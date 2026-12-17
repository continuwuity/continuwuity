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
	///
	/// Defaults to deriving the module path from
	/// [`std::any::type_name_of_val`], stripping the crate prefix and trailing
	/// `::Service`.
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

/// Construct a dependency-holder or store from [`BuildCtx`].
///
/// Usually derived via `#[derive(conduwuit_macros::FromDeps)]`.
pub(crate) trait FromDeps: Sized {
	/// Construct from dependencies
	fn from_deps(ctx: &BuildCtx) -> Self;
}

/// Constructor for services and shared data stores built during
/// [`Services::build`](crate::Services::build).
pub(crate) trait Build: Sized {
	/// Construct and return a shared handle to `Self` using `ctx`.
	fn build(ctx: &BuildCtx) -> Result<Arc<Self>>;
}

impl<T: FromDeps> Build for T {
	fn build(ctx: &BuildCtx) -> Result<Arc<Self>> { Ok(Arc::new(Self::from_deps(ctx))) }
}

/// Type-keyed dependency container used during [`Services::build`](crate::Services::build)
/// to construct services and shared data stores.
pub(crate) struct BuildCtx {
	map: HashMap<TypeId, Box<dyn Any>>,
	lifecycle: Vec<Weak<dyn Service>>,
}

impl BuildCtx {
	/// Create an empty [`BuildCtx`].
	pub(crate) fn new() -> Self {
		Self {
			map: HashMap::new(),
			lifecycle: Vec::new(),
		}
	}

	/// Insert a value keyed by its concrete type `T` and return it.
	///
	/// Panics if an entry for `T` already exists. Use this for non-lifecycle
	/// values (e.g. `Server`, `Database`, shared `Data` stores, or non-worker
	/// services).
	pub(crate) fn insert<T: Clone + 'static>(&mut self, val: T) -> T {
		let prev = self.map.insert(TypeId::of::<T>(), Box::new(val.clone()));
		assert!(prev.is_none(), "duplicate BuildCtx entry for {}", type_name::<T>());
		val
	}

	/// Register a lifecycle [`Service`] in both the type map and the ordered
	/// lifecycle list, returning the `Arc<S>`.
	///
	/// Stores a [`Weak`] reference in the lifecycle list so that it never
	/// retains services or creates reference cycles on shutdown.
	pub(crate) fn register<S: Service + 'static>(&mut self, service: Arc<S>) -> Arc<S> {
		let dyn_service: Arc<dyn Service> = service.clone();
		trace!("built service #{}: {:?}", self.lifecycle.len(), dyn_service.name());
		self.lifecycle.push(Arc::downgrade(&dyn_service));
		self.insert(service)
	}

	/// Retrieve a cloned dependency of type `T`.
	///
	/// Panics if `T` has not been inserted yet (for example, if build order
	/// violates topological dependency order).
	pub(crate) fn get<T: Clone + 'static>(&self) -> T {
		self.map
			.get(&TypeId::of::<T>())
			.and_then(|v| v.downcast_ref::<T>())
			.unwrap_or_else(|| panic!("missing BuildCtx dependency: {}", type_name::<T>()))
			.clone()
	}

	/// Look up a database column [`database::Map`] by name from the registered
	/// [`database::Database`].
	pub(crate) fn map(&self, name: &str) -> Arc<database::Map> {
		self.get::<Arc<database::Database>>()[name].clone()
	}

	/// Construct a [`Build`] type `T` from `self` and insert it into the
	/// context without registering a lifecycle worker.
	pub(crate) fn build<T: Build + 'static>(&mut self) -> Result<Arc<T>> {
		let val = T::build(self)?;
		Ok(self.insert(val))
	}

	/// Construct a lifecycle [`Service`] `S` via [`Build::build`] and register
	/// it in both the context and the lifecycle list.
	pub(crate) fn build_service<S: Service + Build + 'static>(&mut self) -> Result<Arc<S>> {
		let service = S::build(self)?;
		Ok(self.register(service))
	}

	/// Consume this context and return the ordered lifecycle list of weak
	/// service handles.
	pub(crate) fn into_lifecycle(self) -> Arc<[Weak<dyn Service>]> { self.lifecycle.into() }
}
