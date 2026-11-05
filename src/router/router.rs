use std::{sync::Arc, time::Duration};

use axum::{Router, response::IntoResponse};
use conduwuit::Error;
use conduwuit_service::{Services, state, state::Guard};
use http::{HeaderName, Method, StatusCode, Uri, header};
use ruma::api::error::ErrorKind;
use tower_http::cors::{self, CorsLayer};

pub(crate) fn build(services: &Arc<Services>) -> (Router, Guard) {
	let router = Router::<state::State>::new();
	// SAFETY: `guard` is returned alongside `router` and held in `serve()`
	// until the HTTP server has finished serving all requests and dropped
	// `router`, ensuring no `State` copy can be dereferenced after `Services`
	// is dropped.
	let (state, guard) = unsafe { state::create(services.clone()) };
	let router = conduwuit_api::router::build(router, state)
		.layer(api_cors_layer())
		.merge(conduwuit_web::build(services))
		.fallback(not_found)
		.with_state(state);

	(router, guard)
}

async fn not_found(_uri: Uri) -> impl IntoResponse {
	Error::Request(ErrorKind::Unrecognized, "not found :(".into(), StatusCode::NOT_FOUND)
}

fn api_cors_layer() -> CorsLayer {
	const METHODS: [Method; 7] = [
		Method::GET,
		Method::HEAD,
		Method::PATCH,
		Method::POST,
		Method::PUT,
		Method::DELETE,
		Method::OPTIONS,
	];

	let headers: [HeaderName; 5] = [
		header::ORIGIN,
		HeaderName::from_lowercase(b"x-requested-with").unwrap(),
		header::CONTENT_TYPE,
		header::ACCEPT,
		header::AUTHORIZATION,
	];

	CorsLayer::new()
		.allow_origin(cors::Any)
		.allow_methods(METHODS)
		.allow_headers(headers)
		.max_age(Duration::from_hours(24))
}
