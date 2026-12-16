use std::{
	collections::BTreeMap,
	fmt::Write,
	sync::{Arc, Weak},
};

use async_trait::async_trait;
use conduwuit::{Result, SyncRwLock};

/// Abstract interface for a Service
#[async_trait]
pub(crate) trait Service: Send + Sync {
	/// Implement the service's worker loop. The service manager spawns a
	/// task and calls this function after all services have been built.
	async fn worker(self: Arc<Self>) -> Result<()> { Ok(()) }

	/// Interrupt the service. This is sent to initiate a graceful shutdown.
	/// The service worker should return from its work loop.
	fn interrupt(&self) {}

	/// Clear any caches or similar runtime state.
	async fn clear_cache(&self) {}

	/// Memory usage report in a markdown string.
	async fn memory_usage(&self, _out: &mut (dyn Write + Send)) -> Result { Ok(()) }

	/// Return the name of the service.
	fn name(&self) -> &str {
		let full = std::any::type_name_of_val(self);
		let without_crate = full.split_once("::").map_or(full, |(_, rest)| rest);
		without_crate
			.strip_suffix("::Service")
			.unwrap_or(without_crate)
	}

	/// Return true if the service worker opts out of the tokio cooperative
	/// budgeting. This can reduce tail latency at the risk of event loop
	/// starvation.
	fn unconstrained(&self) -> bool { false }
}

pub(crate) type Map = SyncRwLock<MapType>;
pub(crate) type MapType = BTreeMap<MapKey, MapVal>;
pub(crate) type MapVal = Weak<dyn Service>;
pub(crate) type MapKey = String;
