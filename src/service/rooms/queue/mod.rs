mod data;
mod metrics;

use std::{
	collections::{HashMap, hash_map::Entry},
	sync::{
		Arc, OnceLock,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use async_trait::async_trait;
use conduwuit::{
	Error, Result, Server, debug, debug_info, err, error, info, utils::millis_since_unix_epoch,
	warn,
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
		Mutex, Notify, mpsc,
		mpsc::{Receiver, Sender},
	},
	task::JoinSet,
};

use crate::{
	config, rooms,
	service::{Args, Dep},
};

pub struct Services {
	config: Dep<config::Service>,
	event_handler: Dep<rooms::event_handler::Service>,
	server: Arc<Server>,
}

pub struct Service {
	data: data::Data,
	queues: Mutex<HashMap<OwnedRoomId, Sender<(u64, QueueJob)>>>,
	roomworker_backpressure: AtomicU64,
	roomworker_active_workers: AtomicU64,
	roomworker_persistent_backlog: AtomicU64,
	roomworker_inflight: AtomicU64,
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
			queues: Mutex::new(HashMap::new()),
			roomworker_backpressure: AtomicU64::new(0),
			roomworker_active_workers: AtomicU64::new(0),
			roomworker_persistent_backlog: AtomicU64::new(0),
			roomworker_inflight: AtomicU64::new(0),
			shutdown: Notify::new(),
			send: OnceLock::new(),
			services: Services {
				config: args.depend("config"),
				event_handler: args.depend("rooms::event_handler"),
				server: args.server.clone(),
			},
		}))
	}

	/// Coordination worker for the room queue that handles incoming queue jobs
	/// and dispatches them to room-specific workers, spawning them if
	/// necessary, and ultimately controlling their lifecycle.
	async fn worker(self: Arc<Self>) -> Result<()> {
		let (send, recv) = mpsc::channel(self.services.config.max_room_worker_backpressure);
		self.send
			.set(send)
			.expect("send channel cannot already be set during worker init");
		let mut recv = tokio_stream::wrappers::ReceiverStream::new(recv);
		let mut handles = JoinSet::new();
		let (yielder, mut yielding) = mpsc::channel(100);

		let latest_job_id = self.data.current_job_id().await;
		let backlog_count = self.data.txn_jobid_job.count().await;
		debug!(latest_job_id, backlog_count, "Starting room queue worker");
		let backlog_count = u64::try_from(backlog_count).unwrap_or(u64::MAX);
		self.roomworker_persistent_backlog
			.store(backlog_count, Ordering::Relaxed);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_persistent_backlog
			.record(backlog_count, &[]);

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
						self.queues.lock().await.remove(&room_id);
						self.decrement_active_workers();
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

			let mut queues = self.queues.lock().await;
			match queues.entry(job.room_id.clone()) {
				| Entry::Occupied(entry) => {
					entry
						.get()
						.send((job_id, job))
						.await
						.inspect_err(|e| {
							error!(error=?e, %job_id, "failed to send job to existing room worker");
							self.services
								.server
								.metrics
								.instruments
								.roomworker_failures
								.add(1, &[KeyValue::new("reason", "send")]);
						})
						.ok()
						.inspect(|()| self.increment_backpressure());
				},
				| Entry::Vacant(entry) => {
					let room_id = entry.key().to_owned();
					let (sender, receiver) =
						mpsc::channel(self.services.config.max_room_worker_backpressure);
					sender
						.send((job_id, job))
						.await
						.inspect_err(|e| {
							error!(error=?e, %job_id, "failed to send job to new room worker?");
							self.services
								.server
								.metrics
								.instruments
								.roomworker_failures
								.add(1, &[KeyValue::new("reason", "send")]);
						})
						.ok()
						.inspect(|()| self.increment_backpressure());

					handles.spawn_on(
						Self::room_worker(self.clone(), room_id, receiver, yielder.clone()),
						self.services.server.runtime(),
					);
					entry.insert(sender);
					self.increment_active_workers();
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
					self.services
						.server
						.metrics
						.instruments
						.roomworker_failures
						.add(1, &[KeyValue::new("reason", "task")]);
				},
			}
		}

		Ok(())
	}

	/// Stops the service, shutting down all room workers immediately, and
	/// resetting metrics back to zero.
	fn interrupt(&self) {
		self.shutdown.notify_waiters();
		self.roomworker_backpressure.store(0, Ordering::Relaxed);
		self.roomworker_active_workers.store(0, Ordering::Relaxed);
		self.roomworker_inflight.store(0, Ordering::Relaxed);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_global_backpressure
			.record(0, &[]);
		let instruments = &self.services.server.metrics.instruments;
		instruments.roomworker_active_workers.record(0, &[]);
		instruments.roomworker_inflight.record(0, &[]);
	}

	fn name(&self) -> &'static str { module_path!() }
}

impl Service {
	/// Creates a new job and sends it to the queue worker for processing.
	/// An error is returned if the job cannot be checkpointed into the database
	/// or if sending to the queue worker fails (which can happen during
	/// shutdown).
	pub async fn new_job(&self, mut job: QueueJob) -> Result<()> {
		job.queued_at_ms = millis_since_unix_epoch();
		let job_id = self.data.save_job(&job).await?;
		self.increment_persistent_backlog();
		self.services
			.server
			.metrics
			.instruments
			.roomworker_jobs_queued
			.add(1, &[]);
		self.send
			.get()
			.expect("send channel must be set before new_job is called")
			.send((job_id, job))
			.await
			.map_err(|e| {
				self.services
					.server
					.metrics
					.instruments
					.roomworker_failures
					.add(1, &[KeyValue::new("reason", "send")]);
				err!("failed to send PDU to worker: {e}")
			})
	}

	/// Per-room worker that handles incoming jobs for a specific room, which
	/// handles incoming jobs on a channel, and shuts down after 5 minutes of
	/// inactivity or when the service is shutting down.
	#[tracing::instrument(skip(self,channel,yielder), fields(%room_id))]
	async fn room_worker(
		self: Arc<Self>,
		room_id: OwnedRoomId,
		mut channel: Receiver<(u64, QueueJob)>,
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
				() = tokio::time::sleep(Duration::from_secs(self.services.server.config.max_room_worker_lifetime)) => {
					debug!("Room worker self-reaping (no activity in {} seconds)", self.services.server.config.max_room_worker_lifetime);
					yielder.send(room_id).await.ok();
					debug!("Room worker reaped. Goodbye.");
					return;
				},
				job = channel.recv() => job
			};
			let Some((job_id, job)) = job else {
				warn!("Room worker channel closed without shutdown?");
				self.services
					.server
					.metrics
					.instruments
					.roomworker_failures
					.add(1, &[KeyValue::new("reason", "channel_closed")]);
				break;
			};
			self.decrement_backpressure();
			self.increment_inflight();
			self.services
				.server
				.metrics
				.instruments
				.roomworker_jobs_received
				.add(1, &[]);
			if job.queued_at_ms != 0 {
				let wait = millis_since_unix_epoch().saturating_sub(job.queued_at_ms);
				self.services
					.server
					.metrics
					.instruments
					.roomworker_queue_wait
					.record(Duration::from_millis(wait).as_secs_f64(), &[]);
			}
			debug!(
				%job_id,
				event_id=%job.event_id,
				origin=%job.origin,
				backpressure=%channel.len(),
				"Handling incoming job"
			);
			let lock_wait_start = Instant::now();
			let _room_lock = self
				.services
				.event_handler
				.mutex_federation
				.lock(room_id.as_str())
				.await;
			self.services
				.server
				.metrics
				.instruments
				.roomworker_federation_lock_wait
				.record(lock_wait_start.elapsed().as_secs_f64(), &[]);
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
			self.decrement_persistent_backlog();
			self.decrement_inflight();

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

/// Represents the data necessary to handle an incoming PDU.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QueueJob {
	pub origin: OwnedServerName,
	pub event_id: OwnedEventId,
	pub room_id: OwnedRoomId,
	pub object: CanonicalJsonObject,
	#[serde(default)]
	pub queued_at_ms: u64,
}

/// Known event types, or `other`, so remote servers cannot create new
/// attribute values.
fn pdu_type_label(event_type: Option<&str>) -> String {
	match event_type.map(TimelineEventType::from) {
		| Some(TimelineEventType::_Custom(_)) | None => "other".to_owned(),
		| Some(event_type) => event_type.to_string(),
	}
}
