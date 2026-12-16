use conduwuit::{
	Event,
	matrix::{PartialPdu, PduCount},
};
use ruma::{
	RoomId, UserId,
	api::Direction,
	events::{
		TimelineEventType,
		relation::RelationType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use serde_json::{json, value::to_raw_value};

use crate::test_utils::test_services;

#[tokio::test]
async fn recursive_relations_only_follow_matching_events() {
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

	let relations = |max_depth, rel_type, event_type| {
		services.rooms.pdu_metadata.get_relations(
			&alice,
			&room,
			&root_id,
			PduCount::min(),
			100,
			max_depth,
			Direction::Forward,
			rel_type,
			event_type,
		)
	};
	let ids = |relations: Vec<(PduCount, conduwuit::PduEvent)>| -> Vec<_> {
		relations
			.into_iter()
			.map(|(_, pdu)| pdu.event_id().to_owned())
			.collect()
	};

	let annotation = RelationType::Annotation;
	let thread = RelationType::Thread;
	let reaction_type = TimelineEventType::Reaction;

	assert!(
		ids(relations(0, Some(&annotation), None).await).is_empty(),
		"the reaction is not a direct annotation of the thread root"
	);

	assert_eq!(
		ids(relations(3, None, None).await),
		[reply_id.clone(), reaction_id.clone()],
		"without filters, recursion finds the reaction through the threaded reply"
	);

	// Events that would match the filter, but whose only relation to the
	// original given event is through a non-matching intermediate event, will
	// not be included.
	assert!(
		ids(relations(3, Some(&annotation), None).await).is_empty(),
		"the reaction is only related to the root through a non-matching m.thread reply"
	);
	assert!(
		ids(relations(3, None, Some(&reaction_type)).await).is_empty(),
		"the reaction is only related to the root through a non-matching m.room.message"
	);
	assert_eq!(
		ids(relations(3, Some(&thread), None).await),
		[reply_id],
		"the m.thread filter includes the reply but not the reaction to it"
	);

	drop(services);
	std::fs::remove_dir_all(path).unwrap();
}
