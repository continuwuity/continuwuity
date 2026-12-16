pub(super) mod account;
mod data;
pub(super) mod dehydrated_device;
pub(super) mod device;
pub(super) mod filters;
pub(super) mod keys;
pub(super) mod profile;
pub(super) mod remote;

use std::{mem, sync::Arc};

pub use account::{AccessTokenStatus, AccountStatus};
use conduwuit::{Err, Error, Result, err, utils};
use database::Map;
pub use device::{DeviceToken, PreviousTokenAction};
pub use profile::ProfileFieldChange;
use ruma::{UserId, api::error::ErrorKind, encryption::CrossSigningKey, serde::Raw};
use serde::{Deserialize, Serialize};

pub(crate) use self::data::Data;
use crate::{
	account_data, admin, appservice, config, firstrun, globals, oauth, presence,
	rooms::{self, alias, membership},
	sync, threepid,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSuspension {
	/// Whether the user is currently suspended
	pub suspended: bool,
	/// When the user was suspended (Unix timestamp in milliseconds)
	pub suspended_at: u64,
	/// User ID of who suspended this user
	pub suspended_by: String,
}

/// A password hash. This is only for use when setting a user's password,
/// if the hash needs to be kept around for a while without keeping the password
/// in memory.
#[derive(Serialize, Deserialize)]
pub struct HashedPassword(String);

impl HashedPassword {
	pub fn new(password: &str) -> Result<Self> {
		Ok(Self(utils::hash::password(password).map_err(|e| {
			err!(Request(InvalidParam("Password does not meet the requirements: {e}")))
		})?))
	}
}

pub struct Service {
	services: Services,
	db: Arc<Data>,
}

struct Services {
	account_data: Arc<account_data::Service>,
	admin: Arc<admin::Service>,
	alias: Arc<alias::Service>,
	appservice: Arc<appservice::Registry>,
	config: Arc<config::Service>,
	delayed_events: Arc<rooms::delayed_events::Service>,
	firstrun: Arc<firstrun::Service>,
	globals: Arc<globals::Service>,
	membership: Arc<membership::Service>,
	oauth: Arc<oauth::Data>,
	presence: Arc<presence::Service>,
	state: Arc<rooms::state::Service>,
	state_accessor: Arc<rooms::state_accessor::Service>,
	state_cache: Arc<rooms::state_cache::Service>,
	sync: Arc<sync::Service>,
	threepid: Arc<threepid::Service>,
	timeline: Arc<rooms::timeline::Service>,
}

impl crate::Service for Service {
	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	#[allow(clippy::too_many_arguments)]
	pub(crate) fn build(
		db: Arc<Data>,
		account_data: Arc<account_data::Service>,
		admin: Arc<admin::Service>,
		alias: Arc<alias::Service>,
		appservice: Arc<appservice::Registry>,
		config: Arc<config::Service>,
		delayed_events: Arc<rooms::delayed_events::Service>,
		firstrun: Arc<firstrun::Service>,
		globals: Arc<globals::Service>,
		membership: Arc<membership::Service>,
		oauth: Arc<oauth::Data>,
		presence: Arc<presence::Service>,
		state: Arc<rooms::state::Service>,
		state_accessor: Arc<rooms::state_accessor::Service>,
		state_cache: Arc<rooms::state_cache::Service>,
		sync: Arc<sync::Service>,
		threepid: Arc<threepid::Service>,
		timeline: Arc<rooms::timeline::Service>,
	) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				account_data,
				admin,
				alias,
				appservice,
				config,
				delayed_events,
				firstrun,
				globals,
				membership,
				oauth,
				presence,
				state,
				state_accessor,
				state_cache,
				sync,
				threepid,
				timeline,
			},
			db,
		}))
	}
}

pub fn parse_master_key(
	user_id: &UserId,
	master_key: &Raw<CrossSigningKey>,
) -> Result<(Vec<u8>, CrossSigningKey)> {
	let mut prefix = user_id.as_bytes().to_vec();
	prefix.push(0xFF);

	let master_key = master_key
		.deserialize()
		.map_err(|_| Error::BadRequest(ErrorKind::InvalidParam, "Invalid master key"))?;
	let mut master_key_ids = master_key.keys.values();
	let master_key_id = master_key_ids
		.next()
		.ok_or(Error::BadRequest(ErrorKind::InvalidParam, "Master key contained no key."))?;
	if master_key_ids.next().is_some() {
		return Err(Error::BadRequest(
			ErrorKind::InvalidParam,
			"Master key contained more than one key.",
		));
	}
	let mut master_key_key = prefix.clone();
	master_key_key.extend_from_slice(master_key_id.as_bytes());
	Ok((master_key_key, master_key))
}

pub fn parse_user_signing_key(user_signing_key: &Raw<CrossSigningKey>) -> Result<String> {
	let mut user_signing_key_ids = user_signing_key
		.deserialize()
		.map_err(|_| err!(Request(InvalidParam("Invalid user signing key"))))?
		.keys
		.into_values();

	let user_signing_key_id = user_signing_key_ids
		.next()
		.ok_or(err!(Request(InvalidParam("User signing key contained no key."))))?;

	if user_signing_key_ids.next().is_some() {
		return Err!(Request(InvalidParam("User signing key contained more than one key.")));
	}

	Ok(user_signing_key_id)
}

/// Ensure that a user only sees signatures from themselves and the target user
fn clean_signatures<F>(
	mut cross_signing_key: serde_json::Value,
	sender_user: Option<&UserId>,
	user_id: &UserId,
	allowed_signatures: &F,
) -> Result<serde_json::Value>
where
	F: Fn(&UserId) -> bool + Send + Sync,
{
	if let Some(signatures) = cross_signing_key
		.get_mut("signatures")
		.and_then(|v| v.as_object_mut())
	{
		// Don't allocate for the full size of the current signatures, but
		// require at most one resize if nothing is dropped
		let new_capacity = signatures.len() / 2;
		for (user, signature) in
			mem::replace(signatures, serde_json::Map::with_capacity(new_capacity))
		{
			let sid = <&UserId>::try_from(user.as_str())
				.map_err(|_| Error::bad_database("Invalid user ID in database."))?;
			if sender_user == Some(user_id) || sid == user_id || allowed_signatures(sid) {
				signatures.insert(user, signature);
			}
		}
	}

	Ok(cross_signing_key)
}

//TODO: this is an ABA
fn increment(db: &Arc<Map>, key: &[u8]) {
	let old = db.get_blocking(key);
	let new = utils::increment(old.ok().as_deref());
	db.insert(key, new);
}
