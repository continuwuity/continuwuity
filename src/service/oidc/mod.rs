use std::{
	collections::{HashMap, HashSet},
	net::IpAddr,
	str::FromStr,
	sync::Arc,
};

use async_trait::async_trait;
use conduwuit::{
	Result, SyncRwLock,
	config::{OidcConfig, OidcProfileKeyImportMode},
	debug, err, error, info, utils, warn,
};
use database::{Deserialized, Map};
use lettre::Address;
use openid::{
	Claims as _, Options, StandardClaims, StandardClaimsSubject, Token,
	error::StandardClaimsSubjectMissing,
};
use ruma::{
	OwnedUserId, UserId,
	api::client::profile::PropagateTo,
	profile::{ProfileFieldName, ProfileFieldValue},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{runtime, sync::SetOnce};
use url::Url;

use crate::{
	Dep, client, config, globals, media,
	oauth::grant::AuthorizationCodeResponse,
	threepid,
	users::{self, AccountStatus, ProfileFieldChange},
};

pub struct Service {
	services: Services,
	runtime: runtime::Handle,
	db: Data,
	client: Option<OidcClient>,
}

struct Data {
	openidsubject_localpart: Arc<Map>,
	openidsubjectprofilefield_url: Arc<Map>,
}
struct Services {
	client: Dep<client::Service>,
	config: Dep<config::Service>,
	globals: Dep<globals::Service>,
	media: Dep<media::Service>,
	threepid: Dep<threepid::Service>,
	users: Dep<users::Service>,
}

struct OidcClient {
	client_secret: String,
	config: OidcConfig,
	client: SetOnce<SyncRwLock<Arc<IdpClient>>>,
}

type IdpClient = openid::Client<openid::Discovered, Claims>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Claims {
	#[serde(flatten)]
	standard_claims: StandardClaims,

	#[serde(flatten)]
	other_claims: HashMap<String, Value>,
}

impl Claims {
	fn get(&self, key: &str) -> Option<&Value> { self.other_claims.get(key) }

	/// Merge a UserInfo struct into this struct's claims. Claims in this struct
	/// will take priority over the ones in UserInfo.
	fn merge_with_userinfo(&mut self, UserInfo(mut userinfo): UserInfo) {
		// `extend` will overwrite values in the map it's called on with values
		// in the provided map, so we do this swap first to make sure the
		// userinfo map's claims get overwritten with the JWT's claims instead
		// of the other way around.
		std::mem::swap(&mut self.other_claims, &mut userinfo);

		self.other_claims.extend(userinfo);
	}
}

#[derive(Deserialize, Serialize)]
pub struct UserInfo(HashMap<String, Value>);

impl StandardClaimsSubject for UserInfo {
	fn sub(&self) -> Result<&str, StandardClaimsSubjectMissing> {
		self.0
			.get("sub")
			.and_then(|sub| sub.as_str())
			.ok_or(StandardClaimsSubjectMissing)
	}
}

impl openid::CompactJson for UserInfo {}

macro_rules! standard {
	($($field:ident: $type:ty),*$(,)?) => {
		$(
			fn $field(&self) -> $type {
				self.standard_claims.$field()
			}
		)*
	}
}

impl openid::Claims for Claims {
	standard! {
		userinfo: &openid::Userinfo,
		c_hash: Option<&String>,
		at_hash: Option<&String>,
		iss: &Url,
		sub: &str,
		aud: &openid::SingleOrMultiple<String>,
		exp: i64,
		iat: i64,
		auth_time: Option<i64>,
		nonce: Option<&String>,
		acr: Option<&String>,
		amr: Option<&Vec<String>>,
		azp: Option<&String>,
	}
}

impl openid::CompactJson for Claims {}

#[derive(Debug, Deserialize, Serialize)]
pub struct PendingSession {
	pkce_verifier: String,
	nonce: String,
	csrf_token: String,
}

pub enum SessionCompletionStatus {
	NeedsUserId,
	Complete(OwnedUserId),
}

pub enum ClaimedLocalUser {
	/// The claim refers to an existing user.
	Existing(OwnedUserId),
	/// The claim refers to a new user ID which should be registered.
	New(OwnedUserId),
}

impl ClaimedLocalUser {
	fn into_user_id(self) -> OwnedUserId {
		match self {
			| Self::Existing(user_id) | Self::New(user_id) => user_id,
		}
	}
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				client: args.depend::<client::Service>("client"),
				config: args.depend::<config::Service>("config"),
				globals: args.depend::<globals::Service>("globals"),
				media: args.depend::<media::Service>("media"),
				threepid: args.depend::<threepid::Service>("threepid"),
				users: args.depend::<users::Service>("users"),
			},
			runtime: args.server.runtime().clone(),
			db: Data {
				openidsubject_localpart: args.db["openidsubject_localpart"].clone(),
				openidsubjectprofilefield_url: args.db["openidsubjectprofilefield_url"].clone(),
			},
			client: args
				.server
				.config
				.oauth
				.oidc
				.clone()
				.map(Self::create_client)
				.transpose()?,
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		if let Some(OidcClient { client, .. }) = &self.client {
			let discovered = self.discover().await?;
			client
				.set(SyncRwLock::new(Arc::new(discovered)))
				.expect("machine should be empty");
		}

		Ok(())
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	// Profile keys that will be treated as image URLs and imported
	// into the media repository. Keep this synced with the list in the
	// doc comment for `profile_key_map` in the config.
	const IMAGE_PROFILE_KEYS: &[&str] = &["avatar_url", "chat.commet.profile_banner"];
	const NONCE_SIZE: usize = 32;
	const SERVER_MISCONFIGURED: &str =
		"Identity server is misconfigured. Contact your homeserver's administrator.";

	fn create_nonce() -> String { utils::random_string(Self::NONCE_SIZE) }

	fn create_client(config: OidcConfig) -> Result<OidcClient> {
		let client_secret = if let Some(client_secret_file) = &config.client_secret_file {
			std::fs::read_to_string(client_secret_file)
				.map(|client_secret| client_secret.trim().to_owned())
				.map_err(|err| err!("Failed to read OIDC client secret file: {err}"))?
		} else if let Some(client_secret) = &config.client_secret {
			client_secret.clone()
		} else {
			// The config check function should cause an early exit before this
			// happens
			panic!("neither client secret or client secret file were set");
		};

		Ok(OidcClient {
			client_secret,
			config,
			client: SetOnce::new(),
		})
	}

	pub fn enabled(&self) -> bool { self.client.is_some() }

	async fn discover(&self) -> Result<IdpClient> {
		let OidcClient { config, client_secret, .. } =
			self.client.as_ref().expect("oidc should be configured");

		let redirect_url = self
			.services
			.config
			.get_client_domain()
			.join(&format!("{}/oidc/complete", conduwuit::ROUTE_PREFIX))
			.expect("redirect url should be valid");

		IdpClient::discover_with_client(
			self.services.client.external_resource.clone(),
			config.client_id.clone(),
			Some(client_secret.clone()),
			Some(redirect_url.to_string()),
			config.discovery_url.clone(),
		)
		.await
		.map_err(|err| err!("Failed to discover OIDC provider metadata: {err}"))
	}

	pub fn provider_name(&self) -> Option<String> {
		let OidcClient { config, .. } = self.client.as_ref().expect("oidc should be configured");

		config.provider_name.clone()
	}

	pub fn provider_icon(&self) -> Option<Url> {
		let OidcClient { config, .. } = self.client.as_ref().expect("oidc should be configured");

		config.provider_icon.clone()
	}

	pub fn restricted_profile_fields(&self) -> Vec<ProfileFieldName> {
		if let Some(config) = self.client.as_ref().map(|client| &client.config)
			&& matches!(config.profile_key_import_mode, OidcProfileKeyImportMode::OnLogin)
		{
			config
				.profile_key_map
				.keys()
				.map(|key| ProfileFieldName::from(key.as_str()))
				.collect()
		} else {
			vec![]
		}
	}

	pub async fn begin_session(
		&self,
		prompt: Option<openid::Prompt>,
	) -> Result<(PendingSession, Url), &'static str> {
		let OidcClient { client, config, .. } =
			self.client.as_ref().expect("oidc should be configured");
		let client = client.wait().await.read().clone();

		let csrf_token = Self::create_nonce();
		let nonce = Self::create_nonce();

		let (auth_url, pkce) = client
			.auth_url_with_new_pkce(&Options {
				// The client will add the `openid` scope for us.
				scope: Some(config.additional_scopes.join(" ")),
				state: Some(csrf_token.clone()),
				nonce: Some(nonce.clone()),
				prompt: prompt.map(|prompt| HashSet::from_iter([prompt])),

				..Default::default()
			})
			.map_err(|err| {
				error!("Failed to construct auth url: {err}");
				Self::SERVER_MISCONFIGURED
			})?;

		Ok((
			PendingSession {
				pkce_verifier: pkce.code_verifier().to_owned(),
				nonce,
				csrf_token,
			},
			auth_url,
		))
	}

	pub async fn exchange_code(
		&self,
		session: PendingSession,
		response: AuthorizationCodeResponse,
	) -> Result<Claims, &'static str> {
		let Some(OidcClient { client, .. }) = self.client.as_ref() else {
			return Err("Delegated authentication is not enabled on this server.");
		};

		let current = client.wait().await.read().clone();

		if session.csrf_token != response.state {
			return Err("State mismatch.");
		}

		let token = current
			.request_token_pkce(&response.code, Some(&session.pkce_verifier))
			.await
			.map(Token::<Claims>::from)
			.map_err(|err| {
				error!(error=?err, "Failed to exchange OIDC authorization code");
				"Code exchange failed. The identity provider may be unreachable. Contact your \
				 homeserver's administrator."
			})?;

		let userinfo = match current.request_userinfo_custom::<UserInfo>(&token).await {
			| Ok(userinfo) => Some(userinfo),
			| Err(err) => {
				warn!("Failed to request userinfo from identity provider: {err}");
				None
			},
		};

		let Some(mut id_token) = token.id_token else {
			error!("Identity server did not return an ID token");
			return Err(Self::SERVER_MISCONFIGURED);
		};

		if let Err(err) = current.decode_token(&mut id_token) {
			error!(error=?err, "Failed to decode ID token");
			return Err(Self::SERVER_MISCONFIGURED);
		}

		let verify = |client: &IdpClient| {
			client.validate_token(&id_token, Some(session.nonce.as_str()), None)
		};

		let mut result = verify(&current);

		if matches!(
			result,
			Err(openid::error::Error::Jose(openid::error::Jose::ValidationError(
				openid::biscuit::errors::ValidationError::KeyNotFound
			)))
		) {
			match self.discover().await {
				| Ok(discovered) => {
					info!("Refreshed OIDC provider metadata after an unknown signing key");
					result = verify(&discovered);
					*client.wait().await.write() = Arc::new(discovered);
				},
				| Err(err) => warn!("Failed to refresh OIDC provider metadata: {err}"),
			}
		}

		match result {
			| Ok(()) => {
				let (_, mut claims) = id_token.unwrap_decoded();

				if let Some(userinfo) = userinfo {
					claims.merge_with_userinfo(userinfo);
				}

				info!(subject = claims.sub(), "Authenticated subject");

				Ok(claims)
			},
			| Err(err) => {
				error!("Failed to verify id token claims: {err}");
				Err(Self::SERVER_MISCONFIGURED)
			},
		}
	}

	#[tracing::instrument(skip(self, claims), fields(subject = claims.sub().to_owned()))]
	pub async fn complete_session(
		&self,
		claims: Claims,
		supplied_user_id: Option<OwnedUserId>,
		client_ip: &IpAddr,
	) -> Result<SessionCompletionStatus, &'static str> {
		let Some(OidcClient { config, .. }) = self.client.as_ref() else {
			return Err("Delegated authentication is not enabled on this server.");
		};

		debug!(claims = ?claims.other_claims, "Got claims from the identity provider");

		let subject = claims.sub().to_owned();

		let user_id = if let Ok(localpart) = self
			.db
			.openidsubject_localpart
			.get(&subject)
			.await
			.deserialized::<String>()
		{
			UserId::parse(format!("@{localpart}:{}", self.services.globals.server_name()))
				.expect("saved localpart should be valid")
		} else if config.prompt_for_localpart {
			if let Some(supplied_user_id) = supplied_user_id {
				supplied_user_id
			} else {
				return Ok(SessionCompletionStatus::NeedsUserId);
			}
		} else if let Some(preferred_username) = claims
			.get(&config.preferred_username_claim)
			.and_then(|claim| claim.as_str())
		{
			self.identify_claimed_local_user(preferred_username)
				.await
				.map(ClaimedLocalUser::into_user_id)
				.map_err(|err| {
					error!("Preferred username claim is not a valid localpart: {err}");
					"Your preferred username could not be converted to a valid Matrix user ID. \
					 Contact your homeserver's administrator."
				})?
		} else {
			error!("Preferred username claim was not present or was not a string");
			return Err(Self::SERVER_MISCONFIGURED);
		};

		info!(?subject, ?user_id, "User {user_id} successfully authorized with OIDC");

		// Create a shadow account for the user if necessary
		let new_account_registered = match self.services.users.status(&user_id).await {
			| AccountStatus::Active => {
				// Do nothing, an account already exists
				false
			},
			| AccountStatus::NotFound => {
				// Create a new shadow user
				self.services
					.users
					.create_local_account(&user_id, None, None, Some(client_ip), None)
					.await
					.map_err(|err| {
						error!("Failed to create a shadow user for {user_id}: {err}");
						Self::SERVER_MISCONFIGURED
					})?;

				info!(?subject, ?user_id, "Shadow user created for {user_id}");
				true
			},
			| AccountStatus::Deactivated => {
				return Err("Your account has been deactivated.");
			},
		};

		self.link_user(&user_id, &subject);

		// Import profile fields
		if matches!(config.profile_key_import_mode, OidcProfileKeyImportMode::OnLogin)
			|| (matches!(
				config.profile_key_import_mode,
				OidcProfileKeyImportMode::OnRegistration
			) && new_account_registered)
		{
			if let Some(email_claim) = &config.email_claim {
				if let Some(email) = claims.get(email_claim).and_then(|email| email.as_str())
					&& let Ok(address) = Address::from_str(email)
				{
					if let Err(err) = self
						.services
						.threepid
						.associate_localpart_email(user_id.localpart(), &address)
						.await
					{
						warn!(?email_claim, ?address, "Failed to associate email address: {err}");
					}
				} else {
					warn!(
						?email_claim,
						"Email claim was not present or was not a valid email address"
					);
				}
			}

			let user_id = user_id.clone();
			let profile_key_map = config.profile_key_map.clone();
			let openidsubjectprofilefield_url = self.db.openidsubjectprofilefield_url.clone();
			let users = self.services.users.clone();
			let media = self.services.media.clone();

			let import_task = self.runtime.spawn(async move {
				// TODO: once we get support for full profile replacement, use
				// that logic instead
				for (field, claim) in &profile_key_map {
					let Some(value) = claims.get(claim).cloned() else {
						warn!(?field, ?claim, "IDP provided no value for this mapped claim");
						continue;
					};

					let value = if Self::IMAGE_PROFILE_KEYS.contains(&field.as_str()) {
						if let Some(url) = value.as_str() {
							// Check the last value the IDP gave us for this
							// profile field. We have to track this in a
							// separate keyspace because, for fields in
							// `IMAGE_PROFILE_KEYS`, what gets saved in
							// the user's profile data is a MXC URI that has no
							// relationship to the URL the IDP gave us.
							if openidsubjectprofilefield_url
								.qry(&(&subject, field))
								.await
								.deserialized::<String>()
								.ok()
								.is_none_or(|current_url| current_url != url)
							{
								match media.download_media(url).await {
									| Ok((mxc, _)) => {
										openidsubjectprofilefield_url.put((&subject, field), url);
										info!(?url, ?field, ?mxc, "Downloaded profile image");

										ProfileFieldValue::new(
											field,
											Value::String(mxc.to_string()),
										)
										.expect("MXC should be valid for this field")
									},
									| Err(err) => {
										warn!(
											?field,
											?url,
											"Failed to download profile image: {err}"
										);
										continue;
									},
								}
							} else {
								// This claim hasn't changed from its previous
								// value, don't update it.
								continue;
							}
						} else {
							warn!(
								?claim,
								?value,
								"Claim value for profile image was not a string"
							);
							continue;
						}
					} else {
						match ProfileFieldValue::new(field, value.clone()) {
							| Ok(value) => value,
							| Err(err) => {
								warn!(
									?field,
									?claim,
									?value,
									"Failed to parse claim value for profile field: {err}"
								);
								continue;
							},
						}
					};

					if let Err(err) = users
						.set_profile_field(
							&user_id,
							ProfileFieldChange::Set(value),
							PropagateTo::Unchanged,
						)
						.await
					{
						warn!(?field, ?claim, "Error while setting profile field: {err}");
					}
				}

				info!("Profile import complete");
			});

			// Only wait for the import to complete if this is a new account,
			// so they see the correct profile information in the account panel.
			// Otherwise let it run in the background to avoid blocking the
			// sign-in process.
			if new_account_registered {
				let _ = import_task.await;
			}
		}

		Ok(SessionCompletionStatus::Complete(user_id))
	}

	pub fn link_user(&self, user_id: &UserId, subject: &str) {
		self.db
			.openidsubject_localpart
			.insert(subject, user_id.localpart());
	}

	pub fn unlink_user(&self, subject: &str) { self.db.openidsubject_localpart.remove(subject); }

	/// Determine what user ID a localpart claim refers to.
	pub async fn identify_claimed_local_user(&self, claim: &str) -> Result<ClaimedLocalUser> {
		if let Ok(user_id) =
			UserId::parse(format!("@{}:{}", claim, self.services.globals.server_name()))
			&& self.services.users.status(&user_id).await.is_active()
		{
			Ok(ClaimedLocalUser::Existing(user_id))
		} else {
			let user_id = self
				.services
				.users
				.determine_registration_user_id(Some(claim.to_owned()), None, None)
				.await?;

			Ok(ClaimedLocalUser::New(user_id))
		}
	}
}
