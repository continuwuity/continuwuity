use std::sync::Arc;

use conduwuit::{
	Err, Result, Server,
	matrix::event::gen_event_id,
	utils::{self, to_canonical_object},
};
use database::Database;
use ruma::{
	CanonicalJsonObject, OwnedEventId, RoomId, UserId,
	events::{
		StateEventType, StaticEventContent,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_version_rules::RoomVersionRules,
};
use serde::{Deserialize, Serialize};

use crate::{
	Dep, antispam, globals,
	rooms::{
		event_handler, metadata, outlier, pdu_metadata, short, state, state_accessor,
		state_cache, state_compressor, timeline,
	},
	sending, server_keys, sync, users,
};

mod join;
mod leave;

pub use join::{JoinConditionEntity, JoinConditionResult};

pub struct Service {
	services: Services,
}

struct Services {
	server: Arc<Server>,
	db: Arc<Database>,
	antispam: Dep<antispam::Service>,
	event_handler: Dep<event_handler::Service>,
	globals: Dep<globals::Service>,
	metadata: Dep<metadata::Service>,
	outlier: Dep<outlier::Service>,
	pdu_metadata: Dep<pdu_metadata::Service>,
	sending: Dep<sending::Service>,
	server_keys: Dep<server_keys::Service>,
	short: Dep<short::Service>,
	state: Dep<state::Service>,
	state_accessor: Dep<state_accessor::Service>,
	state_cache: Dep<state_cache::Service>,
	state_compressor: Dep<state_compressor::Service>,
	sync: Dep<sync::Service>,
	timeline: Dep<timeline::Service>,
	users: Dep<users::Service>,
}

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				server: args.server.clone(),
				db: args.db.clone(),
				antispam: args.depend::<antispam::Service>("antispam"),
				event_handler: args.depend::<event_handler::Service>("rooms::event_handler"),
				globals: args.depend::<globals::Service>("globals"),
				metadata: args.depend::<metadata::Service>("rooms::metadata"),
				outlier: args.depend::<outlier::Service>("rooms::outlier"),
				pdu_metadata: args.depend::<pdu_metadata::Service>("rooms::pdu_metadata"),
				sending: args.depend::<sending::Service>("sending"),
				server_keys: args.depend::<server_keys::Service>("server_keys"),
				short: args.depend::<short::Service>("rooms::short"),
				state: args.depend::<state::Service>("rooms::state"),
				state_accessor: args.depend::<state_accessor::Service>("rooms::state_accessor"),
				state_cache: args.depend::<state_cache::Service>("rooms::state_cache"),
				state_compressor: args
					.depend::<state_compressor::Service>("rooms::state_compressor"),
				sync: args.depend::<sync::Service>("sync"),
				timeline: args.depend::<timeline::Service>("rooms::timeline"),
				users: args.depend::<users::Service>("users"),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Convert a membership template to a PDU object.
	fn fill_membership_event_template(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		room_version_rules: &RoomVersionRules,
		template: MembershipEventTemplate,
		content: RoomMemberEventContent,
	) -> (OwnedEventId, CanonicalJsonObject) {
		// We need to fill out the fields listed in https://spec.matrix.org/v1.19/rooms/v12/#event-format-1
		// The v12 event format is currently compatible with all room versions
		// we support, so we don't need to check `room_version_rules`

		// The template covers auth_events, prev_events, and depth.
		let mut event_object =
			to_canonical_object(template).expect("should be able to serialize template");

		let content = to_canonical_object(content).expect("should be able to serialize content");

		let origin_server_ts = ruma::Int::try_from(utils::millis_since_unix_epoch())
			.expect("should be able to convert timestamp to js int");

		event_object.insert("content".to_owned(), content.into());
		event_object.insert("origin_server_ts".to_owned(), origin_server_ts.into());
		event_object.insert("room_id".to_owned(), room_id.to_string().into());
		event_object.insert("sender".to_owned(), sender_user.to_string().into());
		event_object.insert("state_key".to_owned(), sender_user.to_string().into());
		event_object.insert("type".to_owned(), StateEventType::RoomMember.to_string().into());

		self.services
			.server_keys
			.hash_and_sign_event(&mut event_object, room_version_rules)
			.expect("event should be valid for signing");

		let event_id = gen_event_id(&event_object, room_version_rules)
			.expect("should be able to generate event id");

		(event_id, event_object)
	}
}

#[derive(Deserialize, Serialize)]
struct MembershipEventTemplate {
	auth_events: Vec<OwnedEventId>,
	prev_events: Vec<OwnedEventId>,
	depth: ruma::Int,
}

/// Validates that an event returned from a remote server by `/make_*`
/// actually is a membership event with the expected fields.
///
/// Without checking this, the remote server could use the remote membership
/// mechanism to trick our server into signing arbitrary malicious events.
pub fn validate_remote_member_event_stub(
	membership: &MembershipState,
	user_id: &UserId,
	room_id: &RoomId,
	event_stub: &CanonicalJsonObject,
) -> Result<()> {
	let Some(event_type) = event_stub.get("type") else {
		return Err!(BadServerResponse(
			"Remote server returned member event with missing type field"
		));
	};
	if event_type != &RoomMemberEventContent::TYPE {
		return Err!(BadServerResponse(
			"Remote server returned member event with invalid event type"
		));
	}

	let Some(sender) = event_stub.get("sender") else {
		return Err!(BadServerResponse(
			"Remote server returned member event with missing sender field"
		));
	};
	if sender != &user_id.as_str() {
		return Err!(BadServerResponse(
			"Remote server returned member event with incorrect sender"
		));
	}

	let Some(state_key) = event_stub.get("state_key") else {
		return Err!(BadServerResponse(
			"Remote server returned member event with missing state_key field"
		));
	};
	if state_key != &user_id.as_str() {
		return Err!(BadServerResponse(
			"Remote server returned member event with incorrect state_key"
		));
	}

	let Some(event_room_id) = event_stub.get("room_id") else {
		return Err!(BadServerResponse(
			"Remote server returned member event with missing room_id field"
		));
	};
	if event_room_id != &room_id.as_str() {
		return Err!(BadServerResponse(
			"Remote server returned member event with incorrect room_id"
		));
	}

	let Some(content) = event_stub
		.get("content")
		.and_then(|content| content.as_object())
	else {
		return Err!(BadServerResponse(
			"Remote server returned member event with missing content field"
		));
	};
	let Some(event_membership) = content.get("membership") else {
		return Err!(BadServerResponse(
			"Remote server returned member event with missing membership field"
		));
	};
	if event_membership != &membership.as_str() {
		return Err!(BadServerResponse(
			"Remote server returned member event with incorrect membership type"
		));
	}

	Ok(())
}
