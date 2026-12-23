use std::{collections::BTreeMap, fmt::Debug, path::PathBuf};

use conduwuit_macros::config_example_generator;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.registration",
	optional = "true"
)]
pub struct Registration {
	/// Text which will be added to the end of the user's displayname upon
	/// registration with a space before the text.
	///
	/// To disable, set this to "" (an empty string).
	///
	/// The default is the trans pride flag.
	///
	/// example: "🏳️‍⚧️"
	///
	/// default: "🏳️‍⚧️"
	#[serde(default = "default_new_user_displayname_suffix")]
	pub new_user_displayname_suffix: String,

	/// Enables registration. If set to false, no users can register on this
	/// server, even with a token or invite code.
	///
	/// If set to true without a token configured, users can register with no
	/// form of 2nd-step only if you set the following option to true:
	/// `yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`
	///
	/// If you would like registration only via token reg, please configure
	/// `registration_token`.
	///
	/// default: true
	#[serde(default = "super::true_fn")]
	pub enable: bool,

	/// If registration is enabled, and this setting is true, new users
	/// registered after the first admin user will be automatically suspended
	/// and will require an admin to run `!admin users unsuspend <user_id>`.
	///
	/// Suspended users are still able to read messages, make profile updates,
	/// leave rooms, and deactivate their account, however cannot send messages,
	/// invites, or create/join or otherwise modify rooms.
	/// They are effectively read-only.
	///
	/// If you want to use this to screen people who register on your server,
	/// you should add a room to `auto_join_rooms` that is public, and contains
	/// information that new users can read (since they won't be able to DM
	/// anyone, or send a message, and may be confused).
	///
	/// default: false
	#[serde(default)]
	pub suspend_on_register: bool,

	/// A static registration token that new users will have to provide when
	/// creating an account. This token does not supersede tokens from other
	/// sources, such as the `!admin token` command or the
	/// `registration_token_file` configuration option.
	///
	/// example: "o&^uCtes4HPf0Vu@F20jQeeWE7"
	///
	/// default: none
	///
	/// display: sensitive
	pub static_token: Option<String>,

	/// A path to a file containing static registration tokens, one per line.
	/// Tokens in this file do not supersede tokens from other sources, such as
	/// the `!admin token` command or the `registration_token` configuration
	/// option.
	///
	/// The file will be read once, when Continuwuity starts. It is not
	/// currently reread when the server configuration is reloaded. If the file
	/// cannot be read, Continuwuity will fail to start.
	///
	/// default: none
	pub static_token_file: Option<PathBuf>,

	/// The public site key for reCaptcha. If this is provided, reCaptcha
	/// becomes required during registration. If both captcha *and*
	/// registration token are enabled, both will be required during
	/// registration.
	///
	/// IMPORTANT: "Verify the origin of reCAPTCHA solutions" **MUST** BE
	/// DISABLED IF YOU WANT THE CAPTCHA TO WORK IN 3RD PARTY CLIENTS, OR
	/// CLIENTS HOSTED ON DOMAINS OTHER THAN YOUR OWN!
	///
	/// Registration must be enabled (`allow_registration` must be true) for
	/// this to have any effect.
	///
	/// default: none
	pub recaptcha_site_key: Option<String>,

	/// The private site key for reCaptcha.
	/// If this is omitted, captcha registration will not work,
	/// even if `recaptcha_site_key` is set.
	///
	/// default: none
	pub recaptcha_private_site_key: Option<String>,

	/// Controls whether users are allowed to deactivate their own accounts
	/// through the account management panel or their Matrix clients. Server
	/// admins can always deactivate users using the relevant admin commands.
	///
	/// Note that, in some jurisdictions, you may be legally required to honor
	/// users who request to deactivate their accounts if you set this option
	/// to `false`.
	///
	/// default: true
	#[serde(default = "super::true_fn")]
	pub allow_deactivation: bool,

	/// display: nested
	#[serde(default)]
	pub terms: RegistrationTerms,
}

config_defaults! {
	default_new_user_displayname_suffix: String = "🏳️‍⚧️".to_owned();
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.registration.terms",
	optional = "true"
)]
pub struct RegistrationTerms {
	/// The language code to provide to clients along with the policy documents.
	///
	/// default: "en"
	#[serde(default = "default_terms_language")]
	pub language: String,
	/// Policy documents, such as terms and conditions or a privacy policy,
	/// which users must agree to when registering an account.
	///
	/// Example:
	/// ```ignore
	/// [global.registration.terms.documents]
	/// privacy_policy = { name = "Privacy Policy", url = "https://homeserver.example/en/privacy_policy.html" }
	/// ```
	pub documents: BTreeMap<String, TermsDocument>,
}

/// A policy document for use with a m.login.terms stage.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TermsDocument {
	pub name: String,
	pub url: String,
}

config_defaults! {
	default_terms_language: String = "en".to_owned();
}
