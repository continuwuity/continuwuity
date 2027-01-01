mod data;

use std::{
	collections::{HashMap, hash_map::Entry},
	sync::{Arc, OnceLock},
	time::{Duration, Instant},
};

use async_trait::async_trait;
use conduwuit::{
	Error, Result, Server, SyncMutex, debug, debug_info, err, error, info,
	utils::millis_since_unix_epoch, warn,
};
use futures::StreamExt;
use opentelemetry::KeyValue;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, OwnedRoomId, OwnedServerName,
	api::error::ErrorKind, events::TimelineEventType,
};
use serde::{Deserialize, Serialize};
use tokio::{
	sync::{
		Notify, mpsc,
		mpsc::{Sender, UnboundedReceiver, UnboundedSender},
	},
	task::JoinSet,
};

use crate::{
	rooms,
	service::{Args, Dep},
};

pub struct Services {
	event_handler: Dep<rooms::event_handler::Service>,
	server: Arc<Server>,
}

pub struct Service {
	data: data::Data,
	queues: SyncMutex<HashMap<OwnedRoomId, UnboundedSender<(u64, QueueJob)>>>,
	send: OnceLock<Sender<(u64, QueueJob)>>,
	shutdown: Notify,
	services: Services,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: Args<'_>) -> Result<Arc<Self>>
	where
		Self: Sized,
	{
		Ok(Arc::new(Self {
			data: data::Data::new(&args),
			queues: SyncMutex::new(HashMap::new()),
			shutdown: Notify::new(),
			send: OnceLock::new(),
			services: Services {
				event_handler: args.depend("rooms::event_handler"),
				server: args.server.clone(),
			},
		}))
	}

	async fn worker(self: Arc<Self>) -> Result<()> {
		let (send, recv) = mpsc::channel(5);
		self.send
			.set(send)
			.expect("send channel cannot already be set during worker init");
		let mut recv = tokio_stream::wrappers::ReceiverStream::new(recv);
		let mut handles = JoinSet::new();
		let (yielder, mut yielding) = mpsc::channel(5);

		let latest_job_id = self.data.current_job_id().await;
		let backlog_count = self.data.txn_jobid_job.count().await;
		debug!(latest_job_id, backlog_count, "Starting room queue worker");

		let backlog = std::pin::pin!(self.data.stream_all_pending_jobs());
		let mut combined_recv = backlog.chain(&mut recv);

		'a: loop {
			let Some((job_id, job)) = tokio::select! (
				() = self.shutdown.notified() => {
					info!("Shutting down");
					recv.close();
					yielding.close();
					break 'a;
				},
				room_id = yielding.recv() => {
					if let Some(room_id) = room_id {
						self.queues.lock().remove(&room_id);
						continue 'a;
					}
					// None values mean `yielding` has been closed,
					// which means the worker is shutting down.
					break 'a;
				},
				job = combined_recv.next() => job,
			) else {
				warn!("Room queue worker channel closed without shutdown?");
				break 'a;
			};

			let mut queues = self.queues.lock();
			match queues.entry(job.room_id.clone()) {
				| Entry::Occupied(entry) => {
					entry
						.get()
						.send((job_id, job))
						.inspect_err(
							|e| error!(error=?e, %job_id, "failed to send job to existing room worker"),
						)
						.ok();
				},
				| Entry::Vacant(entry) => {
					let room_id = entry.key().to_owned();
					let (sender, receiver) = mpsc::unbounded_channel();
					sender
						.send((job_id, job))
						.inspect_err(
							|e| error!(error=?e, %job_id, "failed to send job to new room worker?"),
						)
						.ok();

					handles.spawn_on(
						Self::room_worker(self.clone(), room_id, receiver, yielder.clone()),
						self.services.server.runtime(),
					);
					entry.insert(sender);
				},
			}
		}

		// If the loop broke, make sure that the shutdown signal was sent, so
		// that any room workers are guaranteed to shut down as soon as
		// possible.
		self.interrupt();

		while let Some(ret) = handles.join_next_with_id().await {
			match ret {
				| Ok((id, ())) => {
					debug_info!(?id, "room queue worker finished");
				},
				| Err(error) => {
					error!(id = ?error.id(), ?error, "room queue worker failed");
				},
			}
		}

		Ok(())
	}

	fn interrupt(&self) { self.shutdown.notify_waiters(); }

	fn name(&self) -> &'static str { module_path!() }
}

impl Service {
	pub async fn new_job(&self, job: QueueJob) -> Result<()> {
		let job_id = self.data.save_job(&job).await?;
		self.send
			.get()
			.expect("send channel must be set before new_job is called")
			.send((job_id, job))
			.await
			.map_err(|e| err!("failed to send PDU to worker: {e}"))
	}

	#[tracing::instrument(skip(self,channel,yielder), fields(%room_id))]
	async fn room_worker(
		self: Arc<Self>,
		room_id: OwnedRoomId,
		mut channel: UnboundedReceiver<(u64, QueueJob)>,
		yielder: Sender<OwnedRoomId>,
	) {
		debug!("Room worker starting up");
		loop {
			let job = tokio::select! {
				() = self.shutdown.notified() => {
					debug!("Room worker shutting down");
					channel.close();
					return;
				},
				() = tokio::time::sleep(Duration::from_mins(5)) => {
					debug!("Room worker self-reaping (no activity in 5 minutes)");
					yielder.send(room_id).await.ok();
					debug!("Room worker reaped. Goodbye.");
					return;
				},
				job = channel.recv() => job
			};
			let Some((job_id, job)) = job else {
				warn!("Room worker channel closed without shutdown?");
				break;
			};
			debug!(
				%job_id,
				event_id=%job.event_id,
				origin=%job.origin,
				backpressure=%channel.len(),
				"Handling incoming job"
			);
			let _room_lock = self
				.services
				.event_handler
				.mutex_federation
				.lock(room_id.as_str())
				.await;
			debug!(%job_id, event_id=%job.event_id, origin=%job.origin, "Acquired room federation lock");

			let event_type = KeyValue::new(
				"type",
				pdu_type_label(job.object.get("type").and_then(CanonicalJsonValue::as_str)),
			);
			let origin_server_ts = job
				.object
				.get("origin_server_ts")
				.and_then(CanonicalJsonValue::as_integer)
				.and_then(|ts| u64::try_from(i64::from(ts)).ok());

			let start = Instant::now();

			let result = self
				.services
				.event_handler
				.handle_incoming_pdu(&job.origin, &job.room_id, &job.event_id, job.object, false)
				.await;
			self.data.finish_job(job_id);

			let outcome = KeyValue::new("outcome", match &result {
				| Ok(_) => "accepted",
				| Err(Error::BadRequest(ErrorKind::Forbidden, ..)) => "forbidden",
				| Err(Error::BadRequest(ErrorKind::InvalidParam | ErrorKind::BadJson, ..)) =>
					"invalid",
				| Err(_) => "error",
			});
			let instruments = &self.services.server.metrics.instruments;
			instruments
				.federation_incoming_pdu_duration
				.record(start.elapsed().as_secs_f64(), std::slice::from_ref(&outcome));
			if let (Ok(_), Some(ts)) = (&result, origin_server_ts) {
				let lag = millis_since_unix_epoch().saturating_sub(ts);
				instruments
					.federation_incoming_pdu_lag
					.record(Duration::from_millis(lag).as_secs_f64(), &[]);
			}
			instruments
				.federation_incoming_pdus
				.add(1, &[event_type, outcome]);
			debug!(event_id=%job.event_id, origin=%job.origin, "Job finished");
		}
	}
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QueueJob {
	pub origin: OwnedServerName,
	pub event_id: OwnedEventId,
	pub room_id: OwnedRoomId,
	pub object: CanonicalJsonObject,
}

/// Known event types, or `other`, so remote servers cannot create new
/// attribute values.
fn pdu_type_label(event_type: Option<&str>) -> String {
	match event_type.map(TimelineEventType::from) {
		| Some(TimelineEventType::_Custom(_)) | None => "other".to_owned(),
		| Some(event_type) => event_type.to_string(),
	}
}
