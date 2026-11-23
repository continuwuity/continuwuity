use std::{
	cmp::Reverse,
	collections::BinaryHeap,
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

pub(super) struct SubmissionQueue {
	receiver: Receiver<(SystemTime, String)>,
	interrupt: Receiver<()>,
	queue: BinaryHeap<(Reverse<SystemTime>, String)>,
}

impl SubmissionQueue {
	pub(super) fn new(receiver: Receiver<(SystemTime, String)>, interrupt: Receiver<()>) -> Self {
		Self {
			receiver,
			interrupt,
			queue: BinaryHeap::new(),
		}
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
		.map(|(delay_id, event)| (Reverse(event.send_time()), delay_id.to_owned()))
		.collect()
		.await;
	queue.queue.extend(scheduled);

	let mut prune = interval(PRUNE_INTERVAL);
	prune.set_missed_tick_behavior(MissedTickBehavior::Delay);

	loop {
		let mem_usage = queue
			.queue
			.len()
			.saturating_mul(DELAY_ID_LENGTH.saturating_add(size_of::<SystemTime>()));
		service.mem_usage.store(mem_usage, Ordering::Relaxed);

		let next_due = async {
			let (Reverse(time), _) = queue.queue.peek()?;
			if let Ok(wait) = time.duration_since(SystemTime::now()) {
				sleep(wait).await;
			}

			queue.queue.pop().map(|(_, delay_id)| delay_id)
		};

		// All of these are cancellation-safe
		select! {
			Some(delay_id) = next_due => {
				// Sent in the background so one slow room doesn't hold up the others.
				// Events that were restarted come back through the receiver.
				let task_service = service.clone();
				service.services.server.runtime().spawn(async move {
					if let Some(time) = task_service.send_if_due(&delay_id).await {
						task_service.submission_queue_sender.send((time, delay_id)).ok();
					}
				});
			},
			Ok((time, delay_id)) = receiver.recv_async() => {
				queue.queue.push((Reverse(time), delay_id));
			},
			_ = prune.tick() => service.prune_finalized().await,
			_ = interrupt.recv_async() => break,
		}
	}

	Ok(())
}
