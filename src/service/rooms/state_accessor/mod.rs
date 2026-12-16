mod room_state;
mod server_can;
mod state;
mod user_can;

use std::{collections::HashSet, sync::Arc};

use async_trait::async_trait;
use conduwuit::{
	Event, Pdu, PduEvent, Result, err,
	matrix::pdu::UnsignedContext,
	trace,
	utils::{IterStream, stream::WidebandExt},
};
use futures::{StreamExt, future::join_all};
use ruma::{
	EventEncryptionAlgorithm, JsOption, OwnedEventId, OwnedRoomAliasId, OwnedUserId, RoomId,
	RoomVersionId, UserId,
	api::federation::membership::RawStrippedState,
	events::{
		AnyTimelineEvent, StateEventType, TimelineEventType,
		room::{
			avatar::RoomAvatarEventContent,
			canonical_alias::RoomCanonicalAliasEventContent,
			create::RoomCreateEventContent,
			encryption::RoomEncryptionEventContent,
			guest_access::{GuestAccess, RoomGuestAccessEventContent},
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			join_rules::{JoinRule, RoomJoinRulesEventContent},
			member::RoomMemberEventContent,
			name::RoomNameEventContent,
			power_levels::{RoomPowerLevels, RoomPowerLevelsEventContent},
			topic::RoomTopicEventContent,
		},
	},
	room::RoomType,
	serde::Raw,
};

use crate::{rooms, sending};

pub struct Service {
	services: Services,
}

struct Services {
	short: Arc<rooms::short::Service>,
	state: Arc<rooms::state::Data>,
	state_cache: Arc<rooms::state_cache::Data>,
	state_compressor: Arc<rooms::state_compressor::Service>,
	timeline: Arc<rooms::timeline::Data>,
}

#[async_trait]
impl crate::Service for Service {
	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	pub(crate) fn build(
		short: Arc<rooms::short::Service>,
		state: Arc<rooms::state::Data>,
		state_cache: Arc<rooms::state_cache::Data>,
		state_compressor: Arc<rooms::state_compressor::Service>,
		timeline: Arc<rooms::timeline::Data>,
	) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				short,
				state,
				state_cache,
				state_compressor,
				timeline,
			},
		}))
	}

	/// Returns the room's version.
	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn get_room_version(&self, room_id: &RoomId) -> Result<RoomVersionId> {
		self.room_state_get_content(room_id, &StateEventType::RoomCreate, "")
			.await
			.map(|content: RoomCreateEventContent| content.room_version)
			.map_err(|e| err!(Request(NotFound("No create event found: {e:?}"))))
	}

	#[tracing::instrument(skip_all, level = "debug")]
	pub async fn summary_stripped(
		&self,
		event: &PduEvent,
		room_id: &RoomId,
		target_user: &UserId,
		federation: bool,
	) -> Vec<RawStrippedState> {
		let mut state_events = [
			(&StateEventType::RoomCreate, ""),
			(&StateEventType::RoomJoinRules, ""),
			(&StateEventType::RoomCanonicalAlias, ""),
			(&StateEventType::RoomName, ""),
			(&StateEventType::RoomAvatar, ""),
			(&StateEventType::RoomMember, event.sender().as_str()),
			(&StateEventType::RoomEncryption, ""),
			(&StateEventType::RoomTopic, ""),
		]
		.to_vec();

		if target_user != event.sender() {
			state_events.push((&StateEventType::RoomMember, target_user.as_str()));
		}

		let fetches = state_events
			.into_iter()
			.map(async |(event_type, state_key)| {
				if event.event_type() == &TimelineEventType::from(event_type.clone())
					&& event.state_key() == Some(state_key)
				{
					Ok(event.clone())
				} else {
					self.room_state_get(room_id, event_type, state_key).await
				}
			});

		join_all(fetches)
			.await
			.into_iter()
			.filter_map(Result::ok)
			.stream()
			.wide_then(async |pdu| {
				let formatted = if federation {
					sending::convert_to_outgoing_federation_event(pdu.to_canonical_object())
				} else {
					serde_json::value::to_raw_value(&pdu).unwrap()
				};
				RawStrippedState::Pdu(formatted)
			})
			.collect()
			.await
	}

	/// Fetches contextual unsigned information, like prev content, membership,
	/// and redacted because.
	#[tracing::instrument(skip_all, fields(event_id=%event.event_id(), ?user_id))]
	pub async fn get_unsigned_context<'a, E>(
		&self,
		event: E,
		user_id: Option<&'a UserId>,
	) -> UnsignedContext<'a>
	where
		E: Event,
	{
		let ssh = self.pdu_shortstatehash(event.event_id()).await;
		let (membership, prev_content) = if let Some(sender_user) = user_id
			&& let Ok(ssh) = ssh
		{
			trace!("Fetching membership");
			let membership = Some(self.user_membership(ssh, sender_user).await);
			let prev_content = match event.get_unsigned_property::<OwnedEventId>("replaces_state")
			{
				| Ok(event_id) => {
					let can_see = self
						.user_can_see_event(sender_user, &event.room_id_or_hash(), &event_id)
						.await;
					if can_see {
						trace!(prev_event_id=%event_id, "Fetching prev content");
						self.services
							.timeline
							.get_pdu(&event_id)
							.await
							.map(|p| p.content)
							.ok()
					} else {
						trace!(
							prev_event_id=%event_id,
							"Not fetching prev content as sender cannot see the event"
						);
						None
					}
				},
				| _ => None,
			};

			(membership, prev_content)
		} else {
			trace!(?ssh, "No shortstatehash, cannot fetch prev content or membership");
			(None, None)
		};

		let redacted_because = match event
			.get_unsigned_property::<OwnedEventId>("org.continuwuity.redacted_by")
		{
			| Ok(event_id) => self
				.services
				.timeline
				.get_pdu(&event_id)
				.await
				.map(|mut e| {
					e.unsigned = None;
					e
				})
				.map(Event::into_format::<Raw<AnyTimelineEvent>>)
				.ok()
				.inspect(|_| trace!(redacted_because_id=%event_id, "Fetched redacted_because")),
			| _ => None,
		};
		UnsignedContext {
			user_id,
			membership,
			prev_content,
			redacted_because,
		}
	}

	/// Gets the name of a room, if any.
	pub async fn get_name(&self, room_id: &RoomId) -> Result<String> {
		self.room_state_get_content(room_id, &StateEventType::RoomName, "")
			.await
			.map(|c: RoomNameEventContent| c.name)
	}

	/// Gets the avatar event of a room, if any.
	pub async fn get_avatar(&self, room_id: &RoomId) -> JsOption<RoomAvatarEventContent> {
		let content = self
			.room_state_get_content(room_id, &StateEventType::RoomAvatar, "")
			.await
			.ok();

		JsOption::from_option(content)
	}

	/// Gets a member's event content, if one exists.
	pub async fn get_member(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<RoomMemberEventContent> {
		self.room_state_get_content(room_id, &StateEventType::RoomMember, user_id.as_str())
			.await
	}

	/// Checks if guests are able to view room content without joining
	pub async fn is_world_readable(&self, room_id: &RoomId) -> bool {
		self.room_state_get_content(room_id, &StateEventType::RoomHistoryVisibility, "")
			.await
			.is_ok_and(|c: RoomHistoryVisibilityEventContent| {
				c.history_visibility == HistoryVisibility::WorldReadable
			})
	}

	/// Checks if guests are able to join a given room
	pub async fn guest_can_join(&self, room_id: &RoomId) -> bool {
		self.room_state_get_content(room_id, &StateEventType::RoomGuestAccess, "")
			.await
			.is_ok_and(|c: RoomGuestAccessEventContent| c.guest_access == GuestAccess::CanJoin)
	}

	/// Gets the primary alias from canonical alias event
	pub async fn get_canonical_alias(&self, room_id: &RoomId) -> Result<OwnedRoomAliasId> {
		self.room_state_get_content(room_id, &StateEventType::RoomCanonicalAlias, "")
			.await
			.and_then(|c: RoomCanonicalAliasEventContent| {
				c.alias
					.ok_or_else(|| err!(Request(NotFound("No alias found in event content."))))
			})
	}

	/// Gets the room topic
	pub async fn get_room_topic(&self, room_id: &RoomId) -> Result<String> {
		self.room_state_get_content(room_id, &StateEventType::RoomTopic, "")
			.await
			.map(|c: RoomTopicEventContent| {
				c.topic_block
					.text
					.find_plain()
					.map(ToOwned::to_owned)
					.unwrap_or(c.topic)
			})
	}

	/// Returns the join rules for a given room (`JoinRule` type). Will default
	/// to Invite if doesnt exist or invalid
	pub async fn get_join_rules(&self, room_id: &RoomId) -> JoinRule {
		self.room_state_get_content(room_id, &StateEventType::RoomJoinRules, "")
			.await
			.map_or(JoinRule::Invite, |c: RoomJoinRulesEventContent| c.join_rule)
	}

	/// Gets the room type of a room, typically a space.
	pub async fn get_room_type(&self, room_id: &RoomId) -> Result<RoomType> {
		self.room_state_get_content(room_id, &StateEventType::RoomCreate, "")
			.await
			.and_then(|content: RoomCreateEventContent| {
				content
					.room_type
					.ok_or_else(|| err!(Request(NotFound("No type found in event content"))))
			})
	}

	/// Gets the room's encryption algorithm if `m.room.encryption` state event
	/// is found
	pub async fn get_room_encryption(
		&self,
		room_id: &RoomId,
	) -> Result<EventEncryptionAlgorithm> {
		self.room_state_get_content(room_id, &StateEventType::RoomEncryption, "")
			.await
			.map(|content: RoomEncryptionEventContent| content.algorithm)
	}

	/// Checks if the given room is one with encryption enabled.
	pub async fn is_encrypted_room(&self, room_id: &RoomId) -> bool {
		self.room_state_get(room_id, &StateEventType::RoomEncryption, "")
			.await
			.is_ok()
	}

	/// Get a room's create event.
	pub async fn get_room_create_event(&self, room_id: &RoomId) -> Pdu {
		self.room_state_get(room_id, &StateEventType::RoomCreate, "")
			.await
			.expect("room must have a create event")
	}

	/// Get a set of the room's creators. This will always contain a single user
	/// for room versions 11 and earlier.
	pub async fn get_room_creators(&self, room_id: &RoomId) -> HashSet<OwnedUserId> {
		let room_version_rules = self
			.get_room_version(room_id)
			.await
			.expect("room should have a version")
			.rules()
			.expect("room version should be known");

		let create_event = self.get_room_create_event(room_id).await;

		let create_content: RoomCreateEventContent = create_event
			.get_content()
			.expect("create event content should be valid");

		let mut creators = HashSet::new();
		if room_version_rules.authorization.use_room_create_sender {
			creators.insert(create_event.sender);
		} else {
			#[allow(deprecated)]
			creators.insert(create_content.creator.unwrap());
		}

		if room_version_rules.authorization.additional_room_creators {
			creators.extend(create_content.additional_creators);
		}

		creators
	}

	/// Get the room's power levels. This will never fail - if the room has no
	/// power level state event, the default power levels for the room's
	/// version will be returned.
	pub async fn get_room_power_levels(&self, room_id: &RoomId) -> RoomPowerLevels {
		let room_version_rules = self
			.get_room_version(room_id)
			.await
			.expect("room should have a version")
			.rules()
			.expect("room version should be known");
		let creators = self.get_room_creators(room_id).await;
		let power_levels_event: RoomPowerLevelsEventContent = self
			.room_state_get_content(room_id, &StateEventType::RoomPowerLevels, "")
			.await
			.unwrap_or_else(|err| {
				if err.is_not_found() {
					RoomPowerLevelsEventContent::new(&room_version_rules.authorization)
				} else {
					panic!("Failed to deserialize power levels event content")
				}
			});

		RoomPowerLevels::new(
			power_levels_event.into(),
			&room_version_rules.authorization,
			creators,
		)
	}
}
