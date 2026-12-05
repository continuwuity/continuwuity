use conduwuit::{
	Event, PduEvent, Result, debug_warn, err,
	matrix::{PduCount, event::relation},
	utils::{IterStream, ReadyExt, stream::WidebandExt},
};
use futures::StreamExt;
use ruma::{
	UInt, UserId,
	api::Direction,
	events::{
		AnySyncTimelineEvent,
		relation::{
			BundledMessageLikeRelations, BundledReference, BundledThread, ReferenceChunk,
			RelationType,
		},
	},
	serde::Raw,
};

use crate::rooms::short::ShortRoomId;

impl super::Service {
	/// Gets bundled aggregations for an event according to the Matrix
	/// specification.
	/// - m.replace relations are bundled to include the most recent replacement
	///   event.
	/// - m.reference relations are bundled to include a chunk of event IDs.
	/// - m.thread relations are bundled to include their count, the latest one,
	///   and whether the user has participated.
	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn get_bundled_aggregations(
		&self,
		user_id: &UserId,
		pdu: &PduEvent,
	) -> Result<Option<BundledMessageLikeRelations<Box<serde_json::value::RawValue>>>> {
		// Events that can never get bundled aggregations
		if pdu.state_key().is_some() || Self::is_replacement_event(pdu) {
			return Ok(None);
		}

		let Some((room_id, target)) = self
			.relation_target(&pdu.room_id_or_hash(), pdu.event_id())
			.await
		else {
			return Ok(None);
		};

		let relations: Vec<_> = self
			.relations(room_id, target, PduCount::max(), Direction::Backward)
			.ready_filter(|(_, rel_type)| {
				matches!(
					rel_type,
					RelationType::Replacement | RelationType::Reference | RelationType::Thread
				)
			})
			.collect()
			.await;

		// Events that are themselves relations can't be thread roots
		let can_be_root = relation(pdu).is_none();
		let thread_replies: Vec<_> = relations
			.iter()
			.filter(|(_, rel_type)| can_be_root && *rel_type == RelationType::Thread)
			.map(|&(count, _)| count)
			.collect();

		let mut replace_events = Vec::new();
		let mut reference_events = Vec::new();
		relations
			.into_iter()
			.filter(|(_, rel_type)| *rel_type != RelationType::Thread)
			.stream()
			.wide_filter_map(|(count, rel_type)| async move {
				let (_, pdu) = self.db.get_relation_pdu(room_id, count).await?;
				Some((rel_type, pdu))
			})
			.ready_for_each(|(rel_type, relation)| match rel_type {
				| RelationType::Replacement => replace_events.push(relation),
				| RelationType::Reference => reference_events.push(relation),
				| _ => {},
			})
			.await;

		if replace_events.is_empty() && reference_events.is_empty() && thread_replies.is_empty() {
			return Ok(None);
		}

		let mut bundled = BundledMessageLikeRelations::<Box<serde_json::value::RawValue>>::new();

		// Handle m.thread relations - count them and include the latest one
		bundled.thread = self
			.bundled_thread(user_id, pdu, room_id, &thread_replies)
			.await
			.map(Box::new);

		// Handle m.replace relations - find the most recent valid one (lazy
		// load original event)
		if !replace_events.is_empty() {
			if let Some(replacement) = self
				.find_most_recent_valid_replacement(user_id, pdu, &replace_events)
				.await?
			{
				bundled.replace = Some(Self::serialize_replacement(
					&self.with_unsigned(user_id, replacement.clone()).await,
				)?);
			}
		}

		// Handle m.reference relations - collect event IDs
		if !reference_events.is_empty() {
			let reference_chunk: Vec<_> = reference_events
				.into_iter()
				.map(|relation| BundledReference::new(relation.event_id().to_owned()))
				.collect();

			if !reference_chunk.is_empty() {
				bundled.reference = Some(Box::new(ReferenceChunk::new(reference_chunk)));
			}
		}

		// TODO: Handle other relation types (m.annotation, etc.) when specified

		// None of the relations may have been aggregated, like when no
		// replacement is valid or no thread reply is visible
		Ok((!bundled.is_empty()).then_some(bundled))
	}

	/// The aggregation of the thread of `root`, with the newest first in
	/// `replies`, if it has any that can be loaded. Replies from users
	/// `user_id` has ignored aren't counted, nor can they be the latest.
	async fn bundled_thread(
		&self,
		user_id: &UserId,
		root: &PduEvent,
		room_id: ShortRoomId,
		replies: &[u64],
	) -> Option<BundledThread> {
		let ignored = if self
			.services
			.server
			.config
			.send_messages_from_ignored_users_to_client
		{
			Vec::new()
		} else {
			self.services.users.ignored_users(user_id).await
		};

		// Every reply has to be loaded to count those from ignored users, but
		// otherwise only those until the latest the user can see
		let mut latest = None;
		let mut count = replies.len();
		for &reply in replies {
			if latest.is_some() && ignored.is_empty() {
				break;
			}

			let Some((_, pdu)) = self.db.get_relation_pdu(room_id, reply).await else {
				continue;
			};

			if ignored.iter().any(|ignored| ignored == pdu.sender()) {
				count = count.saturating_sub(1);
				continue;
			}

			if latest.is_none()
				&& self
					.services
					.state_accessor
					.user_can_see_event(user_id, &pdu.room_id_or_hash(), pdu.event_id())
					.await
			{
				latest = Some(pdu);
			}
		}

		let mut latest = self.with_unsigned(user_id, latest?).await;
		if let Err(e) = self
			.add_bundled_aggregations_to_pdu(user_id, &mut latest)
			.await
		{
			debug_warn!("Failed to add bundled aggregations to the latest thread event: {e}");
		}

		let count = count.try_into().unwrap_or(UInt::MAX);
		let participated = root.sender() == user_id
			|| self
				.services
				.threads
				.is_participant(root.event_id(), user_id)
				.await;

		let latest = latest
			.into_format::<Raw<AnySyncTimelineEvent>>()
			.cast_unchecked();

		Some(BundledThread::new(latest, count, participated))
	}

	/// Serialize a replacement event to the bundled format
	fn serialize_replacement(pdu: &PduEvent) -> Result<Box<Box<serde_json::value::RawValue>>> {
		let replacement_json = serde_json::to_string(pdu)
			.map_err(|e| err!(Database("Failed to serialize replacement event: {e}")))?;

		let raw_value = serde_json::value::RawValue::from_string(replacement_json)
			.map_err(|e| err!(Database("Failed to create RawValue: {e}")))?;

		Ok(Box::new(raw_value))
	}

	/// Find the most recent valid replacement event based on origin_server_ts
	/// and lexicographic event_id ordering
	async fn find_most_recent_valid_replacement<'a>(
		&self,
		user_id: &UserId,
		original_event: &PduEvent,
		replacement_events: &'a [PduEvent],
	) -> Result<Option<&'a PduEvent>> {
		// Filter valid replacements and find the maximum in a single pass
		let mut result: Option<&PduEvent> = None;

		for pdu in replacement_events {
			// Validate replacement
			if !Self::is_valid_replacement_event(original_event, pdu).await? {
				continue;
			}

			let next = match result {
				| None => Some(pdu),
				| Some(current) => {
					// Compare by origin_server_ts first, then event_id
					// lexicographically
					match pdu.origin_server_ts().cmp(&current.origin_server_ts()) {
						| std::cmp::Ordering::Greater => Some(pdu),
						| std::cmp::Ordering::Equal if pdu.event_id() > current.event_id() =>
							Some(pdu),
						| _ => None,
					}
				},
			};
			if let Some(pdu) = next
				&& self
					.services
					.state_accessor
					.user_can_see_event(user_id, &pdu.room_id_or_hash(), pdu.event_id())
					.await
			{
				result = Some(pdu);
			}
		}

		Ok(result)
	}

	/// Adds bundled aggregations to a PDU's unsigned field
	#[tracing::instrument(skip(self, pdu), level = "debug")]
	pub async fn add_bundled_aggregations_to_pdu(
		&self,
		user_id: &UserId,
		pdu: &mut PduEvent,
	) -> Result<()> {
		// Older versions stored thread aggregations in `unsigned`, which are
		// replaced by those computed here
		Self::remove_stored_aggregations(pdu)?;

		if pdu.is_redacted() {
			return Ok(());
		}

		// Boxed to keep this future small for callers like search
		// (clippy::large_futures).
		let bundled_aggregations = Box::pin(self.get_bundled_aggregations(user_id, pdu)).await?;

		if let Some(aggregations) = bundled_aggregations {
			let aggregations_json = serde_json::to_value(aggregations)
				.map_err(|e| err!(Database("Failed to serialize bundled aggregations: {e}")))?;

			Self::add_bundled_aggregations_to_unsigned(pdu, aggregations_json)?;
		}

		Ok(())
	}

	/// Removes the aggregations older versions stored in a PDU's unsigned field
	fn remove_stored_aggregations(pdu: &mut PduEvent) -> Result<()> {
		use serde_json::{
			Map, Value as JsonValue,
			value::{RawValue as RawJsonValue, to_raw_value},
		};

		let Some(unsigned) = pdu.unsigned.as_deref().map(RawJsonValue::get) else {
			return Ok(());
		};

		if !unsigned.contains("m.relations") {
			return Ok(());
		}

		let mut unsigned: Map<String, JsonValue> = serde_json::from_str(unsigned)
			.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;
		unsigned.remove("m.relations");
		pdu.unsigned = Some(to_raw_value(&unsigned)?);

		Ok(())
	}

	/// Helper method to add bundled aggregations to a PDU's unsigned field
	fn add_bundled_aggregations_to_unsigned(
		pdu: &mut PduEvent,
		aggregations_json: serde_json::Value,
	) -> Result<()> {
		use serde_json::{
			Map, Value as JsonValue,
			value::{RawValue as RawJsonValue, to_raw_value},
		};

		let mut unsigned: Map<String, JsonValue> = pdu
			.unsigned
			.as_deref()
			.map(RawJsonValue::get)
			.map_or_else(|| Ok(Map::new()), serde_json::from_str)
			.map_err(|e| err!(Database("Invalid unsigned in pdu event: {e}")))?;

		let relations = unsigned
			.entry("m.relations")
			.or_insert_with(|| JsonValue::Object(Map::new()))
			.as_object_mut()
			.ok_or_else(|| err!(Database("m.relations is not an object")))?;

		if let JsonValue::Object(aggregations_map) = aggregations_json {
			relations.extend(aggregations_map);
		}

		pdu.unsigned = Some(to_raw_value(&unsigned)?);

		Ok(())
	}

	/// Validates that an event is acceptable as a replacement for another event
	/// See C/S spec "Validity of replacement events"
	#[tracing::instrument(level = "debug")]
	async fn is_valid_replacement_event(
		original_event: &PduEvent,
		replacement_event: &PduEvent,
	) -> Result<bool> {
		Ok(
			// 1. Same room_id
			original_event.room_id() == replacement_event.room_id()
			// 2. Same sender
			&& original_event.sender() == replacement_event.sender()
			// 3. Same type
			&& original_event.event_type() == replacement_event.event_type()
			// 4. Neither event should have a state_key property
			&& original_event.state_key().is_none()
			&& replacement_event.state_key().is_none()
			// 5. Original event must not have rel_type of m.replace
			&& !Self::is_replacement_event(original_event)
			// 6. Replacement event must have m.new_content property (skip for encrypted)
			&& Self::has_new_content_or_encrypted(replacement_event),
		)
	}

	/// Check if an event is itself a replacement
	#[inline]
	fn is_replacement_event(event: &PduEvent) -> bool {
		relation(event).is_some_and(|relation| relation.rel_type == RelationType::Replacement)
	}

	/// Check if event has m.new_content or is encrypted (where m.new_content
	/// would be in the encrypted payload)
	#[inline]
	fn has_new_content_or_encrypted(event: &PduEvent) -> bool {
		event.event_type() == &ruma::events::TimelineEventType::RoomEncrypted
			|| event.get_content_as_value().get("m.new_content").is_some()
	}
}

#[cfg(test)]
mod tests {
	use conduwuit_core::pdu::{EventHash, PduEvent};
	use ruma::{UInt, events::TimelineEventType, owned_event_id, owned_room_id, owned_user_id};
	use serde_json::{Value as JsonValue, json, value::to_raw_value};

	fn create_test_pdu(unsigned_content: Option<JsonValue>) -> PduEvent {
		PduEvent {
			event_id: owned_event_id!("$test:example.com"),
			room_id: Some(owned_room_id!("!test:example.com")),
			sender: owned_user_id!("@test:example.com"),
			origin_server_ts: UInt::try_from(1_234_567_890_u64).unwrap(),
			kind: TimelineEventType::RoomMessage,
			content: to_raw_value(&json!({"msgtype": "m.text", "body": "test"})).unwrap(),
			sticky: None,
			state_key: None,
			prev_events: vec![],
			depth: UInt::from(1_u32),
			auth_events: vec![],
			redacts: None,
			unsigned: unsigned_content.map(|content| to_raw_value(&content).unwrap()),
			hashes: EventHash { sha256: "test_hash".to_owned() },
			signatures: None,
			origin: None,
		}
	}

	fn create_bundled_aggregations() -> JsonValue {
		json!({
			"m.replace": {
				"event_id": "$replace:example.com",
				"origin_server_ts": 1_234_567_890,
				"sender": "@replacer:example.com"
			},
			"m.reference": {
				"count": 5,
				"chunk": [
					"$ref1:example.com",
					"$ref2:example.com"
				]
			}
		})
	}

	#[test]
	fn test_add_bundled_aggregations_to_unsigned_no_existing_unsigned() {
		let mut pdu = create_test_pdu(None);
		let aggregations = create_bundled_aggregations();

		let result = super::super::Service::add_bundled_aggregations_to_unsigned(
			&mut pdu,
			aggregations.clone(),
		);
		assert!(result.is_ok(), "Should succeed when no unsigned field exists");

		assert!(pdu.unsigned.is_some(), "Unsigned field should be created");

		let unsigned_str = pdu.unsigned.as_ref().unwrap().get();
		let unsigned: JsonValue = serde_json::from_str(unsigned_str).unwrap();

		assert!(unsigned.get("m.relations").is_some(), "m.relations should exist");
		assert_eq!(
			unsigned["m.relations"], aggregations,
			"Relations should match the aggregations"
		);
	}

	#[test]
	fn test_add_bundled_aggregations_to_unsigned_overwrite_same_relation_type() {
		let existing_unsigned = json!({
			"m.relations": {
				"m.replace": {
					"event_id": "$old_replace:example.com",
					"origin_server_ts": 1_111_111_111,
					"sender": "@old_replacer:example.com"
				}
			}
		});

		let mut pdu = create_test_pdu(Some(existing_unsigned));
		let new_aggregations = create_bundled_aggregations();

		let result = super::super::Service::add_bundled_aggregations_to_unsigned(
			&mut pdu,
			new_aggregations.clone(),
		);
		assert!(result.is_ok(), "Should succeed when overwriting same relation type");

		let unsigned_str = pdu.unsigned.as_ref().unwrap().get();
		let unsigned: JsonValue = serde_json::from_str(unsigned_str).unwrap();

		let relations = &unsigned["m.relations"];

		assert_eq!(
			relations["m.replace"], new_aggregations["m.replace"],
			"m.replace should be updated"
		);
		assert_eq!(
			relations["m.replace"]["event_id"], "$replace:example.com",
			"Should have new event_id"
		);

		assert!(relations.get("m.reference").is_some(), "New m.reference should be added");
	}

	#[test]
	fn test_add_bundled_aggregations_to_unsigned_preserve_other_unsigned_fields() {
		// Test case: Other unsigned fields should be preserved
		let existing_unsigned = json!({
			"age": 98765,
			"prev_content": {"msgtype": "m.text", "body": "old message"},
			"redacted_because": {"event_id": "$redaction:example.com"},
			"m.relations": {
				"m.annotation": {"count": 1}
			}
		});

		let mut pdu = create_test_pdu(Some(existing_unsigned));
		let new_aggregations = json!({
			"m.replace": {"event_id": "$new:example.com"}
		});

		let result = super::super::Service::add_bundled_aggregations_to_unsigned(
			&mut pdu,
			new_aggregations,
		);
		assert!(result.is_ok(), "Should succeed while preserving other fields");

		let unsigned_str = pdu.unsigned.as_ref().unwrap().get();
		let unsigned: JsonValue = serde_json::from_str(unsigned_str).unwrap();

		// Verify all existing fields are preserved
		assert_eq!(unsigned["age"], 98765, "age should be preserved");
		assert!(unsigned.get("prev_content").is_some(), "prev_content should be preserved");
		assert!(
			unsigned.get("redacted_because").is_some(),
			"redacted_because should be preserved"
		);

		// Verify relations were merged correctly
		let relations = &unsigned["m.relations"];
		assert!(
			relations.get("m.annotation").is_some(),
			"Existing m.annotation should be preserved"
		);
		assert!(relations.get("m.replace").is_some(), "New m.replace should be added");
	}

	#[test]
	fn test_add_bundled_aggregations_to_unsigned_invalid_existing_unsigned() {
		// Test case: Invalid JSON in existing unsigned should result in error
		let mut pdu = create_test_pdu(None);
		// Manually set invalid unsigned data
		pdu.unsigned = Some(to_raw_value(&"invalid json").unwrap());

		let aggregations = create_bundled_aggregations();
		let result =
			super::super::Service::add_bundled_aggregations_to_unsigned(&mut pdu, aggregations);

		assert!(result.is_err(), "fails when existing unsigned is invalid");
		// Should we ignore the error and overwrite anyway?
	}

	// Test helper function to create test PDU events
	fn create_test_event(
		event_id: &str,
		room_id: &str,
		sender: &str,
		event_type: TimelineEventType,
		content: &JsonValue,
		state_key: Option<&str>,
	) -> PduEvent {
		PduEvent {
			event_id: event_id.try_into().unwrap(),
			room_id: Some(room_id.try_into().unwrap()),
			sender: sender.try_into().unwrap(),
			origin_server_ts: UInt::try_from(1_234_567_890_u64).unwrap(),
			kind: event_type,
			content: to_raw_value(&content).unwrap(),
			sticky: None,
			state_key: state_key.map(Into::into),
			prev_events: vec![],
			depth: UInt::from(1_u32),
			auth_events: vec![],
			redacts: None,
			unsigned: None,
			hashes: EventHash { sha256: "test_hash".to_owned() },
			signatures: None,
			origin: None,
		}
	}

	/// Test that a valid replacement event passes validation
	#[tokio::test]
	async fn test_valid_replacement_event() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({"msgtype": "m.text", "body": "original message"}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({
				"msgtype": "m.text",
				"body": "* edited message",
				"m.new_content": {
					"msgtype": "m.text",
					"body": "edited message"
				},
				"m.relates_to": {
					"rel_type": "m.replace",
					"event_id": "$original:example.com"
				}
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(result.unwrap(), "Valid replacement event should be accepted");
	}

	/// Test replacement event with different room ID is rejected
	#[tokio::test]
	async fn test_replacement_event_different_room() {
		let original = create_test_event(
			"$original:example.com",
			"!room1:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({"msgtype": "m.text", "body": "original message"}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room2:example.com", // Different room
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({
				"msgtype": "m.text",
				"body": "* edited message",
				"m.new_content": {
					"msgtype": "m.text",
					"body": "edited message"
				}
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(!result.unwrap(), "Different room ID should be rejected");
	}

	/// Test replacement event with different sender is rejected
	#[tokio::test]
	async fn test_replacement_event_different_sender() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user1:example.com",
			TimelineEventType::RoomMessage,
			&json!({"msgtype": "m.text", "body": "original message"}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user2:example.com", // Different sender
			TimelineEventType::RoomMessage,
			&json!({
				"msgtype": "m.text",
				"body": "* edited message",
				"m.new_content": {
					"msgtype": "m.text",
					"body": "edited message"
				}
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(!result.unwrap(), "Different sender should be rejected");
	}

	/// Test replacement event with different type is rejected
	#[tokio::test]
	async fn test_replacement_event_different_type() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({"msgtype": "m.text", "body": "original message"}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomTopic, // Different event type
			&json!({
				"topic": "new topic",
				"m.new_content": {
					"topic": "new topic"
				}
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(!result.unwrap(), "Different event type should be rejected");
	}

	/// Test replacement event with state key is rejected
	#[tokio::test]
	async fn test_replacement_event_with_state_key() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomName,
			&json!({"name": "room name"}),
			Some(""), // Has state key
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomName,
			&json!({
				"name": "new room name",
				"m.new_content": {
					"name": "new room name"
				}
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(!result.unwrap(), "Event with state key should be rejected");
	}

	/// Test replacement of an event that is already a replacement is rejected
	#[tokio::test]
	async fn test_replacement_event_original_is_replacement() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({
				"msgtype": "m.text",
				"body": "* edited message",
				"m.relates_to": {
					"rel_type": "m.replace", // Original is already a replacement
					"event_id": "$some_other:example.com"
				}
			}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({
				"msgtype": "m.text",
				"body": "* edited again",
				"m.new_content": {
					"msgtype": "m.text",
					"body": "edited again"
				}
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(!result.unwrap(), "Replacement of replacement should be rejected");
	}

	/// Test replacement event missing m.new_content is rejected
	#[tokio::test]
	async fn test_replacement_event_missing_new_content() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({"msgtype": "m.text", "body": "original message"}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomMessage,
			&json!({
				"msgtype": "m.text",
				"body": "* edited message"
				// Missing m.new_content
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(!result.unwrap(), "Missing m.new_content should be rejected");
	}

	/// Test encrypted replacement event without m.new_content is accepted
	#[tokio::test]
	async fn test_replacement_event_encrypted_missing_new_content_is_valid() {
		let original = create_test_event(
			"$original:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomEncrypted,
			&json!({
				"algorithm": "m.megolm.v1.aes-sha2",
				"ciphertext": "encrypted_payload_base64",
				"sender_key": "sender_key",
				"session_id": "session_id"
			}),
			None,
		);

		let replacement = create_test_event(
			"$replacement:example.com",
			"!room:example.com",
			"@user:example.com",
			TimelineEventType::RoomEncrypted,
			&json!({
				"algorithm": "m.megolm.v1.aes-sha2",
				"ciphertext": "encrypted_replacement_payload_base64",
				"sender_key": "sender_key",
				"session_id": "session_id",
				"m.relates_to": {
					"rel_type": "m.replace",
					"event_id": "$original:example.com"
				}
				// No m.new_content in cleartext - this is valid for encrypted events
			}),
			None,
		);

		let result =
			super::super::Service::is_valid_replacement_event(&original, &replacement).await;
		assert!(result.is_ok(), "Validation should succeed");
		assert!(
			result.unwrap(),
			"Encrypted replacement without cleartext m.new_content should be accepted"
		);
	}
}
