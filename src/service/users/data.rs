use std::sync::Arc;

use database::Map;

use crate::{account_data, globals};

/// Shared user-account persistence layer, split from
/// [`users::Service`](super::Service) so lower-layer services can read and
/// update user records without introducing a dependency cycle.
#[derive(conduwuit_macros::FromDeps)]
pub(crate) struct Data {
	pub(super) keychangeid_userid: Arc<Map>,
	pub(super) keyid_key: Arc<Map>,
	pub(super) onetimekeyid_onetimekeys: Arc<Map>,
	pub(super) fallbackkeyid_fallbackkey: Arc<Map>,
	pub(super) openidtoken_expiresatuserid: Arc<Map>,
	pub(super) logintoken_expiresatuserid: Arc<Map>,
	pub(super) todeviceid_events: Arc<Map>,
	pub(super) token_userdeviceid: Arc<Map>,
	pub(super) remoteuserid_remoteuser: Arc<Map>,
	pub(super) userdeviceid_tokenexpires: Arc<Map>,
	pub(super) userdeviceid_metadata: Arc<Map>,
	pub(super) userdeviceid_token: Arc<Map>,
	pub(super) userdeviceid_previoustoken: Arc<Map>,
	pub(super) userfilterid_filter: Arc<Map>,
	pub(super) userid_avatarurl: Arc<Map>,
	pub(super) userid_deactivated: Arc<Map>,
	pub(super) userid_dehydrateddevice: Arc<Map>,
	pub(super) userid_devicelistversion: Arc<Map>,
	pub(super) userid_displayname: Arc<Map>,
	pub(super) userid_lastonetimekeyupdate: Arc<Map>,
	pub(super) userid_masterkeyid: Arc<Map>,
	pub(super) userid_password: Arc<Map>,
	pub(super) userid_suspension: Arc<Map>,
	pub(super) userid_lock: Arc<Map>,
	pub(super) userid_logindisabled: Arc<Map>,
	pub(super) userid_selfsigningkeyid: Arc<Map>,
	pub(super) userid_usersigningkeyid: Arc<Map>,
	pub(super) useridprofilekey_value: Arc<Map>,
	#[from_deps(nested)]
	pub(super) services: DataServices,
}

/// Dependencies required by [`users::Data`](Data).
#[derive(conduwuit_macros::FromDeps)]
pub(super) struct DataServices {
	pub(super) globals: Arc<globals::Service>,
	pub(super) account_data: Arc<account_data::Service>,
}
