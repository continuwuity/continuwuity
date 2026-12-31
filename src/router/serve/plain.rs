use std::{
	net::SocketAddr,
	sync::{Arc, atomic::Ordering},
};

use axum::Router;
#[cfg(feature = "direct_tls")]
use axum_server::tls_rustls::{RustlsConfig, bind_rustls};
use axum_server::{Handle as ServerHandle, bind};
use conduwuit::{Result, Server, debug_info, err, info, warn};
use tokio::task::JoinSet;

pub(super) async fn serve(
	server: &Arc<Server>,
	app: Router,
	handle: ServerHandle<SocketAddr>,
	addrs: Vec<SocketAddr>,
) -> Result<()> {
	let app = app.into_make_service_with_connect_info::<SocketAddr>();
	let mut join_set = JoinSet::new();

	for addr in &addrs {
		join_set
			.spawn_on(bind(*addr).handle(handle.clone()).serve(app.clone()), server.runtime());
	}

	#[cfg(feature = "direct_tls")]
	if let Some(tls) = &server.config.direct_tls {
		let address = tls.get_bind_addr();
		let config = RustlsConfig::from_pem_file(&tls.certs, &tls.key)
			.await
			.map_err(|err| err!(Config("tls", "Failed to load certificates or key: {err}")))?;

		join_set.spawn_on(
			bind_rustls(address, config)
				.handle(handle.clone())
				.serve(app.clone()),
			server.runtime(),
		);

		warn!(
			"Listening for TLS connections on {address}. If this is not a development \
			 environment, please consider using a reverse proxy."
		);
	}

	info!("Listening on {addrs:?}");
	while join_set.join_next().await.is_some() {}

	let handle_active = server
		.metrics
		.requests_handle_active
		.load(Ordering::Relaxed);
	debug_info!(
		handle_finished = server
			.metrics
			.requests_handle_finished
			.load(Ordering::Relaxed),
		panics = server.metrics.requests_panic.load(Ordering::Relaxed),
		handle_active,
		"Stopped listening on {addrs:?}",
	);

	debug_assert!(handle_active == 0, "active request handles still pending");

	Ok(())
}
