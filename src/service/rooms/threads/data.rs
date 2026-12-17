use std::sync::Arc;

use conduwuit_core::{Result, matrix::pdu::RawPduId};
use conduwuit_database::{Deserialized, Map};
use ruma::{EventId, OwnedUserId, UserId};

use crate::rooms;

#[derive(conduwuit_macros::FromDeps)]
pub(crate) struct Data {
	pub(super) threadid_userids: Arc<Map>,
	timeline: Arc<rooms::timeline::Data>,
}

impl Data {
	pub(super) async fn get_participants(&self, root_id: &RawPduId) -> Result<Vec<OwnedUserId>> {
		self.threadid_userids.get(root_id).await.deserialized()
	}

	/// Whether `user_id` has participated in the thread of `root_event_id`, by
	/// sending its root or an event in it
	pub(crate) async fn is_participant(&self, root_event_id: &EventId, user_id: &UserId) -> bool {
		let Ok(root_id) = self.timeline.get_pdu_id(root_event_id).await else {
			return false;
		};

		self.get_participants(&root_id)
			.await
			.is_ok_and(|participants| {
				participants
					.iter()
					.any(|participant| participant == user_id)
			})
	}
}
