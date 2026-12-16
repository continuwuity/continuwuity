use std::collections::HashSet;

use conduwuit::{Pdu, Result, err, error, info, pdu::PartialPdu, warn};
use futures::{StreamExt, join};
use ruma::{
	OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, UserId,
	api::federation::membership::{create_leave_event, prepare_leave_event},
	assign,
	events::room::member::{MembershipState, RoomMemberEventContent},
};

use crate::rooms::membership::{
	MembershipEventTemplateRequest, MembershipEventTemplateResponse, RemoteMembershipEvent,
};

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
			info!(?current_membership, "User has already left or been banned from the room");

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
			info!("Room is banned or disabled, not creating a leave event");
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

			info!("Successfully left room locally");

			// `build_and_append_pdu` will call `mark_as_left` for us, so we're
			// done here.
			return Ok(());
		} else {
			// Case 3: We aren't participating in the room, so we need a remote
			// server to help us leave.

			let servers = self
				.collect_remote_membership_vias(
					sender_user,
					room_id,
					&current_membership,
					HashSet::new(),
				)
				.await;

			if servers.is_empty() {
				warn!("No servers could assist with leaving the room");
				None
			} else {
				match self
					.leave_remote_room(sender_user, room_id, reason, servers)
					.await
				{
					| Ok(leave_pdu) => Some(leave_pdu),
					| Err(err) => {
						// We failed to leave remotely. We still need to mark
						// the room as left locally, but we don't have a leave
						// event to use for it.
						warn!("Failed to leave room over federation: {err}");
						None
					},
				}
			}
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
	async fn leave_remote_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		servers: HashSet<OwnedServerName>,
	) -> Result<Pdu> {
		info!(?servers, "Asking candidate servers to provide a leave event");

		let content = assign!(RoomMemberEventContent::new(MembershipState::Leave), { reason });

		let RemoteMembershipEvent {
			assisting_server,
			event_id: leave_event_id,
			event: leave_event,
			..
		} = self
			.request_remote_membership_event::<prepare_leave_event::v1::Request>(
				sender_user,
				room_id,
				servers,
				content,
			)
			.await?;

		info!(
			?assisting_server,
			?leave_event_id,
			"Asking assisting server to send leave event"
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
					"Assisting server {assisting_server} failed to send leave event: {err}"
				))
			})?;

		self.services
			.outlier
			.add_pdu_outlier(&leave_event_id, &leave_event);

		info!(?assisting_server, "Successfully left room over federation");

		Ok(Pdu::from_id_val(&leave_event_id, leave_event)
			.expect("should be able to build Pdu from leave event"))
	}

	/// Make a user leave all their joined rooms, rescinds knocks, forgets all
	/// rooms, and ignores errors
	#[tracing::instrument(skip(self), level = "info")]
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

impl MembershipEventTemplateRequest for prepare_leave_event::v1::Request {
	fn create_request(
		room_id: OwnedRoomId,
		user_id: OwnedUserId,
		_supported_room_versions: Vec<ruma::RoomVersionId>,
	) -> Self {
		Self::new(room_id, user_id)
	}
}

impl MembershipEventTemplateResponse for prepare_leave_event::v1::Response {
	fn decompose_response(
		self,
	) -> (Option<ruma::RoomVersionId>, Box<serde_json::value::RawValue>) {
		(self.room_version, self.event)
	}
}
