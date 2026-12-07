mod bundled_aggregations;
mod data;
#[cfg(test)]
mod tests;

use std::{collections::HashSet, sync::Arc};

use conduwuit::{
	Event, Result, Server,
	matrix::{
		PduCount, PduEvent, PduId, RawPduId,
		event::{Relation, relation},
	},
	result::LogErr,
	utils::{IterStream, ReadyExt, stream::WidebandExt},
};
use futures::{Stream, StreamExt, future::join};
use ruma::{
	EventId, RoomId, UserId,
	api::Direction,
	events::{TimelineEventType, relation::RelationType},
};

use self::data::Data;
use crate::{
	Dep,
	rooms::{self, short::ShortRoomId, timeline::PdusIterItem},
	users,
};

/// The short room ID and count of the pdu at `pdu_id`, if it's in the timeline
fn pdu_position(pdu_id: RawPduId) -> Option<(ShortRoomId, u64)> {
	let PduId { shortroomid, shorteventid } = pdu_id.into();

	match shorteventid {
		| PduCount::Normal(count) => Some((shortroomid, count)),
		// TODO: Relations with backfilled pdus
		| PduCount::Backfilled(_) => None,
	}
}

pub struct Service {
	services: Services,
	db: Data,
}

struct Services {
	server: Arc<Server>,
	short: Dep<rooms::short::Service>,
	timeline: Dep<rooms::timeline::Service>,
	state_accessor: Dep<rooms::state_accessor::Service>,
	threads: Dep<rooms::threads::Service>,
	users: Dep<users::Service>,
}

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				server: args.server.clone(),
				short: args.depend::<rooms::short::Service>("rooms::short"),
				timeline: args.depend::<rooms::timeline::Service>("rooms::timeline"),
				state_accessor: args
					.depend::<rooms::state_accessor::Service>("rooms::state_accessor"),
				threads: args.depend::<rooms::threads::Service>("rooms::threads"),
				users: args.depend::<users::Service>("users"),
			},
			db: Data::new(&args),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Marks the pdu at `pdu_id` as being related to another event by
	/// `relation`. Returns `true` if the relation was created successfully.
	///
	/// Relations cannot be created on backfilled events, nor between events in
	/// different rooms.
	pub async fn index_relation(&self, relation: &Relation, pdu_id: &RawPduId) -> bool {
		let Some((from, to)) = self.edge(pdu_id, &relation.event_id).await else {
			return false;
		};

		self.db.add_relation(from, to, &relation.rel_type);
		true
	}

	/// Removes the relation `index_relation` created between the pdu at
	/// `pdu_id` and the event `relation` points to, such as when the pdu is
	/// redacted. Does nothing if there is no such relation.
	pub async fn deindex_relation(&self, relation: &Relation, pdu_id: &RawPduId) {
		if let Some((from, to)) = self.edge(pdu_id, &relation.event_id).await {
			self.db.remove_relation(from, to);
		}
	}

	async fn edge(&self, pdu_id: &RawPduId, target: &EventId) -> Option<(u64, u64)> {
		let (room_id, from) = pdu_position(*pdu_id)?;
		let (target_room_id, to) = self.timeline_position(target).await?;

		(room_id == target_room_id).then_some((from, to))
	}

	async fn timeline_position(&self, event_id: &EventId) -> Option<(ShortRoomId, u64)> {
		pdu_position(self.services.timeline.get_pdu_id(event_id).await.ok()?)
	}

	fn relations(
		&self,
		room_id: ShortRoomId,
		target: u64,
		from: PduCount,
		dir: Direction,
	) -> impl Stream<Item = (u64, RelationType)> + Send + '_ {
		self.db.relations(target, from, dir).wide_filter_map(
			move |(count, rel_type)| async move {
				let rel_type = match rel_type {
					| Some(rel_type) => rel_type,
					| None => self.legacy_rel_type(room_id, target, count).await?,
				};

				Some((count, rel_type))
			},
		)
	}

	fn relation_counts<'a>(
		&'a self,
		room_id: ShortRoomId,
		target: u64,
		from: PduCount,
		dir: Direction,
		rel_type: Option<&'a RelationType>,
	) -> impl Stream<Item = u64> + Send + 'a {
		self.relations(room_id, target, from, dir)
			.ready_filter_map(move |(count, indexed)| {
				rel_type
					.is_none_or(|rel_type| indexed == *rel_type)
					.then_some(count)
			})
	}

	/// The type of a relation indexed before types were stored, if its pdu is
	/// still a relation of `target`. Older versions also indexed replies,
	/// relations to events in other rooms, and never removed redacted ones.
	async fn legacy_rel_type(
		&self,
		room_id: ShortRoomId,
		target: u64,
		count: u64,
	) -> Option<RelationType> {
		let (_, pdu) = self.db.get_relation_pdu(room_id, count).await?;
		let relation = relation(&pdu)?;
		let position = self.timeline_position(&relation.event_id).await?;

		(position == (room_id, target)).then_some(relation.rel_type)
	}

	/// Whether the pdu at `target_id` has at least one direct relation of type
	/// `rel_type`. Always `false` for backfilled pdus, as their relations
	/// aren't indexed.
	pub async fn has_relations(&self, target_id: &RawPduId, rel_type: &RelationType) -> bool {
		let Some((room_id, target)) = pdu_position(*target_id) else {
			return false;
		};

		let relations = self.relation_counts(
			room_id,
			target,
			PduCount::max(),
			Direction::Backward,
			Some(rel_type),
		);

		std::pin::pin!(relations).next().await.is_some()
	}

	/// The events related to `target` in `room_id` that `user_id` can see, for
	/// the `/relations` endpoint.
	///
	/// - `from`: only events after this count, in the order of `dir`, are
	///   returned
	/// - `limit`: the most events returned
	/// - `max_depth`: how many levels of indirect relations to include. With 0,
	///   only events that directly relate to `target` are returned.
	/// - `dir`: whether events are returned oldest first (`Forward`) or newest
	///   first (`Backward`)
	/// - `rel_type`, `event_type`: if given, only events with this relation
	///   type and event type are returned. They also apply to the events
	///   between an indirect relation and `target`, so one related only through
	///   an event that doesn't match isn't returned.
	///
	/// Returns nothing if `target` isn't in the timeline of `room_id`.
	#[allow(clippy::too_many_arguments)]
	pub async fn get_relations(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
		target: &EventId,
		from: PduCount,
		limit: usize,
		max_depth: u8,
		dir: Direction,
		rel_type: Option<&RelationType>,
		event_type: Option<&TimelineEventType>,
	) -> Vec<PdusIterItem> {
		let Some((room_id, target)) = self.relation_target(room_id, target).await else {
			return Vec::new();
		};

		let event_type_matches =
			&|pdu: &PduEvent| event_type.is_none_or(|event_type| event_type == pdu.kind());

		// Direct relations are already in order
		if max_depth == 0 {
			let counts = self.relation_counts(room_id, target, from, dir, rel_type);
			return self
				.load_relations(user_id, room_id, counts, limit, event_type_matches)
				.await;
		}

		// The filters apply to every event on the way to a relation, so an
		// event related only through one that doesn't match isn't included, as
		// the spec requires
		let mut seen = HashSet::from([target]);
		let mut counts: Vec<u64> = Vec::new();
		let mut level = vec![target];
		for _ in 0..=max_depth {
			if level.is_empty() {
				break;
			}

			let found: Vec<Vec<_>> = level
				.iter()
				.copied()
				.stream()
				.wide_then(|target| {
					self.relation_counts(
						room_id,
						target,
						PduCount::min(),
						Direction::Forward,
						rel_type,
					)
					.collect::<Vec<_>>()
				})
				.collect()
				.await;

			let found: Vec<u64> = found
				.into_iter()
				.flatten()
				.filter(|&count| seen.insert(count))
				.collect();

			level = match event_type {
				| None => found,
				| Some(_) =>
					found
						.into_iter()
						.stream()
						.wide_filter_map(|count| async move {
							let (_, pdu) = self.db.get_relation_pdu(room_id, count).await?;
							event_type_matches(&pdu).then_some(count)
						})
						.collect()
						.await,
			};
			counts.extend_from_slice(&level);
		}

		counts.retain(|&count| PduCount::Normal(count).is_after(from, dir));
		counts.sort_unstable_by(|a, b| match dir {
			| Direction::Forward => a.cmp(b),
			| Direction::Backward => b.cmp(a),
		});

		self.load_relations(
			user_id,
			room_id,
			counts.into_iter().stream(),
			limit,
			event_type_matches,
		)
		.await
	}

	/// Loads the pdus of relations in the order of `counts`
	async fn load_relations<S, F>(
		&self,
		user_id: &UserId,
		room_id: ShortRoomId,
		counts: S,
		limit: usize,
		matches: &F,
	) -> Vec<PdusIterItem>
	where
		S: Stream<Item = u64> + Send,
		F: Fn(&PduEvent) -> bool + Send + Sync,
	{
		counts
			.wide_filter_map(|count| self.db.get_relation_pdu(room_id, count))
			.ready_filter(|(_, pdu)| matches(pdu))
			.take(limit)
			.wide_then(|relation| self.finish_relation(user_id, relation))
			.collect()
			.await
	}

	/// The short room ID and count of `target`, if it's in the timeline of
	/// `room_id`
	async fn relation_target(
		&self,
		room_id: &RoomId,
		target: &EventId,
	) -> Option<(ShortRoomId, u64)> {
		let (room_id, target) =
			join(self.services.short.get_shortroomid(room_id), self.timeline_position(target))
				.await;
		let (room_id, (target_room_id, target)) = (room_id.ok()?, target?);

		(room_id == target_room_id).then_some((room_id, target))
	}

	async fn finish_relation(
		&self,
		user_id: &UserId,
		(count, pdu): (u64, PduEvent),
	) -> PdusIterItem {
		(PduCount::Normal(count), self.with_unsigned(user_id, pdu).await)
	}

	async fn with_unsigned(&self, user_id: &UserId, mut pdu: PduEvent) -> PduEvent {
		let ctx = self
			.services
			.timeline
			.get_unsigned_context(&pdu, Some(user_id))
			.await;
		pdu.set_unsigned(Some(ctx)).log_err().ok();

		pdu
	}

	#[inline]
	#[tracing::instrument(skip(self), level = "debug")]
	pub fn mark_event_soft_failed(&self, event_id: &EventId) {
		self.db.mark_event_soft_failed(event_id);
	}

	#[inline]
	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn is_event_soft_failed(&self, event_id: &EventId) -> bool {
		self.db.is_event_soft_failed(event_id).await
	}

	pub async fn is_event_rejected(&self, event_id: &EventId) -> bool {
		self.db.is_event_rejected(event_id).await
	}

	pub async fn is_event_referenced(&self, room_id: &RoomId, event_id: &EventId) -> bool {
		self.db.is_event_referenced(room_id, event_id).await
	}

	pub fn mark_as_referenced(&self, room_id: &RoomId, event_id: &EventId) {
		self.db.mark_as_referenced(room_id, event_id);
	}

	pub fn mark_event_rejected(&self, event_id: &EventId) {
		self.db.mark_event_rejected(event_id);
	}

	pub fn unmark_event_soft_failed(&self, event_id: &EventId) {
		self.db.unmark_event_soft_failed(event_id);
	}

	pub fn unmark_event_rejected(&self, event_id: &EventId) {
		self.db.unmark_event_rejected(event_id);
	}

	/// Returns true if the event is neither soft-failed nor rejected.
	pub async fn is_event_accepted(&self, event_id: &EventId) -> bool {
		!self.db.is_event_rejected(event_id).await
			&& !self.db.is_event_soft_failed(event_id).await
	}

	pub fn clear_pdu_markers(&self, event_id: &EventId) { self.db.clear_pdu_markers(event_id); }
}
