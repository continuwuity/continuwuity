use std::{
	collections::{BTreeMap, BTreeSet},
	time::Duration,
};

use axum::extract::State;
use conduwuit::{
	Result, Server,
	config::{OAuthMode, experiments::ToggledExperiment},
};
#[allow(deprecated)]
use ruma::api::client::discovery::get_capabilities::v3::{
	SetAvatarUrlCapability, SetDisplayNameCapability,
};
use ruma::{
	RoomVersionId, UInt,
	api::{
		OAuthClientScope,
		client::discovery::get_capabilities::{
			self,
			v3::{
				AdminCapability, Capabilities, ChangePasswordCapability, DelayedEventsCapability,
				GetLoginTokenCapability, PreviewUrlCapability, ProfileFieldsCapability,
				RoomVersionStability, RoomVersionsCapability, ThirdPartyIdChangesCapability,
			},
		},
	},
	assign,
	profile::ProfileFieldName,
};
use serde_json::json;

use crate::Ruma;

/// # `GET /_matrix/client/v3/capabilities`
///
/// Get information on the supported feature set and other relevant capabilities
/// of this server.
///
/// https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3capabilities
pub(crate) async fn get_capabilities_route(
	State(services): State<crate::State>,
	body: Ruma<get_capabilities::v3::Request>,
) -> Result<get_capabilities::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let sender_admin = services.users.is_admin(sender_user).await;

	let available: BTreeMap<RoomVersionId, RoomVersionStability> =
		Server::available_room_versions().collect();

	let mut capabilities = Capabilities::default();
	// Definitions ordered per the spec's definition order.

	// Only allow 3pid changes if SMTP is configured
	capabilities.thirdparty_id_changes =
		ThirdPartyIdChangesCapability::new(services.threepid.email_requirement().may_change());

	if sender_admin {
		capabilities.account_moderation.lock = true;
		capabilities.account_moderation.suspend = true;
	}

	// Users can only change their password in-band in disabled or hybrid oauth
	// mode.
	capabilities.change_password = ChangePasswordCapability::new(
		services.config.oauth.compatibility_mode() != OAuthMode::Exclusive,
	);

	capabilities.delayed_events = Some(assign!(DelayedEventsCapability::new(), {
		max_delay_ms: Some(Duration::from_millis(services.config.delayed_events_max_delay_ms)),
		max_scheduled: Some(UInt::new_saturating(services.config.delayed_events_max_scheduled)),
	}));

	capabilities.forget_forced_upon_leave.enabled =
		services.server.config.forget_forced_upon_leave;

	capabilities.get_login_token =
		GetLoginTokenCapability::new(services.server.config.login_via_existing_session);

	capabilities.preview_url = PreviewUrlCapability::new(services.config.url_previews_enabled());

	capabilities.profile_fields = Some(
		assign!(ProfileFieldsCapability::new(true), { disallowed: Some(services.oidc.restricted_profile_fields()) }),
	);

	capabilities.room_versions = RoomVersionsCapability::new(
		services.server.config.default_room_version.clone(),
		available,
	);

	// set_avatar_url and set_displayname MUST be set even if profile_fields is
	// set, for compatibility. Refer to the linked spec for more info.
	#[allow(deprecated)]
	{
		let is_disallowed = |name: ProfileFieldName| -> bool {
			capabilities
				.profile_fields
				.as_ref()
				.unwrap()
				.disallowed
				.as_ref()
				.unwrap()
				.contains(&name)
		};
		capabilities.set_avatar_url =
			SetAvatarUrlCapability::new(!is_disallowed(ProfileFieldName::AvatarUrl));
		capabilities.set_displayname =
			SetDisplayNameCapability::new(!is_disallowed(ProfileFieldName::DisplayName));
	};

	// --- any unstable capabilities ---

	if sender_admin && services.config.experiments.msc4484.is_enabled() {
		capabilities.admin =
			AdminCapability::new(BTreeSet::from_iter([OAuthClientScope::ServerAdministration]));
	}

	capabilities.set(
		"org.matrix.msc4174.webpush",
		json!({
			"enabled": services.config.experiments.msc4174.is_enabled(),
			"vapid": services.pusher.webpush_vapid_public_key()
		}),
	)?;

	Ok(get_capabilities::v3::Response::new(capabilities))
}
