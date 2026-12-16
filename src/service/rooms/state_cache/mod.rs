mod update;
mod via;

use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
};

use conduwuit::{
	Pdu, Result, SyncRwLock,
	result::LogErr,
	utils::{ReadyExt, stream::TryIgnore},
};
use database::{Deserialized, Ignore, Interfix, Map};
use futures::{Stream, StreamExt, future::ready, pin_mut};
use ruma::{
	OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, ServerName, UserId,
	events::{AnyStrippedStateEvent, room::member::MembershipState},
	serde::Raw,
};

use crate::{Dep, account_data, appservice::RegistrationInfo, config, globals, rooms, users};

pub struct Service {
	appservice_in_room_cache: AppServiceInRoomCache,
	services: Services,
	db: Data,
}

struct Services {
	account_data: Dep<account_data::Service>,
	config: Dep<config::Service>,
	globals: Dep<globals::Service>,
	metadata: Dep<rooms::metadata::Service>,
	state: Dep<rooms::state::Service>,
	state_accessor: Dep<rooms::state_accessor::Service>,
	users: Dep<users::Service>,
}

struct Data {
	roomid_invitedcount: Arc<Map>,
	roomid_inviteviaservers: Arc<Map>,
	roomid_joinedcount: Arc<Map>,
	roomserverids: Arc<Map>,
	roomuserid_invitecount: Arc<Map>,
	roomuserid_joined: Arc<Map>,
	roomuserid_leftcount: Arc<Map>,
	roomuserid_knockedcount: Arc<Map>,
	roomuseroncejoinedids: Arc<Map>,
	serverroomids: Arc<Map>,
	userroomid_invitestate: Arc<Map>,
	userroomid_joined: Arc<Map>,
	userroomid_leftstate: Arc<Map>,
	userroomid_knockedstate: Arc<Map>,
	userroomid_invitesender: Arc<Map>,
}

type AppServiceInRoomCache = SyncRwLock<HashMap<OwnedRoomId, HashMap<String, bool>>>;
type StrippedStateEventItem = (OwnedRoomId, Vec<Raw<AnyStrippedStateEvent>>);

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			appservice_in_room_cache: SyncRwLock::new(HashMap::new()),
			services: Services {
				account_data: args.depend::<account_data::Service>("account_data"),
				config: args.depend::<config::Service>("config"),
				globals: args.depend::<globals::Service>("globals"),
				metadata: args.depend::<rooms::metadata::Service>("rooms::metadata"),
				state: args.depend::<rooms::state::Service>("rooms::state"),
				state_accessor: args
					.depend::<rooms::state_accessor::Service>("rooms::state_accessor"),
				users: args.depend::<users::Service>("users"),
			},
			db: Data {
				roomid_invitedcount: args.db["roomid_invitedcount"].clone(),
				roomid_inviteviaservers: args.db["roomid_inviteviaservers"].clone(),
				roomid_joinedcount: args.db["roomid_joinedcount"].clone(),
				roomserverids: args.db["roomserverids"].clone(),
				roomuserid_invitecount: args.db["roomuserid_invitecount"].clone(),
				roomuserid_joined: args.db["roomuserid_joined"].clone(),
				roomuserid_leftcount: args.db["roomuserid_leftcount"].clone(),
				roomuserid_knockedcount: args.db["roomuserid_knockedcount"].clone(),
				roomuseroncejoinedids: args.db["roomuseroncejoinedids"].clone(),
				serverroomids: args.db["serverroomids"].clone(),
				userroomid_invitestate: args.db["userroomid_invitestate"].clone(),
				userroomid_joined: args.db["userroomid_joined"].clone(),
				userroomid_leftstate: args.db["userroomid_leftstate"].clone(),
				userroomid_knockedstate: args.db["userroomid_knockedstate"].clone(),
				userroomid_invitesender: args.db["userroomid_invitesender"].clone(),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Checks if an appservice (or any user in its claimed namespace) is in the
	/// target room.
	pub async fn appservice_in_room(
		&self,
		room_id: &RoomId,
		appservice: &RegistrationInfo,
	) -> bool {
		if let Some(cached) = self
			.appservice_in_room_cache
			.read()
			.get(room_id)
			.and_then(|map| map.get(&appservice.registration.id))
			.copied()
		{
			return cached;
		}

		let appservice_user_id = UserId::parse_with_server_name(
			appservice.registration.sender_localpart.as_str(),
			self.services.globals.server_name(),
		);

		let Ok(bridge_user_id) = appservice_user_id.log_err() else {
			return false;
		};

		let (as_user_joined, any_as_namespace_user_joined) = tokio::join!(
			self.is_joined(&bridge_user_id, room_id),
			self.room_members(room_id)
				.ready_any(|user_id| appservice.users.is_match(user_id.as_str()))
		);
		let in_room = as_user_joined || any_as_namespace_user_joined;

		self.appservice_in_room_cache
			.write()
			.entry(room_id.into())
			.or_default()
			.insert(appservice.registration.id.clone(), in_room);

		in_room
	}

	/// Gets the size of the AS joined room cache and its capacity.
	pub fn get_appservice_in_room_cache_usage(&self) -> (usize, usize) {
		let cache = self.appservice_in_room_cache.read();

		(cache.len(), cache.capacity())
	}

	/// Clears the internal cache of appservice joined rooms.
	pub fn clear_appservice_in_room_cache(&self) {
		self.appservice_in_room_cache.write().clear();
	}

	/// Returns an iterator of all servers participating in this room.
	pub fn room_servers<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedServerName> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.db
			.roomserverids
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, server): (Ignore, OwnedServerName)| server)
	}

	/// Determines if a server name has at least one joined member in a room.
	pub async fn server_in_room<'a>(
		&'a self,
		server: &'a ServerName,
		room_id: &'a RoomId,
	) -> bool {
		let key = (server, room_id);
		self.db.serverroomids.qry(&key).await.is_ok()
	}

	/// Returns an iterator of all rooms a server participates in (as far as we
	/// know).
	pub fn server_rooms<'a>(
		&'a self,
		server: &'a ServerName,
	) -> impl Stream<Item = OwnedRoomId> + Send + 'a {
		let prefix = (server, Interfix);
		self.db
			.serverroomids
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, room_id): (Ignore, OwnedRoomId)| room_id)
	}

	/// Returns true if server can see user by sharing at least one room.
	pub async fn server_sees_user(&self, server: &ServerName, user_id: &UserId) -> bool {
		self.server_rooms(server)
			.any(async |room_id| self.is_joined(user_id, &room_id).await)
			.await
	}

	/// Returns all servers that can see a user by sharing at least one room.
	pub async fn servers_seeing_user(&self, user_id: &UserId) -> HashSet<OwnedServerName> {
		let mut servers = HashSet::new();
		let rooms_joined = self.rooms_joined(user_id);
		pin_mut!(rooms_joined);

		while let Some(room_id) = rooms_joined.next().await {
			self.room_servers(&room_id)
				.for_each(|server| {
					servers.insert(server);
					ready(())
				})
				.await;
		}

		servers
	}

	/// Returns true if user_a and user_b share at least one room.
	pub async fn user_sees_user(&self, user_a: &UserId, user_b: &UserId) -> bool {
		let get_shared_rooms = self.get_shared_rooms(user_a, user_b);

		pin_mut!(get_shared_rooms);
		get_shared_rooms.next().await.is_some()
	}

	/// Lists the rooms common between two users.
	pub fn get_shared_rooms<'a>(
		&'a self,
		user_a: &'a UserId,
		user_b: &'a UserId,
	) -> impl Stream<Item = OwnedRoomId> + Send + 'a {
		use conduwuit::utils::set;

		let a = self.rooms_joined(user_a);
		let b = self.rooms_joined(user_b);
		set::intersection_sorted_stream2(a, b)
	}

	/// Returns an iterator of all joined members of a room.
	pub fn room_members<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.db
			.roomuserid_joined
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, user_id): (Ignore, OwnedUserId)| user_id)
	}

	/// Returns the number of users which are currently in a room.
	pub async fn room_joined_count(&self, room_id: &RoomId) -> Result<u64> {
		self.db.roomid_joinedcount.get(room_id).await.deserialized()
	}

	/// Returns an iterator of all our local users in the room, even if they're
	/// deactivated.
	pub fn local_users_in_room<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		self.room_members(room_id)
			.ready_filter(|user| self.services.globals.user_is_local(user))
	}

	/// Returns an iterator of all our local joined users in a room who are
	/// active (not deactivated)
	pub fn active_local_users_in_room<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		self.local_users_in_room(room_id)
			.filter_map(async |user_id| {
				if self.services.users.status(&user_id).await.is_active() {
					Some(user_id)
				} else {
					None
				}
			})
	}

	/// Returns the number of users which are currently invited to a room
	pub async fn room_invited_count(&self, room_id: &RoomId) -> Result<u64> {
		self.db
			.roomid_invitedcount
			.get(room_id)
			.await
			.deserialized()
	}

	/// Returns an iterator over all User IDs who ever joined a room, even if
	/// they are no longer joined.
	pub fn room_useroncejoined<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.db
			.roomuseroncejoinedids
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, user_id): (Ignore, OwnedUserId)| user_id)
	}

	/// Returns an iterator over all invited members of a room.
	pub fn room_members_invited<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.db
			.roomuserid_invitecount
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, user_id): (Ignore, OwnedUserId)| user_id)
	}

	/// Returns an iterator over all knocking members of a room.
	pub fn room_members_knocked<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = OwnedUserId> + Send + 'a {
		let prefix = (room_id, Interfix);
		self.db
			.roomuserid_knockedcount
			.keys_prefix(&prefix)
			.ignore_err()
			.map(|(_, user_id): (Ignore, OwnedUserId)| user_id)
	}

	/// Gets the invite count value.
	pub async fn get_invite_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
		let key = (room_id, user_id);
		self.db
			.roomuserid_invitecount
			.qry(&key)
			.await
			.deserialized()
	}

	/// Gets the knock count value.
	pub async fn get_knock_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
		let key = (room_id, user_id);
		self.db
			.roomuserid_knockedcount
			.qry(&key)
			.await
			.deserialized()
	}

	/// Gets the left count value.
	pub async fn get_left_count(&self, room_id: &RoomId, user_id: &UserId) -> Result<u64> {
		let key = (room_id, user_id);
		self.db.roomuserid_leftcount.qry(&key).await.deserialized()
	}

	/// Returns an iterator over all rooms this user joined.
	pub fn rooms_joined<'a>(
		&'a self,
		user_id: &'a UserId,
	) -> impl Stream<Item = OwnedRoomId> + Send + 'a {
		self.db
			.userroomid_joined
			.keys_raw_prefix(user_id)
			.ignore_err()
			.map(|(_, room_id): (Ignore, OwnedRoomId)| room_id)
	}

	/// Returns an iterator over all rooms a user was invited to.
	pub fn rooms_invited<'a>(
		&'a self,
		user_id: &'a UserId,
	) -> impl Stream<Item = StrippedStateEventItem> + Send + 'a {
		type KeyVal = (Key, Raw<Vec<AnyStrippedStateEvent>>);
		type Key = (OwnedUserId, OwnedRoomId);

		let prefix = (user_id, Interfix);
		self.db
			.userroomid_invitestate
			.stream_prefix(&prefix)
			.ignore_err()
			.map(|((_, room_id), state): KeyVal| (room_id, state))
			.map(|(room_id, state)| Ok((room_id, state.deserialize_as_unchecked()?)))
			.ignore_err()
	}

	/// Returns an iterator over all rooms a user is currently knocking on.
	pub fn rooms_knocked<'a>(
		&'a self,
		user_id: &'a UserId,
	) -> impl Stream<Item = StrippedStateEventItem> + Send + 'a {
		type KeyVal = (Key, Raw<Vec<AnyStrippedStateEvent>>);
		type Key = (OwnedUserId, OwnedRoomId);

		let prefix = (user_id, Interfix);
		self.db
			.userroomid_knockedstate
			.stream_prefix(&prefix)
			.ignore_err()
			.map(|((_, room_id), state): KeyVal| (room_id, state))
			.map(|(room_id, state)| Ok((room_id, state.deserialize_as_unchecked()?)))
			.ignore_err()
	}

	/// Returns the invite state for a user in a room, if they are invited.
	pub async fn invite_state(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> Result<Vec<Raw<AnyStrippedStateEvent>>> {
		let key = (user_id, room_id);
		self.db
			.userroomid_invitestate
			.qry(&key)
			.await
			.deserialized()
			.and_then(|val: Raw<Vec<AnyStrippedStateEvent>>| {
				val.deserialize_as_unchecked().map_err(Into::into)
			})
	}

	/// Returns the knock state for a user in a room, if they are knocking.
	pub async fn knock_state(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> Result<Vec<Raw<AnyStrippedStateEvent>>> {
		let key = (user_id, room_id);
		self.db
			.userroomid_knockedstate
			.qry(&key)
			.await
			.deserialized()
			.and_then(|val: Raw<Vec<AnyStrippedStateEvent>>| {
				val.deserialize_as_unchecked().map_err(Into::into)
			})
	}

	/// Returns the left state for a user in a room, if they have left.
	pub async fn left_state(&self, user_id: &UserId, room_id: &RoomId) -> Result<Option<Pdu>> {
		let key = (user_id, room_id);
		self.db.userroomid_leftstate.qry(&key).await.deserialized()
	}

	/// Returns an iterator over all rooms a user left.
	pub fn rooms_left<'a>(
		&'a self,
		user_id: &'a UserId,
	) -> impl Stream<Item = (OwnedRoomId, Option<Pdu>)> + Send + 'a {
		type KeyVal = (Key, Raw<Option<Pdu>>);
		type Key = (OwnedUserId, OwnedRoomId);

		let prefix = (user_id, Interfix);
		self.db
			.userroomid_leftstate
			.stream_prefix(&prefix)
			.ignore_err()
			.map(|((_, room_id), state): KeyVal| (room_id, state))
			.map(|(room_id, state)| Ok((room_id, state.deserialize()?)))
			.ignore_err()
	}

	/// Determines a user's membership in a target room. If the user has never
	/// been a member of the target room at any point in time, None is returned.
	pub async fn user_membership(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> Option<MembershipState> {
		let (is_joined, is_left, is_knocked, is_invited, once_joined, is_resident) = futures::join!(
			self.is_joined(user_id, room_id),
			self.is_left(user_id, room_id),
			self.is_knocked(user_id, room_id),
			self.is_invited(user_id, room_id),
			self.once_joined(user_id, room_id),
			self.server_in_room(self.services.globals.server_name(), room_id)
		);

		if is_joined {
			Some(MembershipState::Join)
		} else if is_left {
			Some(MembershipState::Leave)
		} else if is_knocked {
			Some(MembershipState::Knock)
		} else if is_invited {
			Some(MembershipState::Invite)
		} else if once_joined && is_resident {
			// Only return Ban if we're a resident of the room
			// See: https://forgejo.ellis.link/continuwuation/continuwuity/issues/855
			Some(MembershipState::Ban)
		} else {
			None
		}
	}

	/// Checks if a user has joined at least once before.
	pub async fn once_joined(&self, user_id: &UserId, room_id: &RoomId) -> bool {
		let key = (user_id, room_id);
		self.db.roomuseroncejoinedids.qry(&key).await.is_ok()
	}

	/// Checks if a user is currently joined to a room.
	pub async fn is_joined<'a>(&'a self, user_id: &'a UserId, room_id: &'a RoomId) -> bool {
		let key = (user_id, room_id);
		self.db.userroomid_joined.qry(&key).await.is_ok()
	}

	/// Checks if a user is currently knocking on a room.
	pub async fn is_knocked<'a>(&'a self, user_id: &'a UserId, room_id: &'a RoomId) -> bool {
		let key = (user_id, room_id);
		self.db.userroomid_knockedstate.qry(&key).await.is_ok()
	}

	/// Checks if a user is currently invited to a room.
	pub async fn is_invited(&self, user_id: &UserId, room_id: &RoomId) -> bool {
		let key = (user_id, room_id);
		self.db.userroomid_invitestate.qry(&key).await.is_ok()
	}

	/// Checks if a user has left the room.
	pub async fn is_left(&self, user_id: &UserId, room_id: &RoomId) -> bool {
		let key = (user_id, room_id);
		self.db.userroomid_leftstate.qry(&key).await.is_ok()
	}

	/// Fetches the sender who invited a target user.
	pub async fn invite_sender(&self, user_id: &UserId, room_id: &RoomId) -> Result<OwnedUserId> {
		let key = (user_id, room_id);
		self.db
			.userroomid_invitesender
			.qry(&key)
			.await
			.deserialized()
	}
}
