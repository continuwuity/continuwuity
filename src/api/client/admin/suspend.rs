use axum::extract::State;
use conduwuit::{Err, Result};
use ruma::api::client::admin::{is_user_suspended, suspend_user};

use crate::Ruma;

/// # `GET /_matrix/client/v1/admin/suspend/{userId}`
///
/// Check the suspension status of a target user
pub(crate) async fn get_suspended_status(
	State(services): State<crate::State>,
	body: Ruma<is_user_suspended::v1::Request>,
) -> Result<is_user_suspended::v1::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let sender_is_admin = services.admin.user_is_admin(sender_user).await;

	if !sender_is_admin {
		return Err!(Request(Forbidden("Only server administrators can use this endpoint")));
	}

	if body.user_id != *sender_user {
		let target_is_admin = services.admin.user_is_admin(&body.user_id).await;

		if target_is_admin {
			return Err!(Request(Forbidden(
				"You cannot view the suspension status of another server administrator"
			)));
		}
	}

	if !services.globals.user_is_local(&body.user_id) {
		return Err!(Request(InvalidParam("User does not belong to the local server")));
	}

	let status = services.users.status(&body.user_id).await;

	if !status.is_active() {
		return Err!(Request(NotFound("This account does not exist")));
	}

	Ok(is_user_suspended::v1::Response::new(
		services.users.is_suspended(&body.user_id).await?,
	))
}

/// # `PUT /_matrix/client/v1/admin/suspend/{userId}`
///
/// Set the suspension status of a target user
pub(crate) async fn put_suspended_status(
	State(services): State<crate::State>,
	body: Ruma<suspend_user::v1::Request>,
) -> Result<suspend_user::v1::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let sender_is_admin = services.admin.user_is_admin(sender_user).await;

	if !sender_is_admin {
		return Err!(Request(Forbidden("Only server administrators can use this endpoint")));
	}

	if body.user_id == *sender_user {
		return Err!(Request(Forbidden("You cannot suspend yourself")));
	}

	let target_is_admin = services.admin.user_is_admin(&body.user_id).await;
	if target_is_admin {
		return Err!(Request(Forbidden("You cannot suspend another server administrator")));
	}

	if !services.globals.user_is_local(&body.user_id) {
		return Err!(Request(InvalidParam("User does not belong to the local server")));
	}

	let status = services.users.status(&body.user_id).await;

	if !status.is_active() {
		return Err!(Request(NotFound("This account does not exist")));
	}

	if services.users.is_suspended(&body.user_id).await? == body.suspended {
		// No change
		return Ok(suspend_user::v1::Response::new(body.suspended));
	}

	let action = if body.suspended {
		services
			.users
			.suspend_account(&body.user_id, sender_user)
			.await;
		"suspended"
	} else {
		services.users.unsuspend_account(&body.user_id).await;
		"unsuspended"
	};

	if services.config.admin_room_notices {
		// Notify the admin room that an account has been un/suspended
		services
			.admin
			.send_text(&format!("{} has been {} by {}.", body.user_id, action, sender_user))
			.await;
	}

	Ok(suspend_user::v1::Response::new(body.suspended))
}
