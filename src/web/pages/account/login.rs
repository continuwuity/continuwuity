use std::time::SystemTime;

use axum::{
	Extension, Router,
	extract::{Query, RawQuery, State},
	response::{IntoResponse, Redirect},
	routing::{get, on},
};
use conduwuit_core::{error, result::FlatOk};
use conduwuit_service::{oauth::grant::LoginHint, users::ProfileQuerier};
use openidconnect::core::CoreAuthPrompt;
use ruma::{
	OwnedUserId,
	api::client::uiaa::{EmailUserIdentifier, MatrixUserIdentifier, UserIdentifier},
};
use serde::Deserialize;
use tower_sessions::Session;
use url::Url;

use crate::{
	ROUTE_PREFIX, WebError,
	extract::{Expect, PostForm},
	pages::{
		GET_POST, Result, TemplateContext,
		components::UserCard,
		oidc::{OIDC_SESSION_ID_KEY, OidcSession, OidcSessionState},
	},
	response,
	session::{LoginIntent, LoginQuery, LoginTarget, User, UserSession},
	template,
};

pub(crate) fn build() -> Router<crate::State> {
	Router::new()
		.route("/login", on(GET_POST, route_login))
		.route("/logout", get(get_logout))
}

template! {
	struct Login use "login.html.j2" {
		body: LoginBody,
		login_type: LoginType,
		login_error: Option<String>
	}
}

#[derive(Debug)]
enum LoginBody {
	Unauthenticated {
		server_name: String,
		next: Option<LoginTarget>,
	},
	Authenticated {
		user_card: UserCard,
	},
}

#[derive(Debug)]
enum LoginType {
	Interactive {
		registration_available: bool,
	},
	Oidc {
		redirect_url: Url,
		provider_name: Option<String>,
		provider_icon: Option<Url>,
	},
}

#[derive(Deserialize)]
struct LoginForm {
	identifier: Option<String>,
	password: String,
}

async fn route_login(
	State(services): State<crate::State>,
	Extension(context): Extension<TemplateContext>,
	Expect(Query(LoginQuery { next, reauthenticate, intent, login_hint })): Expect<
		Query<LoginQuery>,
	>,
	session_store: Session,
	user: User<true>,
	PostForm(form): PostForm<LoginForm>,
) -> Result {
	let current_user = user.into_session().map(|session| session.user_id);
	let login_hint = login_hint.as_deref().map(str::parse::<LoginHint>).flat_ok();

	if let Some(LoginHint::Mxid(hint_user)) = &login_hint
		&& !services.globals.user_is_local(hint_user)
	{
		return Err(WebError::BadRequest("Login hint is not a local user.".to_owned()));
	}

	let login_type = if services.oidc.enabled() {
		let prompt = match intent {
			| Some(LoginIntent::SwitchAccounts) => Some(CoreAuthPrompt::SelectAccount),
			| _ if reauthenticate => Some(CoreAuthPrompt::Consent),
			| _ => None,
		};

		let login_hint = if let Some(LoginHint::Mxid(user_id)) = &login_hint {
			Some(user_id.as_ref())
		} else {
			current_user.as_deref()
		};

		let (session, redirect_url) = services.oidc.begin_session(prompt, login_hint).await;

		session_store
			.insert(OIDC_SESSION_ID_KEY, OidcSession {
				next: next.clone().unwrap_or_default(),
				state: OidcSessionState::CodeExchange {
					expected_user: current_user.clone(),
					session,
				},
			})
			.await
			.expect("should be able to serialize OIDC session");

		LoginType::Oidc {
			redirect_url,
			provider_name: services.oidc.provider_name(),
			provider_icon: services.oidc.provider_icon(),
		}
	} else {
		LoginType::Interactive {
			registration_available: services
				.uiaa
				.registration_flow_status()
				.await
				.any_available(),
		}
	};

	let body = match (&current_user, &login_hint) {
		| (None, None) => LoginBody::Unauthenticated {
			server_name: services.globals.server_name().to_string(),
			next: next.clone(),
		},
		| (None, Some(LoginHint::Mxid(new_user))) => {
			let user_card = UserCard::for_local_user(
				&services,
				new_user.to_owned(),
				ProfileQuerier::Anonymous,
			)
			.await;

			LoginBody::Authenticated { user_card }
		},
		| (Some(user_id), _) => {
			if !reauthenticate {
				return response!(Redirect::to(&next.unwrap_or_default().target_path()));
			}

			let user_card =
				UserCard::for_local_user(&services, user_id.clone(), ProfileQuerier::Owner).await;

			LoginBody::Authenticated { user_card }
		},
	};

	let mut template = Login::new(context, body, login_type, None);

	if let Some(form) = form {
		let user_id = match perform_login(&services, current_user, login_hint, form).await {
			| Ok(user_id) => user_id,
			| Err(err) => {
				template.login_error = Some(err);
				return response!(template);
			},
		};

		let user_session = UserSession { user_id, last_login: SystemTime::now() };

		session_store
			.insert(User::KEY, user_session)
			.await
			.expect("should be able to serialize user session");

		return response!(Redirect::to(&next.unwrap_or_default().target_path()));
	}

	response!(template)
}

async fn perform_login(
	services: &crate::State,
	current_user: Option<OwnedUserId>,
	login_hint: Option<LoginHint>,
	form: LoginForm,
) -> Result<OwnedUserId, String> {
	let logging_in_user = if let Some(current_user) = current_user {
		current_user
	} else if let Some(LoginHint::Mxid(hint_user)) = login_hint {
		hint_user
	} else if let Some(identifier) = form.identifier {
		let identifier = if identifier.parse::<lettre::Address>().is_ok() {
			UserIdentifier::Email(EmailUserIdentifier::new(identifier))
		} else {
			UserIdentifier::Matrix(MatrixUserIdentifier::new(identifier))
		};

		if let Some(identified_user) = services.users.lookup_by_identifier(identifier).await {
			identified_user
		} else {
			return Err("Failed to parse username or email address.".to_owned());
		}
	} else {
		return Err("No identity provided.".to_owned());
	};

	if services.users.is_login_disabled(&logging_in_user).await {
		return Err("This account is blocked from logging in.".to_owned());
	}

	match services
		.users
		.check_password(&logging_in_user, &form.password)
		.await
	{
		| Ok(user_id) => Ok(user_id),
		| Err(conduwuit_core::Error::Request(_, message, _)) => Err(message.into_owned()),
		| Err(err) => {
			error!(?logging_in_user, "Internal error logging in: {err}");
			Err("Internal error.".to_owned())
		},
	}
}

async fn get_logout(session: Session, RawQuery(query): RawQuery) -> impl IntoResponse {
	let _ = session.remove::<OwnedUserId>(User::KEY).await;

	Redirect::to(&format!("{}/account/login?{}", ROUTE_PREFIX, query.unwrap_or_default()))
}
