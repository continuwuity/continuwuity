use std::{collections::HashSet, sync::Arc};

use conduwuit::result::LogErr;
use conduwuit_core::{
	Err, Event, Result, err,
	matrix::{
		event::relation,
		pdu::{PduCount, PduEvent, PduId, RawPduId},
	},
	utils::{
		ReadyExt,
		stream::{TryIgnore, WidebandExt},
	},
};
use conduwuit_database::{Deserialized, Map};
use futures::{Stream, StreamExt};
use ruma::{
	EventId, OwnedUserId, RoomId, UserId, api::client::threads::get_threads::v1::IncludeThreads,
	events::relation::RelationType,
};

use crate::{Dep, rooms, rooms::short::ShortRoomId};

pub struct Service {
	db: Data,
	services: Services,
}

struct Services {
	short: Dep<rooms::short::Service>,
	pdu_metadata: Dep<rooms::pdu_metadata::Service>,
	timeline: Dep<rooms::timeline::Service>,
}

pub(super) struct Data {
	threadid_userids: Arc<Map>,
}

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				threadid_userids: args.db["threadid_userids"].clone(),
			},
			services: Services {
				short: args.depend::<rooms::short::Service>("rooms::short"),
				pdu_metadata: args.depend::<rooms::pdu_metadata::Service>("rooms::pdu_metadata"),
				timeline: args.depend::<rooms::timeline::Service>("rooms::timeline"),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Whether `root` can be the root of a thread, as events that are
	/// themselves relations can't be
	fn can_be_root(root: &PduEvent) -> bool { relation(root).is_none() }

	/// Records that `event` was sent in the thread of `root_event_id`, so it's
	/// listed as a thread. Its aggregation is computed when it's served.
	pub async fn add_to_thread<E>(&self, root_event_id: &EventId, event: &E) -> Result
	where
		E: Event + Send + Sync,
	{
		let root_id = self
			.services
			.timeline
			.get_pdu_id(root_event_id)
			.await
			.map_err(|e| {
				err!(Request(InvalidParam("Invalid event_id in thread message: {e:?}")))
			})?;

		let root_pdu = self
			.services
			.timeline
			.get_pdu_from_id(&root_id)
			.await
			.map_err(|e| err!(Request(InvalidParam("Thread root not found: {e:?}"))))?;

		if root_pdu.room_id_or_hash() != event.room_id_or_hash() {
			return Err!(Request(InvalidParam("Thread root is in another room")));
		}

		if !Self::can_be_root(&root_pdu) {
			return Err!(Request(InvalidParam("Thread root is itself a relation")));
		}

		let mut users: HashSet<_> = match self.get_participants(&root_id).await {
			| Ok(userids) => userids.into_iter().collect(),
			| _ => HashSet::from([root_pdu.sender().to_owned()]),
		};
		users.insert(event.sender().to_owned());

		self.update_participants(&root_id, &users)
	}

	/// Stops listing the thread of `root_event_id` once it has no events left,
	/// for events in the room `shortroomid`
	pub async fn remove_if_empty(&self, root_event_id: &EventId, shortroomid: ShortRoomId) {
		let Ok(root_id) = self.services.timeline.get_pdu_id(root_event_id).await else {
			return;
		};

		// Events can't be in threads in other rooms, and the relations of
		// backfilled roots aren't indexed
		if root_id.shortroomid() != shortroomid.to_be_bytes()
			|| matches!(root_id.pdu_count(), PduCount::Backfilled(_))
		{
			return;
		}

		if !self
			.services
			.pdu_metadata
			.has_relations(&root_id, &RelationType::Thread)
			.await
		{
			self.db.threadid_userids.remove(&root_id);
		}
	}

	/// Whether `user_id` has participated in the thread of `root_event_id`, by
	/// sending its root or an event in it
	pub async fn is_participant(&self, root_event_id: &EventId, user_id: &UserId) -> bool {
		let Ok(root_id) = self.services.timeline.get_pdu_id(root_event_id).await else {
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

	pub async fn threads_until<'a>(
		&'a self,
		user_id: &'a UserId,
		room_id: &'a RoomId,
		shorteventid: PduCount,
		_inc: &'a IncludeThreads,
	) -> Result<impl Stream<Item = (PduCount, PduEvent)> + Send + 'a> {
		let shortroomid: ShortRoomId = self.services.short.get_shortroomid(room_id).await?;

		let current: RawPduId = PduId {
			shortroomid,
			shorteventid: shorteventid.saturating_sub(1),
		}
		.into();

		let stream = self
			.db
			.threadid_userids
			.rev_raw_keys_from(&current)
			.ignore_err()
			.map(RawPduId::from)
			.ready_take_while(move |pdu_id| pdu_id.shortroomid() == shortroomid.to_be_bytes())
			.wide_filter_map(move |pdu_id| async move {
				let mut pdu = self.services.timeline.get_pdu_from_id(&pdu_id).await.ok()?;

				let pdu_id: PduId = pdu_id.into();
				let ctx = self
					.services
					.timeline
					.get_unsigned_context(&pdu, Some(user_id))
					.await;
				pdu.set_unsigned(Some(ctx)).log_err().ok();

				Some((pdu_id.shorteventid, pdu))
			});

		Ok(stream)
	}

	pub(super) fn update_participants(
		&self,
		root_id: &RawPduId,
		participants: &HashSet<OwnedUserId>,
	) -> Result {
		let users = participants
			.iter()
			.map(|user| user.as_bytes())
			.collect::<Vec<_>>()
			.join(&[0xFF][..]);

		self.db.threadid_userids.insert(root_id, &users);

		Ok(())
	}

	pub(super) async fn get_participants(&self, root_id: &RawPduId) -> Result<Vec<OwnedUserId>> {
		self.db.threadid_userids.get(root_id).await.deserialized()
	}
}
