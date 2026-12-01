use std::sync::Arc;

use conduwuit::{Result, utils::stream::TryIgnore};
use database::{Deserialized, Json, Map};

pub(super) struct Data {
	pub global: Arc<Map>,
	jobcounter_mutex: tokio::sync::RwLock<()>,
	pub txn_jobid_job: Arc<Map>,
}

impl Data {
	pub(super) fn new(services: &crate::Args<'_>) -> Self {
		Self {
			global: services.db["global"].clone(),
			jobcounter_mutex: tokio::sync::RwLock::new(()),
			txn_jobid_job: services.db["txn_jobid_job"].clone(),
		}
	}

	/// Returns the current job counter value.
	#[must_use]
	pub(super) async fn current_job_id(&self) -> u64 {
		let _lock = self.jobcounter_mutex.read().await;
		self.global
			.get("txn_jobcounter")
			.await
			.deserialized()
			.unwrap_or_default()
	}

	/// Increments the global job counter, returning the new value.
	#[must_use]
	pub(super) async fn next_job_id(&self) -> u64 {
		let _lock = self.jobcounter_mutex.write().await;
		let current = self
			.global
			.get("txn_jobcounter")
			.await
			.deserialized::<u64>()
			.unwrap_or_default();
		let next = current.checked_add(1).unwrap_or(current);
		self.global.insert("txn_jobcounter", next.to_be_bytes());
		next
	}

	/// Saves a job and returns its ID.
	pub(super) async fn save_job(&self, job: &super::QueueJob) -> Result<u64> {
		let job_id = self.next_job_id().await;
		self.txn_jobid_job.raw_put(job_id.to_be_bytes(), Json(job));
		Ok(job_id)
	}

	/// Removes a job from the database.
	#[inline]
	pub(super) fn finish_job(&self, job_id: u64) {
		self.txn_jobid_job.remove(&job_id.to_be_bytes());
	}

	pub(super) fn stream_all_pending_jobs(
		&self,
	) -> impl futures::Stream<Item = (u64, super::QueueJob)> + '_ {
		self.txn_jobid_job.stream().ignore_err()
	}
}
