use std::{collections::BTreeMap, fmt::Debug, time::Duration};

use conduwuit_macros::config_example_generator;
use regex::RegexSet;
use ruma::{OwnedServerName, OwnedServerSigningKeyId, api::federation::discovery::OldVerifyKey};
use serde::Deserialize;

use crate::config::TrustedServer;

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.federation",
	optional = "true"
)]
pub struct Federation {
	/// Controls whether federation (inbound and outbound) is allowed or not.
	///
	/// It is not recommended to disable this after the server has started
	/// federating with other servers.
	///
	/// default: true
	#[serde(default = "super::true_fn")]
	pub enable: bool,

	/// Allows continuwuity to federate with itself.
	///
	/// Usually, this happening is a bug, however there are specific situations
	/// where it is not. You should not enable this unless you know why you are
	/// enabling it.
	///
	/// default: false
	#[serde(default)]
	pub allow_loopback: bool,

	/// Allows other servers to query this server's public room directory.
	///
	/// If you want your published room directory to be accessed by users that
	/// aren't on your homeserver, you will want to set this to `true`. It is
	/// `false` by default to prevent room spiders using federated room
	/// directories as scraping targets.
	///
	/// When `false`, only local users can see the public room directory. This
	/// is pointless if you're the only user.
	///
	/// default: false
	#[serde(default)]
	pub expose_public_room_directory: bool,

	/// Allows users on other servers to see the device names of users on this
	/// server.
	///
	/// This is usually undesired due to the privacy implications, and hence is
	/// disabled (`false`) by default. Note that local users can always see the
	/// device names of other local users, regardless of this setting.
	///
	/// default: false
	#[serde(default)]
	pub expose_device_names: bool,

	/// Allows users on remote servers to see the global profiles of users on
	/// this server.
	///
	/// Usually you want this to be enabled (`true`, the default) because while
	/// basic per-room profile information can always be displayed, this is
	/// limited to display names and avatars. If you want remote users to be
	/// able to see things like timezone information, setting this to `false`
	/// will break that.
	///
	/// The main use-case for disabling this (`false`) is if you run bridges.
	/// Since federation requests carry no information about who is requesting
	/// profile data (and malicious servers can just lie), there is no
	/// constraint that only users who share rooms can see each others'
	/// profiles. This presents a problem when you run bridges, as snooping
	/// remote users may be able to enumerate your contacts by specifically
	/// asking for the profiles of bridge puppet users.
	///
	/// Local users can always see the profiles of other users on the same
	/// homeserver, and this configuration option does not control whether local
	/// users can request the global profiles of users on other servers.
	///
	/// default: true
	#[serde(default = "super::true_fn", alias = "allow_profile_lookup_federation_requests")]
	pub expose_local_profiles: bool,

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
	/// By default, both trusted servers and origin servers are queried in
	/// parallel, and handled on a first-come-first-serve basis, meaning the
	/// server always uses the fastest response(s).
	///
	/// If you wish to prioritise handling responses from trusted servers
	/// *before* handling responses from origin servers, set this to true.
	#[serde(default)]
	pub prioritise_trusted_server_queries: bool,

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
	/// The map key should be the key ID, expired_ts should be unix
	/// milliseconds, and the actual key value should be the unpadded base64
	/// representation of the public key component of the expired signing key.
	///
	/// default:
	#[serde(default)]
	pub old_verify_keys: Option<BTreeMap<OwnedServerSigningKeyId, OldVerifyKey>>,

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

	/// Limits the maximum size of gaps the server is willing to fill when
	/// receiving an event that has missing ancestors.
	///
	/// default: 1024
	///
	/// display: hidden
	#[serde(default = "default_max_fetch_prev_events")]
	pub max_fetch_prev_events: u16,

	/// How many incoming federation transactions the server is willing to be
	/// processing at any given time before it becomes overloaded and starts
	/// rejecting further transactions until some slots become available.
	///
	/// Setting this value too low or too high may result in unstable
	/// federation, and setting it too high may cause runaway resource usage.
	///
	/// Usually this limit should not be reached if continuwuity is healthy, as
	/// transactions typically take less than half a second each. This may not
	/// be the case if the server has been offline or unreachable for some time.
	///
	/// default: 150
	#[serde(default = "default_max_concurrent_inbound_transactions")]
	pub max_concurrent_inbound_transactions: usize,

	/// Maximum number of inbound events to keep queued while completing a
	/// remote join.
	///
	/// Joining a room remotely can take a long time, especially if it is large.
	/// However, as soon as your server starts joining, other servers think it
	/// is already ready to participate. Consequently, they may start sending
	/// messages this server can't actually process yet. Continuwuity keeps
	/// these in a queue that is processed once continuwuity finishes joining
	/// and has all the information it needs to handle them.
	///
	/// For a frame of reference, the worst-case size of a single event is 64KiB
	/// (65565 bytes). When changing this value, you should assume that every
	/// event is this size to avoid continuwuity using too much memory while
	/// joining a room. The default value thus allows a queue size of up to
	/// 10MiB.
	///
	/// Events received that overload this queue are dropped entirely, relying
	/// on remote servers trying again later.
	///
	/// default: 160
	#[serde(default = "default_remote_join_pdu_queue_capacity")]
	pub remote_join_pdu_queue_capacity: usize,

	/// Maximum age (in seconds) for cached federation transaction responses.
	/// Entries older than this will be removed during cleanup.
	///
	///
	/// default: 7200 (2 hours)
	///
	/// display: hidden
	#[serde(default = "default_transaction_id_cache_max_age_secs")]
	pub transaction_id_cache_max_age_secs: u64,

	/// Maximum number of cached federation transaction responses.
	/// When the cache exceeds this limit, older entries will be removed.
	///
	/// default: 8192
	///
	/// display: hidden
	#[serde(default = "default_transaction_id_cache_max_entries")]
	pub transaction_id_cache_max_entries: usize,

	//display: nested
	pub connection: FederationConnectivity,

	/// display: nested
	pub sender: FederationSender,
}

config_defaults! {
	default_trusted_servers: Vec<TrustedServer> = vec![
		TrustedServer::Name("continuwuity.org".try_into().unwrap()),
		TrustedServer::Name("continuwuity.rocks".try_into().unwrap()),
		TrustedServer::Name("matrix.org".try_into().unwrap()),
	];
	default_max_fetch_prev_events: u16 = 1024;
	default_max_concurrent_inbound_transactions: usize = 150;
	default_remote_join_pdu_queue_capacity: usize = 160;
	default_transaction_id_cache_max_age_secs: u64 = 7200;
	default_transaction_id_cache_max_entries: usize = 8192;
}

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.federation.connection",
	optional = "true",
	header = "\n# Federation connection settings",
	subheader = "# You can usually leave all of these at their defaults."
)]
pub struct FederationConnectivity {
	/// The maximum number of seconds to wait for the TCP connection to
	/// establish when performing server-to-server destination resolution.
	///
	/// default: 5
	#[serde(default = "default_well_known_conn_timeout")]
	pub well_known_connect_timeout: u64,

	/// The maximum number of seconds to wait for the entire well-known
	/// resolution request to complete. This encompasses the time it takes to
	/// establish the TCP connection, so should not be less than the value of
	/// `well_known_conn_timeout`.
	///
	/// default: 10
	#[serde(default = "default_well_known_timeout")]
	pub well_known_request_timeout: u64,

	/// The maximum number of seconds to wait for the TCP connection to
	/// establish when performing federation requests (requests to other
	/// homeservers).
	///
	/// This should not be set to high values, as improperly decommissioned
	/// homeservers may not answer HTTP requests and consequently can cause a
	/// connection attempt to hang for this many seconds.
	///
	/// default: 5
	#[serde(default = "default_federation_conn_timeout")]
	pub general_connection_timeout: u64,

	/// The maximum number of seconds to wait for entire federation requests
	/// (requests to other homeservers) to complete, including the time taken to
	/// establish the connection.
	///
	/// This should be a meaningfully high value, and no less than 30, as many
	/// federation operations can take a long time to complete.
	/// Requests to join rooms over federation automatically use 6x this value,
	/// so by default a join request can take up to 360 seconds.
	///
	/// You may need to increase this if you have a low-bandwidth connection and
	/// spend a lot of time waiting for data downloads to complete. This is
	/// mainly noticeable if your server is using all of your download speed,
	/// and still taking a long time.
	///
	/// default: 60
	#[serde(default = "default_federation_timeout")]
	pub general_request_timeout: u64,

	/// The maximum number of seconds to wait for policy server requests.
	///
	/// This number should be somewhat low, as policy servers are usually very
	/// fast, but under load they may be slow. Policy servers have to approve
	/// events before they can be sent, which means a slow policy server may
	/// make a room unusable if this value is set too low.
	///
	/// This value must be lower than `federation_timeout`, otherwise the
	/// federation timeout will take priority.
	///
	/// default: 10
	#[serde(default = "default_policy_server_request_timeout")]
	pub policy_server_request_timeout: u64,

	/// How long, in seconds, to keep idle TCP connections alive to remote
	/// servers.
	///
	/// There is not much value in lowering this setting, but diminishing
	/// returns will be reached quickly if raised. This setting only affects
	/// non-transaction federation requests, which are significantly less
	/// common, and thus re-using the connection is less frequent.
	///
	/// default: 25
	#[serde(default = "default_federation_idle_timeout")]
	pub general_idle_timeout: u64,

	/// The maximum number of seconds to wait for remote servers to process a
	/// transaction.
	///
	/// This value should be on the higher end, as sometimes remote servers can
	/// take a while to process a transaction, especially if they're behind in
	/// the relevant rooms (e.g. recovering from downtime). Since sending
	/// multiple concurrent transactions is not allowed, giving up on a request
	/// too early may cause federation connectivity to degrade.
	///
	/// default: 180
	#[serde(default = "default_sender_timeout")]
	pub sender_request_timeout: u64,

	/// How long, in seconds, to keep idle TCP connections alive to remote
	/// servers for the purposes of sending them transactions.
	///
	/// Since participating in rooms often involves sending events, typing
	/// indicators, read receipts, presence, encryption keys, etc, this flavour
	/// of request is the most common and most active. Consequently, having a
	/// high idle timeout allows a connection to be re-used, avoiding the
	/// expensive and slow TCP handshake process otherwise necessary.
	///
	/// default: 180
	#[serde(default = "default_sender_idle_timeout")]
	pub sender_idle_timeout: u64,
}

config_defaults! {
	default_well_known_conn_timeout: u64 = 6;
	default_well_known_timeout: u64 = 10;
	default_federation_conn_timeout: u64 = 10;
	default_federation_timeout: u64 = 60;
	default_policy_server_request_timeout: u64 = 30;
	default_federation_idle_timeout: u64 = 25;
	default_sender_timeout: u64 = 180;
	default_sender_idle_timeout: u64 = 180;
}

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.federation.sender",
	optional = "true",
	header = "\n# Federation sender configuration (advanced)"
)]
pub struct FederationSender {
	/// Enables retrying all unsent transactions to remote servers immediately
	/// after starting the server.
	///
	/// Disabling this (`false`) will result in transactions that did not finish
	/// sending to remote servers before the last shutdown will not be retried
	/// until there is more data to send. Usually, this is fine, but may result
	/// in inactive rooms (like direct messages) potentially missing some
	/// messages until more are sent.
	///
	/// On the other hand, disabling startup netburst may greatly improve
	/// startup performance, especially if your server is in large and/or old
	/// rooms.
	///
	/// default: true
	#[serde(default = "super::true_fn")]
	pub enable_startup_netburst: bool,

	/// The number of transactions that fail to deliver to keep in the netburst
	/// queue.
	///
	/// Set this value to 0 to never store the buffer (akin to setting
	/// startup_netburst=false). Set it to `-1` to disable the size limit of the
	/// queue.
	///
	/// Storing lots of transactions this way may use a lot of storage. It is
	/// recommended you leave this setting at its default value unless you are
	/// turning it off.
	///
	/// default: 50
	#[serde(default = "default_startup_netburst_keep")]
	pub startup_netburst_buffer_size: i64,

	/// Number of sender task futures. Default is
	/// '0' which means the value is determined internally, likely matching the
	/// number of tokio worker-threads or number of cores, etc. Override by
	/// setting a non-zero value.
	///
	/// default: 0
	///
	/// display: hidden
	#[serde(default)]
	pub worker_count: usize,

	/// Federation sender retry backoff base (seconds).
	///
	/// This period will be doubled for each failed federation request until
	/// either the remote server becomes healthy, or the value is clamped to
	/// `retry_backoff_limit`.
	///
	/// default: 10
	#[serde(default = "default_sender_retry_backoff_base")]
	pub retry_backoff_base: u64,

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
	pub retry_backoff_limit: u64,
}

impl FederationSender {
	/// Returns the capped linear retry delay for a federation send attempt.
	#[must_use]
	pub fn calculate_retry_backoff(&self, attempt: u32) -> Duration {
		crate::utils::linear_backoff(
			Duration::from_secs(self.retry_backoff_base),
			Duration::from_secs(self.retry_backoff_limit),
			attempt,
		)
	}
}

config_defaults! {
	default_startup_netburst_keep: i64 = 50;
	default_sender_retry_backoff_base: u64 = 10;
	default_sender_retry_backoff_limit: u64 = 604_800;
}
