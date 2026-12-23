use std::{
	net::{IpAddr, Ipv4Addr, Ipv6Addr},
	path::PathBuf,
};

use conduwuit_macros::config_example_generator;
use either::{Either, Left, Right};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.listener",
	undocumented = "# This item is undocumented. Please contribute documentation for it.",
	header = "### HTTP listener configuration"
)]
pub struct ListenerConfig {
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
	pub(crate) address: ListeningAddr,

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
	pub(crate) port: ListeningPort,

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
	/// default: []
	#[serde(default)]
	pub accepted_ip_sources: Vec<String>,

	/// Max request size for file uploads in bytes. Defaults to 20MB.
	/// Also limits incoming federated media.
	///
	/// default: 20971520
	#[serde(default = "default_max_request_size")]
	pub max_request_size: usize,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(transparent)]
pub(crate) struct ListeningPort {
	#[serde(with = "either::serde_untagged")]
	pub(crate) ports: Either<u16, Vec<u16>>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(transparent)]
pub(crate) struct ListeningAddr {
	#[serde(with = "either::serde_untagged")]
	pub(crate) addrs: Either<IpAddr, Vec<IpAddr>>,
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

config_defaults! {
	default_address: ListeningAddr = ListeningAddr {
		addrs: Right(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()]),
	};
	default_port: ListeningPort = ListeningPort { ports: Left(8008) };
	default_unix_socket_perms: u32 = 660;
	default_max_request_size: usize = 20 * 1024 * 1024;
}
