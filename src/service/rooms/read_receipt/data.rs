use std::sync::Arc;

use conduwuit::{
	Result,
	utils::{ReadyExt, stream::TryIgnore},
};
use database::{Database, Deserialized, Json, Map};
use futures::{Stream, StreamExt};
use ruma::{
	CanonicalJsonObject, OwnedRoomId, OwnedUserId, RoomId, UserId,
	events::{
		AnySyncEphemeralRoomEvent,
		receipt::{ReceiptEvent, ReceiptType},
	},
	serde::Raw,
};

use crate::globals;

pub(crate) struct Data {
	roomuserid_privateread: Arc<Map>,
	roomuserid_lastprivatereadupdate: Arc<Map>,
	services: Services,
	readreceiptid_readreceipt: Arc<Map>,
}

#[derive(conduwuit_macros::FromDeps)]
struct Services {
	globals: Arc<globals::Service>,
}

pub(crate) type ReceiptItem = (OwnedUserId, u64, Raw<AnySyncEphemeralRoomEvent>);

impl Data {
	pub(crate) fn new(ctx: &crate::BuildCtx) -> Arc<Self> {
		let db: Arc<Database> = ctx.get();
		Arc::new(Self {
			roomuserid_privateread: db["roomuserid_privateread"].clone(),
			roomuserid_lastprivatereadupdate: db["roomuserid_lastprivatereadupdate"].clone(),
			readreceiptid_readreceipt: db["readreceiptid_readreceipt"].clone(),
			services: crate::FromDeps::from_deps(ctx),
		})
	}

	pub(super) async fn readreceipt_update(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
		event: &ReceiptEvent,
	) -> bool {
		let Some((new_event, new_receipt)) =
			event.content.user_receipt(user_id, ReceiptType::Read)
		else {
			return false;
		};

		// Find old entries for this user in this room
		let last_possible_key = (room_id, u64::MAX);
		let mut old_entries = Vec::new();
		self.readreceiptid_readreceipt
			.rev_stream_from_raw(&last_possible_key)
			.ignore_err()
			.ready_take_while(|(key, _)| key.starts_with(room_id.as_bytes()))
			.ready_filter_map(|(key, val)| {
				key.ends_with(user_id.as_bytes())
					.then(|| (key.to_vec(), serde_json::from_slice::<ReceiptEvent>(val).ok()))
			})
			.ready_for_each(|entry| old_entries.push(entry))
			.await;

		let mut to_del = Vec::new();

		for (key, existing) in old_entries {
			let Some(existing) = existing else {
				to_del.push(key);
				continue;
			};
			let Some((old_event, old_receipt)) =
				existing.content.user_receipt(user_id, ReceiptType::Read)
			else {
				to_del.push(key);
				continue;
			};

			if old_receipt.thread == new_receipt.thread {
				if old_event == new_event {
					return false;
				}
				to_del.push(key);
			}
		}

		for key in to_del {
			self.readreceiptid_readreceipt.del(&key);
		}

		let count = self.services.globals.next_count().unwrap();
		let latest_id = (room_id, count, user_id);
		self.readreceiptid_readreceipt.put(latest_id, Json(event));
		true
	}

	pub(crate) fn readreceipts_since<'a>(
		&'a self,
		room_id: &'a RoomId,
		since: u64,
	) -> impl Stream<Item = ReceiptItem> + Send + 'a {
		type Key = (OwnedRoomId, u64, OwnedUserId);
		type KeyVal = (Key, CanonicalJsonObject);

		let after_since = since.saturating_add(1); // +1 so we don't send the event at since
		let first_possible_edu = (room_id, after_since);

		self.readreceiptid_readreceipt
			.stream_from(&first_possible_edu)
			.ignore_err()
			.ready_take_while(move |((r, ..), _): &KeyVal| *r == room_id)
			.map(move |((_, count, user_id), mut json): KeyVal| {
				json.remove("room_id");

				let event = serde_json::value::to_raw_value(&json)?;

				Ok((user_id, count, Raw::from_json(event)))
			})
			.ignore_err()
	}

	pub(super) async fn private_read_set(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
		pdu_count: u64,
	) -> bool {
		let key = (room_id, user_id);
		if let Ok(current) = self
			.roomuserid_privateread
			.qry(&key)
			.await
			.deserialized::<u64>()
		{
			if current == pdu_count {
				return false;
			}
		}

		let next_count = self.services.globals.next_count().unwrap();
		self.roomuserid_privateread.put(key, pdu_count);
		self.roomuserid_lastprivatereadupdate.put(key, next_count);
		true
	}

	pub(super) async fn private_read_get_count(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<u64> {
		let key = (room_id, user_id);
		self.roomuserid_privateread.qry(&key).await.deserialized()
	}

	pub(super) async fn last_privateread_update(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> u64 {
		let key = (room_id, user_id);
		self.roomuserid_lastprivatereadupdate
			.qry(&key)
			.await
			.deserialized()
			.unwrap_or(0)
	}
}
