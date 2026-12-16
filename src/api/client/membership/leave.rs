use axum::extract::State;
use conduwuit::Result;
use ruma::api::client::membership::leave_room;

use crate::Ruma;

/// # `POST /_matrix/client/v3/rooms/{roomId}/leave`
///
/// Tries to leave the sender user from a room.
///
/// - This should always work if the user is currently joined.
pub(crate) async fn leave_room_route(
	State(services): State<crate::State>,
	body: Ruma<leave_room::v3::Request>,
) -> Result<leave_room::v3::Response> {
	services
		.rooms
		.membership
		.leave_room(body.identity.expect_sender_user()?, &body.room_id, body.reason.clone())
		.await
		.map(|()| leave_room::v3::Response::new())
}
