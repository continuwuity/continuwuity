use std::{collections::BTreeMap, sync::Arc};

use conduwuit::{
	Result, err,
	utils::{MutexMap, ReadyExt, result::LogErr, stream::TryIgnore},
};
use database::{Deserialized, Handle, Ignore, Json, Map};
use futures::{Stream, StreamExt, TryFutureExt};
use ruma::{
	OwnedRoomId, OwnedUserId, RoomId, UserId,
	events::{
		AnyGlobalAccountDataEvent, AnyRoomAccountDataEvent, False, StaticEventContent,
		tag::{TagEventContent, TagInfo, TagName},
	},
	serde::Raw,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Dep, globals, sync};

#[derive(Debug)]
pub enum AnyRawAccountDataEvent {
	Room(Raw<AnyRoomAccountDataEvent>),
	Global(Raw<AnyGlobalAccountDataEvent>),
}

pub struct Service {
	services: Services,
	db: Data,
	update_mutex: MutexMap<OwnedUserId, ()>,
}

struct Data {
	roomuserdataid_accountdata: Arc<Map>,
	roomusertype_roomuserdataid: Arc<Map>,
}

struct Services {
	globals: Dep<globals::Service>,
	sync: Dep<sync::Service>,
}

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				globals: args.depend::<globals::Service>("globals"),
				sync: args.depend::<sync::Service>("sync"),
			},
			db: Data {
				roomuserdataid_accountdata: args.db["roomuserdataid_accountdata"].clone(),
				roomusertype_roomuserdataid: args.db["roomusertype_roomuserdataid"].clone(),
			},
			update_mutex: MutexMap::new(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

pub trait StorableAccountDataEventContent:
	Serialize + DeserializeOwned + StaticEventContent<IsPrefix = False>
{
}

impl<T> StorableAccountDataEventContent for T where
	T: Serialize + DeserializeOwned + StaticEventContent<IsPrefix = False>
{
}

#[derive(Deserialize, Serialize)]
struct AccountDataSerialized<Content> {
	#[serde(rename = "type")]
	event_type: String,
	content: Content,
}

impl<'de, Content: Serialize + Deserialize<'de>> AccountDataSerialized<Content> {
	fn new(event_type: &str, content: Content) -> Self {
		Self {
			event_type: event_type.to_owned(),
			content,
		}
	}
}

impl Service {
	/// Set a user's account data.
	pub async fn set<Content: StorableAccountDataEventContent>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		content: Content,
	) {
		let _lock = self.update_mutex.lock(user_id).await;

		self.write(user_id, room_id, Content::TYPE, content).await;
	}

	/// Set a particular event type in a user's account data.
	pub async fn set_serialized<'de, Content: Serialize + Deserialize<'de>>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		event_type: &str,
		content: Content,
	) {
		let _lock = self.update_mutex.lock(user_id).await;

		self.write(user_id, room_id, event_type, content).await;
	}

	/// Update a user's account data, given its current value.
	pub async fn update<Content: StorableAccountDataEventContent>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		update: impl FnOnce(Option<Content>) -> Content,
	) {
		let _lock = self.update_mutex.lock(user_id).await;

		let event = update(self.get(user_id, room_id).await);

		self.write(user_id, room_id, Content::TYPE, event).await;
	}

	/// Map a user's account data in-place.
	pub async fn map<Content: StorableAccountDataEventContent>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		map: impl FnOnce(&mut Content),
	) {
		let _lock = self.update_mutex.lock(user_id).await;

		if let Some(mut event) = self.get(user_id, room_id).await {
			map(&mut event);

			self.write(user_id, room_id, Content::TYPE, event).await;
		}
	}

	async fn write<'de, Content: Serialize + Deserialize<'de>>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		event_type: &str,
		content: Content,
	) {
		let count = self.services.globals.next_count().unwrap();
		let roomuserdataid = (room_id, user_id, count, event_type);
		self.db
			.roomuserdataid_accountdata
			.put(roomuserdataid, Json(AccountDataSerialized::new(event_type, content)));

		let key = (room_id, user_id, event_type);
		let prev = self.db.roomusertype_roomuserdataid.qry(&key).await;
		self.db.roomusertype_roomuserdataid.put(key, roomuserdataid);

		// Remove old entry
		if let Ok(prev) = prev {
			self.db.roomuserdataid_accountdata.remove(&prev);
		}

		self.services.sync.wake(user_id).await;
	}

	/// Look up a user's account data.
	pub async fn get<Content: StorableAccountDataEventContent>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
	) -> Option<Content> {
		self.get_deserialized::<Content>(user_id, room_id, Content::TYPE.to_owned())
			.await
	}

	/// Look up a user's account data and deserialize into a custom type.
	pub async fn get_deserialized<Content: DeserializeOwned>(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		event_type: String,
	) -> Option<Content> {
		self.get_raw(user_id, room_id, &event_type)
			.await
			.deserialized::<AccountDataSerialized<Content>>()
			.map(|data| data.content)
			.ok()
	}

	async fn get_raw(
		&self,
		user_id: &UserId,
		room_id: Option<&RoomId>,
		event_type: &str,
	) -> Result<Handle<'_>> {
		let key = (room_id, user_id, event_type);
		self.db
			.roomusertype_roomuserdataid
			.qry(&key)
			.and_then(|roomuserdataid| self.db.roomuserdataid_accountdata.get(&roomuserdataid))
			.await
	}

	/// Returns all changes to the account data that happened after `since`.
	pub fn changes_since<'a>(
		&'a self,
		user_id: &'a UserId,
		room_id: Option<&'a RoomId>,
		since: Option<u64>,
		to: Option<u64>,
	) -> impl Stream<Item = AnyRawAccountDataEvent> + Send + 'a {
		type Key = (Option<OwnedRoomId>, OwnedUserId, u64, Ignore);

		// Skip the data that's exactly at since, because we sent that last time
		// ...unless this is an initial sync, in which case send everything
		let first_possible = (room_id, user_id, since.map_or(0, |since| since.saturating_add(1)));

		self.db
			.roomuserdataid_accountdata
			.stream_from(&first_possible)
			.ignore_err()
			.ready_take_while(move |((room_id_, user_id_, count, _), _): &(Key, _)| {
				room_id == room_id_.as_deref()
					&& user_id == user_id_
					&& to.is_none_or(|to| *count <= to)
			})
			.map(move |(_, v)| {
				match room_id {
					| Some(_) => serde_json::from_slice::<Raw<AnyRoomAccountDataEvent>>(v)
						.map(AnyRawAccountDataEvent::Room),
					| None => serde_json::from_slice::<Raw<AnyGlobalAccountDataEvent>>(v)
						.map(AnyRawAccountDataEvent::Global),
				}
				.map_err(|e| err!(Database("Database contains invalid account data: {e}")))
				.log_err()
			})
			.ignore_err()
	}

	/// Get a user's room tags.
	pub async fn get_room_tags(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> BTreeMap<TagName, TagInfo> {
		self.get::<TagEventContent>(user_id, Some(room_id))
			.await
			.map_or_default(|tags| tags.tags)
	}

	/// Update a user's room tags.
	pub async fn update_room_tags(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
		update: impl FnOnce(&mut BTreeMap<TagName, TagInfo>),
	) {
		self.update::<TagEventContent>(user_id, Some(room_id), |tags| {
			let mut tags = tags.unwrap_or_else(|| TagEventContent::new(BTreeMap::new()));

			update(&mut tags.tags);

			tags
		})
		.await;
	}
}
