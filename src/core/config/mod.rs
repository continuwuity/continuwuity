#![allow(clippy::doc_link_with_quotes)]
pub mod check;
pub mod manager;
pub mod proxy;

use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	hash::Hash,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
	num::NonZero,
	ops::Deref,
	path::PathBuf,
	time::Duration,
};

use conduwuit_macros::config_example_generator;
use either::{
	Either,
	Either::{Left, Right},
};
pub use experiments::Experiments;
use figment::providers::{Env, Format, Toml};
pub use figment::{Figment, value::Value as FigmentValue};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use lettre::message::Mailbox;
use openidconnect::{Audience, ClientId, ClientSecret, Scope};
use regex::RegexSet;
use ruma::{
	OwnedRoomId, OwnedRoomOrAliasId, OwnedServerName, OwnedServerSigningKeyId, OwnedUserId,
	RoomVersionId, ServerName,
	api::{
		OAuthClientScope,
		client::{discovery::discover_support::ContactRole, rtc::RtcTransport},
		federation::discovery::OldVerifyKey,
	},
	profile::ProfileFieldName,
	serde::Base64,
};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use url::Url;

use self::proxy::ProxyConfig;
pub use self::{check::check, manager::Manager};
use crate::{Result, err, error::Error, utils::sys};

/// All the config options for continuwuity.
#[allow(clippy::struct_excessive_bools)]
#[allow(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global",
	undocumented = "# This item is undocumented. Please contribute documentation for it.",
	header = r#"### continuwuity Configuration
###
### THIS FILE IS GENERATED. CHANGES/CONTRIBUTIONS IN THE REPO WILL BE
### OVERWRITTEN!
###
### You should rename this file before configuring your server. Changes to
### documentation and defaults can be contributed in source code at
### src/core/config/mod.rs. This file is generated when building.
###
### Any values pre-populated are the default values for said config option.
###
### At the minimum, you MUST edit all the config options to your environment
### that say "YOU NEED TO EDIT THIS".
###
### For more information, see:
### https://continuwuity.org/configuration.html
"#,
	ignore = "config_paths catchall"
)]
pub struct Config {
	// Paths to config file(s). Not supposed to be set manually in the config
	// file, only updated dynamically from the --config option given at runtime.
	pub config_paths: Option<Vec<PathBuf>>,

	/// The server_name is the pretty name of this server. It is used as a
	/// suffix for user and room IDs/aliases.
	///
	/// See the docs for reverse proxying and delegation:
	/// https://continuwuity.org/deploying/generic.html#setting-up-the-reverse-proxy
	///
	/// Also see the `[global.well_known]` config section at the very bottom.
	///
	/// If `client` is not set under `[global.well_known]`, the server name will
	/// be used as the base domain for user-facing links (such as password
	/// reset links) created by Continuwuity.
	///
	/// Examples of delegation:
	/// - https://continuwuity.org/.well-known/matrix/server
	/// - https://continuwuity.org/.well-known/matrix/client
	///
	/// YOU NEED TO EDIT THIS. THIS CANNOT BE CHANGED AFTER WITHOUT A DATABASE
	/// WIPE.
	///
	/// example: "continuwuity.org"
	pub server_name: OwnedServerName,

	/// The default address (IPv4 or IPv6) continuwuity will listen on.
	///
	/// If you are using Docker or a container NAT networking setup, this must
	/// be "0.0.0.0".
	///
	/// To listen on multiple addresses, specify a vector e.g. ["127.0.0.1",
	/// "::1"]
	///
	/// default: ["127.0.0.1", "::1"]
	#[serde(default = "default_address")]
	address: ListeningAddr,

	/// The port(s) continuwuity will listen on.
	///
	/// For reverse proxying, see:
	/// https://continuwuity.org/deploying/generic.html#setting-up-the-reverse-proxy
	///
	/// If you are using Docker, don't change this, you'll need to map an
	/// external port to this.
	///
	/// To listen on multiple ports, specify a vector e.g. [8080, 8448]
	///
	/// default: 8008
	#[serde(default = "default_port")]
	port: ListeningPort,

	/// display: nested
	#[serde(default)]
	pub tls: TlsConfig,

	/// The UNIX socket continuwuity will listen on.
	///
	/// continuwuity cannot listen on both an IP address and a UNIX socket. If
	/// listening on a UNIX socket, you MUST remove/comment the `address` key.
	///
	/// Remember to make sure that your reverse proxy has access to this socket
	/// file, either by adding your reverse proxy to the appropriate user group
	/// or granting world R/W permissions with `unix_socket_perms` (666
	/// minimum).
	///
	/// example: "/run/continuwuity/continuwuity.sock"
	pub unix_socket_path: Option<PathBuf>,

	/// The default permissions (in octal) to create the UNIX socket with.
	///
	/// default: 660
	#[serde(default = "default_unix_socket_perms")]
	pub unix_socket_perms: u32,

	/// This is the only directory where continuwuity will save its data,
	/// including media. Note: this was previously "/var/lib/matrix-conduit".
	///
	/// YOU NEED TO EDIT THIS, UNLESS you are running continuwuity as a
	/// `systemd` service. The service file sets it to `/var/lib/conduwuit`
	/// using an environment variable and also grants write access.
	///
	/// example: "/var/lib/conduwuit"
	pub database_path: PathBuf,

	/// continuwuity supports online database backups using RocksDB's Backup
	/// engine API. To use this, set a database backup path that continuwuity
	/// can write to.
	///
	/// If you are using systemd, you will need to add the path to
	/// ReadWritePaths in the service file, preferably via a drop-in file
	/// through `systemctl edit`.
	///
	/// For more information, see:
	/// https://continuwuity.org/maintenance.html#backups
	///
	/// example: "/opt/continuwuity-db-backups"
	pub database_backup_path: Option<PathBuf>,

	/// The amount of online RocksDB database backups to keep/retain, if using
	/// "database_backup_path", before deleting the oldest one.
	///
	/// default: 1
	#[serde(default = "default_database_backups_to_keep")]
	pub database_backups_to_keep: i16,

	/// Text which will be added to the end of the user's displayname upon
	/// registration with a space before the text. In Conduit, this was the
	/// lightning bolt emoji.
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

	/// If enabled, continuwuity will send a simple GET request periodically to
	/// `https://continuwuity.org/.well-known/continuwuity/announcements` for any new
	/// announcements or major updates. This is not an update check endpoint.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub allow_announcements_check: bool,

	/// Set this to any float value to multiply continuwuity's in-memory LRU
	/// caches with such as "auth_chain_cache_capacity".
	///
	/// May be useful if you have significant memory to spare to increase
	/// performance.
	///
	/// If you have low memory, reducing this may be viable.
	///
	/// By default, the individual caches such as "auth_chain_cache_capacity"
	/// are scaled by your CPU core count.
	///
	/// default: 1.0
	#[serde(
		default = "default_cache_capacity_modifier",
		alias = "conduit_cache_capacity_modifier"
	)]
	pub cache_capacity_modifier: f64,

	/// Set this to any float value in megabytes for continuwuity to tell the
	/// database engine that this much memory is available for database read
	/// caches.
	///
	/// May be useful if you have significant memory to spare to increase
	/// performance.
	///
	/// Similar to the individual LRU caches, this is scaled up with your CPU
	/// core count.
	///
	/// This defaults to 128.0 + (64.0 * CPU core count).
	///
	/// default: varies by system
	#[serde(default = "default_db_cache_capacity_mb")]
	pub db_cache_capacity_mb: f64,

	/// Set this to any float value in megabytes for continuwuity to tell the
	/// database engine that this much memory is available for database write
	/// caches.
	///
	/// May be useful if you have significant memory to spare to increase
	/// performance.
	///
	/// Similar to the individual LRU caches, this is scaled up with your CPU
	/// core count.
	///
	/// This defaults to 48.0 + (4.0 * CPU core count).
	///
	/// default: varies by system
	#[serde(default = "default_db_write_buffer_capacity_mb")]
	pub db_write_buffer_capacity_mb: f64,

	/// The maximum number of Persisted Data Units (PDUs) to cache.
	/// Accepts any 32-bit integer.
	///
	/// PDUs are events broadcast from one homeserver to any others that have
	/// joined the same room (identified by Room ID). They are persisted in
	/// long-term storage and record the history of messages and state
	/// for a room.
	///
	/// An example of a PDU would be a message or joining a room.
	///
	/// Setting this higher might be useful if the server has a large memory
	/// capacity and is noticeably I/O limited.
	///
	/// This defaults to 100,000 + (10,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_pdu_cache_capacity")]
	pub pdu_cache_capacity: u32,

	/// The maximum number of auth chains to cache.
	/// Accepts any 32-bit integer.
	///
	/// When determining is a user is authorized to send an event,
	/// the server will first check the cache for an auth chain.
	/// If the auth chain is not present in the cache,
	/// The server will read the auth chain from the database
	/// and add it to the cache.
	///
	/// This defaults to 100,000 + (10,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_auth_chain_cache_capacity")]
	pub auth_chain_cache_capacity: u32,

	/// Determines the cache size for eventid data references.
	/// Accepts any 32-bit integer.
	///
	/// Each matrix event can be referenced in the database via either
	/// an eventid (string) or a shorteventid (64-bit integer).
	/// This caps the capacity of cached eventids referenced
	/// by their shorteventid.
	///
	/// This defaults to 100,000 + (50,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_shorteventid_cache_capacity")]
	pub shorteventid_cache_capacity: u32,

	/// Determines the cache size for eventid data references.
	/// Accepts any 32-bit integer.
	///
	/// Each matrix event can be referenced in the database via either
	/// an eventid (string) or a shorteventid (64-bit integer).
	/// This caps the capacity of cached shorteventids referenced
	/// by their eventid.
	///
	/// This defaults to 100,000 + (25,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_eventidshort_cache_capacity")]
	pub eventidshort_cache_capacity: u32,

	/// Determines the cache size for pdu data references.
	/// Accepts any 32-bit integer.
	///
	/// This caps the capacity of cached pdus referenced
	/// by their eventid.
	///
	/// This defaults to 100,000 + (25,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_eventid_pdu_cache_capacity")]
	pub eventid_pdu_cache_capacity: u32,

	/// Determines the cache size for state key data references.
	/// Accepts any 32-bit integer.
	///
	/// State keys are used by the server to verify that a token
	/// from a third-party invite event was actually generated
	/// by the server where the room resides.
	///
	/// These state keys can be referenced in the database via either
	/// a statekey (string) or a shortstatekey (64-bit integer).
	/// This caps the capacity of cached statekeys referenced
	/// by shortstatekeys.
	///
	/// This defaults to 100,000 + (10,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_shortstatekey_cache_capacity")]
	pub shortstatekey_cache_capacity: u32,

	/// Determines the cache size for state key data references.
	/// Accepts any 32-bit integer.
	///
	/// State keys are used by the server to verify that a token
	/// from a third-party invite event was actually generated
	/// by the server where the room resides.
	///
	/// These state keys can be referenced in the database via either
	/// a statekey (string) or a shortstatekey (64-bit integer).
	/// This caps the capacity of cached shortstatekeys referenced
	/// by statekeys.
	///
	/// This defaults to 100,000 + (10,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_statekeyshort_cache_capacity")]
	pub statekeyshort_cache_capacity: u32,

	/// Determines the cache size for event_data references scoped
	/// by server_name.
	/// Accepts any 32-bit integer.
	///
	/// Event data can be referenced in the database by server name.
	/// This is useful if the server needs to clear all events associated
	/// with a particular federated server, for example.
	/// This caps the capacity of cached event_data referenced
	/// by server_name.
	///
	/// This defaults to 500,000 + (100,000 * CPU core count)
	///
	/// default: varies by system
	#[serde(default = "default_servernameevent_data_cache_capacity")]
	pub servernameevent_data_cache_capacity: u32,

	/// Determines the cache size for room states.
	/// Accepts any 32-bit integer.
	///
	/// To ensure data integrity of room events across asynchronous
	/// requests from federated servers, Matrix tracks the state
	/// of a room using a statehash and the changes since the
	/// previous (parent) statehash.
	/// This caps the capacity of cached room state data.
	///
	/// This defaults to 100 * CPU core count.
	///
	/// default: varies by system
	#[serde(default = "default_stateinfo_cache_capacity")]
	pub stateinfo_cache_capacity: u32,

	/// DNS servers to use instead of system defaults. Does NOT accept IP:Port
	/// pairs, only plain IPs. IPv6 addresses should be without brackets.
	///
	/// Uses system configuration (/etc/resolv.conf) if empty.
	///
	/// default: []
	#[serde(default)]
	pub dns_servers: Vec<String>,

	/// Maximum entries stored in DNS memory-cache. The size of an entry may
	/// vary so please take care if raising this value excessively. Only
	/// decrease this when using an external DNS cache. Please note that
	/// systemd-resolved does *not* count as an external cache, even when
	/// configured to do so.
	///
	/// default: 32768
	#[serde(default = "default_dns_cache_entries")]
	pub dns_cache_entries: u32,

	/// Minimum time-to-live in seconds for entries in the DNS cache. The
	/// default may appear high to most administrators; this is by design as the
	/// majority of NXDOMAINs are correct for a long time (e.g. the server is no
	/// longer running Matrix). Only decrease this if you are using an external
	/// DNS cache.
	///
	/// default: 10800
	#[serde(default = "default_dns_min_ttl")]
	pub dns_min_ttl: u64,

	/// Minimum time-to-live in seconds for NXDOMAIN entries in the DNS cache.
	/// This value is critical for the server to federate efficiently.
	/// NXDOMAIN's are assumed to not be returning to the federation and
	/// aggressively cached rather than constantly rechecked.
	///
	/// Defaults to 3 days as these are *very rarely* false negatives.
	///
	/// default: 259200
	#[serde(default = "default_dns_min_ttl_nxdomain")]
	pub dns_min_ttl_nxdomain: u64,

	/// Number of DNS nameserver retries after a timeout or error.
	///
	/// default: 10
	#[serde(default = "default_dns_attempts")]
	pub dns_attempts: u16,

	/// The number of seconds to wait for a reply to a DNS query. Please note
	/// that recursive queries can take up to several seconds for some domains,
	/// so this value should not be too low, especially on slower hardware or
	/// resolvers.
	///
	/// default: 10
	#[serde(default = "default_dns_timeout")]
	pub dns_timeout: u64,

	/// Fallback to TCP on DNS errors. Set this to false if unsupported by
	/// nameserver.
	#[serde(default = "true_fn")]
	pub dns_tcp_fallback: bool,

	/// Enable to query all nameservers until the domain is found. Referred to
	/// as "trust_negative_responses" in hickory_resolver. This can avoid
	/// useless DNS queries if the first nameserver responds with NXDOMAIN or
	/// an empty NOERROR response.
	#[serde(default = "true_fn")]
	pub query_all_nameservers: bool,

	/// Enable using *only* TCP for querying your specified nameservers instead
	/// of UDP.
	///
	/// If you are running continuwuity in a container environment, this config
	/// option may need to be enabled. For more details, see:
	/// https://continuwuity.org/troubleshooting.html#potential-dns-issues-when-using-docker
	#[serde(default)]
	pub query_over_tcp_only: bool,

	/// DNS A/AAAA record lookup strategy
	///
	/// Takes a number of one of the following options:
	/// 1 - Ipv4Only (Only query for A records, no AAAA/IPv6)
	///
	/// 2 - Ipv6Only (Only query for AAAA records, no A/IPv4)
	///
	/// 3 - Ipv4AndIpv6 (Query for A and AAAA records in parallel, uses whatever
	/// returns a successful response first)
	///
	/// 4 - Ipv6thenIpv4 (Query for AAAA record, if that fails then query the A
	/// record)
	///
	/// 5 - Ipv4thenIpv6 (Query for A record, if that fails then query the AAAA
	/// record)
	///
	/// If you don't have IPv6 networking, then for better DNS performance it
	/// may be suitable to set this to Ipv4Only (1) as you will never ever use
	/// the AAAA record contents even if the AAAA record is successful instead
	/// of the A record.
	///
	/// default: 5
	#[serde(default = "default_ip_lookup_strategy")]
	pub ip_lookup_strategy: u8,

	/// DEPRECATED: The preferred source to use for getting the real client IP.
	///
	/// Takes any of the following options:
	///
	/// "cf_connecting_ip" - `Cf-Connecting-Ip` header
	/// "cloudfront_viewer_address" - `CloudFront-Viewer-Address` header
	/// "fly_client_ip" - `Fly-Client-IP` header
	/// "x_forwarded_for" - rightmost value of the `X-Forwarded-For` header
	/// "true_client_ip" - `True-Client-Ip` header
	/// "x_envoy_external_address" - `X-Envoy-External-Address` header
	/// "x_real_ip" - `X-Real-Ip` header
	/// "direct" - the directly connected IP address (fallback for other
	/// options)
	///
	/// Only set this if you are certain only your reverse proxy
	/// will send the expected header. There is no "is the connecting IP allowed
	/// to set this header" check; if the header selected is present, it is
	/// used.
	///
	/// Ignored if `accepted_ip_sources` is set. `accepted_ip_sources` is
	/// the preferred alternative.
	///
	/// If not set, `direct` is used. Additionally, `direct` is used
	/// as a fallback if the chosen header is not found.
	#[serde(default)]
	pub request_ip_source: Option<String>,

	/// The accepted source(s) for the real client IP.
	///
	/// Takes any combination of the following options:
	///
	/// "cf_connecting_ip" - `Cf-Connecting-Ip` header
	/// "cloudfront_viewer_address" - `CloudFront-Viewer-Address` header
	/// "fly_client_ip" - `Fly-Client-IP` header
	/// "x_forwarded_for" - rightmost value of the `X-Forwarded-For` header
	/// "true_client_ip" - `True-Client-Ip` header
	/// "x_envoy_external_address" - `X-Envoy-External-Address` header
	/// "x_real_ip" - `X-Real-Ip` header
	/// "direct" - the directly connected IP address
	///
	/// Only set this if you are certain only your reverse proxy
	/// will send the expected header. There is no "is the connecting IP allowed
	/// to set this header" check; if the header selected is present, it is
	/// used.
	///
	/// One of the configured sources must be available or the request is
	/// rejected. If you want a fallback (including `direct`!), you have to
	/// configure it. Priority is based on configuration order.
	///
	/// If not set, `request_ip_source` configuration is used.
	///
	/// default: []
	#[serde(default)]
	pub accepted_ip_sources: Vec<String>,

	/// Max request size for file uploads in bytes. Defaults to 20MB.
	/// Also limits incoming federated media.
	///
	/// default: 20971520
	#[serde(default = "default_max_request_size")]
	pub max_request_size: usize,

	/// Maximum number of prev_events the server will request from
	/// other servers.
	///
	/// When requesting room events from another server, this server will
	/// specify a maximum prev_events for the other server to return in its
	/// response. This can be used for things like backfilling room data and
	/// getting missing events.
	///
	/// default: 1024
	#[serde(default = "default_max_fetch_prev_events")]
	pub max_fetch_prev_events: u16,

	/// How many incoming federation transactions the server is willing to be
	/// processing at any given time before it becomes overloaded and starts
	/// rejecting further transactions until some slots become available.
	///
	/// Setting this value too low or too high may result in unstable
	/// federation, and setting it too high may cause runaway resource usage.
	///
	/// default: 150
	#[serde(default = "default_max_concurrent_inbound_transactions")]
	pub max_concurrent_inbound_transactions: usize,

	/// Maximum number of federation PDUs queued while completing a remote join.
	///
	/// default: 50
	#[serde(default = "default_remote_join_pdu_queue_capacity")]
	pub remote_join_pdu_queue_capacity: usize,

	/// Maximum age (in seconds) for cached federation transaction responses.
	/// Entries older than this will be removed during cleanup.
	///
	/// default: 7200 (2 hours)
	#[serde(default = "default_transaction_id_cache_max_age_secs")]
	pub transaction_id_cache_max_age_secs: u64,

	/// Maximum number of cached federation transaction responses.
	/// When the cache exceeds this limit, older entries will be removed.
	///
	/// default: 8192
	#[serde(default = "default_transaction_id_cache_max_entries")]
	pub transaction_id_cache_max_entries: usize,

	/// Default/base connection timeout (seconds). This is used only by URL
	/// previews and update/news endpoint checks.
	///
	/// default: 10
	#[serde(default = "default_request_conn_timeout")]
	pub request_conn_timeout: u64,

	/// Default/base request timeout (seconds). The time waiting to receive more
	/// data from another server. This is used only by URL previews,
	/// update/news, and misc endpoint checks.
	///
	/// default: 35
	#[serde(default = "default_request_timeout")]
	pub request_timeout: u64,

	/// Default/base request total timeout (seconds). The time limit for a whole
	/// request. This is set very high to not cancel healthy requests while
	/// serving as a backstop. This is used only by URL previews and update/news
	/// endpoint checks.
	///
	/// default: 320
	#[serde(default = "default_request_total_timeout")]
	pub request_total_timeout: u64,

	/// Default/base idle connection pool timeout (seconds). This is used only
	/// by URL previews and update/news endpoint checks.
	///
	/// default: 5
	#[serde(default = "default_request_idle_timeout")]
	pub request_idle_timeout: u64,

	/// Default/base max idle connections per host. This is used only by URL
	/// previews and update/news endpoint checks. Defaults to 1 as generally the
	/// same open connection can be re-used.
	///
	/// default: 1
	#[serde(default = "default_request_idle_per_host")]
	pub request_idle_per_host: u16,

	/// Federation well-known resolution connection timeout (seconds).
	///
	/// default: 6
	#[serde(default = "default_well_known_conn_timeout")]
	pub well_known_conn_timeout: u64,

	/// Federation HTTP well-known resolution request timeout (seconds).
	///
	/// default: 10
	#[serde(default = "default_well_known_timeout")]
	pub well_known_timeout: u64,

	/// Federation client connection timeout (seconds). You should not set this
	/// to high values, as dead homeservers can significantly slow down
	/// federation, specifically key retrieval, which will take roughly the
	/// amount of time you configure here given that a homeserver doesn't
	/// respond. This will cause most clients to time out /keys/query, causing
	/// E2EE and device verification to fail.
	///
	/// default: 10
	#[serde(default = "default_federation_conn_timeout")]
	pub federation_conn_timeout: u64,

	/// Federation client request timeout (seconds). You most definitely want
	/// this to be high to account for extremely large room joins, slow
	/// homeservers, your own resources etc.
	///
	/// Joins have 6x the timeout.
	///
	/// default: 60
	#[serde(default = "default_federation_timeout")]
	pub federation_timeout: u64,

	/// Policy server request timeout (seconds). Generally policy
	/// servers should respond near instantly, however may slow down under
	/// load. If a policy server doesn't respond in a short amount of time, the
	/// room it is configured in may become unusable if this limit is set too
	/// high. 30 seconds is a good default, however lower values may be
	/// acceptable if temporary send failures are an okay trade-off.
	///
	///
	/// About policy servers: https://matrix.org/blog/2025/04/introducing-policy-servers/
	/// (Stabilized in Matrix v1.18)
	///
	/// default: 30
	#[serde(default = "default_policy_server_request_timeout")]
	pub policy_server_request_timeout: u64,

	/// Federation client idle connection pool timeout (seconds).
	///
	/// default: 25
	#[serde(default = "default_federation_idle_timeout")]
	pub federation_idle_timeout: u64,

	/// Federation client max idle connections per host. Defaults to 1 as
	/// generally the same open connection can be re-used.
	///
	/// default: 1
	#[serde(default = "default_federation_idle_per_host")]
	pub federation_idle_per_host: u16,

	/// Federation sender request timeout (seconds). The time it takes for the
	/// remote server to process sent transactions can take a while.
	///
	/// default: 180
	#[serde(default = "default_sender_timeout")]
	pub sender_timeout: u64,

	/// Federation sender idle connection pool timeout (seconds).
	///
	/// default: 180
	#[serde(default = "default_sender_idle_timeout")]
	pub sender_idle_timeout: u64,

	/// Federation sender retry backoff base (seconds).
	///
	/// This period will be doubled for each failed federation request until
	/// either the remote server becomes healthy, or the value is clamped to
	/// `sender_retry_backoff_limit`.
	///
	/// default: 10
	#[serde(default = "default_sender_retry_backoff_base")]
	pub sender_retry_backoff_base: u64,

	/// Federation sender retry backoff limit (seconds).
	///
	/// Defaults to one week. Requests will never stop being retried if their
	/// backoff period exceeds this value, however the maximum amount of time
	/// between each request will instead be clamped at this value.
	///
	/// The backoff period is reset if a successful request is made, or
	/// continuwuity receives a request from the server that is being backed off
	/// from.
	///
	/// It is not recommended to lower this value below 48 hours or above
	/// 1 year.
	///
	/// default: 604800
	#[serde(default = "default_sender_retry_backoff_limit")]
	pub sender_retry_backoff_limit: u64,

	/// Appservice URL request connection timeout. Defaults to 35 seconds as
	/// generally appservices are hosted within the same network.
	///
	/// default: 35
	#[serde(default = "default_appservice_timeout")]
	pub appservice_timeout: u64,

	/// Appservice URL idle connection pool timeout (seconds).
	///
	/// default: 300
	#[serde(default = "default_appservice_idle_timeout")]
	pub appservice_idle_timeout: u64,

	/// Notification gateway pusher request connection timeout (seconds).
	///
	/// default: 15
	#[serde(default = "default_pusher_conn_timeout")]
	pub pusher_conn_timeout: u64,

	/// Notification gateway pusher total request timeout (seconds).
	///
	/// default: 60
	#[serde(default = "default_pusher_timeout")]
	pub pusher_timeout: u64,

	/// Notification gateway pusher idle connection pool timeout (seconds).
	///
	/// default: 15
	#[serde(default = "default_pusher_idle_timeout")]
	pub pusher_idle_timeout: u64,

	/// Maximum time to receive a request from a client (seconds).
	///
	/// default: 75
	#[serde(default = "default_client_receive_timeout")]
	pub client_receive_timeout: u64,

	/// Maximum time to process a request received from a client (seconds).
	///
	/// default: 180
	#[serde(default = "default_client_request_timeout")]
	pub client_request_timeout: u64,

	/// Maximum time to transmit a response to a client (seconds)
	///
	/// default: 120
	#[serde(default = "default_client_response_timeout")]
	pub client_response_timeout: u64,

	/// Grace period for clean shutdown of client requests (seconds).
	///
	/// default: 10
	#[serde(default = "default_client_shutdown_timeout")]
	pub client_shutdown_timeout: u64,

	/// Grace period for clean shutdown of federation requests (seconds).
	///
	/// default: 5
	#[serde(default = "default_sender_shutdown_timeout")]
	pub sender_shutdown_timeout: u64,

	/// Maximum number of requests per minute that unauthenticated clients
	/// may make to ratelimited client-server API routes. This ratelimit is
	/// global across all endpoints for each IP.
	///
	/// default: 30
	#[serde(default = "default_unauthenticated_request_ratelimit")]
	pub unauthenticated_request_ratelimit: PerMinuteRatelimiter<IpAddr>,

	/// Enables registration. If set to false, no users can register new
	/// accounts on this server.
	///
	/// If set to true without any additional configuration, users can only
	/// register with an admin-issued token.
	///
	/// See https://continuwuity.org/authentication/internal#registration for more
	/// details on the available registration modes.
	#[serde(default = "true_fn")]
	pub allow_registration: bool,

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
	#[serde(default)]
	pub suspend_on_register: bool,

	/// Note: This setting only works if continuwuity was compiled from source
	/// with the "openreg" compile-time feature. It is only intended to be used
	/// as a debugging tool for development purposes.
	///
	/// IMPORTANT NOTE: Enabling this setting allows ANYONE to register an
	/// account without any form of challenge, such as email, captcha or a
	/// token. This makes your server **extremely** vulnerable to abuse, as it
	/// allows scripted bots and other malicious actors to sign up en masse and
	/// conduct attacks using your infrastructure.
	///
	/// DO NOT ENABLE THIS SETTING ANYWHERE IN YOUR PRODUCTION SERVER. Using
	/// this in combination with `suspend_on_register` set to true is **not** an
	/// alternative, as suspended accounts can still propagate some abuse.
	///
	/// display: hidden
	#[serde(default)]
	pub yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse: bool,

	/// A static registration token that new users will have to provide when
	/// creating an account. This token does not supersede tokens from other
	/// sources, such as the `!admin token` command or the
	/// `registration_token_file` configuration option.
	///
	/// example: "o&^uCtes4HPf0Vu@F20jQeeWE7"
	///
	/// display: sensitive
	pub registration_token: Option<String>,

	/// A path to a file containing static registration tokens, one per line.
	/// Tokens in this file do not supersede tokens from other sources, such as
	/// the `!admin token` command or the `registration_token` configuration
	/// option.
	///
	/// The file will be read once, when Continuwuity starts. It is not
	/// currently reread when the server configuration is reloaded. If the file
	/// cannot be read, Continuwuity will fail to start.
	pub registration_token_file: Option<PathBuf>,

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
	pub recaptcha_site_key: Option<String>,

	/// The private site key for reCaptcha.
	/// If this is omitted, captcha registration will not work,
	/// even if `recaptcha_site_key` is set.
	pub recaptcha_private_site_key: Option<String>,

	/// display: nested
	#[serde(default)]
	pub registration_terms: RegistrationTerms,

	/// display: nested
	#[serde(default)]
	pub oauth: OauthConfig,

	/// Controls whether users are allowed to deactivate their own accounts
	/// through the account management panel or their Matrix clients. Server
	/// admins can always deactivate users using the relevant admin commands.
	///
	/// Note that, in some jurisdictions, you may be legally required to honor
	/// users who request to deactivate their accounts if you set this option
	/// to `false`.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub allow_deactivation: bool,

	/// Controls whether encrypted rooms and events are allowed.
	#[serde(default = "true_fn")]
	pub allow_encryption: bool,

	/// Controls whether federation is allowed or not. It is not recommended to
	/// disable this after the fact due to potential federation breakage.
	#[serde(default = "true_fn")]
	pub allow_federation: bool,

	/// Controls the maximum number of backlogged event jobs that a single room
	/// worker can have at any given time. You should only change this if you
	/// know your queue is a problem.
	///
	/// default: 1024
	///
	/// display: hidden
	#[serde(default = "default_max_room_worker_backpressure")]
	pub max_room_worker_backpressure: usize,

	/// Controls the maximum lifetime of a room worker in seconds.
	/// After this number of seconds of inactivity, a room worker will destroy
	/// itself.
	///
	/// default: 300
	///
	/// display: hidden
	#[serde(default = "default_max_room_worker_lifetime")]
	pub max_room_worker_lifetime: u64,

	/// Allows federation requests to be made to itself
	///
	/// This isn't intended and is very likely a bug if federation requests are
	/// being sent to yourself. This currently mainly exists for development
	/// purposes.
	#[serde(default)]
	pub federation_loopback: bool,

	/// Always calls /forget on behalf of the user if leaving a room. This is a
	/// part of MSC4267 "Automatically forgetting rooms on leave"
	#[serde(default)]
	pub forget_forced_upon_leave: bool,

	/// The maximum delay in milliseconds for delayed events (MSC4140). Setting
	/// this or `delayed_events_max_scheduled` to 0 disables delayed events.
	///
	/// default: 604800000
	#[serde(default = "default_delayed_events_max_delay_ms")]
	pub delayed_events_max_delay_ms: u64,

	/// The maximum number of delayed events each user can have scheduled at
	/// once. Setting this or `delayed_events_max_delay_ms` to 0 disables
	/// delayed events.
	///
	/// default: 100
	#[serde(default = "default_delayed_events_max_scheduled")]
	pub delayed_events_max_scheduled: u64,

	/// Set this to true to require authentication when looking up user profiles
	/// through this server.
	///
	/// By default this is false, allowing tools such as matrix.to to access
	/// profiles of users on this server and on other servers.
	/// Setting this to true will block those tools, and may block automated
	/// crawlers from scraping users' profiles, although it will not block
	/// other homeservers from accessing users' profiles.
	///
	/// default: false
	#[serde(default)]
	pub require_auth_for_profile_requests: bool,

	/// Set this to true to require authentication to create a rendezvous
	/// session. Rendezvous sessions are used for QR code login.
	///
	/// For QR code login, the device that shows the QR code is the one that
	/// creates the rendezvous session. Therefore, this must be false to let
	/// a logged-out device show a QR code.
	///
	/// By default this is false to allow logged-out desktop devices (which may
	/// not have a camera) to show a QR code. Setting this to true will
	/// require logged-out devices to scan the QR code instead.
	///
	/// default: false
	#[serde(default)]
	pub require_auth_for_rendezvous: bool,

	/// Set this to true to allow your server's public room directory to be
	/// federated. Set this to false to protect against /publicRooms spiders,
	/// but will forbid external users from viewing your server's public room
	/// directory. If federation is disabled entirely (`allow_federation`), this
	/// is inherently false.
	#[serde(default)]
	pub allow_public_room_directory_over_federation: bool,

	/// Set this to true to lock down your server's public room directory and
	/// only allow admins to publish rooms to the room directory. Unpublishing
	/// is still allowed by all users with this enabled.
	#[serde(default)]
	pub lockdown_public_room_directory: bool,

	/// Set this to true to allow federating device display names / allow
	/// external users to see your device display name. If federation is
	/// disabled entirely (`allow_federation`), this is inherently false. For
	/// privacy reasons, this is best left disabled.
	#[serde(default)]
	pub allow_device_name_federation: bool,

	/// Config option to allow or disallow incoming federation requests that
	/// obtain the profiles of our local users from
	/// `/_matrix/federation/v1/query/profile`
	///
	/// Increases privacy of your local user's such as display names, but some
	/// remote users may get a false "this user does not exist" error when they
	/// try to invite you to a DM or room. Also can protect against profile
	/// spiders.
	///
	/// This is inherently false if `allow_federation` is disabled
	#[serde(default = "true_fn", alias = "allow_profile_lookup_federation_requests")]
	pub allow_inbound_profile_lookup_federation_requests: bool,

	/// Allow standard users to create rooms. Appservices and admins are always
	/// allowed to create rooms
	#[serde(default = "true_fn")]
	pub allow_room_creation: bool,

	/// Set to false to disable users from joining or creating room versions
	/// that aren't officially supported by continuwuity.
	///
	/// continuwuity officially supports room versions 6 - 12.
	///
	/// continuwuity has slightly experimental (though works fine in practice)
	/// support for versions 3 - 5.
	#[serde(default = "true_fn")]
	pub allow_unstable_room_versions: bool,

	/// Default room version continuwuity will create rooms with.
	/// Note that this has to be a string since the room version is a string
	/// rather than an integer. Forgetting the quotes will make the server fail
	/// to start!
	///
	/// Per spec, room version "12" is the default.
	///
	/// default: "12"
	#[serde(default = "default_default_room_version")]
	pub default_room_version: RoomVersionId,

	/// A default allow value for the Access Control List when creating a room.
	///
	/// If a list is provided, new rooms will be created with
	/// a m.room.server_acl event. Only servers which match one of the patterns
	/// in the list will be permitted to participate in the room.
	///
	/// ACLs in existing rooms will not be updated automatically. This is not
	/// a substitute for moderation bots.
	pub default_room_acl_allow: Option<Vec<String>>,

	/// A default deny value for the Access Control List when creating a room.
	///
	/// If a list is provided, new rooms will be created with
	/// a m.room.server_acl event. Servers which match one of the patterns
	/// in the list will be NOT permitted to participate in the room.
	///
	/// This config cannot be used if the default_room_acl_allow config is used.
	///
	/// ACLs in existing rooms will not be updated automatically. This is not
	/// a substitute for moderation bots.
	pub default_room_acl_deny: Option<Vec<String>>,

	/// The number of forward extremities to tolerate in a room before
	/// attempting to manually squash them with a "dummy event". Setting this
	/// above 20 will hinder its efficacy, and setting it below 5 will cause
	/// more dummy events to be sent than necessary (which increases federation
	/// traffic).
	///
	/// default: 10
	#[serde(default = "default_extremity_threshold")]
	pub dummy_event_threshold: u8,

	/// display: nested
	#[serde(default)]
	pub well_known: WellKnownConfig,

	/// display: nested
	pub smtp: Option<SmtpConfig>,

	/// Enable OpenTelemetry OTLP tracing export. This replaces the deprecated
	/// Jaeger exporter. Traces will be sent via OTLP to a collector (such as
	/// Jaeger) that supports the OpenTelemetry Protocol.
	///
	/// Configure your OTLP endpoint using the OTEL_EXPORTER_OTLP_ENDPOINT
	/// environment variable, or OTEL_EXPORTER_OTLP_TRACES_ENDPOINT (defaults to http://localhost:4318), and OTEL_EXPORTER_OTLP_PROTOCOL for the protocol.
	#[serde(default, alias = "allow_jaeger")]
	pub allow_otlp: bool,

	/// Filter for OTLP tracing spans. This controls which spans are exported
	/// to the OTLP collector.
	///
	/// default: "info"
	#[serde(default = "default_otlp_filter", alias = "jaeger_filter")]
	pub otlp_filter: String,

	/// Enable OpenTelemetry OTLP metrics export. Configure your OTLP endpoint
	/// and protocol using standard OpenTelemetry environment variables
	/// (such as OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_EXPORTER_OTLP_PROTOCOL and
	/// OTEL_EXPORTER_OTLP_METRICS_PROTOCOL).
	///
	/// The export interval can be changed with the
	/// OTEL_METRIC_EXPORT_INTERVAL environment variable (milliseconds,
	/// defaults to 60000).
	#[serde(default)]
	pub allow_otlp_metrics: bool,

	/// Enable the Prometheus metrics endpoint at `/_continuwuity/metrics`.
	///
	/// The endpoint is served on the same listener as the rest of the server.
	/// Set `prometheus_metrics_token` or restrict access at your reverse proxy
	/// to avoid exposing it publicly.
	#[serde(default)]
	pub allow_prometheus_metrics: bool,

	/// Bearer token required to scrape the Prometheus metrics endpoint. When
	/// set, requests must include an `Authorization: Bearer <token>` header.
	///
	/// display: sensitive
	pub prometheus_metrics_token: Option<String>,

	/// If the 'perf_measurements' compile-time feature is enabled, enables
	/// collecting folded stack trace profile of tracing spans using
	/// tracing_flame. The resulting profile can be visualized with inferno[1],
	/// speedscope[2], or a number of other tools.
	///
	/// [1]: https://github.com/jonhoo/inferno
	/// [2]: www.speedscope.app
	///
	/// default: false
	#[serde(default)]
	pub tracing_flame: bool,

	/// Which log level tracing_flame will trace.
	///
	/// See "tracing_flame" for more details.
	///
	/// default: "info"
	#[serde(default = "default_tracing_flame_filter")]
	pub tracing_flame_filter: String,

	/// The output path for tracing_flame data.
	///
	/// See "tracing_flame" for more details.
	///
	/// default: "./tracing.folded"
	#[serde(default = "default_tracing_flame_output_path")]
	pub tracing_flame_output_path: String,

	#[cfg(not(doctest))]
	/// Examples:
	///
	/// - No proxy (default):
	///
	///       proxy = "none"
	///
	/// - For global proxy, create the section at the bottom of this file:
	///
	///       [global.proxy]
	///       global = { url = "socks5h://localhost:9050" }
	///
	/// - To proxy some domains:
	///
	///       [global.proxy]
	///       [[global.proxy.by_domain]]
	///       url = "socks5h://localhost:9050"
	///       include = ["*.onion", "matrix.myspecial.onion"]
	///       exclude = ["*.myspecial.onion"]
	///
	/// Include vs. Exclude:
	///
	/// - If include is an empty list, it is assumed to be `["*"]`.
	///
	/// - If a domain matches both the exclude and include list, the proxy will
	///   only be used if it was included because of a more specific rule than
	///   it was excluded. In the above example, the proxy would be used for
	///   `ordinary.onion`, `matrix.myspecial.onion`, but not
	///   `hello.myspecial.onion`.
	///
	/// default: "none"
	#[serde(default)]
	pub proxy: ProxyConfig,

	/// Servers listed here will be used to gather public keys of other servers
	/// (trusted key notary servers), as well as serve as trusted servers for
	/// other operations like backfill and event fetching.
	///
	/// example: ["continuwuity.org", "matrix.org"]
	///
	/// It is possible to restrict which signing keys trusted servers are
	/// allowed to sign responses with. Without configuring this, all responses
	/// from trusted servers will be implicitly trusted, which is fine for most
	/// users. Strict verification is only necessary if TLS interception is part
	/// of your threat model. Even without strict verification, signatures from
	/// the originating server must be valid, regardless of whether the trusted
	/// server's is valid or not.
	///
	/// To enable strict validation, you need to pass a TOML table containing
	/// the trusted server name, and any public keys (not key IDs!) that you
	/// expect to sign responses. You can fetch the current public keys a remote
	/// server uses with `!admin federation get-signing-keys <server name>`.
	/// Only add public keys that aren't expired, and make sure to remove any
	/// that expire at a later date!
	///
	/// Example:
	/// ```ignore
	/// trusted_servers = [{server_name = "starstruck.systems", verify_keys=["Z+WZUaLLgkclXn1iQVzYIiJMjMEyltxg5LG8Dndu34A"]}]
	/// ```
	///
	/// You can also mix-and-match strict verification and lax verification
	/// trusted servers:
	///
	/// ```ignore
	/// trusted_servers = [
	/// 	{server_name = "starstruck.systems", verify_keys=["Z+WZUaLLgkclXn1iQVzYIiJMjMEyltxg5LG8Dndu34A"]},
	/// 	"matrix.org"
	/// ]
	/// ```
	///
	/// Trusted servers are queried in parallel, so order does not matter. You
	/// should not have more than five entries. You can set this value to an
	/// empty list (`[]`) to operate without trusted server assistance, but this
	/// is discouraged for performance and reliability reasons.
	///
	/// default: ["continuwuity.org", "continuwuity.rocks", "matrix.org"]
	#[serde(default = "default_trusted_servers")]
	pub trusted_servers: Vec<TrustedServer>,

	/// Whether to prioritise trusted server lookups over origin server lookups.
	///
	/// By default, both notaries and origin servers are queried in parallel,
	/// and handled on a first-come-first-serve basis, meaning the server always
	/// uses the fastest response(s).
	///
	/// If you wish to prioritise handling responses from trusted servers
	/// *before* handling responses from origin servers, set this to true.
	#[serde(default)]
	pub query_trusted_key_servers_first: bool,

	/// Any old signing keys that were used to sign events using this server
	/// name.
	///
	/// You do not need to populate this unless you previously used a different
	/// server software with the same server_name configured, and then have
	/// migrated to continuwuity.
	///
	/// The expiry timestamp should be as exact as you can get it, as making it
	/// too old may inadvertently invalidate historical events sent by your
	/// server, and potentially make it impossible for you to use some rooms as
	/// a result. If your key was compromised, and you set the expiry timestamp
	/// too late, some forged events may continue to be allowed.
	///
	/// If not configured, continuwuity will discover its own historical keys
	/// through trusted servers. For improved security, you can set this to an
	/// empty map ({}) to disable this behaviour, if you know you have no old
	/// signing keys.
	///
	/// Example:
	/// {"ed25519:1"={expired_ts=1790506890859,key="d29vZndvb2Z3b29md29vZg"}}
	///
	/// Alternatively, you could use the following format for each key:
	/// [global.old_verify_keys."ed25519:1"]
	/// expired_ts=1790506890859
	/// key="d29vZndvb2Z3b29md29vZg"
	///
	/// The map key should be the key ID, expired_ts should be unix
	/// milliseconds, and the actual key value should be the unpadded base64
	/// representation of the public key component of the expired signing key.
	///
	/// default:
	#[serde(default)]
	pub old_verify_keys: Option<BTreeMap<OwnedServerSigningKeyId, OldVerifyKey>>,

	/// Max log level for continuwuity. Allows debug, info, warn, or error.
	///
	/// See also:
	/// https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#directives
	///
	/// **Caveat**:
	/// For release builds, the tracing crate is configured to only implement
	/// levels higher than error to avoid unnecessary overhead in the compiled
	/// binary from trace macros. For debug builds, this restriction is not
	/// applied.
	///
	/// default: "info"
	#[serde(default = "default_log")]
	pub log: String,

	/// Output logs with ANSI colours.
	#[serde(default = "true_fn", alias = "log_colours")]
	pub log_colors: bool,

	/// Configures the span events which will be outputted with the log.
	///
	/// default: "none"
	#[serde(default = "default_log_span_events")]
	pub log_span_events: String,

	/// Configures whether CONTINUWUITY_LOG EnvFilter matches values using
	/// regular expressions. See the tracing_subscriber documentation on
	/// Directives.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub log_filter_regex: bool,

	/// Toggles the display of ThreadId in tracing log output.
	///
	/// default: false
	#[serde(default)]
	pub log_thread_ids: bool,

	/// Enable journald logging on Unix platforms
	///
	/// When enabled, log output will be sent to the systemd journal
	/// This is only supported on Unix platforms
	///
	/// default: false
	#[cfg(target_family = "unix")]
	#[serde(default)]
	pub log_to_journald: bool,

	/// The syslog identifier to use with journald logging
	///
	/// Only used when journald logging is enabled
	///
	/// Defaults to the binary name
	#[cfg(target_family = "unix")]
	pub journald_identifier: Option<String>,

	/// OpenID token expiration/TTL in seconds.
	///
	/// These are the OpenID tokens that are primarily used for Matrix account
	/// integrations (e.g. Vector Integrations in Element), *not* OIDC/OpenID
	/// Connect/etc.
	///
	/// default: 3600
	#[serde(default = "default_openid_token_ttl")]
	pub openid_token_ttl: u64,

	/// Allow an existing session to mint a login token for another client.
	/// This requires interactive authentication, but has security ramifications
	/// as a malicious client could use the mechanism to spawn more than one
	/// session.
	/// Enabled by default.
	#[serde(default = "true_fn")]
	pub login_via_existing_session: bool,

	/// Login token expiration/TTL in milliseconds.
	///
	/// These are short-lived tokens for the m.login.token endpoint.
	/// This is used to allow existing sessions to create new sessions.
	/// see login_via_existing_session.
	///
	/// default: 120000
	#[serde(default = "default_login_token_ttl")]
	pub login_token_ttl: u64,

	/// Static TURN username to provide the client if not using a shared secret
	/// ("turn_secret"), It is recommended to use a shared secret over static
	/// credentials.
	#[serde(default)]
	pub turn_username: String,

	/// Static TURN password to provide the client if not using a shared secret
	/// ("turn_secret"). It is recommended to use a shared secret over static
	/// credentials.
	///
	/// display: sensitive
	#[serde(default)]
	pub turn_password: String,

	/// Vector list of TURN URIs/servers to use.
	///
	/// Replace "example.turn.uri" with your TURN domain, such as the coturn
	/// "realm" config option. If using TURN over TLS, replace the URI prefix
	/// "turn:" with "turns:".
	///
	/// example: ["turn:example.turn.uri?transport=udp",
	/// "turn:example.turn.uri?transport=tcp"]
	///
	/// default: []
	#[serde(default)]
	pub turn_uris: Vec<String>,

	/// TURN secret to use for generating the HMAC-SHA1 hash apart of username
	/// and password generation.
	///
	/// This is more secure, but if needed you can use traditional static
	/// username/password credentials.
	///
	/// display: sensitive
	#[serde(default)]
	pub turn_secret: String,

	/// TURN secret to use that's read from the file path specified.
	///
	/// This takes priority over "turn_secret" first, and falls back to
	/// "turn_secret" if invalid or failed to open.
	///
	/// example: "/etc/continuwuity/.turn_secret"
	pub turn_secret_file: Option<PathBuf>,

	/// TURN TTL, in seconds.
	///
	/// default: 86400
	#[serde(default = "default_turn_ttl")]
	pub turn_ttl: u64,

	/// List/vector of room IDs or room aliases that continuwuity will make
	/// newly registered users join. The rooms specified must be rooms that you
	/// have joined at least once on the server, and must be public.
	///
	/// example: ["#continuwuity:continuwuity.org",
	/// "!main-1:continuwuity.org"]
	///
	/// default: []
	#[serde(default = "Vec::new")]
	pub auto_join_rooms: Vec<OwnedRoomOrAliasId>,

	/// Config option to automatically deactivate the account of any user who
	/// attempts to join a:
	/// - banned room
	/// - forbidden room alias
	/// - room alias or ID with a forbidden server name
	///
	/// This may be useful if all your banned lists consist of toxic rooms or
	/// servers that no good faith user would ever attempt to join, and
	/// to automatically remediate the problem without any admin user
	/// intervention.
	///
	/// This will also make the user leave all rooms. Federation (e.g. remote
	/// room invites) are ignored here.
	///
	/// Defaults to false as rooms can be banned for non-moderation-related
	/// reasons and this performs a full user deactivation.
	#[serde(default)]
	pub auto_deactivate_banned_room_attempts: bool,

	/// RocksDB log level. This is not the same as continuwuity's log level.
	/// This is the log level for the RocksDB engine/library which show up in
	/// your database folder/path as `LOG` files. continuwuity will log RocksDB
	/// errors as normal through tracing or panics if severe for safety.
	///
	/// default: "error"
	#[serde(default = "default_rocksdb_log_level")]
	pub rocksdb_log_level: String,

	/// Whether to output RocksDB errors to stderr.
	///
	/// default: false
	#[serde(default)]
	pub rocksdb_log_stderr: bool,

	/// Max RocksDB `LOG` file size before rotating in bytes. Defaults to 4MB in
	/// bytes.
	///
	/// default: 4194304
	#[serde(default = "default_rocksdb_max_log_file_size")]
	pub rocksdb_max_log_file_size: usize,

	/// Time in seconds before RocksDB will forcibly rotate logs.
	///
	/// default: 0
	#[serde(default = "default_rocksdb_log_time_to_roll")]
	pub rocksdb_log_time_to_roll: usize,

	/// Set this to true to use RocksDB config options that are tailored to HDDs
	/// (slower device storage).
	///
	/// It is worth noting that by default, continuwuity will use RocksDB with
	/// Direct IO enabled. *Generally* speaking this improves performance as it
	/// bypasses buffered I/O (system page cache). However there is a potential
	/// chance that Direct IO may cause issues with database operations if your
	/// setup is uncommon. This has been observed with FUSE filesystems, and
	/// possibly ZFS filesystem. RocksDB generally deals/corrects these issues
	/// but it cannot account for all setups. If you experience any weird
	/// RocksDB issues, try enabling this option as it turns off Direct IO and
	/// feel free to report in the continuwuity Matrix room if this option fixes
	/// your DB issues.
	///
	/// For more information, see:
	/// https://github.com/facebook/rocksdb/wiki/Direct-IO
	#[serde(default)]
	pub rocksdb_optimize_for_spinning_disks: bool,

	/// Enables direct-io to increase database performance via unbuffered I/O.
	///
	/// For more details about direct I/O and RockDB, see:
	/// https://github.com/facebook/rocksdb/wiki/Direct-IO
	///
	/// Set this option to false if the database resides on a filesystem which
	/// does not support direct-io like FUSE, or any form of complex filesystem
	/// setup such as possibly ZFS.
	#[serde(default = "true_fn")]
	pub rocksdb_direct_io: bool,

	/// Amount of threads that RocksDB will use for parallelism on database
	/// operations such as cleanup, sync, flush, compaction, etc. Set to 0 to
	/// use all your logical threads. Defaults to your CPU logical thread count.
	///
	/// default: varies by system
	#[serde(default = "default_rocksdb_parallelism_threads")]
	pub rocksdb_parallelism_threads: usize,

	/// Maximum number of LOG files RocksDB will keep. This must *not* be set to
	/// 0. It must be at least 1. Defaults to 3 as these are not very useful
	/// unless troubleshooting/debugging a RocksDB bug.
	///
	/// default: 3
	#[serde(default = "default_rocksdb_max_log_files")]
	pub rocksdb_max_log_files: usize,

	/// Type of RocksDB database compression to use.
	///
	/// Available options are "zstd", "bz2", "lz4", or "none".
	///
	/// It is best to use ZSTD as an overall good balance between
	/// speed/performance, storage, IO amplification, and CPU usage. For more
	/// performance but less compression (more storage used) and less CPU usage,
	/// use LZ4.
	///
	/// For more details, see:
	/// https://github.com/facebook/rocksdb/wiki/Compression
	///
	/// "none" will disable compression.
	///
	/// default: "zstd"
	#[serde(default = "default_rocksdb_compression_algo")]
	pub rocksdb_compression_algo: String,

	/// Level of compression the specified compression algorithm for RocksDB to
	/// use.
	///
	/// Default is 32767, which is internally read by RocksDB as the default
	/// magic number and translated to the library's default compression level
	/// as they all differ. See their `kDefaultCompressionLevel`.
	///
	/// Note when using the default value we may override it with a setting
	/// tailored specifically for continuwuity.
	///
	/// default: 32767
	#[serde(default = "default_rocksdb_compression_level")]
	pub rocksdb_compression_level: i32,

	/// Level of compression the specified compression algorithm for the
	/// bottommost level/data for RocksDB to use. Default is 32767, which is
	/// internally read by RocksDB as the default magic number and translated to
	/// the library's default compression level as they all differ. See their
	/// `kDefaultCompressionLevel`.
	///
	/// Since this is the bottommost level (generally old and least used data),
	/// it may be desirable to have a very high compression level here as it's
	/// less likely for this data to be used. Research your chosen compression
	/// algorithm.
	///
	/// Note when using the default value we may override it with a setting
	/// tailored specifically for continuwuity.
	///
	/// default: 32767
	#[serde(default = "default_rocksdb_bottommost_compression_level")]
	pub rocksdb_bottommost_compression_level: i32,

	/// Whether to enable RocksDB's "bottommost_compression".
	///
	/// At the expense of more CPU usage, this will further compress the
	/// database to reduce more storage. It is recommended to use ZSTD
	/// compression with this for best compression results. This may be useful
	/// if you're trying to reduce storage usage from the database.
	///
	/// See https://github.com/facebook/rocksdb/wiki/Compression for more details.
	#[serde(default = "true_fn")]
	pub rocksdb_bottommost_compression: bool,

	/// Compression algorithm for RocksDB's Write-Ahead-Log (WAL).
	///
	/// At present, only ZSTD compression is supported by RocksDB for WAL
	/// compression. Enabling this can reduce WAL size at the expense of some
	/// CPU usage during writes.
	///
	/// The options are:
	/// - "none" = No compression
	/// - "zstd" = ZSTD compression
	///
	/// For more information on WAL compression, see:
	/// https://github.com/facebook/rocksdb/wiki/WAL-Compression
	///
	/// default: "zstd"
	#[serde(default = "default_rocksdb_wal_compression")]
	pub rocksdb_wal_compression: String,

	/// Database recovery mode (for RocksDB WAL corruption).
	///
	/// Use this option when the server reports corruption and refuses to start.
	/// Set mode 2 (PointInTime) to cleanly recover from this corruption. The
	/// server will continue from the last good state, several seconds or
	/// minutes prior to the crash. Clients may have to run "clear-cache &
	/// reload" to account for the rollback. Upon success, you may reset the
	/// mode back to default and restart again. Please note in some cases the
	/// corruption error may not be cleared for at least 30 minutes of operation
	/// in PointInTime mode.
	///
	/// As a very last ditch effort, if PointInTime does not fix or resolve
	/// anything, you can try mode 3 (SkipAnyCorruptedRecord) but this will
	/// leave the server in a potentially inconsistent state.
	///
	/// The default mode 1 (TolerateCorruptedTailRecords) will automatically
	/// drop the last entry in the database if corrupted during shutdown, but
	/// nothing more. It is extraordinarily unlikely this will desynchronize
	/// clients. To disable any form of silent rollback set mode 0
	/// (AbsoluteConsistency).
	///
	/// The options are:
	/// 0 = AbsoluteConsistency
	/// 1 = TolerateCorruptedTailRecords (default)
	/// 2 = PointInTime (use me if trying to recover)
	/// 3 = SkipAnyCorruptedRecord (you now voided your Continuwuity warranty)
	///
	/// For more information on these modes, see:
	/// https://github.com/facebook/rocksdb/wiki/WAL-Recovery-Modes
	///
	/// For more details on recovering a corrupt database, see:
	/// https://continuwuity.org/troubleshooting.html#database-corruption
	///
	/// default: 1
	#[serde(default = "default_rocksdb_recovery_mode")]
	pub rocksdb_recovery_mode: u8,

	/// Enables or disables paranoid SST file checks. This can improve RocksDB
	/// database consistency at a potential performance impact due to further
	/// safety checks ran.
	///
	/// For more information, see:
	/// https://github.com/facebook/rocksdb/wiki/Online-Verification#columnfamilyoptionsparanoid_file_checks
	#[serde(default)]
	pub rocksdb_paranoid_file_checks: bool,

	/// Enables or disables checksum verification in rocksdb at runtime.
	/// Checksums are usually hardware accelerated with low overhead; they are
	/// enabled in rocksdb by default. Older or slower platforms may see gains
	/// from disabling.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub rocksdb_checksums: bool,

	/// Whether RocksDB may preallocate disk space for its files (WAL, SST and
	/// manifest) using fallocate(). This can improve write performance, and the
	/// unused space is normally given back when a file is closed.
	///
	/// Set this to false if your database is on btrfs. btrfs cannot free the
	/// unused part of a preallocated extent, so every small WAL file keeps
	/// occupying more bytes than it needs for as long as it exists.
	///
	/// This only affects newly written files.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub rocksdb_allow_fallocate: bool,

	/// Enables the "atomic flush" mode in rocksdb. This option is not intended
	/// for users. It may be removed or ignored in future versions. Atomic flush
	/// may be enabled by the paranoid to possibly improve database integrity at
	/// the cost of performance.
	#[serde(default)]
	pub rocksdb_atomic_flush: bool,

	/// Database repair mode (for RocksDB SST corruption).
	///
	/// Use this option when the server reports corruption while running or
	/// panics. If the server refuses to start use the recovery mode options
	/// first. Corruption errors containing the acronym 'SST' which occur after
	/// startup will likely require this option.
	///
	/// - Backing up your database directory is recommended prior to running the
	///   repair.
	///
	/// - Disabling repair mode and restarting the server is recommended after
	///   running the repair.
	///
	/// See https://continuwuity.org/troubleshooting.html#database-corruption for more details on recovering a corrupt database.
	#[serde(default)]
	pub rocksdb_repair: bool,

	/// Enables idle CPU priority for compaction thread. This is not enabled by
	/// default to prevent compaction from falling too far behind on busy
	/// systems.
	#[serde(default)]
	pub rocksdb_compaction_prio_idle: bool,

	/// Enables idle IO priority for compaction thread. This prevents any
	/// unexpected lag in the server's operation and is usually a good idea.
	/// Enabled by default.
	#[serde(default = "true_fn")]
	pub rocksdb_compaction_ioprio_idle: bool,

	/// Enables RocksDB compaction. You should never ever have to set this
	/// option to false. If you for some reason find yourself needing to use
	/// this option as part of troubleshooting or a bug, please reach out to us
	/// in the continuwuity Matrix room with information and details.
	///
	/// Disabling compaction will lead to a significantly bloated and
	/// explosively large database, gradually poor performance, unnecessarily
	/// excessive disk read/writes, and slower shutdowns and startups.
	#[serde(default = "true_fn")]
	pub rocksdb_compaction: bool,

	/// Level of statistics collection. Some admin commands to display database
	/// statistics may require this option to be set. Database performance may
	/// be impacted by higher settings.
	///
	/// Option is a number ranging from 0 to 6:
	/// 0 = No statistics.
	/// 1 = No statistics in release mode (default).
	/// 2 to 3 = Statistics with no performance impact.
	/// 3 to 5 = Statistics with possible performance impact.
	/// 6 = All statistics.
	///
	/// default: 1
	#[serde(default = "default_rocksdb_stats_level")]
	pub rocksdb_stats_level: u8,

	/// This is a password that can be configured that will let you login to the
	/// server bot account (currently `@conduit`) for emergency troubleshooting
	/// purposes such as recovering/recreating your admin room, or inviting
	/// yourself back.
	///
	/// See https://continuwuity.org/troubleshooting.html#lost-access-to-admin-room for other ways to get back into your admin room.
	///
	/// Once this password is unset, all sessions will be logged out for
	/// security purposes.
	///
	/// example: "F670$2CP@Hw8mG7RY1$%!#Ic7YA"
	///
	/// display: sensitive
	pub emergency_password: Option<String>,

	/// Suffix stripped from the end of a pusher URL before appending
	/// "/_matrix/push/v1/notify". Only change this if your pushers register
	/// URLs ending in a different path.
	///
	/// For more information on Push Gateways: https://spec.matrix.org/latest/push-gateway-api/
	///
	/// default: "/_matrix/push/v1/notify"
	#[serde(default = "default_notification_push_path")]
	pub notification_push_path: String,

	/// Allow local (your server only) presence updates/requests.
	///
	/// Local presence must be enabled for outgoing presence to function.
	///
	/// Note that local presence is not as heavy on the CPU as federated
	/// presence, but will still become more expensive the more local users you
	/// have.
	#[serde(default = "true_fn")]
	pub allow_local_presence: bool,

	/// Allow incoming federated presence updates.
	///
	/// This option enables processing inbound presence updates from other
	/// servers. Without it, remote users will appear as if they are always
	/// offline to your local users. This does not affect typing indicators or
	/// read receipts.
	#[serde(default = "true_fn")]
	pub allow_incoming_presence: bool,

	/// Allow outgoing presence updates/requests.
	///
	/// This option sends presence updates to other servers, and requires that
	/// `allow_local_presence` is also enabled.
	///
	/// Note that outgoing presence is very heavy on the CPU and network, and
	/// will typically cause extreme strain and slowdowns for no real benefit.
	/// There are only a few clients that even implement presence, so you
	/// probably don't want to enable this.
	#[serde(default)]
	pub allow_outgoing_presence: bool,

	/// How many seconds without presence updates before you become idle.
	/// Defaults to 5 minutes.
	///
	/// default: 300
	#[serde(default = "default_presence_idle_timeout_s")]
	pub presence_idle_timeout_s: u64,

	/// How many seconds without presence updates before you become offline.
	/// Defaults to 30 minutes.
	///
	/// default: 1800
	#[serde(default = "default_presence_offline_timeout_s")]
	pub presence_offline_timeout_s: u64,

	/// Enable the presence idle timer for remote users.
	///
	/// Disabling is offered as an optimization for servers participating in
	/// many large rooms or when resources are limited. Disabling it may cause
	/// incorrect presence states (i.e. stuck online) to be seen for some remote
	/// users.
	#[serde(default = "true_fn")]
	pub presence_timeout_remote_users: bool,

	/// Allow local read receipts.
	///
	/// Disabling this will effectively also disable outgoing federated read
	/// receipts.
	#[serde(default = "true_fn")]
	pub allow_local_read_receipts: bool,

	/// Allow receiving incoming read receipts from remote servers.
	#[serde(default = "true_fn")]
	pub allow_incoming_read_receipts: bool,

	/// Allow sending read receipts to remote servers.
	///
	/// Note that sending read receipts to remote servers in large rooms with
	/// lots of other homeservers may cause additional strain on the CPU and
	/// network.
	#[serde(default = "true_fn")]
	pub allow_outgoing_read_receipts: bool,

	/// Allow local typing updates.
	///
	/// Disabling this will effectively also disable outgoing federated typing
	/// updates.
	#[serde(default = "true_fn")]
	pub allow_local_typing: bool,

	/// Allow outgoing typing updates to federation.
	///
	/// Note that sending typing indicators to remote servers in large rooms
	/// with lots of other homeservers may cause additional strain on the CPU
	/// and network.
	#[serde(default = "true_fn")]
	pub allow_outgoing_typing: bool,

	/// Allow incoming typing updates from federation.
	#[serde(default = "true_fn")]
	pub allow_incoming_typing: bool,

	/// Maximum time federation user can indicate typing.
	///
	/// default: 30
	#[serde(default = "default_typing_federation_timeout_s")]
	pub typing_federation_timeout_s: u64,

	/// Minimum time local client can indicate typing. This does not override a
	/// client's request to stop typing. It only enforces a minimum value in
	/// case of no stop request.
	///
	/// default: 15
	#[serde(default = "default_typing_client_timeout_min_s")]
	pub typing_client_timeout_min_s: u64,

	/// Maximum time local client can indicate typing.
	///
	/// default: 45
	#[serde(default = "default_typing_client_timeout_max_s")]
	pub typing_client_timeout_max_s: u64,

	/// Set this to true for continuwuity to compress HTTP response bodies using
	/// zstd. This option does nothing if continuwuity was not built with
	/// `zstd_compression` feature. Please be aware that enabling HTTP
	/// compression may weaken TLS. Most users should not need to enable this.
	/// See https://breachattack.com/ and https://wikipedia.org/wiki/BREACH
	/// before deciding to enable this.
	#[serde(default)]
	pub zstd_compression: bool,

	/// Set this to true for continuwuity to compress HTTP response bodies using
	/// gzip. This option does nothing if continuwuity was not built with
	/// `gzip_compression` feature. Please be aware that enabling HTTP
	/// compression may weaken TLS. Most users should not need to enable this.
	/// See https://breachattack.com/ and https://wikipedia.org/wiki/BREACH before
	/// deciding to enable this.
	///
	/// If you are in a large amount of rooms, you may find that enabling this
	/// is necessary to reduce the significantly large response bodies.
	#[serde(default)]
	pub gzip_compression: bool,

	/// Set this to true for continuwuity to compress HTTP response bodies using
	/// brotli. This option does nothing if continuwuity was not built with
	/// `brotli_compression` feature. Please be aware that enabling HTTP
	/// compression may weaken TLS. Most users should not need to enable this.
	/// See https://breachattack.com/ and https://wikipedia.org/wiki/BREACH
	/// before deciding to enable this.
	#[serde(default)]
	pub brotli_compression: bool,

	/// Check consistency of the media directory at startup:
	/// 1. When `media_compat_file_link` is enabled, this check will upgrade
	///    media when switching back and forth between Conduit and conduwuit.
	///    Both options must be enabled to handle this.
	/// 2. When media is deleted from the directory, this check will also delete
	///    its database entry.
	///
	/// If none of these checks apply to your use cases, and your media
	/// directory is significantly large setting this to false may reduce
	/// startup time.
	#[serde(default = "true_fn")]
	pub media_startup_check: bool,

	/// Enable backward-compatibility with Conduit's media directory by creating
	/// symlinks of media.
	///
	/// This option is only necessary if you plan on using Conduit again.
	/// Otherwise setting this to false reduces filesystem clutter and overhead
	/// for managing these symlinks in the directory. This is now disabled by
	/// default. You may still return to upstream Conduit but you have to run
	/// continuwuity at least once with this set to true and allow the
	/// media_startup_check to take place before shutting down to return to
	/// Conduit.
	#[serde(default)]
	pub media_compat_file_link: bool,

	/// Prune missing media from the database as part of the media startup
	/// checks.
	///
	/// This means if you delete files from the media directory the
	/// corresponding entries will be removed from the database. This is
	/// disabled by default because if the media directory is accidentally moved
	/// or inaccessible, the metadata entries in the database will be lost with
	/// sadness.
	#[serde(default)]
	pub prune_missing_media: bool,

	/// List of forbidden server names via regex patterns that we will block
	/// incoming AND outgoing federation with, and block client room joins /
	/// remote user invites.
	///
	/// Note that your messages can still make it to forbidden servers through
	/// backfilling. Events we receive from forbidden servers via backfill
	/// from servers we *do* federate with will be stored in the database.
	///
	/// This check is applied on the room ID, room alias, sender server name,
	/// sender user's server name, inbound federation X-Matrix origin, and
	/// outbound federation handler.
	///
	/// You can set this to [".*"] to block all servers by default, and then
	/// use `allowed_remote_server_names` to allow only specific servers.
	///
	/// example: ["badserver\\.tld$", "badphrase", "19dollarfortnitecards"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub forbidden_remote_server_names: RegexSet,

	/// List of allowed server names via regex patterns that we will allow,
	/// regardless of if they match `forbidden_remote_server_names`.
	///
	/// This option has no effect if `forbidden_remote_server_names` is empty.
	///
	/// example: ["goodserver\\.tld$", "goodphrase"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub allowed_remote_server_names: RegexSet,

	/// Vector list of regex patterns of server names that continuwuity will
	/// refuse to download remote media from.
	///
	/// example: ["badserver\.tld$", "badphrase", "19dollarfortnitecards"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub prevent_media_downloads_from: RegexSet,

	/// List of forbidden server names via regex patterns that we will block all
	/// outgoing federated room directory requests for. Useful for preventing
	/// our users from wandering into bad servers or spaces.
	///
	/// example: ["badserver\.tld$", "badphrase", "19dollarfortnitecards"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub forbidden_remote_room_directory_server_names: RegexSet,

	/// Vector list of regex patterns of server names that continuwuity will not
	/// send messages to the client from.
	///
	/// Note that there is no way for clients to receive messages once a server
	/// has become unignored without doing a full sync. This is a protocol
	/// limitation with the current sync protocols. This means this is somewhat
	/// of a nuclear option.
	///
	/// example: ["reallybadserver\.tld$", "reallybadphrase",
	/// "69dollarfortnitecards"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub ignore_messages_from_server_names: RegexSet,

	/// List of server names that continuwuity will deprioritize (try last) when
	/// a client requests to join a room.
	///
	/// This can be used to potentially speed up room join requests, by
	/// deprioritizing sending join requests through servers that are known to
	/// be large or slow.
	///
	/// continuwuity will still send join requests to servers in this list if
	/// the room couldn't be joined via other servers it federates with.
	///
	/// example: ["example.com"]
	///
	/// default: []
	#[serde(default = "Vec::new")]
	pub deprioritize_joins_through_servers: Vec<OwnedServerName>,

	/// Send messages from users that the user has ignored to the client.
	///
	/// There is no way for clients to receive messages sent while a user was
	/// ignored without doing a full sync. This is a protocol limitation with
	/// the current sync protocols. Disabling this option will move
	/// responsibility of ignoring messages to the client, which can avoid this
	/// limitation.
	#[serde(default)]
	pub send_messages_from_ignored_users_to_client: bool,

	/// Send "org.matrix.dummy_event" events to the client. This is a debugging
	/// option.
	#[serde(default)]
	pub send_dummy_events_to_clients: bool,

	/// Vector list of IPv4 and IPv6 CIDR ranges / subnets *in quotes* that you
	/// do not want continuwuity to send outbound requests to. Defaults to
	/// RFC1918, unroutable, loopback, multicast, and testnet addresses for
	/// security.
	///
	/// Please be aware that this is *not* a guarantee. You should be using a
	/// firewall with zones as doing this on the application layer may have
	/// bypasses.
	///
	/// Currently this does not account for proxies in use like Synapse does.
	///
	/// To disable, set this to be an empty vector (`[]`).
	///
	/// Defaults to:
	/// ["127.0.0.0/8", "10.0.0.0/8", "172.16.0.0/12",
	/// "192.168.0.0/16", "100.64.0.0/10", "192.0.0.0/24", "169.254.0.0/16",
	/// "192.88.99.0/24", "198.18.0.0/15", "192.0.2.0/24", "198.51.100.0/24",
	/// "203.0.113.0/24", "224.0.0.0/4", "::1/128", "fe80::/10", "fc00::/7",
	/// "2001:db8::/32", "ff00::/8", "fec0::/10"]
	#[serde(default = "default_ip_range_denylist")]
	pub ip_range_denylist: Vec<String>,

	/// Optional IP address or network interface-name to bind as the source of
	/// URL preview requests. If not set, it will not bind to a specific
	/// address or interface.
	///
	/// Interface names only supported on Linux, Android, and Fuchsia platforms;
	/// all other platforms can specify the IP address. To list the interfaces
	/// on your system, use the command `ip link show`.
	///
	/// example: `"eth0"` or `"1.2.3.4"`
	///
	/// default:
	#[serde(default, with = "either::serde_untagged_optional")]
	pub url_preview_bound_interface: Option<Either<IpAddr, String>>,

	/// Vector list of domains allowed to send requests to for URL previews.
	///
	/// This is a *contains* match, not an explicit match. Putting "google.com"
	/// will match "https://google.com" and
	/// "http://mymaliciousdomainexamplegoogle.com" Setting this to "*" will
	/// allow all URL previews. Please note that this opens up significant
	/// attack surface to your server, you are expected to be aware of the risks
	/// by doing so.
	///
	/// default: []
	#[serde(default)]
	pub url_preview_domain_contains_allowlist: Vec<String>,

	/// Vector list of explicit domains allowed to send requests to for URL
	/// previews.
	///
	/// This is an *explicit* match, not a contains match. Putting "google.com"
	/// will match "https://google.com", "http://google.com", but not
	/// "https://mymaliciousdomainexamplegoogle.com". Setting this to "*" will
	/// allow all URL previews. Please note that this opens up significant
	/// attack surface to your server, you are expected to be aware of the risks
	/// by doing so.
	///
	/// default: []
	#[serde(default)]
	pub url_preview_domain_explicit_allowlist: Vec<String>,

	/// Vector list of explicit domains not allowed to send requests to for URL
	/// previews.
	///
	/// This is an *explicit* match, not a contains match. Putting "google.com"
	/// will match "https://google.com", "http://google.com", but not
	/// "https://mymaliciousdomainexamplegoogle.com". The denylist is checked
	/// first before allowlist. Setting this to "*" will not do anything.
	///
	/// default: []
	#[serde(default)]
	pub url_preview_domain_explicit_denylist: Vec<String>,

	/// Vector list of URLs allowed to send requests to for URL previews.
	///
	/// Note that this is a *contains* match, not an explicit match. Putting
	/// "google.com" will match "https://google.com/",
	/// "https://google.com/url?q=https://mymaliciousdomainexample.com", and
	/// "https://mymaliciousdomainexample.com/hi/google.com" Setting this to "*"
	/// will allow all URL previews. Please note that this opens up significant
	/// attack surface to your server, you are expected to be aware of the risks
	/// by doing so.
	///
	/// default: []
	#[serde(default)]
	pub url_preview_url_contains_allowlist: Vec<String>,

	/// Maximum amount of bytes allowed in a URL preview body size when
	/// spidering. Defaults to 256KB in bytes.
	///
	/// default: 256000
	#[serde(default = "default_url_preview_max_spider_size")]
	pub url_preview_max_spider_size: usize,

	/// Total request timeout for URL previews (seconds). This includes
	/// connection, request, and response body reading time.
	///
	/// default: 120
	#[serde(default = "default_url_preview_timeout")]
	pub url_preview_timeout: u64,

	/// Option to decide whether you would like to run the domain allowlist
	/// checks (contains and explicit) on the root domain or not. Does not apply
	/// to URL contains allowlist. Defaults to false.
	///
	/// Example usecase: If this is enabled and you have "wikipedia.org" allowed
	/// in the explicit and/or contains domain allowlist, it will allow all
	/// subdomains under "wikipedia.org" such as "en.m.wikipedia.org" as the
	/// root domain is checked and matched. Useful if the domain contains
	/// allowlist is still too broad for you but you still want to allow all the
	/// subdomains under a root domain.
	#[serde(default)]
	pub url_preview_check_root_domain: bool,

	/// User agent that is used specifically when fetching url previews.
	///
	/// default: "continuwuity/<version> (embedbot; facebookexternalhit/1.1; +https://continuwuity.org)"
	pub url_preview_user_agent: Option<String>,

	/// Determines whether audio and video files will be downloaded for URL
	/// previews.
	#[serde(default)]
	pub url_preview_allow_audio_video: bool,

	/// List of forbidden room aliases and room IDs as strings of regex
	/// patterns.
	///
	/// Regex can be used or explicit contains matches can be done by just
	/// specifying the words (see example).
	///
	/// This is checked upon room alias creation, custom room ID creation if
	/// used, and startup as warnings if any room aliases in your database have
	/// a forbidden room alias/ID.
	///
	/// example: ["19dollarfortnitecards", "b[4a]droom", "badphrase"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub forbidden_alias_names: RegexSet,

	/// List of forbidden username patterns/strings.
	///
	/// Regex can be used or explicit contains matches can be done by just
	/// specifying the words (see example).
	///
	/// This is checked upon username availability check, registration, and
	/// startup as warnings if any local users in your database have a forbidden
	/// username.
	///
	/// example: ["administrator", "b[a4]dusernam[3e]", "badphrase"]
	///
	/// default: []
	#[serde(default, with = "serde_regex")]
	pub forbidden_usernames: RegexSet,

	/// Retry failed and incomplete messages to remote servers immediately upon
	/// startup. This is called bursting. If this is disabled, said messages may
	/// not be delivered until more messages are queued for that server. Do not
	/// change this option unless server resources are extremely limited or the
	/// scale of the server's deployment is huge. Do not disable this unless you
	/// know what you are doing.
	#[serde(default = "true_fn")]
	pub startup_netburst: bool,

	/// Messages are dropped and not reattempted. The `startup_netburst` option
	/// must be enabled for this value to have any effect. Do not change this
	/// value unless you know what you are doing. Set this value to -1 to
	/// reattempt every message without trimming the queues; this may consume
	/// significant disk. Set this value to 0 to drop all messages without any
	/// attempt at redelivery.
	///
	/// default: 50
	#[serde(default = "default_startup_netburst_keep")]
	pub startup_netburst_keep: i64,

	/// Block non-admin local users from sending room invites (local and
	/// remote), and block non-admin users from receiving remote room invites.
	///
	/// Admins are always allowed to send and receive all room invites.
	#[serde(default)]
	pub block_non_admin_invites: bool,

	/// Allow admins to enter commands in rooms other than "#admins" (admin
	/// room) by prefixing your message with "\!admin" or "\\!admin" followed up
	/// a normal continuwuity admin command. The reply will be publicly visible
	/// to the room, originating from the sender.
	///
	/// example: \\!admin debug ping continuwuity.org
	#[serde(default = "true_fn")]
	pub admin_escape_commands: bool,

	/// Automatically activate the continuwuity admin room console / CLI on
	/// startup. This option can also be enabled with `--console` continuwuity
	/// argument.
	#[serde(default)]
	pub admin_console_automatic: bool,

	/// List of admin commands to execute on startup.
	///
	/// This option can also be configured with the `--execute` continuwuity
	/// argument and can take standard shell commands and environment variables
	///
	/// For example: `./continuwuity --execute "server admin-notice continuwuity
	/// has started up at $(date)"`
	///
	/// example: admin_execute = ["debug ping continuwuity.org", "debug echo
	/// hi"]`
	///
	/// default: []
	#[serde(default)]
	pub admin_execute: Vec<String>,

	/// Ignore errors in startup commands.
	///
	/// If false, continuwuity will error and fail to start if an admin execute
	/// command (`--execute` / `admin_execute`) fails.
	#[serde(default)]
	pub admin_execute_errors_ignore: bool,

	/// List of admin commands to execute on SIGUSR2.
	///
	/// Similar to admin_execute, but these commands are executed when the
	/// server receives SIGUSR2 on supporting platforms.
	///
	/// default: []
	#[serde(default)]
	pub admin_signal_execute: Vec<String>,

	/// Controls the max log level for admin command log captures (logs
	/// generated from running admin commands). Defaults to "info" on release
	/// builds, else "debug" on debug builds.
	///
	/// default: "info"
	#[serde(default = "default_admin_log_capture")]
	pub admin_log_capture: String,

	/// The default room tag to apply on the admin room.
	///
	/// On some clients like Element, the room tag "m.server_notice" is a
	/// special pinned room at the very bottom of your room list. The
	/// continuwuity admin room can be pinned here so you always have an
	/// easy-to-access shortcut dedicated to your admin room.
	///
	/// default: "m.server_notice"
	#[serde(default = "default_admin_room_tag")]
	pub admin_room_tag: String,

	/// A list of Matrix IDs that are qualified as server admins.
	///
	/// Any Matrix IDs within this list are regarded as an admin
	/// regardless of whether they are in the admin room or not
	///
	/// default: []
	#[serde(default)]
	pub admins_list: Vec<OwnedUserId>,

	/// Defines whether those within the admin room are added to the
	/// admins_list.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub admins_from_room: bool,

	/// Sentry.io crash/panic reporting, performance monitoring/metrics, etc.
	/// This is NOT enabled by default.
	#[serde(default)]
	pub sentry: bool,

	/// Sentry reporting URL, if a custom one is desired.
	///
	/// display: sensitive
	/// default: ""
	#[serde(default = "default_sentry_endpoint")]
	pub sentry_endpoint: Option<Url>,

	/// Report your continuwuity server_name in Sentry.io crash reports and
	/// metrics.
	#[serde(default)]
	pub sentry_send_server_name: bool,

	/// Performance monitoring/tracing sample rate for Sentry.io.
	///
	/// Note that too high values may impact performance, and can be disabled by
	/// setting it to 0.0 (0%) This value is read as a percentage to Sentry,
	/// represented as a decimal. Defaults to 15% of traces (0.15)
	///
	/// default: 0.15
	#[serde(default = "default_sentry_traces_sample_rate")]
	pub sentry_traces_sample_rate: f32,

	/// Whether to attach a stacktrace to Sentry reports.
	#[serde(default)]
	pub sentry_attach_stacktrace: bool,

	/// Send panics to Sentry. This is true by default, but Sentry has to be
	/// enabled. The global `sentry` config option must be enabled to send any
	/// data.
	#[serde(default = "true_fn")]
	pub sentry_send_panic: bool,

	/// Send errors to sentry. This is true by default, but sentry has to be
	/// enabled. This option is only effective in release-mode; forced to false
	/// in debug-mode.
	#[serde(default = "true_fn")]
	pub sentry_send_error: bool,

	/// Controls the tracing log level for Sentry to send things like
	/// breadcrumbs and transactions
	///
	/// default: "info"
	#[serde(default = "default_sentry_filter")]
	pub sentry_filter: String,

	/// Enable the tokio-console. This option is only relevant to developers.
	///
	///    For more information, see:
	/// https://continuwuity.org/development.html#debugging-with-tokio-console
	#[serde(default)]
	pub tokio_console: bool,

	/// A list of flags that modify startup behavior.
	/// Accepts an array of strings.
	///
	/// During startup, the program will check for the presence of certain
	/// strings in this array. Matching values will modify how the program runs
	/// those startup tasks.
	///
	/// If this variable is empty or contains no matches, the server will start
	/// normally.
	///
	/// Currently this only checks for "smoke" which enables "Smoketest mode."
	/// This mode exits the program after running startup tasks.
	///
	/// default: false
	#[serde(default)]
	pub test: BTreeSet<String>,

	/// Controls whether admin room notices like account registrations, password
	/// changes, account deactivations, room directory publications, etc will be
	/// sent to the admin room. Update notices and normal admin command
	/// responses will still be sent.
	#[serde(default = "true_fn")]
	pub admin_room_notices: bool,

	/// Enable database pool affinity support. On supporting systems, block
	/// device queue topologies are detected and the request pool is optimized
	/// for the hardware; db_pool_workers is determined automatically.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub db_pool_affinity: bool,

	/// Sets the number of worker threads in the frontend-pool of the database.
	/// This number should reflect the I/O capabilities of the system,
	/// such as the queue-depth or the number of simultaneous requests in
	/// flight. Defaults to 32 or four times the number of CPU cores, whichever
	/// is greater.
	///
	/// Note: This value is only used if db_pool_affinity is disabled or not
	/// detected on the system, otherwise it is determined automatically.
	///
	/// default: 32
	#[serde(default = "default_db_pool_workers")]
	pub db_pool_workers: usize,

	/// When db_pool_affinity is enabled and detected, the size of any worker
	/// group will not exceed the determined value. This is necessary when
	/// thread-pooling approach does not scale to the full capabilities of
	/// high-end hardware; using detected values without limitation could
	/// degrade performance.
	///
	/// The value is multiplied by the number of cores which share a device
	/// queue, since group workers can be scheduled on any of those cores.
	///
	/// default: 64
	#[serde(default = "default_db_pool_workers_limit")]
	pub db_pool_workers_limit: usize,

	/// Determines the size of the queues feeding the database's frontend-pool.
	/// The size of the queue is determined by multiplying this value with the
	/// number of pool workers. When this queue is full, tokio tasks conducting
	/// requests will yield until space is available; this is good for
	/// flow-control by avoiding buffer-bloat, but can inhibit throughput if
	/// too low.
	///
	/// default: 4
	#[serde(default = "default_db_pool_queue_mult")]
	pub db_pool_queue_mult: usize,

	/// Sets the initial value for the concurrency of streams. This value simply
	/// allows overriding the default in the code. The default is 32, which is
	/// the same as the default in the code. Note this value is itself
	/// overridden by the computed stream_width_scale, unless that is disabled;
	/// this value can serve as a fixed-width instead.
	///
	/// default: 32
	#[serde(default = "default_stream_width_default")]
	pub stream_width_default: usize,

	/// Scales the stream width starting from a base value detected for the
	/// specific system. The base value is the database pool worker count
	/// determined from the hardware queue size (e.g. 32 for SSD or 64 or 128+
	/// for NVMe). This float allows scaling the width up or down by multiplying
	/// it (e.g. 1.5, 2.0, etc). The maximum result can be the size of the pool
	/// queue (see: db_pool_queue_mult) as any larger value will stall the tokio
	/// task. The value can also be scaled down (e.g. 0.5)  to improve
	/// responsiveness for many users at the cost of throughput for each.
	///
	/// Setting this value to 0.0 causes the stream width to be fixed at the
	/// value of stream_width_default. The default scale is 1.0 to match the
	/// capabilities detected for the system.
	///
	/// default: 1.0
	#[serde(default = "default_stream_width_scale")]
	pub stream_width_scale: f32,

	/// Sets the initial amplification factor. This controls batch sizes of
	/// requests made by each pool worker, multiplying the throughput of each
	/// stream. This value is somewhat abstract from specific hardware
	/// characteristics and can be significantly larger than any thread count or
	/// queue size. This is because each database query may require several
	/// index lookups, thus many database queries in a batch may make progress
	/// independently while also sharing index and data blocks which may or may
	/// not be cached. It is worthwhile to submit huge batches to reduce
	/// complexity. The maximum value is 32768, though sufficient hardware is
	/// still advised for that.
	///
	/// default: 1024
	#[serde(default = "default_stream_amplification")]
	pub stream_amplification: usize,

	/// Number of sender task workers; determines sender parallelism. Default is
	/// '0' which means the value is determined internally, likely matching the
	/// number of tokio worker-threads or number of cores, etc. Override by
	/// setting a non-zero value.
	///
	/// default: 0
	#[serde(default)]
	pub sender_workers: usize,

	/// Enables listener sockets; can be set to false to disable listening. This
	/// option is intended for developer/diagnostic purposes only.
	#[serde(default = "true_fn")]
	pub listening: bool,

	/// Enables configuration reload when the server receives SIGUSR1 on
	/// supporting platforms.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub config_reload_signal: bool,

	/// Toggles ignore checking/validating TLS certificates
	///
	/// This applies to everything, including URL previews, federation requests,
	/// etc. This is a hidden argument that should NOT be used in production as
	/// it is highly insecure and I will personally yell at you if I catch you
	/// using this.
	///
	/// display: hidden
	#[serde(default)]
	pub allow_invalid_tls_certificates_yes_i_know_what_the_fuck_i_am_doing_with_this_and_i_know_this_is_insecure:
		bool,

	/// Forcibly disables first-run mode.
	///
	/// This is intended to be used for Complement testing to allow the test
	/// suite to register users, because first-run mode interferes with open
	/// registration.
	///
	/// display: hidden
	#[serde(default)]
	pub force_disable_first_run_mode: bool,

	/// Allow search engines and crawlers to index Continuwuity's built-in
	/// webpages served under the `/_continuwuity/` prefix.
	///
	/// default: false
	#[serde(default)]
	pub allow_web_indexing: bool,

	/// Configuration for antispam support
	/// display: nested
	#[serde(default)]
	pub antispam: Option<Antispam>,

	/// Configuration for MatrixRTC (MSC4143) transport discovery.
	/// display: nested
	#[serde(default)]
	pub matrix_rtc: MatrixRtcConfig,

	/// Configuration for unstable features.
	///
	/// display: nested
	#[serde(default)]
	pub experiments: Experiments,

	#[serde(flatten)]
	#[allow(clippy::zero_sized_map_values)]
	// this is a catchall, the map shouldn't be zero at runtime
	catchall: BTreeMap<String, IgnoredAny>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[config_example_generator(filename = "conduwuit-example.toml", section = "global.tls")]
pub struct TlsConfig {
	/// Path to a valid TLS certificate file.
	///
	/// example: "/path/to/my/certificate.crt"
	pub certs: Option<String>,

	/// Path to a valid TLS certificate private key.
	///
	/// example: "/path/to/my/certificate.key"
	pub key: Option<String>,

	/// Whether to listen and allow for HTTP and HTTPS connections (insecure!)
	#[serde(default)]
	pub dual_protocol: bool,
}

#[allow(rustdoc::broken_intra_doc_links, rustdoc::bare_urls)]
#[derive(Clone, Debug, Deserialize, Default)]
#[config_example_generator(filename = "conduwuit-example.toml", section = "global.well_known")]
pub struct WellKnownConfig {
	/// The server URL that the client well-known file will serve. This should
	/// not contain a port, and should just be a valid HTTPS URL.
	///
	/// example: "https://matrix.example.com"
	pub client: Option<Url>,

	/// The server base domain of the URL with a specific port that the server
	/// well-known file will serve. This should contain a port at the end, and
	/// should not be a URL.
	///
	/// example: "matrix.example.com:443"
	pub server: Option<OwnedServerName>,

	/// URL to a support page for the server, which will be served as part of
	/// the MSC1929 server support endpoint at /.well-known/matrix/support.
	/// Will be included alongside any contact information
	pub support_page: Option<Url>,

	/// The ed25519 public key for the policy server available at this server's
	/// name. Must be unpadded base64.
	pub policy_server_public_key: Option<Base64<ruma::serde::base64::Standard>>,

	/// Role string for server support contacts, to be served as part of the
	/// MSC1929 server support endpoint at /.well-known/matrix/support.
	///
	/// default: "m.role.admin"
	pub support_role: Option<ContactRole>,

	/// Email address for server support contacts, to be served as part of the
	/// MSC1929 server support endpoint.
	/// This will be used along with support_mxid if specified.
	pub support_email: Option<String>,

	/// Matrix ID for server support contacts, to be served as part of the
	/// MSC1929 server support endpoint.
	/// This will be used along with support_email if specified.
	///
	/// If no email or mxid is specified, all of the server's admins will be
	/// listed.
	pub support_mxid: Option<OwnedUserId>,

	/// PGP key URI for server support contacts, to be served as part of the
	/// MSC1929 server support endpoint.
	pub support_pgp_key: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[config_example_generator(filename = "conduwuit-example.toml", section = "global.matrix_rtc")]
pub struct MatrixRtcConfig {
	/// A list of MatrixRTC foci (transports) which will be served via the
	/// MSC4143 RTC transports endpoint at
	/// `/_matrix/client/v1/rtc/transports`. If you're setting up livekit,
	/// you'd want something like:
	/// ```toml
	/// [global.matrix_rtc]
	/// foci = [
	///     { type = "livekit", livekit_service_url = "https://livekit.example.com" },
	/// ]
	/// ```
	///
	/// To disable, set this to an empty list (`[]`).
	///
	/// default: []
	#[serde(default)]
	pub foci: Vec<RtcTransport>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(transparent)]
struct ListeningPort {
	#[serde(with = "either::serde_untagged")]
	ports: Either<u16, Vec<u16>>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(transparent)]
struct ListeningAddr {
	#[serde(with = "either::serde_untagged")]
	addrs: Either<IpAddr, Vec<IpAddr>>,
}

#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.antispam",
	optional = "true"
)]
pub struct Antispam {
	/// display: nested
	pub meowlnir: Option<MeowlnirConfig>,
	/// display: nested
	pub draupnir: Option<DraupnirConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.antispam.meowlnir",
	optional = "true"
)]
pub struct MeowlnirConfig {
	/// The base URL on which to contact Meowlnir (before /_meowlnir/antispam).
	///
	/// Example: "http://127.0.0.1:29339"
	pub base_url: Url,

	/// The authentication secret defined in antispam->secret. Required for
	/// continuwuity to talk to Meowlnir.
	pub secret: String,

	/// The management room for which to send requests
	pub management_room: OwnedRoomId,

	/// If enabled run all federated join attempts (both federated and local)
	/// through the Meowlnir anti-spam checks.
	///
	/// By default, only join attempts for rooms with the `fi.mau.spam_checker`
	/// restricted join rule are checked.
	#[serde(default)]
	pub check_all_joins: bool,
}

// TODO: the DraupnirConfig and MeowlnirConfig are basically identical.
// Maybe management_room could just become an Option<> and these structs merged?
#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.antispam.draupnir",
	optional = "true"
)]
pub struct DraupnirConfig {
	/// The base URL on which to contact Draupnir (before /api/).
	///
	/// Example: "http://127.0.0.1:29339"
	pub base_url: Url,

	/// The authentication secret defined in
	/// web->synapseHTTPAntispam->authorization
	pub secret: String,
}

#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.smtp",
	optional = "true"
)]
pub struct SmtpConfig {
	/// A `smtp://`` URI which will be used to connect to a mail server.
	/// Uncommenting the [global.smtp] group and setting this option enables
	/// features which depend on the ability to send email,
	/// such as self-service password resets.
	///
	/// For most modern mail servers, format the URI like this:
	/// 	`smtps://username:password@hostname:port`
	/// Note that you will need to URL-encode the username and password. If your
	/// username _is_ your email address, you will need to replace the `@` with
	/// `%40`.
	///
	/// For a guide on the accepted URI syntax, consult Lettre's documentation:
	/// https://docs.rs/lettre/latest/lettre/transport/smtp/struct.AsyncSmtpTransport.html#method.from_url
	pub connection_uri: Option<String>,

	/// Same as `connection_uri`, except loaded from a file. If `connection_uri`
	/// is defined, it is prioritized and `connection_uri_file` is ignored.
	///
	/// The file will be read once, when Continuwuity starts. It is not
	/// currently reread when the server configuration is reloaded. If the file
	/// cannot be read, Continuwuity will fail to start.
	pub connection_uri_file: Option<PathBuf>,

	/// The outgoing address which will be used for sending emails.
	///
	/// For a syntax guide, see https://datatracker.ietf.org/doc/html/rfc2822#section-3.4
	///
	/// ...or if you don't want to read the RFC, for some reason:
	/// - `Name <address@domain.org>` to specify a sender name
	/// - `address@domain.org` to not use a name
	pub sender: Mailbox,

	/// Whether to allow public registration with an email address.
	///
	/// Note that, if this option is enabled, anyone will be able to register an
	/// account with just an email address.
	///
	/// If either this option or `require_email_for_token_registration` are set,
	/// users will not be allowed to remove their email address.
	///
	/// default: false
	#[serde(default)]
	pub require_email_for_registration: bool,

	/// Whether to require that users who register with a registration token
	/// provide an email address. This option is independent of
	/// `require_email_for_registration`.
	///
	/// default: false
	#[serde(default)]
	pub require_email_for_token_registration: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.registration_terms",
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
	/// [global.registration_terms.documents]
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

#[derive(Clone, Debug, Default, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.oauth",
	optional = "true"
)]
pub struct OauthConfig {
	/// The compatibility mode to use for OAuth.
	///
	/// - "disabled": OAuth will be unavailable. Users will only be able to log
	///   in using legacy authentication.
	/// - "hybrid": OAuth and legacy authentication will both be available. Some
	///   clients may only use one or the other.
	/// - "exclusive": Only OAuth will be available. Clients which require
	///   legacy authentication will be unable to log in.
	///
	/// default: "hybrid"
	#[serde(default)]
	compatibility_mode: OAuthMode,

	/// display: hidden
	#[serde(default)]
	pub oidc: Option<OidcConfig>,

	/// display: hidden
	#[serde(default)]
	pub clients: HashMap<String, OAuthClient>,
}

impl OauthConfig {
	#[must_use]
	pub fn compatibility_mode(&self) -> OAuthMode {
		if self.oidc.is_some() {
			OAuthMode::Exclusive
		} else {
			self.compatibility_mode
		}
	}
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OAuthMode {
	Disabled,
	#[default]
	Hybrid,
	Exclusive,
}

impl OAuthMode {
	#[must_use]
	pub fn uiaa_available(&self) -> bool { matches!(self, Self::Disabled | Self::Hybrid) }

	#[must_use]
	pub fn oauth_available(&self) -> bool { matches!(self, Self::Hybrid | Self::Exclusive) }
}

#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.oauth.oidc",
	optional = "true",
	subheader = "\
# Uncommenting this section will enable Continuwuity's support for
# authenticating users using an OpenID Connect-compatible identity provider.
# This is referred to as \"delegated authentication\".
#
# IMPORTANT NOTE: When delegated authentication is active, Continuwuity will behave as if
# the `global.oauth.compatibility_mode` setting is set to `exclusive`.
# Matrix clients which do not support OAuth login (also referred to as \"next-gen auth\") will \
	             NOT be able
# to log in while delegated authentication is active."
)]
pub struct OidcConfig {
	/// The OIDC issuer URL. Continuwuity will use OpenID Connect Discovery to
	/// automatically fetch the identity provider's metadata from this URL.
	/// Generally you should set this to the base domain your identity provider
	/// runs on.
	pub discovery_url: String,

	/// The OAuth client ID for Continuwuity to use when communicating with the
	/// identity provider.
	pub client_id: ClientId,

	/// The OAuth client secret for Continuwuity to use when communicating with
	/// the identity provider.
	pub client_secret: Option<ClientSecret>,

	/// A path to a file which Continuwuity will read the client secret from.
	/// If this option is set, it will override `client_secret`.
	///
	/// The server will fail to start if the file cannot be read.
	pub client_secret_file: Option<PathBuf>,

	/// Additional scopes Continuwuity should request from the IDP. This may be
	/// necessary to access certain claims. Continuwuity always requests the
	/// `openid` scope, regardless of the contents of this option,
	/// and will also request the `profile` scope by default if this option is
	/// not set.
	///
	/// default: ["profile"]
	#[serde(default = "default_additional_scopes")]
	pub additional_scopes: Vec<Scope>,

	/// Additional trusted audiences that Continuwuity will accept in the `aud`
	/// claim of the OIDC token returned by the IDP. If your identity
	/// provider includes other values in the `aud` claim in addition to the
	/// client ID, they must be listed here for Continuwuity to accept them.
	///
	/// Most deployments will not need to set this, because most identity
	/// providers only include the client ID in the `aud` claim by default.
	///
	/// default: []
	#[serde(default)]
	pub additional_trusted_audiences: BTreeSet<Audience>,

	/// The name of the identity provider. If this is set, the login page's
	/// button reads "Continue with <name>" instead of just "Continue".
	///
	/// example: "Kanidm"
	pub provider_name: Option<String>,

	/// The URL of an icon for the identity provider, shown on the login page
	/// next to its name.
	///
	/// example: "https://idm.example.com/pkg/img/logo-square.svg"
	pub provider_icon: Option<Url>,

	/// Whether the user should be prompted to choose a localpart
	/// when signing in for the first time. If this is `false`, Continuwuity
	/// will attempt to use the value of the `preferred_username_claim`
	/// (see below) as the user's localpart. Authentication will
	/// fail if this claim is missing or is not a valid localpart.
	///
	/// default: true
	#[serde(default = "true_fn")]
	pub prompt_for_localpart: bool,

	/// The claim to use for the user's localpart, if `prompt_for_localpart` is
	/// false.
	///
	/// default: "preferred_username"
	#[serde(default = "default_preferred_username_claim")]
	pub preferred_username_claim: String,

	/// The claim which will be used to set the user's email address,
	/// either on initial registration or on every login depending on
	/// the value of `profile_key_import_mode`. Continuwuity assumes that
	/// the IDP has taken care of verifying that the user controls the email
	/// address it provides.
	///
	/// This option does nothing if SMTP is not configured.
	///
	/// If this option is set, and `profile_key_import_mode` is `on_login`,
	/// users will not be able to change their email addresses themselves.
	///
	/// default: "email"
	pub email_claim: Option<String>,

	/// Defines how claims returned from the IDP should be mapped to a user's
	/// profile data. The profile field named in each key will be set from the
	/// claim named in the corresponding value when the user first registers,
	/// and possibly on subsequent logins as well, depending on the value of
	/// `profile_key_import_mode` (see below).
	///
	/// Per-room overrides to the user's display name or avatar will be
	/// preserved by the import process.
	///
	/// SECURITY NOTE: For the following profile fields, Continuwuity will treat
	/// the value of the mapped claim as an HTTP URL and upload the file located
	/// at that URL to its internal media repository:
	///
	/// - `avatar_url`
	/// - `chat.commet.profile_banner`
	///
	/// If you map these fields to claims, make sure your users cannot set those
	/// claims to arbitrary URLs.
	///
	/// default: { displayname = "name" }
	#[serde(default = "default_profile_key_map")]
	pub profile_key_map: HashMap<String, String>,

	/// When profile keys should be imported from the IDP's claims.
	///
	/// - "on_registration": Listed keys will be imported once, when the user
	///   logs in for the first time and their shadow account is created.
	/// - "on_login": Listed keys will be imported every time the user logs in.
	///   Additionally, users will not be able to manually edit any listed keys
	///   through their Matrix client.
	///
	/// default: "on_registration"
	#[serde(default)]
	pub profile_key_import_mode: OidcProfileKeyImportMode,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OidcProfileKeyImportMode {
	#[default]
	OnRegistration,
	OnLogin,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum TrustedServer {
	Config(TrustedServerConfig),
	Name(OwnedServerName),
}

impl TrustedServer {
	#[must_use]
	pub fn server_name(&self) -> &ServerName {
		match self {
			| Self::Name(server_name) => server_name,
			| Self::Config(config) => &config.server_name,
		}
	}

	#[must_use]
	pub fn verify_keys(&self) -> &[Base64] {
		let Self::Config(config) = self else {
			return &[];
		};
		config.verify_keys.as_slice()
	}
}

#[derive(Clone, Debug, Deserialize)]
pub struct TrustedServerConfig {
	pub server_name: OwnedServerName,
	#[serde(default)]
	pub verify_keys: Vec<Base64>,
}

impl TrustedServerConfig {
	#[must_use]
	pub fn new(server_name: OwnedServerName) -> Self {
		Self { server_name, verify_keys: Vec::new() }
	}
}

#[derive(Debug)]
pub struct PerMinuteRatelimiter<K: Hash + Eq + Clone> {
	ratelimiter: DefaultKeyedRateLimiter<K>,
}

impl<K: Hash + Eq + Clone> PerMinuteRatelimiter<K> {
	fn new(quota: Quota) -> Self { Self { ratelimiter: RateLimiter::keyed(quota) } }
}

impl<K: Hash + Eq + Clone> Deref for PerMinuteRatelimiter<K> {
	type Target = DefaultKeyedRateLimiter<K>;

	fn deref(&self) -> &Self::Target { &self.ratelimiter }
}

impl<'de, K: Hash + Eq + Clone> Deserialize<'de> for PerMinuteRatelimiter<K> {
	fn deserialize<D>(deserializer: D) -> std::prelude::v1::Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		let max_burst = NonZero::<u32>::deserialize(deserializer)?;

		Ok(Self::new(Quota::per_minute(max_burst)))
	}
}

#[derive(Clone, Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.oauth.clients.\"$id\"",
	optional = "true",
	subheader = "\
# Use this section to add static OAuth clients for bots and automation.
# Clients added here may use the client credentials OAuth grant to authorize
# themselves with Continuwuity.
#
# Make sure to replace `$id` in the header with your client ID of choice! You can
# add more copies of this section with different IDs to add multiple clients.
#
# Because the client credentials grant authorizes the client as itself, without
# an attached user, clients that use it will not be able to access most of the Matrix
# client-server API. Administrative functionality that does not require a user
# will still be available."
)]
pub struct OAuthClient {
	/// The client's client secret.
	///
	/// This must be supplied as the `client_secret` parameter when requesting
	/// an access token with the OAuth 2.0 token endpoint. Continuwuity does
	/// not check the `Authorization` header for requests to this endpoint.
	pub client_secret: String,

	/// A list of scopes that the client may request. Continuwuity allows static
	/// clients to request the following scopes:
	///
	/// - "urn:matrix:client:cc.c10y.msc4484.server_administration" (MSC4484):
	///   This scope grants access to the Matrix server administration APIs, as
	///   well as Continuwuity's internal admin API (currently a work in
	///   progress).
	/// - "urn:matrix:client:api:*": This scope grants access to the Matrix
	///   client-server API. Most endpoints require an authenticated Matrix user
	///   and thus will not be usable by static clients.
	///
	/// The `urn:matrix:client:device:<id>` scope may not be requested by static
	/// clients.
	///
	/// Scopes listed here are not granted by default. The client must
	/// explicitly include them in the `scope` parameter of its access token
	/// request.
	///
	/// default: []
	pub scopes: BTreeSet<OAuthClientScope>,
}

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

impl Config {
	/// Returns the capped linear retry delay for a federation send attempt.
	#[must_use]
	pub fn sender_retry_backoff(&self, attempt: u32) -> Duration {
		crate::utils::linear_backoff(
			Duration::from_secs(self.sender_retry_backoff_base),
			Duration::from_secs(self.sender_retry_backoff_limit),
			attempt,
		)
	}

	/// Get the base domain to use for user-facing URLs.
	#[must_use]
	pub fn get_client_domain(&self) -> Url {
		self.well_known.client.clone().unwrap_or_else(|| {
			let host = self.server_name.host();
			format!("https://{host}")
				.as_str()
				.try_into()
				.expect("server name should be a valid host")
		})
	}

	/// Contact for the VAPID `sub` claim.
	#[must_use]
	pub fn webpush_vapid_contact(&self) -> Url {
		self.get_client_domain()
			.join("/_continuwuity/about")
			.expect("about page is a valid path")
	}

	/// Pre-initialize config
	pub fn load(paths: &[PathBuf]) -> Result<Figment> {
		let envs = [
			Env::var("CONDUIT_CONFIG"),
			Env::var("CONDUWUIT_CONFIG"),
			Env::var("CONTINUWUITY_CONFIG"),
		];
		let mut config = envs
			.into_iter()
			.flatten()
			.map(Toml::file)
			.chain(paths.iter().cloned().map(Toml::file))
			.fold(Figment::new(), |config, file| config.merge(file.nested()))
			.merge(Env::prefixed("CONDUIT_").global().split("__"))
			.merge(Env::prefixed("CONDUWUIT_").global().split("__"))
			.merge(Env::prefixed("CONTINUWUITY_").global().split("__"));

		config = config.join(("config_paths", paths));

		Ok(config)
	}

	/// Finalize config
	pub fn new(raw_config: &Figment) -> Result<Self> {
		let config = raw_config
			.extract::<Self>()
			.map_err(|e| err!("There was a problem with your configuration file: {e}"))?;

		// don't start if we're listening on both UNIX sockets and TCP at same
		// time
		check::is_dual_listening(raw_config)?;

		Ok(config)
	}

	#[must_use]
	pub fn get_bind_addrs(&self) -> Vec<SocketAddr> {
		let mut addrs = Vec::with_capacity(
			self.get_bind_hosts()
				.len()
				.saturating_mul(self.get_bind_ports().len()),
		);
		for host in &self.get_bind_hosts() {
			for port in &self.get_bind_ports() {
				addrs.push(SocketAddr::new(*host, *port));
			}
		}

		addrs
	}

	fn get_bind_hosts(&self) -> Vec<IpAddr> {
		match &self.address.addrs {
			| Left(addr) => vec![*addr],
			| Right(addrs) => addrs.clone(),
		}
	}

	fn get_bind_ports(&self) -> Vec<u16> {
		match &self.port.ports {
			| Left(port) => vec![*port],
			| Right(ports) => ports.clone(),
		}
	}

	pub fn check(&self) -> Result<(), Error> { check(self) }

	#[cfg(debug_assertions)]
	#[inline]
	#[must_use]
	pub fn enable_challengeless_registration(&self) -> bool {
		cfg!(feature = "openreg")
			&& self.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse
	}

	#[cfg(not(debug_assertions))]
	#[inline(always)]
	#[must_use]
	pub fn enable_challengeless_registration(&self) -> bool { false }

	/// Determines whether URL previews are likely to be allowed, for the URL
	/// preview capability. Since the enabledness of url previews depends on the
	/// URL being previewed, this is a best-effort guess, aka "is the allowlist
	/// populated".
	#[must_use]
	#[inline]
	pub fn url_previews_enabled(&self) -> bool {
		!self.url_preview_domain_contains_allowlist.is_empty()
			|| !self.url_preview_url_contains_allowlist.is_empty()
	}
}

fn true_fn() -> bool { true }

fn default_address() -> ListeningAddr {
	ListeningAddr {
		addrs: Right(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()]),
	}
}

fn default_port() -> ListeningPort { ListeningPort { ports: Left(8008) } }

fn default_unix_socket_perms() -> u32 { 660 }

fn default_database_backups_to_keep() -> i16 { 1 }

fn default_db_write_buffer_capacity_mb() -> f64 { 48.0 + parallelism_scaled_f64(4.0) }

fn default_db_cache_capacity_mb() -> f64 { 512.0 + parallelism_scaled_f64(512.0) }

fn default_pdu_cache_capacity() -> u32 { parallelism_scaled_u32(50_000).saturating_add(100_000) }

fn default_cache_capacity_modifier() -> f64 { 1.0 }

fn default_auth_chain_cache_capacity() -> u32 {
	parallelism_scaled_u32(50_000).saturating_add(100_000)
}

fn default_shorteventid_cache_capacity() -> u32 {
	parallelism_scaled_u32(100_000).saturating_add(100_000)
}

fn default_eventidshort_cache_capacity() -> u32 {
	parallelism_scaled_u32(50_000).saturating_add(100_000)
}

fn default_eventid_pdu_cache_capacity() -> u32 {
	parallelism_scaled_u32(50_000).saturating_add(100_000)
}

fn default_shortstatekey_cache_capacity() -> u32 {
	parallelism_scaled_u32(100_000).saturating_add(100_000)
}

fn default_statekeyshort_cache_capacity() -> u32 {
	parallelism_scaled_u32(50_000).saturating_add(100_000)
}

fn default_servernameevent_data_cache_capacity() -> u32 {
	parallelism_scaled_u32(100_000).saturating_add(100_000)
}

fn default_stateinfo_cache_capacity() -> u32 { parallelism_scaled_u32(500).clamp(100, 12000) }

fn default_dns_cache_entries() -> u32 { 32768 }

fn default_dns_min_ttl() -> u64 { 60 * 180 }

fn default_dns_min_ttl_nxdomain() -> u64 { 60 * 60 * 24 * 3 }

fn default_dns_attempts() -> u16 { 10 }

fn default_dns_timeout() -> u64 { 10 }

fn default_ip_lookup_strategy() -> u8 { 5 }

fn default_max_request_size() -> usize {
	20 * 1024 * 1024 // Default to 20 MB
}

fn default_request_conn_timeout() -> u64 { 10 }

fn default_request_timeout() -> u64 { 35 }

fn default_request_total_timeout() -> u64 { 320 }

fn default_request_idle_timeout() -> u64 { 5 }

fn default_request_idle_per_host() -> u16 { 1 }

fn default_well_known_conn_timeout() -> u64 { 6 }

fn default_well_known_timeout() -> u64 { 10 }

fn default_federation_conn_timeout() -> u64 { 10 }

fn default_federation_timeout() -> u64 { 60 }

fn default_policy_server_request_timeout() -> u64 { 30 }

fn default_federation_idle_timeout() -> u64 { 25 }

fn default_federation_idle_per_host() -> u16 { 1 }

fn default_sender_timeout() -> u64 { 180 }

fn default_sender_idle_timeout() -> u64 { 180 }

fn default_sender_retry_backoff_base() -> u64 { 10 }

fn default_sender_retry_backoff_limit() -> u64 { 604_800 }

fn default_appservice_timeout() -> u64 { 35 }

fn default_appservice_idle_timeout() -> u64 { 300 }

fn default_pusher_conn_timeout() -> u64 { 15 }

fn default_pusher_timeout() -> u64 { 60 }

fn default_pusher_idle_timeout() -> u64 { 15 }

fn default_max_fetch_prev_events() -> u16 { 1024 }

fn default_max_concurrent_inbound_transactions() -> usize { 150 }

fn default_remote_join_pdu_queue_capacity() -> usize { 50 }

fn default_transaction_id_cache_max_age_secs() -> u64 { 60 * 60 * 2 }

fn default_transaction_id_cache_max_entries() -> usize { 8192 }

fn default_tracing_flame_filter() -> String {
	cfg!(debug_assertions)
		.then_some("trace,h2=off")
		.unwrap_or("info")
		.to_owned()
}

fn default_otlp_filter() -> String {
	cfg!(debug_assertions)
		.then_some("trace,h2=off")
		.unwrap_or("info")
		.to_owned()
}

fn default_tracing_flame_output_path() -> String { "./tracing.folded".to_owned() }

fn default_trusted_servers() -> Vec<TrustedServer> {
	let trusted_servers = vec![
		ruma::owned_server_name!("continuwuity.org"),
		ruma::owned_server_name!("continuwuity.rocks"),
		ruma::owned_server_name!("matrix.org"),
	];
	trusted_servers
		.into_iter()
		.map(TrustedServer::Name)
		.collect()
}

/// do debug logging by default for debug builds
#[must_use]
pub fn default_log() -> String {
	cfg!(debug_assertions)
		.then_some("debug")
		.unwrap_or("info")
		.to_owned()
}

#[must_use]
pub fn default_log_span_events() -> String { "none".into() }

fn default_notification_push_path() -> String { "/_matrix/push/v1/notify".to_owned() }

fn default_openid_token_ttl() -> u64 { 60 * 60 }

fn default_login_token_ttl() -> u64 { 2 * 60 * 1000 }

fn default_turn_ttl() -> u64 { 60 * 60 * 24 }

fn default_presence_idle_timeout_s() -> u64 { 5 * 60 }

fn default_presence_offline_timeout_s() -> u64 { 30 * 60 }

fn default_typing_federation_timeout_s() -> u64 { 30 }

fn default_typing_client_timeout_min_s() -> u64 { 15 }

fn default_typing_client_timeout_max_s() -> u64 { 45 }

fn default_rocksdb_recovery_mode() -> u8 { 1 }

fn default_rocksdb_log_level() -> String { "error".to_owned() }

fn default_rocksdb_log_time_to_roll() -> usize { 0 }

fn default_rocksdb_max_log_files() -> usize { 3 }

fn default_rocksdb_max_log_file_size() -> usize {
	// 4 megabytes
	4 * 1024 * 1024
}

fn default_rocksdb_parallelism_threads() -> usize { 0 }

fn default_rocksdb_compression_algo() -> String {
	cfg!(feature = "zstd_compression")
		.then_some("zstd")
		.unwrap_or("none")
		.to_owned()
}

fn default_rocksdb_wal_compression() -> String { "zstd".to_owned() }

/// Default RocksDB compression level is 32767, which is internally read by
/// RocksDB as the default magic number and translated to the library's default
/// compression level as they all differ. See their `kDefaultCompressionLevel`.
#[allow(clippy::doc_markdown)]
fn default_rocksdb_compression_level() -> i32 { 32767 }

/// Default RocksDB compression level is 32767, which is internally read by
/// RocksDB as the default magic number and translated to the library's default
/// compression level as they all differ. See their `kDefaultCompressionLevel`.
#[allow(clippy::doc_markdown)]
fn default_rocksdb_bottommost_compression_level() -> i32 { 32767 }

fn default_rocksdb_stats_level() -> u8 { 1 }

// I know, it's a great name
#[must_use]
#[inline]
pub fn default_default_room_version() -> RoomVersionId { RoomVersionId::V12 }

fn default_extremity_threshold() -> u8 { 10 }

fn default_ip_range_denylist() -> Vec<String> {
	vec![
		"127.0.0.0/8".to_owned(),
		"10.0.0.0/8".to_owned(),
		"172.16.0.0/12".to_owned(),
		"192.168.0.0/16".to_owned(),
		"100.64.0.0/10".to_owned(),
		"192.0.0.0/24".to_owned(),
		"169.254.0.0/16".to_owned(),
		"192.88.99.0/24".to_owned(),
		"198.18.0.0/15".to_owned(),
		"192.0.2.0/24".to_owned(),
		"198.51.100.0/24".to_owned(),
		"203.0.113.0/24".to_owned(),
		"224.0.0.0/4".to_owned(),
		"::1/128".to_owned(),
		"fe80::/10".to_owned(),
		"fc00::/7".to_owned(),
		"2001:db8::/32".to_owned(),
		"ff00::/8".to_owned(),
		"fec0::/10".to_owned(),
	]
}

fn default_url_preview_max_spider_size() -> usize {
	256_000 // 256KB
}

fn default_url_preview_timeout() -> u64 { 120 }

fn default_new_user_displayname_suffix() -> String { "🏳️‍⚧️".to_owned() }

fn default_sentry_endpoint() -> Option<Url> { None }

fn default_sentry_traces_sample_rate() -> f32 { 0.15 }

fn default_sentry_filter() -> String { "info".to_owned() }

fn default_startup_netburst_keep() -> i64 { 50 }

fn default_admin_log_capture() -> String {
	cfg!(debug_assertions)
		.then_some("debug")
		.unwrap_or("info")
		.to_owned()
}

fn default_admin_room_tag() -> String { "m.server_notice".to_owned() }

#[must_use]
#[allow(clippy::as_conversions, clippy::cast_precision_loss)]
pub fn parallelism_scaled_f64(val: f64) -> f64 { val * (sys::available_parallelism() as f64) }

#[must_use]
#[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
pub fn parallelism_scaled_u32(val: u32) -> u32 {
	val.saturating_mul(sys::available_parallelism() as u32)
}

#[must_use]
pub fn parallelism_scaled(val: usize) -> usize {
	val.saturating_mul(sys::available_parallelism())
}

fn default_db_pool_workers() -> usize {
	sys::available_parallelism()
		.saturating_mul(4)
		.clamp(32, 1024)
}

fn default_db_pool_workers_limit() -> usize { 64 }

fn default_db_pool_queue_mult() -> usize { 4 }

fn default_stream_width_default() -> usize { 32 }

fn default_stream_width_scale() -> f32 { 1.0 }

fn default_stream_amplification() -> usize { 1024 }

fn default_client_receive_timeout() -> u64 { 75 }

fn default_client_request_timeout() -> u64 { 180 }

fn default_client_response_timeout() -> u64 { 120 }

fn default_client_shutdown_timeout() -> u64 { 15 }

fn default_sender_shutdown_timeout() -> u64 { 5 }

fn default_terms_language() -> String { "en".to_owned() }

fn default_preferred_username_claim() -> String { "preferred_username".to_owned() }

fn default_profile_key_map() -> HashMap<String, String> {
	HashMap::from_iter([(ProfileFieldName::DisplayName.to_string(), "name".to_owned())])
}

fn default_unauthenticated_request_ratelimit<K: Hash + Eq + Clone>() -> PerMinuteRatelimiter<K> {
	PerMinuteRatelimiter::new(Quota::per_minute(30.try_into().unwrap()))
}

fn default_delayed_events_max_delay_ms() -> u64 { 7 * 24 * 60 * 60 * 1000 }

fn default_delayed_events_max_scheduled() -> u64 { 100 }

fn default_additional_scopes() -> Vec<Scope> { vec![Scope::new("profile".to_owned())] }

fn default_max_room_worker_backpressure() -> usize { 1024 }
fn default_max_room_worker_lifetime() -> u64 { 300 }

// NOTE: This must be declared *after* every config struct in this file. The
// example config generator writes sections in macro expansion order, and the
// `global` section truncates the file, so declaring this module any earlier
// causes its sections to be wiped from the generated example config.
pub mod experiments;
