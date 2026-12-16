use std::{
	collections::{BTreeSet, HashMap},
	sync::{Arc, atomic::Ordering},
	time::{Duration, SystemTime},
};

use conduwuit::{Result, utils::stream::TryIgnore};
use futures::StreamExt;
use loole::Receiver;
use tokio::{
	select,
	time::{MissedTickBehavior, interval, sleep},
};

use super::{DELAY_ID_LENGTH, ScheduledDelayedEvent, Service};

const PRUNE_INTERVAL: Duration = Duration::from_hours(1);

pub(super) enum QueueUpdate {
	/// Queues the delayed event to be sent at the given time, replacing any
	/// existing entry for it.
	Schedule(SystemTime, String),
	/// Removes a delayed event that was finalized before it was due.
	Remove(String),
}

pub(super) struct SubmissionQueue {
	receiver: Receiver<QueueUpdate>,
	interrupt: Receiver<()>,
	queue: BTreeSet<(SystemTime, String)>,
	send_times: HashMap<String, SystemTime>,
}

impl SubmissionQueue {
	pub(super) fn new(receiver: Receiver<QueueUpdate>, interrupt: Receiver<()>) -> Self {
		Self {
			receiver,
			interrupt,
			queue: BTreeSet::new(),
			send_times: HashMap::new(),
		}
	}

	fn schedule(&mut self, time: SystemTime, delay_id: String) {
		if let Some(old_time) = self.send_times.insert(delay_id.clone(), time) {
			self.queue.remove(&(old_time, delay_id.clone()));
		}
		self.queue.insert((time, delay_id));
	}

	fn remove(&mut self, delay_id: String) {
		if let Some(time) = self.send_times.remove(&delay_id) {
			self.queue.remove(&(time, delay_id));
		}
	}

	fn pop(&mut self) -> Option<String> {
		let (_, delay_id) = self.queue.pop_first()?;
		self.send_times.remove(&delay_id);
		Some(delay_id)
	}
}

pub(super) async fn worker(service: &Arc<Service>) -> Result {
	let mut queue = service
		.submission_queue
		.try_lock()
		.expect("only one delayed events worker should be running");
	let receiver = queue.receiver.clone();
	let interrupt = queue.interrupt.clone();

	let scheduled: Vec<_> = service
		.db
		.delayid_scheduleddelayedevent
		.stream::<'_, &str, ScheduledDelayedEvent>()
		.ignore_err()
		.map(|(delay_id, event)| (event.send_time(), delay_id.to_owned()))
		.collect()
		.await;
	for (time, delay_id) in scheduled {
		queue.schedule(time, delay_id);
	}

	let mut prune = interval(PRUNE_INTERVAL);
	prune.set_missed_tick_behavior(MissedTickBehavior::Delay);

	loop {
		let mem_usage = queue.queue.len().saturating_mul(
			// Each delay ID and send time is stored in both the queue and the
			// index.
			DELAY_ID_LENGTH
				.saturating_add(size_of::<SystemTime>())
				.saturating_mul(2),
		);
		service.mem_usage.store(mem_usage, Ordering::Relaxed);

		let next_due = async {
			let (time, _) = queue.queue.first()?;
			if let Ok(wait) = time.duration_since(SystemTime::now()) {
				sleep(wait).await;
			}

			queue.pop()
		};

		// All of these are cancellation-safe
		select! {
			Some(delay_id) = next_due => {
				// Sent in the background so one slow room doesn't hold up the others.
				let task_service = service.clone();
				service.services.server.runtime().spawn(async move {
					task_service.send_if_due(&delay_id).await;
				});
			},
			Ok(update) = receiver.recv_async() => match update {
				| QueueUpdate::Schedule(time, delay_id) => queue.schedule(time, delay_id),
				| QueueUpdate::Remove(delay_id) => queue.remove(delay_id),
			},
			_ = prune.tick() => {
				let task_service = service.clone();
				service.services.server.runtime().spawn(async move {
					task_service.prune_finalized().await;
				});
			},
			_ = interrupt.recv_async() => break,
		}
	}

	Ok(())
}
