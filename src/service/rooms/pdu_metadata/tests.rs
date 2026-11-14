use conduwuit::{
	Event,
	matrix::{PartialPdu, PduCount},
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

use crate::test_utils::test_services;

#[tokio::test]
async fn recursive_relations_find_nested_annotation_through_filter() {
	let (services, path, _database) = test_services().await;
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

	drop(services);
	std::fs::remove_dir_all(path).unwrap();
}
