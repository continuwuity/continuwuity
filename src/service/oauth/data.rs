use std::sync::Arc;

use conduwuit::{info, utils::MutexMap};
use database::{Database, Deserialized, Map};
use ruma::{DeviceId, OwnedDeviceId, OwnedUserId, UserId};

use super::SessionInfo;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct SessionLockKey(OwnedUserId, OwnedDeviceId);

impl From<&(&UserId, &DeviceId)> for SessionLockKey {
	fn from((user_id, device_id): &(&UserId, &DeviceId)) -> Self {
		Self((*user_id).to_owned(), (*device_id).to_owned())
	}
}

pub(crate) struct Data {
	pub(super) clientid_clientmetadata: Arc<Map>,
	pub(super) userdeviceid_oauthsessioninfo: Arc<Map>,
	pub(super) refreshtoken_refreshtokeninfo: Arc<Map>,
	pub(super) session_mutex: MutexMap<SessionLockKey, ()>,
}

impl Data {
	pub(crate) fn new(ctx: &crate::BuildCtx) -> Arc<Self> {
		let db: Arc<Database> = ctx.get();
		Arc::new(Self {
			clientid_clientmetadata: db["clientid_clientmetadata"].clone(),
			userdeviceid_oauthsessioninfo: db["userdeviceid_oauthsessioninfo"].clone(),
			refreshtoken_refreshtokeninfo: db["refreshtoken_refreshtokeninfo"].clone(),
			session_mutex: MutexMap::new(),
		})
	}

	pub(crate) async fn get_session_info_for_device(
		&self,
		user_id: &UserId,
		device_id: &DeviceId,
	) -> Option<SessionInfo> {
		self.userdeviceid_oauthsessioninfo
			.qry(&(user_id, device_id))
			.await
			.deserialized::<SessionInfo>()
			.ok()
	}

	pub(crate) async fn remove_session(&self, user_id: &UserId, device_id: &DeviceId) {
		let _lock = self.session_mutex.lock(&(user_id, device_id)).await;
		let session_info = self.get_session_info_for_device(user_id, device_id).await;

		if let Some(session_info) = session_info {
			self.refreshtoken_refreshtokeninfo
				.remove(&session_info.current_refresh_token);
			if let Some(previous_refresh_token) = session_info.previous_refresh_token {
				self.refreshtoken_refreshtokeninfo
					.remove(&previous_refresh_token);
			}
			self.userdeviceid_oauthsessioninfo.del((user_id, device_id));
			info!(?user_id, ?device_id, "Removed OAuth session");
		}
	}
}
