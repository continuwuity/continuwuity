use std::sync::Arc;

use conduwuit_core::Result;
use conduwuit_database::{Deserialized, Map};
use ruma::RoomId;

use crate::rooms::short::{ShortEventId, ShortStateHash};

/// Shared room-state persistence layer, split from
/// [`state::Service`](super::Service) so lower-layer services (such as
/// `state_accessor`) can query state hashes without introducing a dependency
/// cycle.
#[derive(conduwuit_macros::FromDeps)]
pub(crate) struct Data {
	pub(super) shorteventid_shortstatehash: Arc<Map>,
	pub(super) roomid_shortstatehash: Arc<Map>,
	pub(super) roomid_pduleaves: Arc<Map>,
}

impl Data {
	/// Return the current [`ShortStateHash`] for `room_id`.
	pub(crate) async fn get_room_shortstatehash(
		&self,
		room_id: &RoomId,
	) -> Result<ShortStateHash> {
		self.roomid_shortstatehash.get(room_id).await.deserialized()
	}

	/// Return the [`ShortStateHash`] associated with `shorteventid`.
	pub(crate) async fn get_shortstatehash_for_event(
		&self,
		shorteventid: ShortEventId,
	) -> Result<ShortStateHash> {
		const BUFSIZE: usize = size_of::<ShortEventId>();

		self.shorteventid_shortstatehash
			.aqry::<BUFSIZE, _>(&shorteventid)
			.await
			.deserialized()
	}
}
