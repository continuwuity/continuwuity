mod data;

use std::{collections::BTreeMap, sync::Arc};

use conduwuit::{
	Result, debug, err,
	matrix::{
		Event,
		pdu::{PduCount, PduId, RawPduId},
	},
	result::LogErr,
	warn,
};
use futures::{Stream, TryFutureExt, try_join};
use ruma::{
	EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedUserId, RoomId, UserId,
	api::appservice::event::push_events::v1::EphemeralData,
	events::{
		AnySyncEphemeralRoomEvent, SyncEphemeralRoomEvent,
		receipt::{ReceiptEvent, ReceiptEventContent, Receipts},
	},
	serde::Raw,
};

use self::data::{Data, ReceiptItem};
use crate::{
	Dep, rooms,
	sending::{self, EduBuf},
	sync,
};

pub struct Service {
	services: Services,
	db: Data,
}

struct Services {
	sending: Dep<sending::Service>,
	short: Dep<rooms::short::Service>,
	state_cache: Dep<rooms::state_cache::Service>,
	sync: Dep<sync::Service>,
	timeline: Dep<rooms::timeline::Service>,
}

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				sending: args.depend::<sending::Service>("sending"),
				short: args.depend::<rooms::short::Service>("rooms::short"),
				state_cache: args.depend::<rooms::state_cache::Service>("rooms::state_cache"),
				sync: args.depend::<sync::Service>("sync"),
				timeline: args.depend::<rooms::timeline::Service>("rooms::timeline"),
			},
			db: Data::new(&args),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Replaces the previous read receipt.
	pub async fn readreceipt_update(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
		event: ReceiptEvent,
	) {
		if !self.db.readreceipt_update(user_id, room_id, &event).await {
			return;
		}

		self.services
			.sync
			.wake_all_joined(&self.services.state_cache, room_id)
			.await;
		// update appservices
		let edu = EphemeralData::Receipt(event);
		let mut buf = EduBuf::new();
		serde_json::to_writer(&mut buf, &edu).expect("Serialized EphemeralData::Receipt");
		_ = self
			.services
			.sending
			.send_edu_appservice_room(room_id, buf)
			.await
			.log_err();
	}

	/// Gets the latest private read receipt from the user in the room
	pub async fn private_read_get(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<Raw<AnySyncEphemeralRoomEvent>> {
		let pdu_count = self.private_read_get_count(room_id, user_id).map_err(|e| {
			err!(Database(warn!("No private read receipt was set in {room_id}: {e}")))
		});
		let shortroomid = self.services.short.get_shortroomid(room_id).map_err(|e| {
			err!(Database(warn!("Short room ID does not exist in database for {room_id}: {e}")))
		});

		let (pdu_count, shortroomid) = try_join!(pdu_count, shortroomid)?;
		let shorteventid = PduCount::from_unsigned(pdu_count);
		let pdu_id: RawPduId = PduId { shortroomid, shorteventid }.into();
		let pdu = self.services.timeline.get_pdu_from_id(&pdu_id).await?;

		let event_id: OwnedEventId = pdu.event_id().to_owned();
		let user_id: OwnedUserId = user_id.to_owned();

		let mut receipt = ruma::events::receipt::Receipt::default();
		receipt.ts = Some(pdu.origin_server_ts());
		receipt.thread = ruma::events::receipt::ReceiptThread::Unthreaded;

		let content: BTreeMap<OwnedEventId, Receipts> = BTreeMap::from_iter([(
			event_id,
			BTreeMap::from_iter([(
				ruma::events::receipt::ReceiptType::ReadPrivate,
				BTreeMap::from_iter([(user_id, receipt)]),
			)]),
		)]);
		let receipt_event_content = ReceiptEventContent(content);
		let receipt_sync_event = SyncEphemeralRoomEvent::new(receipt_event_content);

		let event = serde_json::value::to_raw_value(&receipt_sync_event)
			.expect("receipt created manually");

		Ok(Raw::from_json(event))
	}

	/// Returns an iterator over the most recent read_receipts in a room,
	/// optionally after the event with id `since`.
	#[inline]
	#[tracing::instrument(skip(self), level = "debug")]
	pub fn readreceipts_since<'a>(
		&'a self,
		room_id: &'a RoomId,
		since: Option<u64>,
	) -> impl Stream<Item = ReceiptItem> + Send + 'a {
		self.db.readreceipts_since(room_id, since.unwrap_or(0))
	}

	/// Sets a private read marker at PDU `count` and notifies interested
	/// appservices matching the user's namespace.
	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn private_read_set(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
		event_id: &EventId,
		count: u64,
	) {
		if !self.db.private_read_set(room_id, user_id, count).await {
			return;
		}

		// update appservices matching the user's namespace (MSC2409)
		let receipt_content = [(
			event_id.to_owned(),
			BTreeMap::from_iter([(
				ruma::events::receipt::ReceiptType::ReadPrivate,
				BTreeMap::from_iter([(
					user_id.to_owned(),
					ruma::events::receipt::Receipt::new(MilliSecondsSinceUnixEpoch::now()),
				)]),
			)]),
		)];
		let event = ReceiptEvent::new(
			room_id.to_owned(),
			ReceiptEventContent::from_iter(receipt_content),
		);
		let edu = EphemeralData::Receipt(event);
		let mut buf = EduBuf::new();
		serde_json::to_writer(&mut buf, &edu).expect("Serialized EphemeralData::Receipt");
		_ = self
			.services
			.sending
			.send_edu_appservice_room_filtered(room_id, buf, |appservice| {
				appservice.is_user_match(user_id)
			})
			.await
			.log_err();
	}

	/// Returns the private read marker PDU count.
	#[inline]
	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn private_read_get_count(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<u64> {
		self.db.private_read_get_count(room_id, user_id).await
	}

	/// Returns the PDU count of the last typing update in this room.
	#[inline]
	pub async fn last_privateread_update(&self, user_id: &UserId, room_id: &RoomId) -> u64 {
		self.db.last_privateread_update(user_id, room_id).await
	}
}

#[must_use]
pub fn pack_receipts<I>(receipts: I) -> Raw<SyncEphemeralRoomEvent<ReceiptEventContent>>
where
	I: Iterator<Item = Raw<AnySyncEphemeralRoomEvent>>,
{
	let mut json: BTreeMap<OwnedEventId, Receipts> = BTreeMap::new();
	for value in receipts {
		let receipt = serde_json::from_str::<SyncEphemeralRoomEvent<ReceiptEventContent>>(
			value.json().get(),
		);
		match receipt {
			| Ok(value) =>
				for (event, receipt_types) in value.content {
					let event_receipts = json.entry(event).or_default();
					for (receipt_type, users) in receipt_types {
						event_receipts
							.entry(receipt_type)
							.or_default()
							.extend(users);
					}
				},
			| _ => {
				debug!("failed to parse receipt: {:?}", receipt);
			},
		}
	}
	let content = ReceiptEventContent::from_iter(json);

	conduwuit::trace!(?content);
	Raw::from_json(
		serde_json::value::to_raw_value(&SyncEphemeralRoomEvent::new(content))
			.expect("received valid json"),
	)
}

#[cfg(test)]
mod tests {
	use ruma::{
		events::receipt::{Receipt, ReceiptType},
		user_id,
	};

	use super::*;

	fn receipt(event_id: OwnedEventId, user_id: OwnedUserId) -> Raw<AnySyncEphemeralRoomEvent> {
		let content = ReceiptEventContent::from_iter([(
			event_id,
			BTreeMap::from([(
				ReceiptType::Read,
				BTreeMap::from([(user_id, Receipt::default())]),
			)]),
		)]);
		Raw::from_json(
			serde_json::value::to_raw_value(&SyncEphemeralRoomEvent::new(content))
				.expect("receipt event serializes"),
		)
	}

	#[test]
	fn pack_receipts_keeps_users_reading_the_same_event() {
		let event_id: OwnedEventId = "$event:example.org".try_into().expect("valid event ID");
		let packed = pack_receipts(
			[
				receipt(event_id.clone(), user_id!("@alice:example.org").to_owned()),
				receipt(event_id.clone(), user_id!("@bob:example.org").to_owned()),
			]
			.into_iter(),
		);
		let packed: SyncEphemeralRoomEvent<ReceiptEventContent> =
			serde_json::from_str(packed.json().get()).expect("packed receipt is valid");

		let users = &packed.content[&event_id][&ReceiptType::Read];
		assert_eq!(users.len(), 2);
		assert!(users.contains_key(user_id!("@alice:example.org")));
		assert!(users.contains_key(user_id!("@bob:example.org")));
	}

	#[test]
	fn pack_receipts_merges_threaded_and_private_receipts() {
		let event_a: OwnedEventId = "$event_a:example.org".try_into().expect("valid event ID");
		let event_b: OwnedEventId = "$event_b:example.org".try_into().expect("valid event ID");

		let mut public_threaded_receipt = Receipt::default();
		public_threaded_receipt.thread = ruma::events::receipt::ReceiptThread::Main;

		let r1_content = ReceiptEventContent::from_iter([(
			event_a.clone(),
			BTreeMap::from([(
				ReceiptType::Read,
				BTreeMap::from([(
					user_id!("@alice:example.org").to_owned(),
					public_threaded_receipt,
				)]),
			)]),
		)]);
		let r1: Raw<AnySyncEphemeralRoomEvent> = Raw::from_json(
			serde_json::value::to_raw_value(&SyncEphemeralRoomEvent::new(r1_content)).unwrap(),
		);

		let mut private_receipt = Receipt::default();
		private_receipt.thread = ruma::events::receipt::ReceiptThread::Unthreaded;
		let r2_content = ReceiptEventContent::from_iter([(
			event_b.clone(),
			BTreeMap::from([(
				ReceiptType::ReadPrivate,
				BTreeMap::from([(user_id!("@alice:example.org").to_owned(), private_receipt)]),
			)]),
		)]);
		let r2: Raw<AnySyncEphemeralRoomEvent> = Raw::from_json(
			serde_json::value::to_raw_value(&SyncEphemeralRoomEvent::new(r2_content)).unwrap(),
		);

		let packed = pack_receipts([r1, r2].into_iter());
		let packed: SyncEphemeralRoomEvent<ReceiptEventContent> =
			serde_json::from_str(packed.json().get()).expect("packed receipt is valid");

		assert_eq!(
			packed.content[&event_a][&ReceiptType::Read][user_id!("@alice:example.org")].thread,
			ruma::events::receipt::ReceiptThread::Main
		);
		assert_eq!(
			packed.content[&event_b][&ReceiptType::ReadPrivate][user_id!("@alice:example.org")]
				.thread,
			ruma::events::receipt::ReceiptThread::Unthreaded
		);
	}
}
