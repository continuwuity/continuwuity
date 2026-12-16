use std::collections::HashSet;

use conduwuit::{Err, Result, err, error, info, pdu::PartialPdu};
use ruma::{
	OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, UserId,
	api::federation::membership::{RawStrippedState, create_knock_event, prepare_knock_event},
	assign,
	events::room::member::MembershipState,
};

use crate::rooms::membership::{
	MembershipEventTemplateRequest, MembershipEventTemplateResponse, RemoteMembershipEvent,
	RemoteMembershipState,
};

impl super::Service {
	#[tracing::instrument(skip(self, additional_vias), level = "info")]
	pub async fn knock_on_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		additional_vias: HashSet<OwnedServerName>,
	) -> Result<()> {
		assert!(self.services.globals.user_is_local(sender_user), "user should be local");

		let state_lock = self.services.state.mutex.lock(room_id).await;

		let server_in_room = self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await;

		let current_membership = self
			.services
			.state_cache
			.user_membership(sender_user, room_id)
			.await
			.unwrap_or(MembershipState::Leave);

		match current_membership {
			| MembershipState::Knock => {
				info!("User is already knocking on the room");
				return Ok(());
			},
			| MembershipState::Ban =>
				return Err!(Request(Forbidden("You are banned from this room."))),
			| MembershipState::Join =>
				return Err!(Request(Forbidden(
					"You cannot knock on a room that you are a member of."
				))),
			| _ => {},
		}

		if server_in_room {
			let room_version = self
				.services
				.state
				.get_room_version(room_id)
				.await
				.expect("room should exist");

			let room_version_rules = room_version
				.rules()
				.expect("room version should have defined rules");

			if !room_version_rules.authorization.knocking {
				return Err!(Request(Forbidden("This room does not support knocking.")));
			}

			let content = self
				.create_member_event_content_with_profile(
					MembershipState::Knock,
					sender_user,
					reason,
				)
				.await;

			self.services
				.timeline
				.build_and_append_pdu(
					PartialPdu::state(sender_user.to_string(), &content),
					sender_user,
					Some(room_id),
					&state_lock,
				)
				.await
				.inspect_err(|err| error!("Failed to knock on room locally: {err}"))?;

			info!("Successfully knocked on room locally");
		} else {
			let servers = self
				.collect_remote_membership_vias(
					sender_user,
					room_id,
					&current_membership,
					additional_vias,
				)
				.await;

			if servers.is_empty() {
				return Err!(Request(NotFound(
					"No servers could be found to assist with knocking on this room."
				)));
			}

			self.knock_on_remote_room(sender_user, room_id, reason, servers)
				.await
				.inspect_err(|err| error!("Failed to knock on room over federation: {err}"))?;
		}

		Ok(())
	}

	async fn knock_on_remote_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		servers: HashSet<OwnedServerName>,
	) -> Result<()> {
		info!(?servers, "Asking candidate servers to provide a knock event");

		let content = self
			.create_member_event_content_with_profile(MembershipState::Knock, sender_user, reason)
			.await;

		let RemoteMembershipEvent {
			assisting_server,
			event_id: knock_event_id,
			event: knock_event,
			room_version_rules,
		} = self
			.request_remote_membership_event::<prepare_knock_event::v1::Request>(
				sender_user,
				room_id,
				servers,
				content,
			)
			.await?;

		if !room_version_rules.authorization.knocking {
			return Err!(Request(Forbidden("This room does not support knocking.")));
		}

		info!(
			?assisting_server,
			?knock_event_id,
			"Asking assisting server to send knock event"
		);

		let create_knock_event::v1::Response { mut knock_room_state, .. } = self
			.services
			.sending
			.send_federation_request(
				&assisting_server,
				create_knock_event::v1::Request::new(
					room_id.to_owned(),
					knock_event_id.clone(),
					self.services
						.sending
						.convert_to_outgoing_federation_event(knock_event.clone())
						.await,
				),
			)
			.await
			.map_err(|err| {
				err!(BadServerResponse(
					"Assisting server {assisting_server} failed to send knock event: {err}"
				))
			})?;

		let RemoteMembershipState { create_event_id, create_event } = self
			.validate_remote_membership_state(&knock_room_state, room_id, &room_version_rules)
			.await?;

		// We save the create event as an outlier so we can make sure that a
		// future invite to the room is actually for the same room.
		self.services
			.outlier
			.add_pdu_outlier(&create_event_id, &create_event);

		// We need to add our knock membership event to the stripped state
		// before we store it so clients know we actually knocked on the room.
		knock_room_state.push(RawStrippedState::Pdu(
			serde_json::value::to_raw_value(&knock_event)
				.expect("should be able to serialize knock event"),
		));

		self.services
			.state_cache
			.mark_as_knocked(sender_user, room_id, knock_room_state);

		self.services.state_cache.update_joined_count(room_id).await;

		self.services.sync.wake(sender_user).await;

		info!(?assisting_server, "Successfully knocked on room over federation");

		Ok(())
	}
}

impl MembershipEventTemplateRequest for prepare_knock_event::v1::Request {
	fn create_request(
		room_id: OwnedRoomId,
		user_id: OwnedUserId,
		supported_room_versions: Vec<ruma::RoomVersionId>,
	) -> Self {
		assign!(Self::new(room_id, user_id), { ver: supported_room_versions })
	}
}

impl MembershipEventTemplateResponse for prepare_knock_event::v1::Response {
	fn decompose_response(
		self,
	) -> (Option<ruma::RoomVersionId>, Box<serde_json::value::RawValue>) {
		(Some(self.room_version), self.event)
	}
}
