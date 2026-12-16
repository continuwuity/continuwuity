use std::sync::Arc;

use conduwuit::{Result, utils::stream::TryIgnore};
use database::{Database, Deserialized, Ignore, Interfix, Map};
use futures::{Stream, StreamExt};
use ruma::{OwnedRoomAliasId, OwnedRoomId, RoomAliasId, RoomId};

pub(crate) struct Data {
	pub(super) alias_userid: Arc<Map>,
	pub(super) alias_roomid: Arc<Map>,
	pub(super) aliasid_alias: Arc<Map>,
}

impl Data {
	pub(crate) fn new(ctx: &crate::BuildCtx) -> Arc<Self> {
		let db: Arc<Database> = ctx.get();
		Arc::new(Self {
			alias_userid: db["alias_userid"].clone(),
			alias_roomid: db["alias_roomid"].clone(),
			aliasid_alias: db["aliasid_alias"].clone(),
		})
	}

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
