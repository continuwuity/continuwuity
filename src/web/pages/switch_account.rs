use axum::response::{IntoResponse, Response};
use conduwuit_core::result::FlatOk;
use conduwuit_service::{oauth::grant::LoginHint, users::ProfileQuerier};
use ruma::UserId;
use serde::Serialize;

use crate::{
	pages::{TemplateContext, components::Avatar},
	session::{LoginQuery, LoginTarget},
	template,
};

template! {
	struct SwitchAccount<'a> use "switch_account.html.j2" {
		current_user_avatar: Avatar,
		new_user_avatar: Avatar,
		current_user_name: String,
		new_user_name: String,
		current_user_id: &'a UserId,
		new_user_id: &'a UserId,
		switch_account_query: String,
		continue_query: String
	}
}

pub(super) async fn prompt_to_switch_account<Query: LoginHintQuery>(
	services: &crate::State,
	context: TemplateContext,
	current_user: &UserId,
	login_hint: Option<&str>,
	query: &Query,
) -> Option<Response> {
	let Some(LoginHint::Mxid(new_user)) = login_hint.map(str::parse).flat_ok() else {
		return None;
	};

	if current_user == new_user {
		return None;
	}

	let switch_account_query = serde_urlencoded::to_string(LoginQuery {
		next: Some(query.suppress_login_hint().into_login_target()),
		login_hint: Some(LoginHint::Mxid(new_user.clone()).to_string()),
		..Default::default()
	})
	.unwrap();

	let continue_query = serde_urlencoded::to_string(query.suppress_login_hint()).unwrap();

	let can_see_new_user_profile = services
		.users
		.user_can_see_profile(&new_user, ProfileQuerier::Other(current_user))
		.await;

	let current_user_name = services
		.users
		.displayname(current_user)
		.await
		.unwrap_or_else(|_| current_user.localpart().to_owned());
	let current_user_avatar =
		Avatar::for_local_user(services, current_user, ProfileQuerier::Owner).await;

	let new_user_name = if can_see_new_user_profile {
		services
			.users
			.displayname(&new_user)
			.await
			.unwrap_or_else(|_| new_user.localpart().to_owned())
	} else {
		new_user.localpart().to_owned()
	};

	let new_user_avatar =
		Avatar::for_local_user(services, &new_user, ProfileQuerier::Other(current_user)).await;

	Some(
		SwitchAccount::new(
			context,
			current_user_avatar,
			new_user_avatar,
			current_user_name,
			new_user_name,
			current_user,
			&new_user,
			switch_account_query,
			continue_query,
		)
		.into_response(),
	)
}

/// A trait for query parameter structs that have a login hint.
pub(super) trait LoginHintQuery: Serialize + Sync {
	/// Modify this query parameter struct to suppress
	/// the login hint. The resulting query should keep the
	/// page it belongs to from prompting the user to switch accounts.
	fn suppress_login_hint(&self) -> Self;

	/// Wrap this query parameter struct in its particular variant of
	/// [`LoginTarget`].
	fn into_login_target(self) -> LoginTarget;
}
