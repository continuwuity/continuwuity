use std::collections::HashSet;

use axum::extract::State;
use conduwuit::{Err, Result};
use futures::FutureExt;
use ruma::api::client::membership::{join_room_by_id, join_room_by_id_or_alias};

use super::banned_room_check;
use crate::Ruma;

const MAX_VIAS: usize = 32;

/// # `POST /_matrix/client/r0/rooms/{roomId}/join`
///
/// Tries to join the sender user into a room.
///
/// - If the server knowns about this room: creates the join event and does auth
///   rules locally
/// - If the server does not know about the room: asks other servers over
///   federation
#[tracing::instrument(skip_all, name = "join", level = "info")]
pub(crate) async fn join_room_by_id_route(
	State(services): State<crate::State>,
	body: Ruma<join_room_by_id::v3::Request>,
) -> Result<join_room_by_id::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	if services.users.is_suspended(sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	banned_room_check(&services, sender_user, Some(&body.room_id), body.room_id.server_name())
		.await?;

	let room_id = services
		.rooms
		.membership
		.join_room(sender_user, &body.room_id, body.reason.clone(), HashSet::new())
		.boxed()
		.await?;

	Ok(join_room_by_id::v3::Response::new(room_id))
}

/// # `POST /_matrix/client/r0/join/{roomIdOrAlias}`
///
/// Tries to join the sender user into a room.
///
/// - If the server knowns about this room: creates the join event and does auth
///   rules locally
/// - If the server does not know about the room: use the server name query
///   param if specified. if not specified, asks other servers over federation
///   via room alias server name and room ID server name
#[tracing::instrument(skip_all, name = "join", level = "info")]
pub(crate) async fn join_room_by_id_or_alias_route(
	State(services): State<crate::State>,
	body: Ruma<join_room_by_id_or_alias::v3::Request>,
) -> Result<join_room_by_id_or_alias::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let body = &body.body;
	if services.users.is_suspended(sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	if body.via.len() > MAX_VIAS {
		return Err!(Request(TooLarge("Too many vias, please be less indecisive.")));
	}

	let (room_id, servers) = services
		.rooms
		.alias
		.resolve_with_servers(&body.room_id_or_alias, Some(body.via.clone()))
		.await?;

	banned_room_check(&services, sender_user, Some(&room_id), room_id.server_name()).await?;

	let room_id = services
		.rooms
		.membership
		.join_room(sender_user, &room_id, body.reason.clone(), HashSet::from_iter(servers))
		.boxed()
		.await?;

	Ok(join_room_by_id_or_alias::v3::Response::new(room_id))
}
