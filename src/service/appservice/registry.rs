use std::{collections::BTreeMap, sync::Arc};

use conduwuit::{Result, SyncRwLock, SyncRwLockReadGuard, SyncRwLockWriteGuard, err};
use ruma::{RoomAliasId, UserId, api::appservice::Registration};

use super::RegistrationInfo;

pub(super) type Registrations = BTreeMap<String, RegistrationInfo>;

/// Shared in-memory registry of active appservice registrations.
///
/// Split out from [`appservice::Service`](super::Service) so lower-layer
/// services (such as alias, timeline, and users) can query appservice
/// namespaces and tokens without introducing a dependency cycle.
pub(crate) struct Registry(SyncRwLock<Registrations>);

impl Registry {
	/// Create an empty [`Registry`].
	pub(crate) fn new() -> Arc<Self> { Arc::new(Self(SyncRwLock::new(BTreeMap::new()))) }

	/// Acquire a read guard over the registered appservices map.
	pub(crate) fn read(&self) -> SyncRwLockReadGuard<'_, Registrations> { self.0.read() }

	/// Acquire a write guard over the registered appservices map.
	pub(super) fn write(&self) -> SyncRwLockWriteGuard<'_, Registrations> { self.0.write() }

	/// Return the [`Registration`] for appservice `id`, if registered.
	pub(crate) fn get_registration(&self, id: &str) -> Option<Registration> {
		self.read().get(id).cloned().map(|info| info.registration)
	}

	/// Look up an appservice [`RegistrationInfo`] by its `as_token`.
	pub(crate) fn find_from_token(&self, token: &str) -> Result<RegistrationInfo> {
		self.read()
			.values()
			.find(|info| info.registration.as_token == token)
			.cloned()
			.ok_or_else(|| err!(Request(NotFound("Appservice token not found"))))
	}

	/// Return `true` if any registered appservice exclusively claims `user_id`.
	pub(crate) fn is_exclusive_user_id(&self, user_id: &UserId) -> bool {
		self.read()
			.values()
			.any(|info| info.is_exclusive_user_match(user_id))
	}

	/// Return `true` if `user_id` matches any registered appservice user
	/// namespace (exclusive or non-exclusive).
	pub(crate) fn is_user_id(&self, user_id: &UserId) -> bool {
		self.read().values().any(|info| info.is_user_match(user_id))
	}

	/// Return `true` if any registered appservice exclusively claims `alias`.
	pub(crate) fn is_exclusive_alias(&self, alias: &RoomAliasId) -> bool {
		self.read()
			.values()
			.any(|info| info.aliases.is_exclusive_match(alias.as_str()))
	}
}
