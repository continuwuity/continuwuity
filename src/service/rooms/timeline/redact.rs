use conduwuit::config::experiments::ToggledExperiment;
use conduwuit_core::{
	Err, Result, err,
	matrix::event::{Event, relation},
	utils,
};
use ruma::{EventId, events::relation::RelationType, signatures::content_hash};

use super::ExtractBody;
use crate::rooms::short::ShortRoomId;

impl super::Service {
	/// Replace a PDU with the redacted form.
	#[tracing::instrument(name = "redact", level = "debug", skip(self))]
	pub async fn redact_pdu<Pdu: Event + Send + Sync>(
		&self,
		event_id: &EventId,
		reason: &Pdu,
		shortroomid: ShortRoomId,
	) -> Result {
		// TODO: Don't reserialize, keep original json
		let Ok(pdu_id) = self.get_pdu_id(event_id).await else {
			// If event does not exist, just noop
			return Ok(());
		};

		let mut pdu = self
			.get_pdu_from_id(&pdu_id)
			.await
			.map(Event::into_pdu)
			.map_err(|e| {
				err!(Database(error!(?pdu_id, %event_id, ?e, "PDU ID points to invalid PDU.")))
			})?;

		if pdu.room_id() != reason.room_id() {
			return Err!(Request(Forbidden(
				"Cannot redact an event that belongs to a different room."
			)));
		}

		let relation = relation(&pdu);

		if let Ok(content) = pdu.get_content::<ExtractBody>() {
			if let Some(body) = content.body {
				self.services
					.search
					.deindex_pdu(shortroomid, &pdu_id, &body);
			}
		}

		let room_version_id = self
			.services
			.state_accessor
			.get_room_version(&pdu.room_id_or_hash())
			.await?;

		if self.services.config.experiments.msc2815.is_enabled() {
			let mut pdu_json = self.get_pdu_json_from_id(&pdu_id).await?;
			pdu_json.remove("event_id");
			if content_hash(&pdu_json)
				.is_ok_and(|hash| hash.encode() == pdu.hashes.sha256.trim_end_matches('='))
			{
				self.db.save_unredacted_content(&pdu_id, &pdu.content);
			}
		}

		pdu.redact(&room_version_id, Some(reason.event_id()))?;

		let obj = utils::to_canonical_object(&pdu).map_err(|e| {
			err!(Database(error!(%event_id, ?e, "Failed to convert PDU to canonical JSON")))
		})?;

		self.replace_pdu(&pdu_id, &obj).await?;

		if let Some(relation) = &relation {
			self.services
				.pdu_metadata
				.deindex_relation(relation, &pdu_id)
				.await;
		}

		// So the thread isn't listed once its last event is redacted
		if let Some(relation) = relation
			&& relation.rel_type == RelationType::Thread
		{
			self.services
				.threads
				.remove_if_empty(&relation.event_id, shortroomid)
				.await;
		}

		Ok(())
	}
}
