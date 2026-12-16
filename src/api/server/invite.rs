use std::collections::HashSet;

use axum::extract::State;
use base64::{Engine as _, engine::general_purpose};
use conduwuit::{
	Err, Error, PduEvent, Result, debug, err, error, matrix::Event, metrics::KeyValue,
	result::FlatOk, trace, utils::hash::sha256, warn,
};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, OwnedRoomId, OwnedUserId, ServerName,
	UserId,
	api::{
		error::{ErrorKind, IncompatibleRoomVersionErrorData},
		federation::membership::{RawStrippedState, create_invite},
	},
	events::{StateEventType, room::member::MembershipState},
	room_version_rules::RoomVersionRules,
};
use service::{Services, rooms::membership::RemoteMembershipState};

use crate::{Ruma, server::utils::validate_any_membership_event};

/// # `PUT /_matrix/federation/v2/invite/{roomId}/{eventId}`
///
/// Invites a remote user to a room.
#[tracing::instrument(skip_all, name = "invite", level = "info")]
pub(crate) async fn create_invite_route(
	State(services): State<crate::State>,
	body: Ruma<create_invite::v2::Request>,
) -> Result<create_invite::v2::Response> {
	let result = create_invite(&services, body).await;

	services.server.metrics.instruments.invites.add(1, &[
		KeyValue::new("direction", "incoming"),
		KeyValue::new("destination", "local"),
		KeyValue::new("outcome", if result.is_ok() { "success" } else { "failure" }),
	]);

	result
}

async fn create_invite(
	services: &Services,
	body: Ruma<create_invite::v2::Request>,
) -> Result<create_invite::v2::Response> {
	if !services.server.supported_room_version(&body.room_version) {
		return Err(Error::BadRequest(
			ErrorKind::IncompatibleRoomVersion(IncompatibleRoomVersionErrorData::new(
				body.room_version.clone(),
			)),
			"This server does not support that room version",
		));
	}
	let room_version_rules = body.room_version.rules().unwrap();

	if services
		.moderation
		.is_remote_server_forbidden(&body.identity)
	{
		warn!(
			"Received federated/remote invite from banned server {} for room ID {}. Rejecting.",
			body.identity, body.room_id
		);

		return Err!(Request(Forbidden("Federation denied with {}", body.identity)));
	}

	// First, validate the invite room state, so we can compare with the create
	// event.
	debug!(
		event_id=%body.event_id,
		room_id=%body.room_id,
		room_version=?body.room_version,
		via=?body.via,
		"Validating invite room state for invite request"
	);
	let RemoteMembershipState { create_event_id, create_event } = services
		.rooms
		.membership
		.validate_remote_membership_state(
			&body.invite_room_state,
			&body.room_id,
			&room_version_rules,
		)
		.await?;

	// We can now perform the banned remote server check with the create event.
	// N.B. this checks the sender field, which is technically incorrect for
	// rooms v10 and below. This usually isn't the case though so sue me
	let creator = create_event
		.get("sender")
		.and_then(|v| v.as_str())
		.map(UserId::parse)
		.flat_ok()
		.expect("must have valid sender in create event");
	if services
		.moderation
		.is_remote_server_forbidden(creator.server_name())
	{
		return Err!(Request(Forbidden("Server is banned on this homeserver.")));
	}

	// And then we can validate the member event itself
	let (mut signed_event, sender_user, recipient_user) = validate_invite_membership_event(
		services,
		&body.event,
		&room_version_rules,
		&body.identity,
		create_event_id.clone(),
		body.room_id.clone(),
		body.event_id.clone(),
	)
	.await?;

	if services.rooms.metadata.is_banned(&body.room_id).await
		&& !services.users.is_admin(&recipient_user).await
	{
		return Err!(Request(Forbidden("That room is banned on this homeserver.")));
	}

	if services.config.block_non_admin_invites && !services.users.is_admin(&recipient_user).await
	{
		return Err!(Request(Forbidden("This server does not allow room invites.")));
	}

	if let Err(e) = services
		.antispam
		.user_may_invite(sender_user.clone(), recipient_user.clone(), body.room_id.clone())
		.await
	{
		warn!("Antispam rejected invite: {e:?}");
		return Err!(Request(Forbidden("Invite rejected by antispam service.")));
	}

	// If we're already in the room, ensure that neither the origin nor
	// ourselves are ACL'd.
	let resident = services
		.rooms
		.state_cache
		.server_in_room(services.globals.server_name(), &body.room_id)
		.await;
	if resident {
		// Make sure the invite is for the room we are in, then authorise it
		// against our current view of the room state.
		let create_event = services
			.rooms
			.state_accessor
			.room_state_get(&body.room_id, &StateEventType::RoomCreate, "")
			.await?;
		if create_event.event_id != create_event_id
			|| services.rooms.state.get_room_version(&body.room_id).await? != body.room_version
		{
			return Err!(Request(InvalidParam(
				"Invite does not match the room's create event or version."
			)));
		}

		let invite_pdu = PduEvent::from_id_val(&body.event_id, signed_event.clone())?;
		if !services
			.rooms
			.event_handler
			.current_state_check_6(&invite_pdu, &room_version_rules, &create_event)
			.await?
		{
			return Err!(Request(Forbidden(
				"Invite is not authorised by the current room state."
			)));
		}

		services
			.rooms
			.event_handler
			.acl_check(&body.identity, &body.room_id)
			.await?;
		services
			.rooms
			.event_handler
			.acl_check(recipient_user.server_name(), &body.room_id)
			.await
			.map_err(|_| err!(Request(Forbidden("This server is ACL'd from that room"))))?;
	}

	services
		.server_keys
		.hash_and_sign_event(&mut signed_event, &room_version_rules)
		.map_err(|e| err!(Request(InvalidParam("Failed to sign event: {e}"))))?;

	// Add event_id back
	signed_event
		.insert("event_id".to_owned(), CanonicalJsonValue::String(body.event_id.to_string()));

	let mut invite_state = body.invite_room_state.clone();
	let pdu = PduEvent::from_id_val(&body.event_id, signed_event.clone())
		.expect("must be able to create PDU object");
	invite_state.push(RawStrippedState::Pdu(serde_json::value::to_raw_value(&signed_event)?));

	let mut invite_via = body.via.iter().flatten().cloned().collect::<HashSet<_>>();

	invite_via.insert(body.identity.clone());

	// We always mark the room as invited, because we don't act on invites
	// through /send
	services
		.rooms
		.state_cache
		.mark_as_invited(&recipient_user, &body.room_id, &sender_user, invite_state, invite_via)
		.await?;

	services
		.rooms
		.state_cache
		.update_joined_count(&body.room_id)
		.await;

	services.sync.wake(&recipient_user).await;

	// If we are active in the room, the remote server will send us the invite
	// through /send, which notifies pushers and appservices now that the invite
	// has been recorded. If we are not in the room, we need to manually send
	// the invite PDU to the relevant appservices.
	if !resident {
		// We will start by recording the room's create event as an outlier.
		// This will allow us to recognise it later in case the sender revokes
		// the invite over federation later.
		services
			.rooms
			.outlier
			.add_pdu_outlier(&create_event_id, &create_event);

		let matching_appservices: Vec<_> = services
			.appservice
			.read()
			.values()
			.filter(|appservice| appservice.is_user_match(&recipient_user))
			.cloned()
			.collect();

		for appservice in matching_appservices {
			let transaction_id = general_purpose::URL_SAFE_NO_PAD
				.encode(sha256::hash(pdu.event_id.as_bytes()))
				.into();

			let request = ruma::api::appservice::event::push_events::v1::Request::new(
				transaction_id,
				vec![pdu.to_format()],
			);

			services
				.sending
				.send_appservice_request(appservice.registration.clone(), request)
				.await
				.map_err(|e| {
					error!(
						"failed to notify appservice {} about incoming invite: {e}",
						appservice.registration.id
					);
					err!(BadServerResponse("Failed to notify appservice about incoming invite."))
				})?;
		}
	}

	Ok(create_invite::v2::Response::new(
		services
			.sending
			.convert_to_outgoing_federation_event(signed_event)
			.await,
	))
}

/// Validates the *membership event* in the invite request, per the steps listed
/// under the invite endpoint's [spec].
///
/// Returns the validated JSON body, sender user ID, and recipient user ID.
///
/// Since this function performs a PDU format check, the create event must be
/// known ahead of time. This implies validating the invite state before the
/// invite event itself.
///
/// [spec]: https://spec.matrix.org/v1.19/server-server-api/#put_matrixfederationv2inviteroomideventid
async fn validate_invite_membership_event(
	services: &Services,
	body: &serde_json::value::RawValue,
	room_version_rules: &RoomVersionRules,
	origin: &ServerName,
	create_event_id: OwnedEventId,
	room_id: OwnedRoomId,
	event_id: OwnedEventId,
) -> Result<(CanonicalJsonObject, OwnedUserId, OwnedUserId)> {
	trace!(?body, "Invite membership event");
	let (pdu, target_membership, sender_user, recipient_user) = validate_any_membership_event(
		services,
		body,
		room_version_rules,
		create_event_id,
		room_id,
		event_id,
	)
	.await?;

	// Ensure the sender belongs to the remote that is sending the invite
	if sender_user.server_name() != origin {
		return Err!(Request(Forbidden("Sender belongs to a different server")));
	}

	// Ensure the target user belongs to this server
	if !services
		.globals
		.server_is_ours(recipient_user.server_name())
	{
		return Err!(Request(InvalidParam("Recipient does not belong to this homeserver")));
	}

	if target_membership != MembershipState::Invite {
		return Err!(Request(BadJson("Invalid membership (expected `invite`)")));
	}

	Ok((pdu, sender_user, recipient_user))
}
