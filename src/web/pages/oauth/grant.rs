use axum::{
	Extension, Router,
	extract::{Query, State},
	response::Redirect,
	routing::on,
};
use conduwuit_service::{
	oauth::{
		SessionInfo,
		client_metadata::ClientMetadata,
		grant::{AuthorizationCodeQuery, DeviceCodeVerifyQuery, Prompt, RequestedScopes},
	},
	users::ProfileQuerier,
};
use ruma::{OwnedUserId, api::OAuthClientScope, assign};
use serde::{Deserialize, de::IgnoredAny};

use crate::{
	ROUTE_PREFIX, WebError,
	extract::{Expect, PostForm},
	pages::{
		GET_POST, Result, TemplateContext,
		account::register::{RegisterQuery, RequestedRegistrationFlow},
		components::{Avatar, ClientScopes, UserCard},
		switch_account::{LoginHintQuery, prompt_to_switch_account},
	},
	response,
	session::{LoginIntent, LoginQuery, LoginTarget, User},
	template,
};

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/authorization_code", on(GET_POST, route_authorization_code))
		.route("/device_code", on(GET_POST, route_device_code))
}

template! {
	struct Grant use "grant.html.j2" {
		logout_query: String,
		user_id: OwnedUserId,
		user_avatar: Avatar,
		client_metadata: ClientMetadata,
		scopes: ClientScopes,
		existing_session_info: Option<SessionInfo>,
		device_code: Option<String>
	}
}

impl LoginHintQuery for AuthorizationCodeQuery {
	fn into_login_target(self) -> LoginTarget { LoginTarget::AuthorizationCode(self) }

	fn suppress_login_hint(&self) -> Self { assign!(self.clone(), { login_hint: None }) }
}

async fn route_authorization_code(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	user: User<true>,
	Expect(Query(query)): Expect<Query<AuthorizationCodeQuery>>,
	PostForm(form): PostForm<IgnoredAny>,
) -> Result {
	let user_id = if let Some(user) = user.into_session() {
		user.user_id
	} else {
		let is_first_run = services.firstrun.is_first_run();
		let next = LoginTarget::AuthorizationCode(query.suppress_login_hint());

		let uri = if query
			.prompt
			.is_some_and(|prompt| matches!(prompt, Prompt::Create))
			|| is_first_run
		{
			format!(
				"{}/account/register/?{}",
				ROUTE_PREFIX,
				serde_urlencoded::to_string(RegisterQuery {
					next: Some(next),
					flow: if is_first_run {
						Some(RequestedRegistrationFlow::Trusted)
					} else {
						None
					},
					..Default::default()
				})
				.unwrap()
			)
		} else {
			format!(
				"{}/account/login?{}",
				ROUTE_PREFIX,
				serde_urlencoded::to_string(LoginQuery {
					next: Some(next),
					login_hint: query.login_hint,
					..Default::default()
				})
				.unwrap()
			)
		};

		return response!(Redirect::to(&uri));
	};

	if let Some(switcher) = prompt_to_switch_account(
		&services,
		context.clone(),
		&user_id,
		query.login_hint.as_deref(),
		&query,
	)
	.await
	{
		return Ok(switcher);
	}

	if form.is_some() {
		let redirect_uri = services
			.oauth
			.request_authorization_code(user_id, query)
			.await
			.map_err(WebError::BadRequest)?;

		return response!(Redirect::to(&redirect_uri));
	}

	let Some(client) = services.oauth.get_client_metadata(&query.client_id).await else {
		return Err(WebError::BadRequest("Invalid client ID".to_owned()));
	};

	let RequestedScopes { device_id, mut scopes } =
		query.scope.to_scopes().map_err(WebError::BadRequest)?;

	let existing_session_info = if let Some(device_id) = &device_id {
		services
			.oauth
			.get_session_info_for_device(&user_id, device_id)
			.await
	} else {
		None
	};

	if let Some(existing_session_info) = &existing_session_info {
		// For step-up auth, don't show scopes that the device already has
		let existing_scopes = existing_session_info.scopes();
		scopes.retain(|scope| !existing_scopes.contains(scope));
	}

	let user_avatar = Avatar::for_local_user(&services, &user_id, ProfileQuerier::Owner).await;

	response!(Grant::new(
		context,
		serde_urlencoded::to_string(LoginQuery {
			next: Some(LoginTarget::AuthorizationCode(query)),
			intent: Some(LoginIntent::SwitchAccounts),
			..Default::default()
		})
		.unwrap(),
		user_id,
		user_avatar,
		client,
		ClientScopes { scopes },
		existing_session_info,
		None,
	))
}

#[derive(Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum DeviceCodeForm {
	Lookup {
		user_code: String,
	},
	Confirm {
		device_code: String,
	},
}

template! {
	struct DeviceCodeGrant use "device_code_grant.html.j2" {
		user_card: UserCard,
		body: DeviceCodeGrantBody
	}
}

#[derive(Debug)]
enum DeviceCodeGrantBody {
	Lookup {
		user_code_error: bool,
	},
	Success,
}

impl LoginHintQuery for DeviceCodeVerifyQuery {
	fn into_login_target(self) -> LoginTarget { LoginTarget::DeviceCode(self) }

	fn suppress_login_hint(&self) -> Self { assign!(self.clone(), { ignore_login_hint: true }) }
}

async fn route_device_code(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	user: User<true>,
	Expect(Query(query)): Expect<Query<DeviceCodeVerifyQuery>>,
	PostForm(form): PostForm<DeviceCodeForm>,
) -> Result {
	let user_id = if let Some(user) = user.into_session() {
		user.user_id
	} else {
		let next = LoginTarget::DeviceCode(query.suppress_login_hint());

		let login_hint = if let Some(user_code) = &query.user_code
			&& let Some(grant_info) = services.oauth.grant_info_for_user_code(user_code).await
		{
			grant_info.login_hint
		} else {
			None
		};

		let uri = format!(
			"{}/account/login?{}",
			ROUTE_PREFIX,
			serde_urlencoded::to_string(LoginQuery {
				next: Some(next),
				login_hint,
				..Default::default()
			})
			.unwrap()
		);

		return response!(Redirect::to(&uri));
	};

	let user_card =
		UserCard::for_local_user(&services, user_id.clone(), ProfileQuerier::Owner).await;

	match (form, query.user_code.clone()) {
		| (None, Some(user_code)) | (Some(DeviceCodeForm::Lookup { user_code }), _) => {
			let Some(grant_info) = services.oauth.grant_info_for_user_code(&user_code).await
			else {
				return response!(DeviceCodeGrant::new(
					context,
					user_card,
					DeviceCodeGrantBody::Lookup { user_code_error: true }
				));
			};

			if !query.ignore_login_hint
				&& let Some(switcher) = prompt_to_switch_account(
					&services,
					context.clone(),
					&user_id,
					grant_info.login_hint.as_deref(),
					&query,
				)
				.await
			{
				return Ok(switcher);
			}

			let RequestedScopes { device_id, mut scopes } = grant_info.requested_scopes;

			let existing_session_info = if let Some(device_id) = &device_id {
				services
					.oauth
					.get_session_info_for_device(&user_id, device_id)
					.await
			} else {
				None
			};

			if let Some(existing_session_info) = &existing_session_info {
				// For step-up auth, don't show scopes that the device already
				// has
				let existing_scopes = existing_session_info.scopes();
				scopes.retain(|scope| !existing_scopes.contains(scope));
			}

			let user_avatar =
				Avatar::for_local_user(&services, &user_id, ProfileQuerier::Owner).await;

			response!(Grant::new(
				context,
				serde_urlencoded::to_string(LoginQuery {
					next: Some(LoginTarget::DeviceCode(query)),
					intent: Some(LoginIntent::SwitchAccounts),
					..Default::default()
				})
				.unwrap(),
				user_id,
				user_avatar,
				grant_info.client_metadata,
				ClientScopes { scopes },
				existing_session_info,
				Some(grant_info.device_code),
			))
		},
		| (Some(DeviceCodeForm::Confirm { device_code }), _) => {
			services
				.oauth
				.validate_device_code(user_id, &device_code)
				.map_err(WebError::BadRequest)?;

			response!(DeviceCodeGrant::new(context, user_card, DeviceCodeGrantBody::Success))
		},
		| (None, None) =>
			response!(DeviceCodeGrant::new(context, user_card, DeviceCodeGrantBody::Lookup {
				user_code_error: false
			})),
	}
}
