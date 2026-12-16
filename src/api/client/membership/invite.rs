use axum::extract::State;
use conduwuit::{
	Err, Result, debug_error, err, info,
	matrix::{event::gen_event_id_canonical_json, pdu::PartialPdu},
	metrics::KeyValue,
	trace, warn,
};
use futures::FutureExt;
use ruma::{
	RoomId, UserId,
	api::{
		client::membership::invite_user::{self, v3::InviteUserId},
		federation::membership::create_invite,
	},
	events::room::member::{MembershipState, RoomMemberEventContent},
};
use ruminuwuity::invite_permission_config::FilterLevel;
use service::{Services, sending};

use super::banned_room_check;
use crate::Ruma;

/// # `POST /_matrix/client/r0/rooms/{roomId}/invite`
///
/// Tries to send an invite event into the room.
#[tracing::instrument(skip_all, name = "invite", level = "info")]
pub(crate) async fn invite_user_route(
	State(services): State<crate::State>,
	body: Ruma<invite_user::v3::Request>,
) -> Result<invite_user::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	if services.users.is_suspended(sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	if !services.admin.user_is_admin(sender_user).await && services.config.block_non_admin_invites
	{
		debug_error!(
			"User {sender_user} is not an admin and attempted to send an invite to room {}",
			&body.room_id
		);
		return Err!(Request(Forbidden("Invites are not allowed on this server.")));
	}

	banned_room_check(&services, sender_user, Some(&body.room_id), body.room_id.server_name())
		.await?;

	match &body.recipient {
		| invite_user::v3::InvitationRecipient::UserId(InviteUserId {
			user_id: recipient_user,
			reason,
			..
		}) => {
			// silently drop invites to users the sender has ignored
			if services
				.users
				.user_is_ignored(recipient_user, sender_user)
				.await
			{
				return Ok(invite_user::v3::Response::new());
			}

			if let Ok(target_user_membership) = services
				.rooms
				.state_accessor
				.get_member(&body.room_id, recipient_user)
				.await
			{
				if target_user_membership.membership == MembershipState::Ban {
					return Err!(Request(Forbidden("User is banned from this room.")));
				}
			}

			// check for blocked invites if the recipient is a local user.
			if services.globals.user_is_local(recipient_user) {
				let recipient_filter_level = services
					.rooms
					.state_cache
					.invite_filter_level(sender_user, recipient_user)
					.await;

				// ignored invites aren't handled here
				// since the recipient's membership should still be changed to
				// `invite`. they're filtered out in the individual /sync
				// handlers.
				if matches!(recipient_filter_level, FilterLevel::Block) {
					return Err!(Request(InviteBlocked(
						"{recipient_user} has blocked invites from you."
					)));
				}
			}

			invite_helper(
				&services,
				sender_user,
				recipient_user,
				&body.room_id,
				reason.clone(),
				false,
			)
			.boxed()
			.await?;

			Ok(invite_user::v3::Response::new())
		},
		| _ => {
			Err!(Request(NotFound("User not found.")))
		},
	}
}

pub(crate) async fn invite_helper(
	services: &Services,
	sender_user: &UserId,
	recipient_user: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	is_direct: bool,
) -> Result {
	let result =
		send_invite(services, sender_user, recipient_user, room_id, reason, is_direct).await;

	let destination = if services.globals.user_is_local(recipient_user) {
		"local"
	} else {
		"remote"
	};
	services.server.metrics.instruments.invites.add(1, &[
		KeyValue::new("direction", "outgoing"),
		KeyValue::new("destination", destination),
		KeyValue::new("outcome", if result.is_ok() { "success" } else { "failure" }),
	]);

	result
}

async fn send_invite(
	services: &Services,
	sender_user: &UserId,
	recipient_user: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	is_direct: bool,
) -> Result {
	if !services.admin.user_is_admin(sender_user).await && services.config.block_non_admin_invites
	{
		info!(
			"User {sender_user} is not an admin and attempted to send an invite to room \
			 {room_id}"
		);
		return Err!(Request(Forbidden("Invites are not allowed on this server.")));
	}

	if let Err(e) = services
		.antispam
		.user_may_invite(sender_user.to_owned(), recipient_user.to_owned(), room_id.to_owned())
		.await
	{
		warn!(
			"Invite from {} to {} in room {} blocked by antispam: {e:?}",
			sender_user, recipient_user, room_id
		);
		return Err!(Request(Forbidden("Invite blocked by antispam service.")));
	}

	if !services.globals.user_is_local(recipient_user) {
		let (pdu, pdu_json, invite_room_state) = {
			let state_lock = services.rooms.state.mutex.lock(room_id).await;

			let mut content = RoomMemberEventContent::new(MembershipState::Invite);
			content.displayname = services.users.displayname(recipient_user).await.ok();
			content.avatar_url = services.users.avatar_url(recipient_user).await.ok();
			content.is_direct = Some(is_direct);
			content.reason = reason;

			let (pdu, pdu_json) = services
				.rooms
				.timeline
				.create_hash_and_sign_event(
					PartialPdu::state(recipient_user.to_string(), &content),
					sender_user,
					Some(room_id),
					&state_lock,
				)
				.await?;

			let invite_room_state = services
				.rooms
				.state_accessor
				.summary_stripped(&pdu, room_id, recipient_user, true)
				.await;

			drop(state_lock);

			(pdu, pdu_json, invite_room_state)
		};

		let room_version_id = services
			.rooms
			.state_accessor
			.get_room_version(room_id)
			.await?;

		let mut request = create_invite::v2::Request::new(
			room_id.to_owned(),
			(*pdu.event_id).to_owned(),
			room_version_id.clone(),
			sending::convert_to_outgoing_federation_event(pdu_json.clone()),
			invite_room_state,
		);
		request.via = services
			.rooms
			.state_cache
			.servers_route_via(room_id)
			.await
			.ok();

		trace!(?request, "Sending invite");
		let response = services
			.federation
			.execute(recipient_user.server_name(), request)
			.await?;

		// We do not add the event_id field to the pdu here because of signature
		// and hashes checks
		let (event_id, value) = gen_event_id_canonical_json(
			&response.event,
			&room_version_id
				.rules()
				.expect("room version should have defined rules"),
		)
		.map_err(|e| {
			err!(Request(BadJson(warn!("Could not convert event to canonical JSON: {e}"))))
		})?;

		if pdu.event_id != event_id {
			return Err!(Request(BadJson(warn!(
				%pdu.event_id, %event_id,
				"Server {} sent event with wrong event ID",
				recipient_user.server_name()
			))));
		}

		let pdu_id = services
			.rooms
			.event_handler
			.handle_incoming_pdu(recipient_user.server_name(), room_id, &event_id, value, false)
			.boxed()
			.await?
			.ok_or_else(|| {
				err!(Request(InvalidParam("Could not accept incoming PDU as timeline event.")))
			})?;

		return services.sending.send_pdu_room(room_id, &pdu_id).await;
	}

	if !services
		.rooms
		.state_cache
		.is_joined(sender_user, room_id)
		.await
	{
		return Err!(Request(Forbidden(
			"You must be joined in the room you are trying to invite from."
		)));
	}

	let state_lock = services.rooms.state.mutex.lock(room_id).await;

	let mut content = RoomMemberEventContent::new(MembershipState::Invite);
	content.displayname = services.users.displayname(recipient_user).await.ok();
	content.avatar_url = services.users.avatar_url(recipient_user).await.ok();
	content.is_direct = Some(is_direct);
	content.reason = reason;

	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(recipient_user.to_string(), &content),
			sender_user,
			Some(room_id),
			&state_lock,
		)
		.await?;

	drop(state_lock);

	Ok(())
}
