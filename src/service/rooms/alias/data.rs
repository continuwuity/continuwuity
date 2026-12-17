use std::sync::Arc;

use conduwuit::{Result, utils::stream::TryIgnore};
use database::{Deserialized, Ignore, Interfix, Map};
use futures::{Stream, StreamExt};
use ruma::{OwnedRoomAliasId, OwnedRoomId, RoomAliasId, RoomId};

#[derive(conduwuit_macros::FromDeps)]
pub(crate) struct Data {
	pub(super) alias_userid: Arc<Map>,
	pub(super) alias_roomid: Arc<Map>,
	pub(super) aliasid_alias: Arc<Map>,
}

impl Data {
	#[tracing::instrument(skip(self), level = "debug")]
	pub(crate) async fn resolve_local_alias(&self, alias: &RoomAliasId) -> Result<OwnedRoomId> {
		self.alias_roomid.get(alias.alias()).await.deserialized()
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub(crate) fn local_aliases_for_room<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedRoomAliasId> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.aliasid_alias
			.stream_prefix(&prefix)
			.ignore_err()
			.map(|(_, alias): (Ignore, OwnedRoomAliasId)| alias)
	}
}
