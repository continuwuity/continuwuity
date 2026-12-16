mod submission_queue;

use std::{
	collections::BTreeMap,
	fmt::Write,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::{Duration, SystemTime},
};

use async_trait::async_trait;
use conduwuit::{
	Err, Error, Result, Server, debug_warn, err, error,
	matrix::pdu::{PartialPdu, sticky},
	utils::{
		self, MutexMap,
		stream::{ReadyExt, TryIgnore},
	},
};
use database::{Deserialized, Ignore, Interfix, Json, Map};
use futures::StreamExt;
use http::StatusCode;
use loole::Sender;
use ruma::{
	DeviceId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedTransactionId,
	OwnedUserId, TransactionId, UserId,
	api::{
		client::delayed_events::{
			DelayedEvent, DelayedEventCancelled, DelayedEventError, DelayedEventOutcome,
			DelayedEventSent, FinalizedDelayedEvent as FinalizedDelayedEventData,
			update_delayed_event::UpdateAction,
		},
		error::{ErrorKind, LimitExceededErrorData, RetryAfter, StandardErrorBody},
	},
	events::{AnyTimelineEventContent, TimelineEventType, sticky::StickyDurationMs},
	serde::Raw,
};
use serde::{Deserialize, Serialize};
use submission_queue::{QueueUpdate, SubmissionQueue};
use tokio::sync::Mutex;

use crate::{Dep, config, rooms, transactions, users};

const DELAY_ID_LENGTH: usize = 32;

/// The retention limits for finalized delayed events recommended by MSC4140.
const FINALIZED_RETENTION: Duration = Duration::from_hours(7 * 24);
const MAX_FINALIZED_PER_USER: usize = 1000;

struct Data {
	delayid_scheduleddelayedevent: Arc<Map>,
	delayid_finalizeddelayedevent: Arc<Map>,
	useriddelayid: Arc<Map>,
	useridfinalizedtsdelayid: Arc<Map>,
}

struct Services {
	server: Arc<Server>,
	config: Dep<config::Service>,
	state: Dep<rooms::state::Service>,
	timeline: Dep<rooms::timeline::Service>,
	transactions: Dep<transactions::Service>,
	users: Dep<users::Service>,
}

pub struct Service {
	db: Data,
	services: Services,

	/// Ensures each delayed event is only finalized once.
	event_locks: MutexMap<String, ()>,
	transaction_locks: MutexMap<OwnedUserId, ()>,
	submission_queue: Mutex<SubmissionQueue>,
	submission_queue_sender: Sender<QueueUpdate>,
	interrupt: Sender<()>,
	mem_usage: AtomicUsize,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		let (sender, receiver) = loole::unbounded();
		let (interrupt_sender, interrupt_receiver) = loole::bounded(1);

		Ok(Arc::new(Self {
			db: Data {
				delayid_scheduleddelayedevent: args.db["delayid_scheduleddelayedevent"].clone(),
				delayid_finalizeddelayedevent: args.db["delayid_finalizeddelayedevent"].clone(),
				useriddelayid: args.db["useriddelayid"].clone(),
				useridfinalizedtsdelayid: args.db["useridfinalizedtsdelayid"].clone(),
			},
			services: Services {
				server: args.server.clone(),
				config: args.depend::<config::Service>("config"),
				state: args.depend::<rooms::state::Service>("rooms::state"),
				timeline: args.depend::<rooms::timeline::Service>("rooms::timeline"),
				transactions: args.depend::<transactions::Service>("transactions"),
				users: args.depend::<users::Service>("users"),
			},
			event_locks: MutexMap::new(),
			transaction_locks: MutexMap::new(),
			submission_queue: Mutex::new(SubmissionQueue::new(receiver, interrupt_receiver)),
			submission_queue_sender: sender,
			interrupt: interrupt_sender,
			mem_usage: AtomicUsize::new(0),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result { submission_queue::worker(&self).await }

	fn interrupt(&self) { self.interrupt.try_send(()).ok(); }

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let mem_usage = self.mem_usage.load(Ordering::Relaxed);
		writeln!(out, "submission_queue: {mem_usage} bytes")?;

		Ok(())
	}
}

pub struct NewDelayedEvent {
	pub room_id: OwnedRoomId,
	pub event_type: TimelineEventType,
	pub state_key: Option<String>,
	pub content: Raw<AnyTimelineEventContent>,
	pub delay: Duration,
	pub timestamp: Option<MilliSecondsSinceUnixEpoch>,
	pub sticky_duration_ms: Option<StickyDurationMs>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ScheduledDelayedEvent {
	user_id: OwnedUserId,
	room_id: OwnedRoomId,
	event_type: TimelineEventType,
	state_key: Option<String>,
	content: Raw<AnyTimelineEventContent>,
	delay: Duration,
	delayed_since: SystemTime,
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
	sticky_duration_ms: Option<StickyDurationMs>,
}

impl ScheduledDelayedEvent {
	fn send_time(&self) -> SystemTime {
		// Can't overflow on Unix, where SystemTime holds i64 seconds and the
		// delay is at most u64::MAX milliseconds.
		self.delayed_since
			.checked_add(self.delay)
			.expect("send time must not overflow SystemTime")
	}

	fn into_delayed_event(self, delay_id: String) -> DelayedEvent {
		DelayedEvent::new(
			delay_id,
			self.room_id,
			self.event_type,
			self.state_key,
			self.content,
			self.delay,
			MilliSecondsSinceUnixEpoch::from_system_time(self.delayed_since)
				.unwrap_or_else(MilliSecondsSinceUnixEpoch::now),
		)
	}
}

#[derive(Debug, Serialize, Deserialize)]
struct FinalizedDelayedEvent {
	event: ScheduledDelayedEvent,
	finalized: FinalizedDelayedEventData,
}

impl FinalizedDelayedEvent {
	fn into_delayed_event(self, delay_id: String) -> DelayedEvent {
		let mut event = self.event.into_delayed_event(delay_id);
		event.finalized = Some(self.finalized);
		event
	}

	fn satisfies(&self, action: &UpdateAction) -> bool {
		matches!(
			(action, &self.finalized.outcome),
			(UpdateAction::Send, DelayedEventOutcome::Sent(_))
				| (
					UpdateAction::Cancel,
					DelayedEventOutcome::Cancelled(_) | DelayedEventOutcome::Error(_)
				)
		)
	}
}

impl Service {
	/// Returns the maximum delay users may request, or `None` if delayed events
	/// are disabled.
	#[must_use]
	pub fn max_delay(&self) -> Option<Duration> {
		let config = &self.services.config;
		(config.delayed_events_max_delay_ms > 0 && config.delayed_events_max_scheduled > 0)
			.then(|| Duration::from_millis(config.delayed_events_max_delay_ms))
	}

	/// Stores a new delayed event and queues it for sending, returning its
	/// delay ID. Retries with the same transaction ID return the same delay ID.
	pub async fn schedule(
		&self,
		user_id: &UserId,
		device_id: Option<&DeviceId>,
		txn_id: &TransactionId,
		event: NewDelayedEvent,
	) -> Result<String> {
		let txn_id: OwnedTransactionId = format!("delayed_event/{txn_id}").into();
		let _lock = self.transaction_locks.lock(user_id).await;

		if let Ok(response) = self
			.services
			.transactions
			.get_client_txn(user_id, device_id, &txn_id)
			.await
		{
			return utils::string_from_bytes(&response)
				.map_err(|e| err!(Database("Invalid delay ID in transaction data: {e}")));
		}

		self.check_scheduled_limit(user_id).await?;

		let delay_id = utils::random_string(DELAY_ID_LENGTH);
		let event = ScheduledDelayedEvent {
			user_id: user_id.to_owned(),
			room_id: event.room_id,
			event_type: event.event_type,
			state_key: event.state_key,
			content: event.content,
			delay: event.delay,
			delayed_since: SystemTime::now(),
			timestamp: event.timestamp,
			sticky_duration_ms: event.sticky_duration_ms,
		};
		let send_time = event.send_time();

		self.db
			.delayid_scheduleddelayedevent
			.raw_put(&delay_id, Json(&event));
		self.db
			.useriddelayid
			.put_raw((user_id, delay_id.as_str()), []);
		self.services.transactions.add_client_txnid(
			user_id,
			device_id,
			&txn_id,
			delay_id.as_bytes(),
		);

		self.submission_queue_sender
			.send(QueueUpdate::Schedule(send_time, delay_id.clone()))
			.map_err(|_| err!("The delayed events worker is not running"))?;

		Ok(delay_id)
	}

	/// Returns `M_LIMIT_EXCEEDED` if the user already has the maximum number of
	/// delayed events scheduled, with `Retry-After` set to when the next one is
	/// due.
	async fn check_scheduled_limit(&self, user_id: &UserId) -> Result {
		let max_scheduled = usize::try_from(self.services.config.delayed_events_max_scheduled)
			.unwrap_or(usize::MAX);

		let send_times: Vec<SystemTime> = self
			.user_delay_ids(user_id)
			.filter_map(async |delay_id| {
				self.get_scheduled(&delay_id)
					.await
					.map(|event| event.send_time())
			})
			.collect()
			.await;

		if send_times.len() < max_scheduled {
			return Ok(());
		}

		let retry_after = send_times
			.iter()
			.min()
			.and_then(|time| time.duration_since(SystemTime::now()).ok())
			.unwrap_or_default();
		let retry_after = Duration::from_secs(
			retry_after
				.as_millis()
				// MSC4140 requires rounding up to the nearest second.
				.div_ceil(1000)
				.try_into()
				.unwrap_or(u64::MAX),
		);

		let mut data = LimitExceededErrorData::new();
		data.retry_after = Some(RetryAfter::Delay(retry_after));

		Err(Error::Request(
			ErrorKind::LimitExceeded(data),
			"The maximum number of delayed events has been reached.".into(),
			StatusCode::TOO_MANY_REQUESTS,
		))
	}

	/// Restarts, sends or cancels one of the user's delayed events. Repeating
	/// an action on an event that was already finalized the same way succeeds,
	/// and conflicting actions return 409.
	pub async fn update(&self, user_id: &UserId, delay_id: &str, action: UpdateAction) -> Result {
		let _lock = self.event_locks.lock(delay_id).await;

		if let Some(mut event) = self.get_scheduled(delay_id).await {
			if event.user_id != user_id {
				return Err!(Request(NotFound("No delayed event with this ID was found.")));
			}

			return match action {
				| UpdateAction::Restart => {
					event.delayed_since = SystemTime::now();
					self.db
						.delayid_scheduleddelayedevent
						.raw_put(delay_id, Json(&event));
					self.queue(QueueUpdate::Schedule(event.send_time(), delay_id.to_owned()));
					Ok(())
				},
				| UpdateAction::Send => {
					// On error, the event stays scheduled, as recommended by
					// MSC4140.
					let event_id = self.send(delay_id, &event).await?;
					self.finalize(
						delay_id,
						event,
						DelayedEventOutcome::Sent(DelayedEventSent::new(event_id)),
					)
					.await;
					Ok(())
				},
				| UpdateAction::Cancel => {
					self.finalize(
						delay_id,
						event,
						DelayedEventOutcome::Cancelled(DelayedEventCancelled::new()),
					)
					.await;
					Ok(())
				},
				| _ => Err!(Request(InvalidParam("Unknown delayed event action."))),
			};
		}

		match self.get_finalized(delay_id).await {
			| Some(finalized) if finalized.event.user_id == user_id =>
				if finalized.satisfies(&action) {
					Ok(())
				} else {
					Err(Error::Request(
						ErrorKind::Unknown,
						"The delayed event has already been finalized with a different outcome."
							.into(),
						StatusCode::CONFLICT,
					))
				},
			| _ => Err!(Request(NotFound("No delayed event with this ID was found."))),
		}
	}

	/// Returns one of the user's delayed events, whether scheduled or
	/// finalized.
	pub async fn get(&self, user_id: &UserId, delay_id: &str) -> Result<DelayedEvent> {
		if let Some(event) = self.get_scheduled(delay_id).await
			&& event.user_id == user_id
		{
			return Ok(event.into_delayed_event(delay_id.to_owned()));
		}

		if let Some(finalized) = self.get_finalized(delay_id).await
			&& finalized.event.user_id == user_id
		{
			return Ok(finalized.into_delayed_event(delay_id.to_owned()));
		}

		Err!(Request(NotFound("No delayed event with this ID was found.")))
	}

	/// Removes a user's scheduled delayed events without keeping them for
	/// lookup, for account deactivation.
	pub async fn remove_all_for_user(&self, user_id: &UserId) {
		self.user_delay_ids(user_id)
			.for_each(async |delay_id| {
				let _lock = self.event_locks.lock(delay_id.as_str()).await;
				self.db
					.delayid_scheduleddelayedevent
					.remove(delay_id.as_str());
				self.db.useriddelayid.del((user_id, delay_id.as_str()));
				self.queue(QueueUpdate::Remove(delay_id));
			})
			.await;
	}

	/// Updates the worker's submission queue. This only fails if the worker has
	/// stopped, and it rebuilds the queue from the database when it starts.
	fn queue(&self, update: QueueUpdate) { self.submission_queue_sender.send(update).ok(); }

	/// Sends the delayed event if it is due, otherwise requeues it for its send
	/// time. Called by the worker, which records any error on the finalized
	/// event as there is no client to return it to.
	async fn send_if_due(&self, delay_id: &str) {
		let _lock = self.event_locks.lock(delay_id).await;

		let Some(event) = self.get_scheduled(delay_id).await else {
			return;
		};

		let send_time = event.send_time();
		if send_time > SystemTime::now() {
			self.queue(QueueUpdate::Schedule(send_time, delay_id.to_owned()));
			return;
		}

		let outcome = match self.send(delay_id, &event).await {
			| Ok(event_id) => DelayedEventOutcome::Sent(DelayedEventSent::new(event_id)),
			| Err(error) => {
				debug_warn!(%delay_id, %error, "Failed to send delayed event");
				let error = StandardErrorBody::new(error.kind(), error.message());
				DelayedEventOutcome::Error(DelayedEventError::new(error))
			},
		};
		self.finalize(delay_id, event, outcome).await;
	}

	/// Sends the delayed event into its room with the same checks as a normal
	/// send, using the room state at the time of sending.
	async fn send(&self, delay_id: &str, event: &ScheduledDelayedEvent) -> Result<OwnedEventId> {
		if self.services.users.is_suspended(&event.user_id).await? {
			return Err!(Request(UserSuspended(
				"You cannot perform this action while suspended."
			)));
		}

		let content = event.content.clone().into_json();

		let redacts = (event.event_type == TimelineEventType::RoomRedaction)
			.then(|| serde_json::from_str::<MaybeRedaction>(content.get()).ok())
			.flatten()
			.and_then(|redaction| redaction.redacts);

		let mut unsigned = BTreeMap::new();
		unsigned.insert("delay_id".to_owned(), delay_id.into());

		let partial_pdu = PartialPdu {
			event_type: event.event_type.clone(),
			content,
			state_key: event.state_key.clone().map(Into::into),
			timestamp: event.timestamp,
			sticky: event.sticky_duration_ms.map(sticky::object),
			unsigned: Some(unsigned),
			redacts,
		};

		let state_lock = if event.state_key.is_some() {
			Some(&self.services.state.mutex.lock(&event.room_id).await)
		} else {
			None
		};
		self.services
			.timeline
			.send_timeline_event(partial_pdu, &event.user_id, &event.room_id, state_lock)
			.await
	}

	/// Moves a scheduled delayed event to the finalized events, where it can
	/// still be looked up until it is pruned.
	async fn finalize(
		&self,
		delay_id: &str,
		event: ScheduledDelayedEvent,
		outcome: DelayedEventOutcome,
	) {
		let user_id = event.user_id.clone();
		let finalized_ts = MilliSecondsSinceUnixEpoch::now();

		// The finalized event is written before the scheduled one is removed,
		// so it isn't lost if the server stops in between.
		self.db.delayid_finalizeddelayedevent.raw_put(
			delay_id,
			Json(FinalizedDelayedEvent {
				event,
				finalized: FinalizedDelayedEventData::new(outcome, finalized_ts),
			}),
		);
		self.db
			.useridfinalizedtsdelayid
			.put_raw((&user_id, u64::from(finalized_ts.get()), delay_id), []);
		self.db.useriddelayid.del((&user_id, delay_id));
		self.db.delayid_scheduleddelayedevent.remove(delay_id);
		self.queue(QueueUpdate::Remove(delay_id.to_owned()));

		self.limit_finalized(&user_id).await;
	}

	/// Removes the user's oldest finalized delayed events beyond
	/// [`MAX_FINALIZED_PER_USER`].
	async fn limit_finalized(&self, user_id: &UserId) {
		let prefix = (user_id, Interfix);
		let count = self
			.db
			.useridfinalizedtsdelayid
			.keys_prefix_raw(&prefix)
			.count()
			.await;

		self.db
			.useridfinalizedtsdelayid
			.keys_prefix(&prefix)
			.ignore_err()
			.take(count.saturating_sub(MAX_FINALIZED_PER_USER))
			.ready_for_each(|(_, finalized_ts, delay_id): (Ignore, u64, &str)| {
				self.remove_finalized(user_id, finalized_ts, delay_id);
			})
			.await;
	}

	fn remove_finalized(&self, user_id: &UserId, finalized_ts: u64, delay_id: &str) {
		self.db
			.useridfinalizedtsdelayid
			.del((user_id, finalized_ts, delay_id));
		self.db.delayid_finalizeddelayedevent.remove(delay_id);
	}

	/// Removes finalized delayed events older than [`FINALIZED_RETENTION`].
	/// Called periodically by the worker. Only the index keys are scanned, so
	/// the events themselves are never deserialized.
	async fn prune_finalized(&self) {
		let Some(cutoff) = SystemTime::now()
			.checked_sub(FINALIZED_RETENTION)
			.and_then(MilliSecondsSinceUnixEpoch::from_system_time)
		else {
			return;
		};
		let cutoff = u64::from(cutoff.get());

		self.db
			.useridfinalizedtsdelayid
			.keys::<(OwnedUserId, u64, &str)>()
			.ignore_err()
			.ready_filter(|(_, finalized_ts, _)| *finalized_ts < cutoff)
			.ready_for_each(|(user_id, finalized_ts, delay_id)| {
				self.remove_finalized(&user_id, finalized_ts, delay_id);
			})
			.await;
	}

	async fn get_scheduled(&self, delay_id: &str) -> Option<ScheduledDelayedEvent> {
		self.db
			.delayid_scheduleddelayedevent
			.get(delay_id)
			.await
			.deserialized()
			.inspect_err(|e| {
				if !e.is_not_found() {
					error!(%delay_id, "Invalid scheduled delayed event in the database: {e}");
				}
			})
			.ok()
	}

	async fn get_finalized(&self, delay_id: &str) -> Option<FinalizedDelayedEvent> {
		self.db
			.delayid_finalizeddelayedevent
			.get(delay_id)
			.await
			.deserialized()
			.inspect_err(|e| {
				if !e.is_not_found() {
					error!(%delay_id, "Invalid finalized delayed event in the database: {e}");
				}
			})
			.ok()
	}

	/// Streams the delay IDs of the user's scheduled delayed events.
	fn user_delay_ids<'a>(
		&'a self,
		user_id: &'a UserId,
	) -> impl futures::Stream<Item = String> + Send + 'a {
		self.db
			.useriddelayid
			.keys_prefix(&(user_id, Interfix))
			.ignore_err()
			.map(|(_, delay_id): (Ignore, &str)| delay_id.to_owned())
	}
}

#[derive(Deserialize)]
struct MaybeRedaction {
	redacts: Option<OwnedEventId>,
}
