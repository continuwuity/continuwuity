use std::sync::Arc;

use database::{Database, Map};

use crate::{account_data, globals};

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
	pub(super) services: DataServices,
}

pub(super) struct DataServices {
	pub(super) globals: Arc<globals::Service>,
	pub(super) account_data: Arc<account_data::Service>,
}

impl Data {
	pub(crate) fn new(
		db: &Arc<Database>,
		globals: Arc<globals::Service>,
		account_data: Arc<account_data::Service>,
	) -> Arc<Self> {
		Arc::new(Self {
			keychangeid_userid: db["keychangeid_userid"].clone(),
			keyid_key: db["keyid_key"].clone(),
			onetimekeyid_onetimekeys: db["onetimekeyid_onetimekeys"].clone(),
			fallbackkeyid_fallbackkey: db["fallbackkeyid_fallbackkey"].clone(),
			openidtoken_expiresatuserid: db["openidtoken_expiresatuserid"].clone(),
			logintoken_expiresatuserid: db["logintoken_expiresatuserid"].clone(),
			todeviceid_events: db["todeviceid_events"].clone(),
			token_userdeviceid: db["token_userdeviceid"].clone(),
			remoteuserid_remoteuser: db["remoteuserid_remoteuser"].clone(),
			userdeviceid_metadata: db["userdeviceid_metadata"].clone(),
			userdeviceid_token: db["userdeviceid_token"].clone(),
			userdeviceid_previoustoken: db["userdeviceid_previoustoken"].clone(),
			userfilterid_filter: db["userfilterid_filter"].clone(),
			userid_avatarurl: db["userid_avatarurl"].clone(),
			userid_deactivated: db["userid_deactivated"].clone(),
			userid_dehydrateddevice: db["userid_dehydrateddevice"].clone(),
			userid_devicelistversion: db["userid_devicelistversion"].clone(),
			userid_displayname: db["userid_displayname"].clone(),
			userid_lastonetimekeyupdate: db["userid_lastonetimekeyupdate"].clone(),
			userid_masterkeyid: db["userid_masterkeyid"].clone(),
			userid_password: db["userid_password"].clone(),
			userid_suspension: db["userid_suspension"].clone(),
			userid_lock: db["userid_lock"].clone(),
			userid_logindisabled: db["userid_logindisabled"].clone(),
			userid_selfsigningkeyid: db["userid_selfsigningkeyid"].clone(),
			userid_usersigningkeyid: db["userid_usersigningkeyid"].clone(),
			useridprofilekey_value: db["useridprofilekey_value"].clone(),
			userdeviceid_tokenexpires: db["userdeviceid_tokenexpires"].clone(),
			services: DataServices { globals, account_data },
		})
	}
}
