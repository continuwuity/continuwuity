use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use super::Capture;
use crate::SyncRwLock;

/// Capture layer state.
pub struct State {
	pub(super) active: SyncRwLock<Vec<Arc<Capture>>>,
	active_count: AtomicUsize,
}

impl Default for State {
	fn default() -> Self { Self::new() }
}

impl State {
	#[must_use]
	pub fn new() -> Self {
		Self {
			active: SyncRwLock::new(Vec::new()),
			active_count: AtomicUsize::new(0),
		}
	}

	#[inline]
	pub(super) fn is_active(&self) -> bool { self.active_count.load(Ordering::Acquire) > 0 }

	pub(super) fn add(&self, capture: &Arc<Capture>) {
		let was_empty = {
			let mut vec = self.active.write();
			let was_empty = vec.is_empty();
			vec.push(capture.clone());
			self.active_count.store(vec.len(), Ordering::Release);
			was_empty
		};

		if was_empty {
			tracing_core::callsite::rebuild_interest_cache();
		}
	}

	pub(super) fn del(&self, capture: &Arc<Capture>) {
		let is_empty = {
			let mut vec = self.active.write();
			let Some(pos) = vec.iter().position(|v| Arc::ptr_eq(v, capture)) else {
				return;
			};
			vec.swap_remove(pos);
			self.active_count.store(vec.len(), Ordering::Release);
			vec.is_empty()
		};

		if is_empty {
			tracing_core::callsite::rebuild_interest_cache();
		}
	}
}
