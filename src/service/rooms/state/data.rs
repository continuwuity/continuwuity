use std::sync::Arc;

use conduwuit_core::Result;
use conduwuit_database::{Database, Deserialized, Map};
use ruma::RoomId;

use crate::rooms::short::{ShortEventId, ShortStateHash};

pub(crate) struct Data {
	pub(super) shorteventid_shortstatehash: Arc<Map>,
	pub(super) roomid_shortstatehash: Arc<Map>,
	pub(super) roomid_pduleaves: Arc<Map>,
}

impl Data {
	pub(crate) fn new(ctx: &crate::BuildCtx) -> Arc<Self> {
		let db: Arc<Database> = ctx.get();
		Arc::new(Self {
			shorteventid_shortstatehash: db["shorteventid_shortstatehash"].clone(),
			roomid_shortstatehash: db["roomid_shortstatehash"].clone(),
			roomid_pduleaves: db["roomid_pduleaves"].clone(),
		})
	}

	pub(crate) async fn get_room_shortstatehash(
		&self,
		room_id: &RoomId,
	) -> Result<ShortStateHash> {
		self.roomid_shortstatehash.get(room_id).await.deserialized()
	}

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
