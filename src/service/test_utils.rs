use std::{path::PathBuf, sync::Arc};

use conduwuit::{
	Config, Server,
	log::{Log, LogLevelReloadHandles},
	metrics::Metrics,
};
use serde_json::json;
use tokio::sync::{Mutex, MutexGuard};

/// RocksDB's default `Env` is shared by the whole process and closing a
/// database stops its background threads, so tests must not keep databases
/// open in parallel. Hold the returned guard until the services are dropped.
static DATABASE: Mutex<()> = Mutex::const_new(());

type TestServices = (Arc<crate::Services>, PathBuf, MutexGuard<'static, ()>);

/// Build a test [`Services`](crate::Services) instance backed by a temporary
/// RocksDB database with default test configuration.
pub(crate) async fn test_services() -> TestServices { test_services_with(json!({})).await }

/// Build a test [`Services`](crate::Services) instance with JSON config
/// `overrides`, returning `(services, temp_dir, db_lock_guard)`.
///
/// Callers should hold the returned [`MutexGuard`] until `services` is dropped
/// (and clean up `temp_dir` afterward) so RocksDB instances do not overlap.
pub(crate) async fn test_services_with(overrides: serde_json::Value) -> TestServices {
	let guard = DATABASE.lock().await;
	let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
	let path = std::env::temp_dir()
		.join(format!("continuwuity-shared-state-{:016x}", rand::random::<u64>()));
	std::fs::create_dir(&path).unwrap();
	let mut config = json!({
		"server_name": "test.example",
		"database_path": path,
		"db_cache_capacity_mb": 16.0,
		"rocksdb_write_buffer_capacity_mb": 4.0,
		"allow_local_presence": false,
		"dns_servers": ["127.0.0.1"],
		"allow_invalid_tls_certificates_yes_i_know_what_the_fuck_i_am_doing_with_this_and_i_know_this_is_insecure": true
	});
	config
		.as_object_mut()
		.unwrap()
		.extend(overrides.as_object().unwrap().clone());
	let config: Config = serde_json::from_value(config).unwrap();
	let runtime = tokio::runtime::Handle::current();
	let server = Arc::new(Server::new(
		config,
		Some(runtime.clone()),
		Log {
			reload: LogLevelReloadHandles::default(),
			capture: Arc::default(),
		},
		Metrics::new(Some(runtime), opentelemetry::global::meter("test"), None),
	));
	let services = crate::Services::build(server).await.unwrap();
	(services, path, guard)
}

/// Ensure dropping [`Services`](crate::Services)
/// releases both `timeline` and the underlying `Database` without retaining
/// `Arc` reference cycles.
#[tokio::test]
async fn services_and_database_drop_after_cyclic_dep_access() {
	use conduwuit::matrix::PartialPdu;
	use ruma::{RoomId, UserId, events::StateEventType};

	let (services, path, _database) = test_services().await;
	let alice = UserId::parse("@alice:test.example").unwrap();
	let room_id = RoomId::parse("!test:test.example").unwrap();
	let bootstrap = services.rooms.state.mutex.lock("!test:test.example").await;
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu {
				event_type: "m.room.create".into(),
				content: serde_json::value::to_raw_value(&json!({ "room_version": "11" }))
					.unwrap(),
				state_key: Some("".into()),
				..Default::default()
			},
			&alice,
			Some(&room_id),
			&bootstrap,
		)
		.await
		.unwrap();
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu {
				event_type: "m.room.member".into(),
				content: serde_json::value::to_raw_value(&json!({ "membership": "join" }))
					.unwrap(),
				state_key: Some(alice.as_str().into()),
				..Default::default()
			},
			&alice,
			Some(&room_id),
			&bootstrap,
		)
		.await
		.unwrap();
	drop(bootstrap);

	services
		.rooms
		.state_accessor
		.room_state_get(&room_id, &StateEventType::RoomCreate, "")
		.await
		.unwrap();

	let timeline = Arc::downgrade(&services.rooms.timeline);
	let db = Arc::downgrade(&services.db);
	drop(services);

	assert_eq!(
		std::sync::Weak::strong_count(&timeline),
		0,
		"Timeline service must drop when Services is dropped"
	);
	assert_eq!(
		std::sync::Weak::strong_count(&db),
		0,
		"Database must drop when Services is dropped"
	);
	std::fs::remove_dir_all(path).unwrap();
}
