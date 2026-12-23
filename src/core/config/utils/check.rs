use std::{collections::HashSet, env::consts::OS};

use either::Either;
use figment::Figment;
use ruma::{OwnedServerName, events::room::server_acl::RoomServerAclEventContent};

use crate::{Config, Err, Result, Server, debug, debug_info, error, warn};

const DEPRECATED_KEYS: &[&str] = &[
	"allow_check_for_updates",
	"allow_moderators_to_view_redacted_content",
	"allow_sticky_events",
	"cache_capacity",
	"conduit_cache_capacity_modifier",
	"max_concurrent_requests",
	"otlp_protocol",
	"request_ip_source",
	"roomid_spacehierarchy_cache_capacity",
	"unredacted_content_max_age_secs",
	"well_known_client",
	"well_known_server",
	"well_known_support_page",
	"well_known_support_role",
	"well_known_support_email",
	"well_known_support_mxid",
	"well_known.rtc_focus_server_urls",
];

/// Performs check() with additional checks specific to reloading old config
/// with new config.
pub fn reload(old: &Config, new: &Config) -> Result {
	check(new)?;

	if new.server_name != old.server_name {
		return Err!(Config(
			"server_name",
			"You can't change the server's name from {:?}.",
			old.server_name
		));
	}

	Ok(())
}

#[allow(clippy::cognitive_complexity)]
pub fn check(config: &Config) -> Result {
	if cfg!(debug_assertions) {
		warn!("Note: conduwuit was built without optimisations (i.e. debug build)");
	}

	if config.allow_invalid_tls_certificates_yes_i_know_what_the_fuck_i_am_doing_with_this_and_i_know_this_is_insecure {
        warn!("\n\nWARNING: \n\nTLS CERTIFICATE VALIDATION IS DISABLED, THIS IS HIGHLY INSECURE AND SHOULD NOT BE USED IN PRODUCTION.\n\n");
    }

	warn_deprecated(config);
	warn_unknown_key(config);

	if config.sentry && config.sentry_endpoint.is_none() {
		return Err!(Config(
			"sentry_endpoint",
			"Sentry cannot be enabled without an endpoint set"
		));
	}

	if cfg!(not(unix)) && config.listener.unix_socket_path.is_some() {
		return Err!(Config(
			"unix_socket_path",
			"UNIX socket support is only available on *nix platforms. Please remove \
			 'unix_socket_path' from your config."
		));
	}

	if config.listener.unix_socket_path.is_none() && config.get_bind_hosts().is_empty() {
		return Err!(Config("address", "No TCP addresses were specified to listen on"));
	}

	if config.listener.unix_socket_path.is_none() && config.get_bind_ports().is_empty() {
		return Err!(Config("port", "No ports were specified to listen on"));
	}

	if config.listener.unix_socket_path.is_none() {
		config.get_bind_addrs().iter().for_each(|addr| {
			use std::path::Path;

			if addr.ip().is_loopback() {
				debug_info!(
					"Found loopback listening address {addr}, running checks if we're in a \
					 container."
				);

				if Path::new("/proc/vz").exists() /* Guest */ && !Path::new("/proc/bz").exists()
				/* Host */
				{
					error!(
						"You are detected using OpenVZ with a loopback/localhost listening \
						 address of {addr}. If you are using OpenVZ for containers and you use \
						 NAT-based networking to communicate with the host and guest, this will \
						 NOT work. Please change this to \"0.0.0.0\". If this is expected, you \
						 can ignore.",
					);
				} else if Path::new("/.dockerenv").exists() {
					error!(
						"You are detected using Docker with a loopback/localhost listening \
						 address of {addr}. If you are using a reverse proxy on the host and \
						 require communication to conduwuit in the Docker container via \
						 NAT-based networking, this will NOT work. Please change this to \
						 \"0.0.0.0\". If this is expected, you can ignore.",
					);
				} else if Path::new("/run/.containerenv").exists() {
					error!(
						"You are detected using Podman with a loopback/localhost listening \
						 address of {addr}. If you are using a reverse proxy on the host and \
						 require communication to conduwuit in the Podman container via \
						 NAT-based networking, this will NOT work. Please change this to \
						 \"0.0.0.0\". If this is expected, you can ignore.",
					);
				}
			}
		});
	}

	// rocksdb does not allow max_log_files to be 0
	if config.database.rocksdb.max_log_files == 0 {
		return Err!(Config(
			"max_log_files",
			"rocksdb_max_log_files cannot be 0. Please set a value at least 1."
		));
	}

	if config.federation.remote_join_pdu_queue_capacity == 0 {
		return Err!(Config(
			"remote_join_pdu_queue_capacity",
			"The remote join PDU queue capacity must be greater than zero"
		));
	}

	// yeah, unless the user built a debug build hopefully for local testing
	// only
	if cfg!(not(debug_assertions)) && config.server_name == "your.server.name" {
		return Err!(Config(
			"server_name",
			"You must specify a valid server name for production usage of continuwuity."
		));
	}

	if config.emergency_password == Some(String::from("F670$2CP@Hw8mG7RY1$%!#Ic7YA")) {
		return Err!(Config(
			"emergency_password",
			"The public example emergency password is being used, this is insecure. Please \
			 change this."
		));
	}

	if config.emergency_password == Some(String::new()) {
		return Err!(Config(
			"emergency_password",
			"Emergency password was set to an empty string, this is not valid. Unset \
			 emergency_password to disable it or set it to a real password."
		));
	}

	// check if the user specified a registration token as `""`
	if config.registration.static_token == Some(String::new()) {
		return Err!(Config(
			"registration_token",
			"Registration token was specified but is empty (\"\")"
		));
	}

	if config.listener.max_request_size < 10_000_000 {
		return Err!(Config(
			"max_request_size",
			"Max request size is less than 10MB. Please increase it as this is too low for \
			 operable federation."
		));
	}

	// check if user specified valid IP CIDR ranges on startup
	for cidr in &config.ip_range_denylist {
		if let Err(e) = ipaddress::IPAddress::parse(cidr) {
			return Err!(Config(
				"ip_range_denylist",
				"Parsing specified IP CIDR range from string failed: {e}."
			));
		}
	}

	if config.registration.recaptcha_site_key.is_some()
		&& config.registration.recaptcha_private_site_key.is_none()
	{
		return Err!(Config(
			"recaptcha_private_site_key",
			"reCAPTCHA private site key is required when reCAPTCHA site key is set."
		));
	}

	if config.registration.enable
		&& config.enable_challengeless_registration()
		&& config.registration.static_token.is_none()
		&& config.registration.static_token_file.is_none()
	{
		warn!(
			"Open registration is enabled via setting \
			 `yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse` and \
			 `global.registration.enable` to true without a registration token configured. You \
			 are expected to be aware of the risks now. If this is not the desired behaviour, \
			 please set a registration token."
		);
	}

	if config.allow_prometheus_metrics && config.prometheus_metrics_token.is_none() {
		warn!(
			"The Prometheus metrics endpoint is enabled without `prometheus_metrics_token`. \
			 Anyone who can reach /_continuwuity/metrics can read server metrics unless access \
			 is restricted at your reverse proxy."
		);
	}

	if config.allow_outgoing_presence && !config.allow_local_presence {
		return Err!(Config(
			"allow_local_presence",
			"Outgoing presence requires allowing local presence. Please enable \
			 'allow_local_presence' or disable outgoing presence."
		));
	}

	// Check if support contact information is configured
	if config.well_known.support_email.is_none() && config.well_known.support_mxid.is_none() {
		warn!(
			"No support contact information (support_email or support_mxid) is configured in \
			 the well_known section. Users in the admin room will be automatically listed as \
			 support contacts in the /.well-known/matrix/support endpoint."
		);
	}

	if config
		.url_preview_domain_contains_allowlist
		.contains(&"*".to_owned())
	{
		warn!(
			"All URLs are allowed for URL previews via setting \
			 \"url_preview_domain_contains_allowlist\" to \"*\". This opens up significant \
			 attack surface to your server. You are expected to be aware of the risks by doing \
			 this."
		);
	}
	if config
		.url_preview_domain_explicit_allowlist
		.contains(&"*".to_owned())
	{
		warn!(
			"All URLs are allowed for URL previews via setting \
			 \"url_preview_domain_explicit_allowlist\" to \"*\". This opens up significant \
			 attack surface to your server. You are expected to be aware of the risks by doing \
			 this."
		);
	}
	if config
		.url_preview_url_contains_allowlist
		.contains(&"*".to_owned())
	{
		warn!(
			"All URLs are allowed for URL previews via setting \
			 \"url_preview_url_contains_allowlist\" to \"*\". This opens up significant attack \
			 surface to your server. You are expected to be aware of the risks by doing this."
		);
	}

	if let Some(Either::Right(_)) = config.url_preview_bound_interface.as_ref() {
		if !matches!(OS, "android" | "fuchsia" | "linux") {
			return Err!(Config(
				"url_preview_bound_interface",
				"Not a valid IP address. Interface names not supported on {OS}."
			));
		}
	}

	if !Server::available_room_versions()
		.any(|(version, _)| version == config.default_room_version)
	{
		return Err!(Config(
			"default_room_version",
			"Room version {:?} is not available",
			config.default_room_version
		));
	}

	if config.smtp.as_ref().is_some_and(|f| {
		f.connection_uri.as_ref().is_none_or(String::is_empty)
			&& f.connection_uri_file
				.as_ref()
				.is_none_or(|f| f.as_os_str().is_empty())
	}) {
		return Err!(Config(
			"connection_uri",
			"If smtp is enabled, either connection_uri or connection_uri_file has to be defined."
		));
	}

	match (&config.default_room_acl_allow, &config.default_room_acl_deny) {
		| (Some(_), Some(_)) => {
			return Err!(Config(
				"default_room_acl_deny",
				"Cannot provide a value for both default_room_acl_allow and \
				 default_room_acl_deny."
			));
		},
		| (Some(allow), None) => {
			if !RoomServerAclEventContent::new(true, allow.clone(), vec![])
				.is_allowed(&config.server_name)
			{
				return Err!(Config(
					"default_room_acl_allow",
					"The default room Access Control List does not allow this server in the \
					 rooms it creates. Note that when using an allow list, servers are denied \
					 unless they match an allow value."
				));
			}
		},
		| (None, Some(deny)) => {
			if !RoomServerAclEventContent::new(true, vec!["*".to_owned()], deny.clone())
				.is_allowed(&config.server_name)
			{
				return Err!(Config(
					"default_room_acl_deny",
					"The default room Access Control List denies this server access to the \
					 rooms it creates."
				));
			}
		},
		| _ => (),
	}

	if let Some(oidc) = &config.oauth.oidc
		&& oidc.client_secret.is_none()
		&& oidc.client_secret_file.is_none()
	{
		return Err!(
			"Either `client_secret` or `client_secret_file` must be set if OIDC is configured."
		);
	}

	if config
		.federation
		.trusted_servers
		.iter()
		.any(|t| t.server_name() == config.server_name)
		&& !config.federation.allow_loopback
	{
		return Err!(Config(
			"trusted_servers",
			"Your own `server_name` cannot appear in `trusted_servers`"
		));
	}
	config
		.federation
		.trusted_servers
		.iter()
		.map(super::super::TrustedServer::server_name)
		.try_fold(HashSet::<OwnedServerName>::new(), |mut servers, server_name| {
			if !servers.insert(server_name.to_owned()) {
				Err!(Config(
					"trusted_servers",
					"Duplicate `server_name` in `trusted_servers`: {}",
					server_name.as_str()
				))
			} else {
				Ok(servers)
			}
		})?;

	for (id, client) in &config.oauth.clients {
		if client.scopes.is_empty() {
			warn!(
				"The static OAuth client `{id}` has no scopes configured. It will not be able \
				 to access any API endpoints."
			);
		}
	}

	Ok(())
}

/// Iterates over all the keys in the config file and warns if there is a
/// deprecated key specified
fn warn_deprecated(config: &Config) {
	debug!("Checking for deprecated config keys");
	let mut was_deprecated = false;
	for key in config
		.catchall
		.keys()
		.filter(|key| DEPRECATED_KEYS.iter().any(|s| s == key))
	{
		warn!("Config parameter \"{}\" is deprecated, ignoring.", key);
		was_deprecated = true;
	}

	if was_deprecated {
		warn!(
			"Read continuwuity config documentation at https://continuwuity.org/configuration.html and check your \
			 configuration if any new configuration parameters should be adjusted"
		);
	}
}

/// iterates over all the catchall keys (unknown config options) and warns
/// if there are any.
fn warn_unknown_key(config: &Config) {
	debug!("Checking for unknown config keys");
	for key in config
		.catchall
		.keys()
		.filter(|key| "config".to_owned().ne(key.to_owned()) /* "config" is expected */)
	{
		warn!("Config parameter \"{}\" is unknown to conduwuit, ignoring.", key);
	}
}

/// Checks the presence of the `address` and `unix_socket_path` keys in the
/// raw_config, exiting the process if both keys were detected.
pub(crate) fn is_dual_listening(raw_config: &Figment) -> Result<()> {
	let contains_address = raw_config.contains("address");
	let contains_unix_socket = raw_config.contains("unix_socket_path");
	if contains_address && contains_unix_socket {
		return Err!(
			"TOML keys \"address\" and \"unix_socket_path\" were both defined. Please specify \
			 only one option."
		);
	}

	Ok(())
}
