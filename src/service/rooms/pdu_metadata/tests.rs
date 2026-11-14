use std::sync::Arc;

use conduwuit::{
	Config, Event, Server,
	log::{Log, LogLevelReloadHandles},
	matrix::{PartialPdu, PduCount},
	metrics::Metrics,
};
use ruma::{
	RoomId, UserId,
	api::Direction,
	events::{
		relation::RelationType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use serde_json::{json, value::to_raw_value};

async fn test_services() -> (Arc<crate::Services>, std::path::PathBuf) {
	let _ = rustls::crypto::ring::default_provider().install_default();
	let path = std::env::temp_dir()
		.join(format!("continuwuity-relations-{:016x}", rand::random::<u64>()));
	std::fs::create_dir(&path).unwrap();
	let config: Config = serde_json::from_value(json!({
		"server_name": "test.example",
		"database_path": path,
		"db_cache_capacity_mb": 16.0,
		"rocksdb_write_buffer_capacity_mb": 4.0,
		"allow_local_presence": false,
		"dns_servers": ["127.0.0.1"],
		"allow_invalid_tls_certificates_yes_i_know_what_the_fuck_i_am_doing_with_this_and_i_know_this_is_insecure": true
	}))
	.unwrap();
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
	(services, path)
}

#[tokio::test]
async fn recursive_relations_find_nested_annotation_through_filter() {
	let (services, _path) = test_services().await;
	let alice = UserId::parse("@alice:test.example").unwrap();

	let bootstrap = services
		.rooms
		.state
		.mutex
		.lock("!bootstrap:test.example")
		.await;
	let create_id = services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu {
				event_type: "m.room.create".into(),
				content: to_raw_value(&json!({ "room_version": "12" })).unwrap(),
				state_key: Some("".into()),
				..Default::default()
			},
			&alice,
			None,
			&bootstrap,
		)
		.await
		.unwrap();
	drop(bootstrap);
	let room = RoomId::parse(create_id.as_str().replacen('$', "!", 1)).unwrap();

	let lock = services.rooms.state.mutex.lock(&room).await;
	services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu::state(
				alice.to_string(),
				&RoomMemberEventContent::new(MembershipState::Join),
			),
			&alice,
			Some(&room),
			&lock,
		)
		.await
		.unwrap();

	let root_id = services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu {
				event_type: "m.room.message".into(),
				content: to_raw_value(&json!({ "msgtype": "m.text", "body": "root" })).unwrap(),
				..Default::default()
			},
			&alice,
			Some(&room),
			&lock,
		)
		.await
		.unwrap();

	let reply_id = services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu {
				event_type: "m.room.message".into(),
				content: to_raw_value(&json!({
					"msgtype": "m.text",
					"body": "reply",
					"m.relates_to": { "rel_type": "m.thread", "event_id": root_id },
				}))
				.unwrap(),
				..Default::default()
			},
			&alice,
			Some(&room),
			&lock,
		)
		.await
		.unwrap();

	let reaction_id = services
		.rooms
		.timeline
		.build_and_append_pdu(
			PartialPdu {
				event_type: "m.reaction".into(),
				content: to_raw_value(&json!({
					"m.relates_to": {
						"rel_type": "m.annotation",
						"event_id": reply_id,
						"key": "\u{1f44d}",
					},
				}))
				.unwrap(),
				..Default::default()
			},
			&alice,
			Some(&room),
			&lock,
		)
		.await
		.unwrap();
	drop(lock);

	let annotation = RelationType::Annotation;

	let direct = services
		.rooms
		.pdu_metadata
		.get_relations(
			&alice,
			&room,
			&root_id,
			PduCount::min(),
			100,
			0,
			Direction::Forward,
			Some(&annotation),
			None,
		)
		.await;
	assert!(
		!direct.iter().any(|(_, pdu)| pdu.event_id() == reaction_id),
		"reaction should not be a direct annotation of the thread root"
	);

	let recursive = services
		.rooms
		.pdu_metadata
		.get_relations(
			&alice,
			&room,
			&root_id,
			PduCount::min(),
			100,
			3,
			Direction::Forward,
			Some(&annotation),
			None,
		)
		.await;
	assert!(
		recursive
			.iter()
			.any(|(_, pdu)| pdu.event_id() == reaction_id),
		"recursive relations should find the reaction nested under the threaded reply"
	);
	assert!(
		!recursive.iter().any(|(_, pdu)| pdu.event_id() == reply_id),
		"the m.thread reply must be excluded by the m.annotation filter"
	);
}
