use std::sync::Arc;

use conduwuit::{Result, matrix::PduEvent};
use database::{Database, Deserialized, Json, Map};
use ruma::{CanonicalJsonObject, EventId};

pub struct Service {
	db: Data,
}

struct Data {
	eventid_outlierpdu: Arc<Map>,
}

impl crate::Service for Service {
	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	pub(crate) fn build(db: &Arc<Database>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				eventid_outlierpdu: db["eventid_outlierpdu"].clone(),
			},
		}))
	}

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
