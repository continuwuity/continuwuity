use std::{mem::size_of, sync::Arc};

use conduwuit::{
	arrayvec::ArrayVec,
	matrix::{PduCount, PduEvent},
	utils::{ReadyExt, str_from_bytes, stream::TryIgnore, u64_from_u8},
};
use database::Map;
use futures::{Stream, StreamExt};
use ruma::{EventId, RoomId, api::Direction, events::relation::RelationType};

use crate::{
	Dep,
	rooms::{
		self,
		short::ShortRoomId,
		timeline::{PduId, RawPduId},
	},
};

const RELATION_KEY_SIZE: usize = size_of::<u64>() * 2;

pub(super) struct Data {
	tofrom_relation: Arc<Map>,
	softfailedeventids: Arc<Map>,
	rejectedeventids: Arc<Map>,
	referencedevents: Arc<Map>,
	services: Services,
}

struct Services {
	timeline: Dep<rooms::timeline::Service>,
}

impl Data {
	pub(super) fn new(args: &crate::Args<'_>) -> Self {
		let db = &args.db;
		Self {
			tofrom_relation: db["tofrom_relation"].clone(),
			softfailedeventids: db["softfailedeventids"].clone(),
			rejectedeventids: db["rejectedeventids"].clone(),
			referencedevents: db["referencedevents"].clone(),
			services: Services {
				timeline: args.depend::<rooms::timeline::Service>("rooms::timeline"),
			},
		}
	}

	pub(super) fn add_relation(&self, from: u64, to: u64, rel_type: &RelationType) {
		let key: &[u64] = &[to, from];
		self.tofrom_relation
			.aput_raw::<RELATION_KEY_SIZE, _, _>(key, rel_type.as_str());
	}

	pub(super) fn remove_relation(&self, from: u64, to: u64) {
		let key: &[u64] = &[to, from];
		self.tofrom_relation.adel::<RELATION_KEY_SIZE, _>(key);
	}

	/// The counts and types of the direct relations of `target`, in the order
	/// of `dir`, starting after `from`. The type is `None` for relations
	/// indexed before types were stored.
	pub(super) fn relations(
		&self,
		target: u64,
		from: PduCount,
		dir: Direction,
	) -> impl Stream<Item = (u64, Option<RelationType>)> + Send + '_ {
		let start_count = match from {
			| PduCount::Normal(count) => count,
			| PduCount::Backfilled(_) => 0,
		};
		let mut start = ArrayVec::<u8, RELATION_KEY_SIZE>::new();
		start.extend(target.to_be_bytes());
		start.extend(start_count.to_be_bytes());
		let start = start.as_slice();
		match dir {
			| Direction::Forward => self.tofrom_relation.raw_stream_from(start).boxed(),
			| Direction::Backward => self.tofrom_relation.rev_raw_stream_from(start).boxed(),
		}
		.ignore_err()
		.ready_take_while(move |(key, _)| key.starts_with(&target.to_be_bytes()))
		.map(|(to_from, value)| {
			let rel_type = str_from_bytes(value)
				.ok()
				.filter(|rel_type| !rel_type.is_empty());
			(u64_from_u8(&to_from[8..16]), rel_type.map(Into::into))
		})
		// The scan includes `from` itself, which should be skipped
		.ready_filter(move |&(count, _)| PduCount::Normal(count).is_after(from, dir))
	}

	pub(super) async fn get_relation_pdu(
		&self,
		shortroomid: ShortRoomId,
		count: u64,
	) -> Option<(u64, PduEvent)> {
		let shorteventid = PduCount::Normal(count);
		let pdu_id: RawPduId = PduId { shortroomid, shorteventid }.into();
		let pdu = self.services.timeline.get_pdu_from_id(&pdu_id).await.ok()?;

		Some((count, pdu))
	}

	pub(super) fn mark_event_soft_failed(&self, event_id: &EventId) {
		self.softfailedeventids.insert(event_id, []);
	}

	pub(super) fn unmark_event_soft_failed(&self, event_id: &EventId) {
		self.softfailedeventids.remove(event_id);
	}

	pub(super) async fn is_event_soft_failed(&self, event_id: &EventId) -> bool {
		self.softfailedeventids.get(event_id).await.is_ok()
	}

	pub(super) fn mark_event_rejected(&self, event_id: &EventId) {
		self.rejectedeventids.insert(event_id, []);
	}

	pub(super) fn unmark_event_rejected(&self, event_id: &EventId) {
		self.rejectedeventids.remove(event_id);
	}

	pub(super) async fn is_event_rejected(&self, event_id: &EventId) -> bool {
		self.rejectedeventids.get(event_id).await.is_ok()
	}

	/// Removes any soft-fail or rejection markers applied to the target PDU
	pub(super) fn clear_pdu_markers(&self, event_id: &EventId) {
		self.unmark_event_rejected(event_id);
		self.unmark_event_soft_failed(event_id);
	}

	#[inline]
	pub(super) fn mark_as_referenced(&self, room_id: &RoomId, event_id: &EventId) {
		let key = (room_id, event_id);
		self.referencedevents.put_raw(key, []);
	}

	#[inline]
	pub(super) async fn is_event_referenced(&self, room_id: &RoomId, event_id: &EventId) -> bool {
		let key = (room_id, event_id);
		self.referencedevents.qry(&key).await.is_ok()
	}
}
