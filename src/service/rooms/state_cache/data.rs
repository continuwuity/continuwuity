use std::sync::Arc;

use conduwuit::utils::stream::TryIgnore;
use database::{Ignore, Interfix, Map};
use futures::{Stream, StreamExt};
use ruma::{OwnedUserId, RoomId, UserId};

/// Shared room membership cache persistence layer, split from
/// [`state_cache::Service`](super::Service) so lower-layer services can query
/// room membership without introducing a dependency cycle.
#[derive(conduwuit_macros::FromDeps)]
pub(crate) struct Data {
	pub(super) roomid_invitedcount: Arc<Map>,
	pub(super) roomid_inviteviaservers: Arc<Map>,
	pub(super) roomid_joinedcount: Arc<Map>,
	pub(super) roomserverids: Arc<Map>,
	pub(super) roomuserid_invitecount: Arc<Map>,
	pub(super) roomuserid_joined: Arc<Map>,
	pub(super) roomuserid_leftcount: Arc<Map>,
	pub(super) roomuserid_knockedcount: Arc<Map>,
	pub(super) roomuseroncejoinedids: Arc<Map>,
	pub(super) serverroomids: Arc<Map>,
	pub(super) userroomid_invitestate: Arc<Map>,
	pub(super) userroomid_joined: Arc<Map>,
	pub(super) userroomid_leftstate: Arc<Map>,
	pub(super) userroomid_knockedstate: Arc<Map>,
	pub(super) userroomid_invitesender: Arc<Map>,
}

impl Data {
	/// Stream all currently joined user IDs in `room_id`.
	pub(crate) fn room_members<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.roomuserid_joined
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, user_id): (Ignore, OwnedUserId)| user_id)
	}

	/// Return `true` if `user_id` is currently joined to `room_id`.
	pub(crate) async fn is_joined<'a>(
		&'a self,
		user_id: &'a UserId,
		room_id: &'a RoomId,
	) -> bool {
		let key = (user_id, room_id);
		self.userroomid_joined.qry(&key).await.is_ok()
	}

	/// Return `true` if `user_id` currently has a pending invite to `room_id`.
	pub(crate) async fn is_invited(&self, user_id: &UserId, room_id: &RoomId) -> bool {
		let key = (user_id, room_id);
		self.userroomid_invitestate.qry(&key).await.is_ok()
	}
}
