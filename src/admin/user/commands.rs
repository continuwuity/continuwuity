use std::collections::{BTreeMap, HashSet};

use api::client::{
	full_user_deactivate, leave_room, recreate_push_rules_and_return, remote_leave_room,
};
use conduwuit::{
	Err, Result, debug_warn, info,
	matrix::{Event, pdu::PartialPdu},
	utils::{self, ReadyExt},
	warn,
};
use futures::{FutureExt, StreamExt};
use lettre::Address;
use ruma::{
	OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedRoomOrAliasId, OwnedServerName, OwnedUserId,
	ServerName, UserId, assign,
	events::{
		RoomAccountDataEventType,
		room::{power_levels::RoomPowerLevelsEventContent, redaction::RoomRedactionEventContent},
		tag::{TagEvent, TagEventContent, TagInfo},
	},
};
use service::users::{AccountStatus, DeviceToken, HashedPassword};

use crate::{
	get_room_info,
	utils::{parse_active_local_user_id, parse_local_user_id},
};

const AUTO_GEN_PASSWORD_LENGTH: usize = 25;
const BULK_JOIN_REASON: &str = "Bulk force joining this room as initiated by the server admin.";

impl crate::Context<'_> {
	pub(super) async fn list_users(
		&self,
		show_deactivated: bool,
		hide_suspended: bool,
		hide_locked: bool,
	) -> Result {
		let mut users: Vec<String> = Vec::new();
		let mut user_stream = self.services.users.stream_local_users();
		while let Some(id) = user_stream.next().await {
			if !show_deactivated {
				if matches!(self.services.users.status(&id).await, AccountStatus::Deactivated) {
					continue;
				}
			}
			let suspended = match self.services.users.is_suspended(&id).await {
				| Err(_) => continue,
				| Ok(suspended) => suspended,
			};
			if hide_suspended && suspended {
				continue;
			}
			let locked = match self.services.users.is_locked(&id).await {
				| Err(_) => continue,
				| Ok(locked) => locked,
			};
			if hide_locked && locked {
				continue;
			}
			users.push(id.as_str().to_owned());
		}

		let mut plain_msg = format!("Found {} local user account(s):\n```\n", users.len());
		plain_msg += users.join("\n").as_str();
		plain_msg += "\n```";

		self.write_str(&plain_msg).await
	}

	pub(super) async fn create_user(&self, username: String, password: Option<String>) -> Result {
		let user_id = self
			.services
			.users
			.determine_registration_user_id(Some(username), None, None)
			.await?;

		let password =
			&password.unwrap_or_else(|| utils::random_string(AUTO_GEN_PASSWORD_LENGTH));

		self.services
			.users
			.create_local_account(
				&user_id,
				Some(HashedPassword::new(password)?),
				None,
				None,
				None,
			)
			.await?;

		self.write_str(&format!("Created user {user_id} with password `{password}`"))
			.await
	}

	pub(super) async fn issue_access_token(&self, username: String, password: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &username).await?;

		let user_id = self
			.services
			.users
			.check_password(&user_id, &password)
			.await?;
		let token = DeviceToken::new_random();

		let device_id = self
			.services
			.users
			.create_device(&user_id, None, Some(token.clone()), None, None)
			.await?;

		self.write_str(&format!(
			"Created device `{device_id}` with access token `{}` for {user_id}",
			token.into_token()
		))
		.await
	}

	pub(super) async fn deactivate(&self, no_leave_rooms: bool, user_id: String) -> Result {
		// Validate user id
		let user_id = parse_local_user_id(self.services, &user_id)?;

		// don't deactivate the server service account
		if user_id == self.services.globals.server_user {
			return Err!("Not allowed to deactivate the server service account.",);
		}

		self.services.users.deactivate_account(&user_id).await?;

		if !no_leave_rooms {
			self.services
				.admin
				.send_text(&format!("Making {user_id} leave all rooms after deactivation..."))
				.await;

			let all_joined_rooms: Vec<OwnedRoomId> = self
				.services
				.rooms
				.state_cache
				.rooms_joined(&user_id)
				.map(Into::into)
				.collect()
				.await;

			full_user_deactivate(self.services, &user_id, &all_joined_rooms)
				.boxed()
				.await?;
		}

		self.write_str(&format!("User {user_id} has been deactivated"))
			.await
	}

	pub(super) async fn suspend(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		if user_id == self.services.globals.server_user {
			return Err!("Not allowed to suspend the server service account.",);
		}

		if self.services.users.is_admin(&user_id).await {
			return Err!("Admin users cannot be suspended.");
		}
		// TODO: Record the actual user that sent the suspension where possible
		self.services
			.users
			.suspend_account(&user_id, self.sender_or_service_user())
			.await;

		self.write_str(&format!("User {user_id} has been suspended."))
			.await
	}

	pub(super) async fn unsuspend(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		if user_id == self.services.globals.server_user {
			return Err!("Not allowed to unsuspend the server service account.",);
		}

		self.services.users.unsuspend_account(&user_id).await;

		self.write_str(&format!("User {user_id} has been unsuspended."))
			.await
	}

	pub(super) async fn reset_password(
		&self,
		logout: bool,
		username: String,
		password: Option<String>,
		convert_to_local_account: bool,
	) -> Result {
		let user_id = parse_local_user_id(self.services, &username)?;

		if user_id == self.services.globals.server_user {
			return Err!(
				"Not allowed to set the password for the server account. Please use the \
				 emergency password config option.",
			);
		}

		let new_password =
			password.unwrap_or_else(|| utils::random_string(AUTO_GEN_PASSWORD_LENGTH));
		let new_password_hash = HashedPassword::new(&new_password)?;

		if convert_to_local_account {
			self.services
				.users
				.convert_to_local_account(&user_id, new_password_hash)
				.await?;
		} else {
			match self.services.users.status(&user_id).await {
				| AccountStatus::Active if !self.services.users.is_shadow(&user_id).await => {
					self.services
						.users
						.set_password(&user_id, new_password_hash)
						.await?;
				},
				| AccountStatus::NotFound => {
					return Err!("The provided user does not exist.");
				},
				| _ => {
					return Err!(
						"The provided user is a shadow or deactivated account. To convert it to \
						 a local account, pass the --convert-to-local-account flag."
					);
				},
			}
		}

		self.write_str(&format!(
			"Successfully reset the password for user {user_id}: `{new_password}`"
		))
		.await?;

		if logout {
			self.services
				.users
				.all_device_ids(&user_id)
				.for_each(async |device_id| {
					self.services
						.users
						.remove_device(&user_id, &device_id)
						.await;
				})
				.await;
			write!(self, "\nAll existing sessions have been logged out.").await?;
		}

		Ok(())
	}

	pub(super) async fn deactivate_all(&self, no_leave_rooms: bool, force: bool) -> Result {
		if self.body.len() < 2
			|| !self.body[0].trim().starts_with("```")
			|| self.body.last().unwrap_or(&"").trim() != "```"
		{
			return Err!("Expected code block in command body. Add --help for details.",);
		}

		let usernames = self
			.body
			.to_vec()
			.drain(1..self.body.len().saturating_sub(1))
			.collect::<Vec<_>>();

		let mut user_ids: Vec<OwnedUserId> = Vec::with_capacity(usernames.len());
		let mut admins = Vec::new();

		for username in usernames {
			match parse_active_local_user_id(self.services, username).await {
				| Err(e) => {
					self.services
						.admin
						.send_text(&format!(
							"{username} is not a valid username, skipping over: {e}"
						))
						.await;

					continue;
				},
				| Ok(user_id) => {
					if self.services.users.is_admin(&user_id).await && !force {
						self.services
							.admin
							.send_text(&format!(
								"{username} is an admin and --force is not set, skipping over"
							))
							.await;

						admins.push(username);
						continue;
					}

					// don't deactivate the server service account
					if user_id == self.services.globals.server_user {
						self.services
							.admin
							.send_text(&format!(
								"{username} is the server service account, skipping over"
							))
							.await;

						continue;
					}

					user_ids.push(user_id);
				},
			}
		}

		let mut deactivation_count: usize = 0;

		for user_id in user_ids {
			match self.services.users.deactivate_account(&user_id).await {
				| Err(e) => {
					self.services
						.admin
						.send_text(&format!("Failed deactivating user: {e}"))
						.await;
				},
				| Ok(()) => {
					deactivation_count = deactivation_count.saturating_add(1);
					if !no_leave_rooms {
						info!(
							"Forcing user {user_id} to leave all rooms apart of deactivate-all"
						);
						let all_joined_rooms: Vec<OwnedRoomId> = self
							.services
							.rooms
							.state_cache
							.rooms_joined(&user_id)
							.map(Into::into)
							.collect()
							.await;

						full_user_deactivate(self.services, &user_id, &all_joined_rooms)
							.boxed()
							.await?;
					}
				},
			}
		}

		if admins.is_empty() {
			write!(self, "Deactivated {deactivation_count} accounts.")
		} else {
			write!(
				self,
				"Deactivated {deactivation_count} accounts.\nSkipped admin accounts: {}. Use \
				 --force to deactivate admin accounts",
				admins.join(", ")
			)
		}
		.await
	}

	pub(super) async fn list_invited_rooms(&self, user_id: String) -> Result {
		// Validate user id
		let user_id = parse_local_user_id(self.services, &user_id)?;

		let mut rooms: Vec<((OwnedRoomId, u64, String), Result<OwnedUserId>)> = self
			.services
			.rooms
			.state_cache
			.rooms_invited(&user_id)
			.then(async |(room_id, _)| {
				let sender = self
					.services
					.rooms
					.state_cache
					.invite_sender(&user_id, &room_id)
					.await;
				(get_room_info(self.services, &room_id).await, sender)
			})
			.collect()
			.await;

		if rooms.is_empty() {
			return Err!("User is not invited to any rooms.");
		}

		rooms.sort_by_key(|r| r.0.1);
		rooms.reverse();

		let body = rooms
			.iter()
			.map(|((id, members, name), sender)| match sender {
				| Ok(user_id) =>
					format!("{id}\tInviter: {user_id}\tMembers: {members}\tName: {name}"),
				| Err(_) => format!("{id}\tMembers: {members}\tName: {name}"),
			})
			.collect::<Vec<_>>()
			.join("\n");

		self.write_str(&format!(
			"Rooms {user_id} is Invited to ({}):\n```\n{body}\n```",
			rooms.len()
		))
		.await
	}

	pub(super) async fn reject_all_invites(&self, user_id: String) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;

		assert!(
			self.services.globals.user_is_local(&user_id),
			"Parsed user_id must be a local user"
		);

		let fails = self
			.services
			.rooms
			.state_cache
			.rooms_invited(&user_id)
			.filter_map(async |(room_id, _)| {
				match leave_room(self.services, &user_id, &room_id, None).await {
					| Err(ref e) => {
						warn!(%user_id, "Failed to leave {room_id}: {e}");
						Some(())
					},
					| Ok(()) => None,
				}
			})
			.count()
			.await;

		if fails > 0 {
			return Err!("{fails} invites could not be rejected");
		}

		self.write_str("Successfully rejected all invites.").await
	}

	pub(super) async fn list_joined_rooms(&self, user_id: String) -> Result {
		// Validate user id
		let user_id = parse_local_user_id(self.services, &user_id)?;

		let mut rooms: Vec<(OwnedRoomId, u64, String)> = self
			.services
			.rooms
			.state_cache
			.rooms_joined(&user_id)
			.then(async |room_id| get_room_info(self.services, &room_id).await)
			.collect()
			.await;

		if rooms.is_empty() {
			return Err!("User is not in any rooms.");
		}

		rooms.sort_by_key(|r| r.1);
		rooms.reverse();

		let body = rooms
			.iter()
			.map(|(id, members, name)| format!("{id}\tMembers: {members}\tName: {name}"))
			.collect::<Vec<_>>()
			.join("\n");

		self.write_str(&format!("Rooms {user_id} Joined ({}):\n```\n{body}\n```", rooms.len()))
			.await
	}

	pub(super) async fn force_join_list_of_local_users(
		&self,
		room_id: OwnedRoomOrAliasId,
		yes_i_want_to_do_this: bool,
	) -> Result {
		if self.body.len() < 2
			|| !self.body[0].trim().starts_with("```")
			|| self.body.last().unwrap_or(&"").trim() != "```"
		{
			return Err!("Expected code block in command body. Add --help for details.",);
		}

		if !yes_i_want_to_do_this {
			return Err!(
				"You must pass the --yes-i-want-to-do-this-flag to ensure you really want to \
				 force bulk join all specified local users.",
			);
		}

		let server_admins = self.services.admin.get_admins().await;

		if server_admins.is_empty() {
			return Err!("There are no admins set for this server.");
		}

		let (room_id, servers) = self
			.services
			.rooms
			.alias
			.resolve_with_servers(&room_id, None)
			.await?;

		if !self
			.services
			.rooms
			.state_cache
			.server_in_room(self.services.globals.server_name(), &room_id)
			.await
		{
			return Err!("We are not joined in this room.");
		}

		if !self
			.services
			.rooms
			.state_cache
			.room_members(&room_id)
			.ready_any(|user_id| server_admins.contains(&user_id))
			.await
		{
			return Err!("There is not a single server admin in the room.",);
		}

		let usernames = self
			.body
			.to_vec()
			.drain(1..self.body.len().saturating_sub(1))
			.collect::<Vec<_>>();

		let mut user_ids: Vec<OwnedUserId> = Vec::with_capacity(usernames.len());

		for username in usernames {
			match parse_active_local_user_id(self.services, username).await {
				| Ok(user_id) => {
					// don't make the server service account join
					if user_id == self.services.globals.server_user {
						self.services
							.admin
							.send_text(&format!(
								"{username} is the server service account, skipping over"
							))
							.await;

						continue;
					}

					user_ids.push(user_id);
				},
				| Err(e) => {
					self.services
						.admin
						.send_text(&format!(
							"{username} is not a valid username, skipping over: {e}"
						))
						.await;

					continue;
				},
			}
		}

		let mut failed_joins: usize = 0;
		let mut successful_joins: usize = 0;

		for user_id in user_ids {
			match self
				.services
				.rooms
				.membership
				.join_room(&user_id, &room_id, Some(String::from(BULK_JOIN_REASON)), &servers)
				.await
			{
				| Ok(_res) => {
					successful_joins = successful_joins.saturating_add(1);
				},
				| Err(e) => {
					debug_warn!(
						"Failed force joining {user_id} to {room_id} during bulk join: {e}"
					);
					failed_joins = failed_joins.saturating_add(1);
				},
			}
		}

		self.write_str(&format!(
			"{successful_joins} local users have been joined to {room_id}. {failed_joins} joins \
			 failed.",
		))
		.await
	}

	pub(super) async fn force_join_all_local_users(
		&self,
		room_id: OwnedRoomOrAliasId,
		yes_i_want_to_do_this: bool,
	) -> Result {
		if !yes_i_want_to_do_this {
			return Err!(
				"You must pass the --yes-i-want-to-do-this-flag to ensure you really want to \
				 force bulk join all local users.",
			);
		}

		let server_admins = self.services.admin.get_admins().await;

		if server_admins.is_empty() {
			return Err!("There are no admins set for this server.");
		}

		let (room_id, servers) = self
			.services
			.rooms
			.alias
			.resolve_with_servers(&room_id, None)
			.await?;

		if !self
			.services
			.rooms
			.state_cache
			.server_in_room(self.services.globals.server_name(), &room_id)
			.await
		{
			return Err!("We are not joined in this room.");
		}

		if !self
			.services
			.rooms
			.state_cache
			.room_members(&room_id)
			.ready_any(|user_id| server_admins.contains(&user_id))
			.await
		{
			return Err!("There is not a single server admin in the room.",);
		}

		let mut failed_joins: usize = 0;
		let mut successful_joins: usize = 0;

		for user_id in &self
			.services
			.users
			.stream_local_users()
			.collect::<Vec<_>>()
			.await
		{
			match self
				.services
				.rooms
				.membership
				.join_room(user_id, &room_id, Some(String::from(BULK_JOIN_REASON)), &servers)
				.await
			{
				| Ok(_res) => {
					successful_joins = successful_joins.saturating_add(1);
				},
				| Err(e) => {
					debug_warn!(
						"Failed force joining {user_id} to {room_id} during bulk join: {e}"
					);
					failed_joins = failed_joins.saturating_add(1);
				},
			}
		}

		self.write_str(&format!(
			"{successful_joins} local users have been joined to {room_id}. {failed_joins} joins \
			 failed.",
		))
		.await
	}

	pub(super) async fn force_join_room(
		&self,
		user_id: String,
		room_id: OwnedRoomOrAliasId,
		via: Option<String>,
	) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;
		let (room_id, mut servers) = self
			.services
			.rooms
			.alias
			.resolve_with_servers(&room_id, None)
			.await?;
		if let Some(via) = via.map(ServerName::parse).transpose()? {
			servers.retain(|n| *n != via);
			servers.insert(0, via);
		}

		assert!(
			self.services.globals.user_is_local(&user_id),
			"Parsed user_id must be a local user"
		);
		self.services
			.rooms
			.membership
			.join_room(&user_id, &room_id, None, &servers)
			.await?;

		self.write_str(&format!("{user_id} has been joined to {room_id}."))
			.await
	}

	pub(super) async fn force_leave_room(
		&self,
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;
		let room_id = self.services.rooms.alias.resolve(&room_id).await?;

		assert!(
			self.services.globals.user_is_local(&user_id),
			"Parsed user_id must be a local user"
		);

		if !self
			.services
			.rooms
			.state_cache
			.is_joined(&user_id, &room_id)
			.await
		{
			return Err!("{user_id} is not joined in the room");
		}

		leave_room(self.services, &user_id, &room_id, None)
			.boxed()
			.await?;

		self.write_str(&format!("{user_id} has left {room_id}."))
			.await
	}

	pub(super) async fn force_demote(
		&self,
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;
		let room_id = self.services.rooms.alias.resolve(&room_id).await?;

		assert!(
			self.services.globals.user_is_local(&user_id),
			"Parsed user_id must be a local user"
		);

		let state_lock = self.services.rooms.state.mutex.lock(room_id.as_str()).await;

		let mut room_power_levels = self
			.services
			.rooms
			.state_accessor
			.get_room_power_levels(&room_id)
			.await;

		let user_can_demote_self =
			room_power_levels.user_can_change_user_power_level(&user_id, &user_id);

		if !user_can_demote_self {
			return Err!("User is not allowed to modify their own power levels in the room.",);
		}

		room_power_levels.users.remove(&user_id);

		let event_id = self
			.services
			.rooms
			.timeline
			.build_and_append_pdu(
				PartialPdu::state(
					String::new(),
					&RoomPowerLevelsEventContent::try_from(room_power_levels)
						.expect("PLs should be valid for room version"),
				),
				&user_id,
				Some(&room_id),
				&state_lock,
			)
			.await?;

		self.write_str(&format!(
			"User {user_id} demoted themselves to the room default power level in {room_id} - \
			 {event_id}"
		))
		.await
	}

	pub(super) async fn make_user_admin(&self, user_id: String) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;
		assert!(
			self.services.globals.user_is_local(&user_id),
			"Parsed user_id must be a local user"
		);

		self.services
			.admin
			.make_user_admin(&user_id)
			.boxed()
			.await?;

		self.write_str(&format!("{user_id} has been granted admin privileges."))
			.await
	}

	pub(super) async fn put_room_tag(
		&self,
		user_id: String,
		room_id: OwnedRoomId,
		tag: String,
	) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		let mut tags_event = self
			.services
			.account_data
			.get_room(&room_id, &user_id, RoomAccountDataEventType::Tag)
			.await
			.unwrap_or_else(|_| TagEvent::new(TagEventContent::new(BTreeMap::new())));

		tags_event
			.content
			.tags
			.insert(tag.clone().into(), TagInfo::new());

		self.services
			.account_data
			.update(
				Some(&room_id),
				&user_id,
				RoomAccountDataEventType::Tag,
				&serde_json::to_value(tags_event).expect("to json value always works"),
			)
			.await?;

		self.write_str(&format!(
			"Successfully updated room account data for {user_id} and room {room_id} with tag \
			 {tag}"
		))
		.await
	}

	pub(super) async fn delete_room_tag(
		&self,
		user_id: String,
		room_id: OwnedRoomId,
		tag: String,
	) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		let mut tags_event = self
			.services
			.account_data
			.get_room(&room_id, &user_id, RoomAccountDataEventType::Tag)
			.await
			.unwrap_or_else(|_| TagEvent::new(TagEventContent::new(BTreeMap::new())));

		tags_event.content.tags.remove(&tag.clone().into());

		self.services
			.account_data
			.update(
				Some(&room_id),
				&user_id,
				RoomAccountDataEventType::Tag,
				&serde_json::to_value(tags_event).expect("to json value always works"),
			)
			.await?;

		self.write_str(&format!(
			"Successfully updated room account data for {user_id} and room {room_id}, deleting \
			 room tag {tag}"
		))
		.await
	}

	pub(super) async fn get_room_tags(&self, user_id: String, room_id: OwnedRoomId) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		let tags_event = self
			.services
			.account_data
			.get_room(&room_id, &user_id, RoomAccountDataEventType::Tag)
			.await
			.unwrap_or_else(|_| TagEvent::new(TagEventContent::new(BTreeMap::new())));

		self.write_str(&format!("```\n{:#?}\n```", tags_event.content.tags))
			.await
	}

	pub(super) async fn redact_event(&self, event_id: OwnedEventId) -> Result {
		let Ok(event) = self
			.services
			.rooms
			.timeline
			.get_non_outlier_pdu(&event_id)
			.await
		else {
			return Err!("Event does not exist in our database.");
		};

		if event.is_redacted() {
			return Err!("Event is already redacted.");
		}

		if !self.services.globals.user_is_local(event.sender()) {
			return Err!("This command only works on local users.");
		}

		let reason = format!(
			"The administrator(s) of {} has redacted this user's message.",
			self.services.globals.server_name()
		);

		let redaction_event_id = {
			let state_lock = self
				.services
				.rooms
				.state
				.mutex
				.lock(event.room_id_or_hash().as_str())
				.await;

			self.services
				.rooms
				.timeline
				.build_and_append_pdu(
					PartialPdu {
						redacts: Some(event.event_id().to_owned()),
						..PartialPdu::timeline(&assign!(RoomRedactionEventContent::new_v1(), {
							redacts: Some(event.event_id().to_owned()),
							reason: Some(reason),
						}))
					},
					event.sender(),
					Some(&event.room_id_or_hash()),
					&state_lock,
				)
				.await?
		};

		self.write_str(&format!(
			"Successfully redacted event. Redaction event ID: {redaction_event_id}"
		))
		.await
	}

	pub(super) async fn force_leave_remote_room(
		&self,
		user_id: String,
		room_id: OwnedRoomOrAliasId,
		via: Option<String>,
	) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;
		let (room_id, vias_raw) = self
			.services
			.rooms
			.alias
			.resolve_with_servers(
				&room_id,
				if let Some(v) = via.clone() {
					Some(vec![ServerName::parse(v)?])
				} else {
					None
				},
			)
			.await?;

		assert!(
			self.services.globals.user_is_local(&user_id),
			"Parsed user_id must be a local user"
		);
		let mut vias: HashSet<OwnedServerName> = HashSet::new();
		if let Some(via) = via {
			vias.insert(ServerName::parse(via)?);
		}
		for server in vias_raw {
			vias.insert(server);
		}
		remote_leave_room(self.services, &user_id, &room_id, None, vias)
			.boxed()
			.await?;

		self.write_str(&format!("{user_id} successfully left {room_id} via remote server."))
			.await
	}

	pub(super) async fn lock(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		if user_id == self.services.globals.server_user {
			return Err!("Not allowed to lock the server service account.",);
		}

		if self.services.users.is_admin(&user_id).await {
			return Err!("Admin users cannot be locked.");
		}

		self.services
			.users
			.lock_account(&user_id, self.sender_or_service_user())
			.await;

		self.write_str(&format!("User {user_id} has been locked."))
			.await
	}

	pub(super) async fn unlock(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		self.services.users.unlock_account(&user_id).await;

		self.write_str(&format!("User {user_id} has been unlocked."))
			.await
	}

	pub(super) async fn logout(&self, user_id: String, all_devices: bool) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		if user_id == self.services.globals.server_user {
			return Err!("Not allowed to log out the server service account.",);
		}

		if self.services.users.is_admin(&user_id).await {
			return Err!("You cannot forcefully log out admin users.");
		}

		if all_devices {
			self.services
				.users
				.all_device_ids(&user_id)
				.for_each(async |device_id| {
					self.services
						.users
						.remove_device(&user_id, &device_id)
						.await;
				})
				.await;

			self.write_str(&format!("User {user_id} has been logged out from all devices."))
				.await
		} else {
			if self.body.len() < 2
				|| !self.body[0].trim().starts_with("```")
				|| self.body.last().unwrap_or(&"").trim() != "```"
			{
				return Err!("Expected code block in command body. Add --help for details.",);
			}

			let device_ids = self
				.body
				.to_vec()
				.drain(1..self.body.len().saturating_sub(1))
				.collect::<Vec<_>>();

			let mut logged_out_count: usize = 0;
			for device_id in device_ids {
				let device_id = OwnedDeviceId::from(device_id.trim());
				match self
					.services
					.users
					.get_device_metadata(&user_id, &device_id)
					.await
				{
					| Ok(_) => {
						self.services
							.users
							.remove_device(&user_id, &device_id)
							.await;
						logged_out_count = logged_out_count.saturating_add(1);
					},
					| Err(_) => {
						self.write_str(&format!(
							"User {user_id} does not have a session {device_id}, skipping."
						))
						.await?;
					},
				}
				self.write_str(&format!("Logged out {logged_out_count} devices."))
					.await?;
			}
			Ok(())
		}
	}

	pub(super) async fn disable_login(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		if user_id == self.services.globals.server_user {
			return Err!("Not allowed to disable login for the server service account.",);
		}

		if self.services.users.is_admin(&user_id).await {
			return Err!("Admin users cannot have their login disallowed.");
		}
		self.services.users.disable_login(&user_id);

		self.write_str(&format!(
			"{user_id} can no longer log in. Their existing sessions remain unaffected."
		))
		.await
	}

	pub(super) async fn enable_login(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		self.services.users.enable_login(&user_id);

		self.write_str(&format!("{user_id} can now log in.")).await
	}

	pub(super) async fn get_email(&self, user_id: String) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;

		match self
			.services
			.threepid
			.get_email_for_localpart(user_id.localpart())
			.await
		{
			| Some(email) =>
				self.write_str(&format!("{user_id} has the associated email address {email}."))
					.await,
			| None =>
				self.write_str(&format!("{user_id} has no associated email address."))
					.await,
		}
	}

	pub(super) async fn get_user_by_email(&self, email: String) -> Result {
		let Ok(email) = Address::try_from(email) else {
			return Err!("Invalid email address.");
		};

		match self.services.threepid.get_localpart_for_email(&email).await {
			| Some(localpart) => {
				let user_id = UserId::parse(format!(
					"@{localpart}:{}",
					self.services.globals.server_name()
				))
				.unwrap();

				self.write_str(&format!("{email} belongs to {user_id}."))
					.await
			},
			| None =>
				self.write_str(&format!("No user has {email} as their email address."))
					.await,
		}
	}

	pub(super) async fn change_email(&self, user_id: String, email: Option<String>) -> Result {
		let user_id = parse_local_user_id(self.services, &user_id)?;
		if matches!(self.services.users.status(&user_id).await, AccountStatus::NotFound) {
			return Err!("This account does not exist.");
		}
		let Ok(new_email) = email.map(Address::try_from).transpose() else {
			return Err!("Invalid email address.");
		};

		if self.services.mailer.mailer().is_none() {
			warn!("SMTP has not been configured on this server, emails cannot be sent.");
		}

		let current_email = self
			.services
			.threepid
			.get_email_for_localpart(user_id.localpart())
			.await;

		match (current_email, new_email) {
			| (None, None) =>
				self.write_str(&format!(
					"{user_id} already had no associated email. No changes have been made."
				))
				.await,
			| (current_email, Some(new_email)) => {
				self.services
					.threepid
					.associate_localpart_email(user_id.localpart(), &new_email)
					.await?;

				if let Some(current_email) = current_email {
					self.write_str(&format!(
						"The associated email of {user_id} has been changed from \
						 {current_email} to {new_email}."
					))
					.await
				} else {
					self.write_str(&format!(
						"{user_id} has been associated with the email {new_email}."
					))
					.await
				}
			},
			| (Some(current_email), None) => {
				self.services
					.threepid
					.disassociate_localpart_email(user_id.localpart())
					.await;

				self.write_str(&format!(
					"The associated email of {user_id} has been removed (it was \
					 {current_email})."
				))
				.await
			},
		}
	}

	pub(super) async fn reset_push_rules(&self, user_id: String) -> Result {
		let user_id = parse_active_local_user_id(self.services, &user_id).await?;

		recreate_push_rules_and_return(self.services, &user_id).await?;
		self.write_str("Reset user's push rules to the server default.")
			.await
	}
}
