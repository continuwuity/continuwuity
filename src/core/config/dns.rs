use std::fmt::Debug;

use conduwuit_macros::config_example_generator;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.dns",
	optional = "true"
)]
pub struct DNS {
	/// DNS servers to use instead of system defaults. Does NOT accept IP:Port
	/// pairs, only plain IPs. IPv6 addresses should be without brackets.
	///
	/// Uses system configuration (/etc/resolv.conf) if empty.
	///
	/// example:
	/// ["8.8.8.8", "8.8.4.4", "2001:4860:4860::8888", "2001:4860:4860::8844"]
	///
	/// DNS resolvers have to be able to sustain several thousand queries per second. Resolvers like systemd-resolved and Cloudflare's 1.1.1.1 cannot do this. Read more here: https://continuwuity.org/guides/dns
	///
	/// default: []
	#[serde(default)]
	pub resolvers: Vec<String>,

	/// Maximum entries stored in DNS memory-cache. The size of an entry may
	/// vary so please take care if raising this value excessively. Only
	/// decrease this when using an external DNS cache. Please note that
	/// systemd-resolved does *not* count as an external cache, even when
	/// configured to do so.
	///
	/// Set this to zero if you are using an external caching DNS resolver, like
	/// Unbound.
	///
	/// default: 32768
	#[serde(default = "default_dns_cache_entries")]
	pub cache_entries: u32,

	/// Minimum time-to-live in seconds for NXDOMAIN entries in the DNS cache.
	/// This value is critical for the server to federate efficiently.
	/// NXDOMAIN's are assumed to not be returning to the federation and
	/// aggressively cached rather than constantly rechecked.
	///
	/// Defaults to 3 days as these are *very rarely* false negatives.
	///
	/// default: 259200
	#[serde(default = "default_dns_min_ttl_nxdomain")]
	pub nxdomain_minimum_ttl: u64,

	/// Number of DNS nameserver retries after a timeout or error.
	///
	/// default: 10
	#[serde(default = "default_dns_attempts")]
	pub retries: u16, // TODO(nex) 10 -> 3? 10 is a lot

	/// The number of seconds to wait for a reply to a DNS query. Please note
	/// that recursive queries can take up to several seconds for some domains,
	/// so this value should not be too low, especially on slower hardware or
	/// resolvers.
	///
	/// default: 10
	#[serde(default = "default_dns_timeout")]
	pub query_timeout: u64, // TODO(nex) 10 -> 5? 10 is unusually high for a DNS timeout

	/// Retry failing queries with TCP if UDP errors.
	/// Set this to false if unsupported by nameserver.
	///
	/// default: true
	#[serde(default = "super::true_fn")]
	pub retry_with_tcp: bool,

	// TODO(nex): remove? I don't think the problem this was made for is
	// relevant now
	/// Enable using *only* TCP for querying your specified nameservers instead
	/// of UDP.
	///
	/// default: false
	///
	/// display: hidden
	#[serde(default)]
	pub query_over_tcp_only: bool,

	/// DNS A/AAAA record lookup strategy.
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
	/// the AAAA record contents.
	///
	/// If you have IPv6 networking, it is recommended to leave this value on
	/// Ipv4thenIpv6 (5), since IPv6 in federation is still rare and is also
	/// commonly misconfigured.
	///
	/// Continuwuity does not support the "happy eyeballs" algorithm yet, you
	/// have to prefer IPv4 OR IPv6 - connection failures will not degrade to
	/// the other family.
	///
	/// default: 5
	#[serde(default = "default_ip_lookup_strategy")]
	pub ip_lookup_strategy: u8,
}

config_defaults! {
	default_dns_cache_entries: u32 = 32768;
	default_dns_min_ttl_nxdomain: u64 = 60 * 60 * 24 * 3;
	default_dns_attempts: u16 = 10;
	default_dns_timeout: u64 = 10;
	default_ip_lookup_strategy: u8 = 5;
}
