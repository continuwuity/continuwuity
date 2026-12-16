use std::sync::Arc;

use conduwuit::utils::stream::TryIgnore;
use database::{Database, Ignore, Interfix, Map};
use futures::{Stream, StreamExt};
use ruma::{OwnedUserId, RoomId, UserId};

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
	pub(crate) fn new(ctx: &crate::BuildCtx) -> Arc<Self> {
		let db: Arc<Database> = ctx.get();
		Arc::new(Self {
			roomid_invitedcount: db["roomid_invitedcount"].clone(),
			roomid_inviteviaservers: db["roomid_inviteviaservers"].clone(),
			roomid_joinedcount: db["roomid_joinedcount"].clone(),
			roomserverids: db["roomserverids"].clone(),
			roomuserid_invitecount: db["roomuserid_invitecount"].clone(),
			roomuserid_joined: db["roomuserid_joined"].clone(),
			roomuserid_leftcount: db["roomuserid_leftcount"].clone(),
			roomuserid_knockedcount: db["roomuserid_knockedcount"].clone(),
			roomuseroncejoinedids: db["roomuseroncejoinedids"].clone(),
			serverroomids: db["serverroomids"].clone(),
			userroomid_invitestate: db["userroomid_invitestate"].clone(),
			userroomid_joined: db["userroomid_joined"].clone(),
			userroomid_leftstate: db["userroomid_leftstate"].clone(),
			userroomid_knockedstate: db["userroomid_knockedstate"].clone(),
			userroomid_invitesender: db["userroomid_invitesender"].clone(),
		})
	}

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

	pub(crate) async fn is_joined<'a>(
		&'a self,
		user_id: &'a UserId,
		room_id: &'a RoomId,
	) -> bool {
		let key = (user_id, room_id);
		self.userroomid_joined.qry(&key).await.is_ok()
	}

	pub(crate) async fn is_invited(&self, user_id: &UserId, room_id: &RoomId) -> bool {
		let key = (user_id, room_id);
		self.userroomid_invitestate.qry(&key).await.is_ok()
	}
}
