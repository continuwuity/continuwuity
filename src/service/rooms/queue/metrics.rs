use std::sync::atomic::Ordering;

impl super::Service {
	#[inline]
	pub(super) fn increment_active_workers(&self) {
		let count = self
			.roomworker_active_workers
			.fetch_add(1, Ordering::Relaxed)
			.saturating_add(1);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_active_workers
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn decrement_active_workers(&self) {
		let count = self
			.roomworker_active_workers
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_sub(1))
			.unwrap_or_else(|count| count);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_active_workers
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn increment_backpressure(&self) {
		let count = self
			.roomworker_backpressure
			.fetch_add(1, Ordering::Relaxed)
			.saturating_add(1);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_global_backpressure
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn decrement_backpressure(&self) {
		let count = self
			.roomworker_backpressure
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_sub(1))
			.unwrap_or_else(|count| count);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_global_backpressure
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn increment_persistent_backlog(&self) {
		let count = self
			.roomworker_persistent_backlog
			.fetch_add(1, Ordering::Relaxed)
			.saturating_add(1);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_persistent_backlog
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn decrement_persistent_backlog(&self) {
		let count = self
			.roomworker_persistent_backlog
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_sub(1))
			.unwrap_or_else(|count| count);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_persistent_backlog
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn increment_inflight(&self) {
		let count = self
			.roomworker_inflight
			.fetch_add(1, Ordering::Relaxed)
			.saturating_add(1);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_inflight
			.record(count, &[]);
	}

	#[inline]
	pub(super) fn decrement_inflight(&self) {
		let count = self
			.roomworker_inflight
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_sub(1))
			.unwrap_or_else(|count| count);
		self.services
			.server
			.metrics
			.instruments
			.roomworker_inflight
			.record(count, &[]);
	}
}
