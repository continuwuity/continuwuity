use axum::extract::State;
use conduwuit::{Err, Result};
use ruma::api::client::membership::invite_user::{self, v3::InviteUserId};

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

	banned_room_check(&services, sender_user, Some(&body.room_id), body.room_id.server_name())
		.await?;

	match &body.recipient {
		| invite_user::v3::InvitationRecipient::UserId(InviteUserId {
			user_id: recipient_user,
			reason,
			..
		}) => {
			services
				.rooms
				.membership
				.invite_to_room(sender_user, recipient_user, &body.room_id, reason.clone(), false)
				.await?;

			Ok(invite_user::v3::Response::new())
		},
		| _ => {
			Err!(Request(NotFound("User not found.")))
		},
	}
}
