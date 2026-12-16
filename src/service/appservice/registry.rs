use std::{collections::BTreeMap, sync::Arc};

use conduwuit::{Result, SyncRwLock, SyncRwLockReadGuard, SyncRwLockWriteGuard, err};
use ruma::{RoomAliasId, UserId, api::appservice::Registration};

use super::RegistrationInfo;

pub(super) type Registrations = BTreeMap<String, RegistrationInfo>;

pub(crate) struct Registry(SyncRwLock<Registrations>);

impl Registry {
	pub(crate) fn new() -> Arc<Self> { Arc::new(Self(SyncRwLock::new(BTreeMap::new()))) }

	pub(crate) fn read(&self) -> SyncRwLockReadGuard<'_, Registrations> { self.0.read() }

	pub(super) fn write(&self) -> SyncRwLockWriteGuard<'_, Registrations> { self.0.write() }

	pub(crate) fn get_registration(&self, id: &str) -> Option<Registration> {
		self.read().get(id).cloned().map(|info| info.registration)
	}

	pub(crate) fn find_from_token(&self, token: &str) -> Result<RegistrationInfo> {
		self.read()
			.values()
			.find(|info| info.registration.as_token == token)
			.cloned()
			.ok_or_else(|| err!(Request(NotFound("Appservice token not found"))))
	}

	pub(crate) fn is_exclusive_user_id(&self, user_id: &UserId) -> bool {
		self.read()
			.values()
			.any(|info| info.is_exclusive_user_match(user_id))
	}

	pub(crate) fn is_user_id(&self, user_id: &UserId) -> bool {
		self.read().values().any(|info| info.is_user_match(user_id))
	}

	pub(crate) fn is_exclusive_alias(&self, alias: &RoomAliasId) -> bool {
		self.read()
			.values()
			.any(|info| info.aliases.is_exclusive_match(alias.as_str()))
	}
}
