use std::sync::Arc;

use conduwuit::{Result, utils::stream::TryIgnore};
use database::{Deserialized, Ignore, Interfix, Map};
use futures::{Stream, StreamExt};
use ruma::{OwnedRoomAliasId, OwnedRoomId, RoomAliasId, RoomId};

/// Shared room-alias persistence layer, split from
/// [`alias::Service`](super::Service) so lower-layer services can resolve
/// local aliases without introducing a dependency cycle.
#[derive(conduwuit_macros::FromDeps)]
pub(crate) struct Data {
	pub(super) alias_userid: Arc<Map>,
	pub(super) alias_roomid: Arc<Map>,
	pub(super) aliasid_alias: Arc<Map>,
}

impl Data {
	/// Resolve a local [`RoomAliasId`] to its target [`OwnedRoomId`].
	#[tracing::instrument(skip(self), level = "debug")]
	pub(crate) async fn resolve_local_alias(&self, alias: &RoomAliasId) -> Result<OwnedRoomId> {
		self.alias_roomid.get(alias.alias()).await.deserialized()
	}

	/// Stream all local aliases pointing to `room_id`.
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
