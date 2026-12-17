use std::sync::Arc;

use conduwuit::{Result, matrix::PduEvent};
use database::{Deserialized, Json, Map};
use ruma::{CanonicalJsonObject, EventId};

#[derive(conduwuit_macros::FromDeps)]
pub struct Service {
	#[from_deps(nested)]
	db: Data,
}

#[derive(conduwuit_macros::FromDeps)]
struct Data {
	eventid_outlierpdu: Arc<Map>,
}

impl Service {
	/// Returns the pdu from the outlier tree.
	pub async fn get_outlier_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
		self.db
			.eventid_outlierpdu
			.get(event_id)
			.await
			.deserialized()
	}

	/// Returns the pdu from the outlier tree.
	pub async fn get_pdu_outlier(&self, event_id: &EventId) -> Result<PduEvent> {
		self.db
			.eventid_outlierpdu
			.get(event_id)
			.await
			.deserialized()
	}

	/// Append the PDU as an outlier.
	pub fn add_pdu_outlier(&self, event_id: &EventId, pdu: &CanonicalJsonObject) {
		self.db.eventid_outlierpdu.raw_put(event_id, Json(pdu));
	}
}
