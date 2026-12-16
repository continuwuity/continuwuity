use std::{
	any::{Any, TypeId, type_name},
	collections::HashMap,
	fmt::Write,
	sync::{Arc, Weak},
};

use async_trait::async_trait;
use conduwuit::{Result, trace};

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

pub(crate) trait FromDeps: Sized {
	fn from_deps(ctx: &BuildCtx) -> Self;
}

pub(crate) struct BuildCtx {
	map: HashMap<TypeId, Box<dyn Any>>,
	lifecycle: Vec<Weak<dyn Service>>,
}

impl BuildCtx {
	pub(crate) fn new() -> Self {
		Self {
			map: HashMap::new(),
			lifecycle: Vec::new(),
		}
	}

	pub(crate) fn insert<T: Clone + 'static>(&mut self, val: T) -> T {
		let prev = self.map.insert(TypeId::of::<T>(), Box::new(val.clone()));
		assert!(prev.is_none(), "duplicate BuildCtx entry for {}", type_name::<T>());
		val
	}

	pub(crate) fn register<S: Service + 'static>(&mut self, service: Arc<S>) -> Arc<S> {
		let dyn_service: Arc<dyn Service> = service.clone();
		trace!("built service #{}: {:?}", self.lifecycle.len(), dyn_service.name());
		self.lifecycle.push(Arc::downgrade(&dyn_service));
		self.insert(service)
	}

	pub(crate) fn get<T: Clone + 'static>(&self) -> T {
		self.map
			.get(&TypeId::of::<T>())
			.and_then(|v| v.downcast_ref::<T>())
			.unwrap_or_else(|| panic!("missing BuildCtx dependency: {}", type_name::<T>()))
			.clone()
	}

	pub(crate) fn into_lifecycle(self) -> Arc<[Weak<dyn Service>]> { self.lifecycle.into() }
}
