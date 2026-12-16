use std::{
	net::{IpAddr, SocketAddr},
	sync::Arc,
};

use hickory_resolver::{Resolver, net::runtime::TokioRuntimeProvider};
use ipaddress::IPAddress;
use reqwest::dns::{Addrs, Resolving};

/// A simple struct to implement reqwest::dns::Resolve, as that is what's
/// required by the reqwest client builder. Most code is based on
/// reqwest::dns::HickoryDnsResolver, which we here have to almost re-create
/// because it's pub(crate) instead of pub:
pub struct DnsResolver {
	resolver: Arc<TokioResolver>,
	filter: Option<Arc<AddressFilter>>,
}

pub(crate) struct AddressFilter {
	pub(crate) denylist: Arc<[IPAddress]>,
	pub(crate) exempt_hosts: Vec<String>,
}

type TokioResolver = Resolver<TokioRuntimeProvider>;

impl DnsResolver {
	pub(crate) fn new(resolver: Arc<TokioResolver>) -> Self { Self { resolver, filter: None } }

	pub(crate) fn filtered(resolver: Arc<TokioResolver>, filter: AddressFilter) -> Self {
		Self { resolver, filter: Some(Arc::new(filter)) }
	}

	async fn lookup(
		resolver: Arc<TokioResolver>,
		filter: Option<Arc<AddressFilter>>,
		name: &str,
	) -> Result<Addrs, Box<dyn std::error::Error + Send + Sync>> {
		let lookup = resolver.lookup_ip(name).await?;
		let mut addrs: Vec<IpAddr> = lookup.iter().collect();

		let normalised = name.trim_end_matches('.');
		if let Some(filter) = filter.filter(|filter| {
			!filter
				.exempt_hosts
				.iter()
				.any(|host| host.trim_end_matches('.').eq_ignore_ascii_case(normalised))
		}) {
			addrs.retain(|&ip| !super::ip_denied(&filter.denylist, ip));

			if addrs.is_empty() {
				return Err(format!("{name} only resolves to denied addresses").into());
			}
		}

		Ok(Box::new(SocketAddrs { iter: addrs.into_iter() }))
	}
}

struct SocketAddrs {
	iter: std::vec::IntoIter<IpAddr>,
}

impl Iterator for SocketAddrs {
	type Item = SocketAddr;

	fn next(&mut self) -> Option<Self::Item> {
		self.iter.next().map(|ip_addr| SocketAddr::new(ip_addr, 0))
	}
}

impl reqwest::dns::Resolve for DnsResolver {
	fn resolve(&self, name: reqwest::dns::Name) -> Resolving {
		let resolver = self.resolver.clone();
		let filter = self.filter.clone();
		Box::pin(async move { Self::lookup(resolver, filter, name.as_str()).await })
	}
}

// openidconnect is weird and vendors reqwest (?), therefore we have to
// completely re-implement Resolve with different types
impl openidconnect::reqwest::dns::Resolve for DnsResolver {
	fn resolve(&self, name: openidconnect::reqwest::dns::Name) -> Resolving {
		let resolver = self.resolver.clone();
		let filter = self.filter.clone();
		Box::pin(async move { Self::lookup(resolver, filter, name.as_str()).await })
	}
}
