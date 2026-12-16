use std::collections::HashSet;

use axum::extract::State;
use conduwuit::{Err, Result};
use ruma::api::client::knock::knock_room;

use super::banned_room_check;
use crate::Ruma;

/// # `POST /_matrix/client/*/knock/{roomIdOrAlias}`
///
/// Tries to knock the room to ask permission to join for the sender user.
#[tracing::instrument(skip_all, name = "knock", level = "info")]
pub(crate) async fn knock_room_route(
	State(services): State<crate::State>,
	body: Ruma<knock_room::v3::Request>,
) -> Result<knock_room::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let body = &body.body;

	if services.users.is_suspended(sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	if body.via.len() > super::MAX_VIAS {
		return Err!(Request(TooLarge("Too many vias, please be less indecisive.")));
	}

	let (room_id, servers) = services
		.rooms
		.alias
		.resolve_with_servers(&body.room_id_or_alias, Some(body.via.clone()))
		.await?;

	banned_room_check(
		&services,
		sender_user,
		Some(&room_id),
		body.room_id_or_alias.server_name(),
	)
	.await?;

	services
		.rooms
		.membership
		.knock_on_room(sender_user, &room_id, body.reason.clone(), HashSet::from_iter(servers))
		.await?;

	Ok(knock_room::v3::Response::new(room_id))
}
