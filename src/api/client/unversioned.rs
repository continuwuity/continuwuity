use axum::{Json, extract::State, response::IntoResponse};
use conduwuit::{
	Err, Result,
	matrix::versions::{unstable_features, versions},
	metrics::PROMETHEUS_CONTENT_TYPE,
	utils::string::constant_time_eq,
};
use futures::StreamExt;
use http::{HeaderMap, header};
use ruma::{api::client::discovery::get_supported_versions, assign};

use crate::Ruma;

/// # `GET /_matrix/client/versions`
///
/// Get the versions of the specification and unstable features supported by
/// this server.
///
/// - Versions take the form MAJOR.MINOR.PATCH
/// - Only the latest PATCH release will be reported for each MAJOR.MINOR value
/// - Unstable features are namespaced and may include version information in
///   their name
///
/// Note: Unstable features are used while developing new features. Clients
/// should avoid using unstable features in their stable releases
pub(crate) async fn get_supported_versions_route(
	State(services): State<crate::State>,
	_body: Ruma<get_supported_versions::Request>,
) -> Result<get_supported_versions::Response> {
	let unstable_features = unstable_features(&services.config.experiments);

	Ok(assign!(get_supported_versions::Response::new(versions()), {
		unstable_features
	}))
}

/// # `GET /_continuwuity/server_version`
///
/// Conduwuit-specific API to get the server version, results akin to
/// `/_matrix/federation/v1/version`
pub(crate) async fn continuwuity_server_version() -> Result<impl IntoResponse> {
	Ok(Json(serde_json::json!({
		"name": conduwuit::BRANDING,
		"version": conduwuit::version(),
	})))
}

/// # `GET /_continuwuity/local_user_count`
///
/// conduwuit-specific API to return the amount of users registered on this
/// homeserver. Endpoint is disabled if federation is disabled for privacy. This
///
/// only includes active users (not deactivated, etc)
pub(crate) async fn continuwuity_local_user_count(
	State(services): State<crate::State>,
) -> Result<impl IntoResponse> {
	let user_count = services
		.users
		.stream_local_users()
		.filter_map(async |user_id| {
			if !services.users.status(&user_id).await.is_active()
				|| services.appservice.is_exclusive_user_id(&user_id)
			{
				None
			} else {
				Some(user_id)
			}
		})
		.count()
		.await;

	Ok(Json(serde_json::json!({
		"count": user_count
	})))
}

fn verify_bearer_token(headers: &HeaderMap, expected: &str) -> bool {
	headers
		.get(header::AUTHORIZATION)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.split_once(' '))
		.is_some_and(|(scheme, provided)| {
			scheme.eq_ignore_ascii_case("bearer") && constant_time_eq(provided, expected)
		})
}

/// # `GET /_continuwuity/metrics`
///
/// Prometheus metrics in the text exposition format. Only routed when
/// `allow_prometheus_metrics` is enabled.
pub(crate) async fn continuwuity_metrics(
	State(services): State<crate::State>,
	headers: HeaderMap,
) -> Result<impl IntoResponse> {
	if let Some(token) = &services.config.prometheus_metrics_token
		&& !verify_bearer_token(&headers, token)
	{
		return Err!(Request(Unauthorized("Invalid metrics token")));
	}

	let body = services.server.metrics.render()?;

	Ok(([(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)], body))
}

/// # `GET /_continuwuity/debug/pprof/heap`
///
/// jemalloc heap profile in gzipped pprof protobuf format. Only routed when
/// `allow_pprof_heap` is enabled and the server is built with the
/// `jemalloc_pprof` feature.
#[cfg(all(not(target_env = "msvc"), feature = "jemalloc_pprof"))]
pub(crate) async fn continuwuity_pprof_heap(
	State(services): State<crate::State>,
	headers: HeaderMap,
) -> Result<impl IntoResponse> {
	if let Some(token) = &services.config.pprof_token
		&& !verify_bearer_token(&headers, token)
	{
		return Err!(Request(Unauthorized("Invalid pprof token")));
	}

	let Some(prof_ctl) = jemalloc_pprof::PROF_CTL.as_ref() else {
		return Err!("jemalloc profiling is not available");
	};

	let mut prof_ctl = prof_ctl.lock().await;
	if !prof_ctl.activated() {
		return Err!(
			"jemalloc profiling is not active (set MALLOC_CONF=prof:true,prof_active:true, or \
			 _RJEM_MALLOC_CONF on musl/macOS)"
		);
	}

	let pprof = tokio::task::spawn_blocking(move || prof_ctl.dump_pprof())
		.await
		.map_err(|e| conduwuit::err!("Failed to join jemalloc pprof task: {e}"))?
		.map_err(|e| conduwuit::err!("Failed to dump jemalloc pprof heap profile: {e}"))?;

	Ok(([(header::CONTENT_TYPE, "application/octet-stream")], pprof))
}
