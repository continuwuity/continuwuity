use axum::extract::State;
use conduwuit::{Err, Error, Result, info, matrix::pdu::PartialPdu, utils};
use ruma::{
	api::{
		error::{ErrorKind, IncompatibleRoomVersionErrorData},
		federation::membership::prepare_join_event,
	},
	assign,
	events::room::member::{MembershipState, RoomMemberEventContent},
};
use serde_json::value::to_raw_value;
use service::rooms::membership::LocalJoinAuth;

use crate::Ruma;

/// # `GET /_matrix/federation/v1/make_join/{roomId}/{userId}`
///
/// Creates a join template.
#[tracing::instrument(skip_all, fields(room_id = %body.room_id, user_id = %body.user_id, origin = %body.identity), level = "info")]
pub(crate) async fn create_join_event_template_route(
	State(services): State<crate::State>,
	body: Ruma<prepare_join_event::v1::Request>,
) -> Result<prepare_join_event::v1::Response> {
	if !services
		.rooms
		.state_cache
		.server_in_room(services.globals.server_name(), &body.room_id)
		.await
	{
		info!(
			origin = body.identity.as_str(),
			room_id = %body.room_id,
			"Refusing to serve make_join for room we aren't participating in"
		);
		return Err!(Request(NotFound("This server is not participating in that room.")));
	}

	if body.user_id.server_name() != body.identity {
		return Err!(Request(BadJson("Not allowed to join on behalf of another server/user.")));
	}

	// ACL check origin server
	services
		.rooms
		.event_handler
		.acl_check(&body.identity, &body.room_id)
		.await?;

	let room_version = services
		.rooms
		.state
		.get_room_version(&body.room_id)
		.await
		.expect("room version should be known");

	if !body.ver.contains(&room_version) {
		return Err(Error::BadRequest(
			ErrorKind::IncompatibleRoomVersion(IncompatibleRoomVersionErrorData::new(
				room_version,
			)),
			"This room's version is not supported by your server.",
		));
	}

	let state_lock = services.rooms.state.mutex.lock(body.room_id.as_str()).await;

	let current_membership = services
		.rooms
		.state_cache
		.user_membership(&body.user_id, &body.room_id)
		.await
		.unwrap_or(MembershipState::Leave);

	let auth_user = match services
		.rooms
		.membership
		.can_authorize_join(&body.user_id, &body.room_id, &current_membership, &state_lock)
		.await?
	{
		| LocalJoinAuth::Authorized(auth_user) => auth_user,
		| LocalJoinAuth::UnableToAuthorizeJoin => {
			return Err!(Request(UnableToAuthorizeJoin(
				"This server cannot check this room's join conditions."
			)));
		},
		| LocalJoinAuth::UnableToGrantJoin => {
			return Err!(Request(UnableToGrantJoin(
				"You satisfy this room's join conditions, but this server cannot grant your \
				 join request. Try another server."
			)));
		},
	};

	let (pdu, _) = services
		.rooms
		.timeline
		.create_event(
			PartialPdu::state(
				body.user_id.to_string(),
				&assign!(RoomMemberEventContent::new(MembershipState::Join), {
					join_authorized_via_users_server: auth_user,
				}),
			),
			&body.user_id,
			Some(&body.room_id),
			&state_lock,
		)
		.await?;
	drop(state_lock);
	let mut pdu_json = utils::to_canonical_object(&pdu)
		.expect("Barebones PDU should be convertible to canonical JSON");
	pdu_json.remove("event_id");

	Ok(
		assign!(prepare_join_event::v1::Response::new(to_raw_value(&pdu_json).expect("CanonicalJson can be serialized to JSON")), {
			room_version: Some(room_version),
		}),
	)
}
