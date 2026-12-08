use std::collections::HashSet;

use conduwuit::{Err, Pdu, Result, err, error, info, pdu::PartialPdu, utils::ReadyExt, warn};
use futures::{StreamExt, join};
use ruma::{
	OwnedServerName, RoomId, RoomVersionId, UserId,
	api::federation::membership::{create_leave_event, prepare_leave_event},
	assign,
	events::room::member::{MembershipState, RoomMemberEventContent},
};

use crate::rooms::membership::MembershipEventTemplate;

impl super::Service {
	/// Make a local user leave a room, rescind a knock, or reject an
	/// invitation.
	///
	/// Prefer this over creating a m.room.member event directly, which will not
	/// work for rooms this server is not participating in.
	#[tracing::instrument(level = "info", skip(self))]
	pub async fn leave_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
	) -> Result<()> {
		// There are three possible ways we can leave a room:
		// 1. If the room is banned or federation-disabled, we can't talk to
		//    anybody about leaving it. Instead, we make up a fake leave event
		//    and use that to mark the room as left. Clients will see the fake
		//    leave in sync and mark the room as left on their end.
		// 2. If we're participating in the room (meaning we've got one or more
		//    of our users joined to it), we can federate a m.room.member event
		//    to leave.
		// 3. If we aren't participating in the room, we have to ask a remote
		//    server to help us leave. This is probably because our user was
		//    invited to the room or knocked on it, and wishes to reject the
		//    invite or rescind the knock.
		let state_lock = self.services.state.mutex.lock(room_id).await;

		let current_membership = self
			.services
			.state_cache
			.user_membership(sender_user, room_id)
			.await
			.unwrap_or(MembershipState::Leave);

		if matches!(current_membership, MembershipState::Ban | MembershipState::Leave) {
			info!(
				?current_membership,
				"User cannot leave the room as they are not joined, invited, or knocking on it"
			);

			return Ok(());
		}

		let (is_banned, is_disabled, is_participant) = join!(
			self.services.metadata.is_banned(room_id),
			self.services.metadata.is_disabled(room_id),
			self.services
				.state_cache
				.server_in_room(self.services.globals.server_name(), room_id),
		);

		// `leave_pdu` is the event we sent to leave the room.
		// We'll pass it to `mark_as_left` once we're done leaving.
		let leave_pdu = if is_banned || is_disabled {
			// Case 1: We aren't federating with this room, so we can't send an
			// event to leave it.
			None
		} else if is_participant {
			// Case 2: We're participating in the room and can send a
			// m.room.member event.
			let leave_event =
				assign!(RoomMemberEventContent::new(MembershipState::Leave), { reason });

			self.services
				.timeline
				.build_and_append_pdu(
					PartialPdu::state(sender_user.as_str(), &leave_event),
					sender_user,
					Some(room_id),
					&state_lock,
				)
				.await
				.inspect_err(|err| error!("Failed to send leave event: {err}"))?;

			// `build_and_append_pdu` will call `mark_as_left` for us, so we're
			// done here.
			return Ok(());
		} else {
			// Case 3: We aren't participating in the room, so we need a remote
			// server to help us leave.

			let servers = self
				.collect_remote_leave_servers(
					sender_user,
					room_id,
					matches!(current_membership, MembershipState::Knock),
				)
				.await;

			if servers.is_empty() {
				return Err!(BadServerResponse(error!(
					"No servers could assist with leaving the room"
				)));
			}

			let remote_leave_pdu = self
				.leave_remote_room(sender_user, room_id, reason, servers)
				.await?;

			Some(remote_leave_pdu)
		};

		self.services
			.state_cache
			.mark_as_left(sender_user, room_id, leave_pdu)
			.await;

		self.services.state_cache.update_joined_count(room_id).await;

		self.services.sync.wake(sender_user).await;

		Ok(())
	}

	/// Remove a local user from a room this server is not participating in.
	#[tracing::instrument(level = "info", skip(self))]
	async fn leave_remote_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		servers: HashSet<OwnedServerName>,
	) -> Result<Pdu> {
		struct SuccessfulPreparedLeave {
			membership_template: MembershipEventTemplate,
			room_version: Option<RoomVersionId>,
		}

		let (assisting_server, SuccessfulPreparedLeave { membership_template, room_version }) =
			match self
				.services
				.sending
				.send_federation_request_candidates_mapped(
					servers,
					prepare_leave_event::v1::Request::new(
						room_id.to_owned(),
						sender_user.to_owned(),
					),
					|remote, prepare_leave_event::v1::Response { event, room_version, .. }| {
						let membership_template =
							match serde_json::from_str::<MembershipEventTemplate>(event.get()) {
								| Ok(template) => template,
								| Err(err) => {
									return Err!(BadServerResponse(warn!(
										"Leave-assisting server {remote} provided a malformed \
										 remote leave template: {err}"
									)));
								},
							};

						Ok(SuccessfulPreparedLeave { membership_template, room_version })
					},
				)
				.await?
			{
				| Ok(response) => response,
				| Err(errors) => {
					return Err!(BadServerResponse(error!(
						"No candidate servers could prepare a leave event for us: {errors:?}"
					)));
				},
			};

		let room_version_id = room_version.unwrap_or(RoomVersionId::V1);

		if !self
			.services
			.server
			.supported_room_version(&room_version_id)
		{
			return Err!(BadServerResponse(error!(
				"Leave-assisting server {assisting_server} reports room version \
				 {room_version_id} for {room_id}, which is not supported by continuwuity",
			)));
		}

		let room_version_rules = room_version_id
			.rules()
			.expect("room version should have defined rules");

		let content = RoomMemberEventContent::new(MembershipState::Leave);

		let (leave_event_id, leave_event) = self.fill_membership_event_template(
			sender_user,
			room_id,
			&room_version_rules,
			membership_template,
			content,
		);

		self.services
			.sending
			.send_federation_request(
				&assisting_server,
				create_leave_event::v2::Request::new(
					room_id.to_owned(),
					leave_event_id.clone(),
					self.services
						.sending
						.convert_to_outgoing_federation_event(leave_event.clone())
						.await,
				),
			)
			.await
			.map_err(|err| {
				err!(BadServerResponse(
					"Leave-assisting server {assisting_server} failed to send leave event for \
					 us: {err}"
				))
			})?;

		self.services
			.outlier
			.add_pdu_outlier(&leave_event_id, &leave_event);

		info!(?assisting_server, "Successfully left room remotely");

		Ok(Pdu::from_id_val(&leave_event_id, leave_event)
			.expect("should be able to build Pdu from leave event"))
	}

	/// Collect the set of servers that might be able to help us perform a
	/// remote-assisted leave.
	///
	/// The `sender_user` is expected to be invited or knocking on `room_id`,
	/// and the local server is expected to not be participating in `room_id`.
	async fn collect_remote_leave_servers(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		is_knocked: bool,
	) -> HashSet<OwnedServerName> {
		// We're going to consider two sources for candidates: the server names
		// of the users who sent the invite/knock stripped state, and the
		// vias provided by the server that sent us the invite, if any.

		let mut candidate_servers = HashSet::new();

		let remote_stripped_state = if is_knocked {
			self.services
				.state_cache
				.knock_state(sender_user, room_id)
				.await
				.ok()
		} else {
			self.services
				.state_cache
				.invite_state(sender_user, room_id)
				.await
				.ok()
		};

		if let Some(remote_stripped_state) = remote_stripped_state {
			// We have knock/invite state, so we can use the server names of the
			// state events' senders to help us leave. These should include the
			// server that sent us the invite in the first place.

			for event in remote_stripped_state {
				let Ok(event) = event.deserialize() else {
					continue;
				};

				candidate_servers.insert(event.sender().server_name().to_owned());
			}
		} else {
			// We don't have knock/invite state, indicating either a bug or a
			// really old membership change from before we tracked that data
			// properly.
			warn!(?is_knocked, "No knock/invite state available for remote-assisted leave");
		}

		// Add invite vias if we have them.
		self.services
			.state_cache
			.servers_invite_via(room_id)
			.ready_for_each(|server| {
				candidate_servers.insert(server);
			})
			.await;

		// Prevent funny business by removing our own name from the candidates.
		candidate_servers.remove(self.services.globals.server_name());

		candidate_servers
	}

	/// Make a user leave all their joined rooms, rescinds knocks, forgets all
	/// rooms, and ignores errors
	pub async fn leave_all_rooms(&self, user_id: &UserId) {
		let rooms_joined = self.services.state_cache.rooms_joined(user_id);

		let rooms_invited = self
			.services
			.state_cache
			.rooms_invited(user_id)
			.map(|(r, _)| r);

		let rooms_knocked = self
			.services
			.state_cache
			.rooms_knocked(user_id)
			.map(|(r, _)| r);

		let all_rooms: Vec<_> = rooms_joined
			.chain(rooms_invited)
			.chain(rooms_knocked)
			.collect()
			.await;

		for room_id in all_rooms {
			// ignore errors
			if let Err(e) = self.leave_room(user_id, &room_id, None).await {
				warn!(%user_id, "Failed to leave {room_id}: {e}");
			}

			self.services.state_cache.forget(&room_id, user_id);
		}
	}
}
