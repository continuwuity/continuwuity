use std::{
	collections::{HashMap, HashSet},
	fmt::Debug,
	sync::Arc,
};

use conduwuit::{
	Err, Event, Pdu, Result, Server, err,
	matrix::event::{gen_event_id, gen_event_id_canonical_json},
	state_res, trace,
	utils::{self, TryFutureExtExt, to_canonical_object},
};
use database::Database;
use itertools::Itertools;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId, OwnedServerName,
	OwnedUserId, RoomId, RoomVersionId, ServerName, UserId,
	api::{
		IncomingResponse, OutgoingRequest,
		federation::{authentication, membership::RawStrippedState},
		path_builder::PathBuilder,
	},
	assign,
	canonical_json::CanonicalJsonObjectExt,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_version_rules::RoomVersionRules,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::{
	Dep, antispam, config,
	federation::FederationPathBuilderInput,
	globals,
	rooms::{
		event_handler, metadata, outlier, pdu_metadata, short, state, state_accessor,
		state_cache, state_compressor, timeline,
	},
	sending, server_keys, sync, users,
};

mod invite;
mod join;
mod knock;
mod leave;

pub use join::{JoinConditionEntity, JoinConditionResult, LocalJoinAuth};

pub struct Service {
	services: Services,
}

struct Services {
	server: Arc<Server>,
	db: Arc<Database>,
	antispam: Dep<antispam::Service>,
	config: Dep<config::Service>,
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
				config: args.depend::<config::Service>("config"),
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
	/// Collect the set of servers that might be able to help us perform a
	/// remote-assisted membership change.
	///
	/// The local server is expected to not be participating in `room_id`.
	pub async fn collect_remote_membership_vias(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		current_membership: &MembershipState,
		additional_candidates: HashSet<OwnedServerName>,
	) -> HashSet<OwnedServerName> {
		// We're going to consider the servers of the users that sent the
		// invite/knock stripped state, as well as invite vias for the room if
		// we have any.

		let mut candidate_servers = additional_candidates;

		let remote_stripped_state = match current_membership {
			| MembershipState::Knock => self
				.services
				.state_cache
				.knock_state(sender_user, room_id)
				.await
				.ok(),
			| MembershipState::Invite => self
				.services
				.state_cache
				.invite_state(sender_user, room_id)
				.await
				.ok(),
			| _ => None,
		};

		if let Some(remote_stripped_state) = remote_stripped_state {
			// We have knock/invite state, so we can use the server names of the
			// state events' senders to help us leave. These should include the
			// server that sent us the invite in the first place.

			for event in remote_stripped_state {
				let Ok(event) = event.deserialize() else {
					continue;
				};

				candidate_servers.insert(event.sender().server_name().to_owned());
			}
		}

		// Add invite vias if we have them.
		candidate_servers.extend(self.services.state_cache.servers_invite_via(room_id).await);

		// Prevent funny business by removing our own name from the candidates.
		candidate_servers.remove(self.services.globals.server_name());

		candidate_servers
	}

	/// Create a [`RoomMemberEventContent`] with `sender_user`'s displayname and
	/// avatar_url already filled in.
	async fn create_member_event_content_with_profile(
		&self,
		membership: MembershipState,
		user_id: &UserId,
		reason: Option<String>,
	) -> RoomMemberEventContent {
		let (displayname, avatar_url) = futures::join!(
			self.services.users.displayname(user_id).ok(),
			self.services.users.avatar_url(user_id).ok(),
		);

		assign!(RoomMemberEventContent::new(membership), { displayname, avatar_url, reason })
	}

	/// Create a membership event using a remote server for assistance.
	async fn request_remote_membership_event<'i, Route>(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		destinations: HashSet<OwnedServerName>,
		content: RoomMemberEventContent,
	) -> Result<RemoteMembershipEvent>
	where
		Route: MembershipEventTemplateRequest<Authentication = authentication::ServerSignatures>
			+ Debug
			+ Send
			+ 'static,
		<Route::PathBuilder as PathBuilder>::Input<'i>: FederationPathBuilderInput,
		Route::IncomingResponse: Send + 'static,
	{
		let RemoteMembershipTemplateDetails {
			template,
			assisting_server,
			room_version_id,
		} = self
			.fetch_remote_membership_template::<Route>(sender_user, room_id, destinations)
			.await?;

		let room_version_rules = room_version_id
			.rules()
			.expect("room version should have defined rules");

		let (event_id, event) = self.fill_membership_event_template(
			sender_user,
			room_id,
			&room_version_rules,
			template,
			content,
		);

		trace!(
			?assisting_server,
			?event_id,
			"Prepared membership event from assisting server: {event:#?}"
		);

		Ok(RemoteMembershipEvent {
			assisting_server,
			event_id,
			event,
			room_version_rules,
		})
	}

	/// Fetch a membership event template from a remote server.
	async fn fetch_remote_membership_template<'i, Route>(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		destinations: HashSet<OwnedServerName>,
	) -> Result<RemoteMembershipTemplateDetails>
	where
		Route: MembershipEventTemplateRequest<Authentication = authentication::ServerSignatures>
			+ Debug
			+ Send
			+ 'static,
		<Route::PathBuilder as PathBuilder>::Input<'i>: FederationPathBuilderInput,
		Route::IncomingResponse: Send + 'static,
	{
		let response = self
			.services
			.sending
			.send_federation_request_candidates_mapped(
				destinations,
				Route::create_request(
					room_id.to_owned(),
					sender_user.to_owned(),
					self.services.server.supported_room_versions().collect(),
				),
				|remote, response| {
					let (room_version, event) = response.decompose_response();

					let template =
						match serde_json::from_str::<MembershipEventTemplate>(event.get()) {
							| Ok(template) => template,
							| Err(err) => {
								return Err!(BadServerResponse(warn!(
									"Assisting server {remote} provided a malformed membership \
									 event template: {err}"
								)));
							},
						};

					Ok((room_version, template))
				},
			)
			.await?;

		let (assisting_server, (room_version, template)) = match response {
			| Ok(response) => response,
			| Err(errors) => {
				let error_list = errors
					.iter()
					.map(|(server_name, error)| format!("- {server_name}: {error}"))
					.join("\n");

				return Err!(Request(Forbidden(error!(
					"No server could assist with this membership change:\n{error_list}"
				))));
			},
		};

		trace!(
			?assisting_server,
			?room_version,
			?template,
			"Got room information from assisting server"
		);

		let room_version_id = room_version.unwrap_or(RoomVersionId::V1);

		if !self
			.services
			.server
			.supported_room_version(&room_version_id)
		{
			return Err!(Request(UnsupportedRoomVersion(error!(
				"Assisting server {assisting_server} reports room version {room_version_id} for \
				 {room_id}, which is not supported by continuwuity",
			))));
		}

		Ok(RemoteMembershipTemplateDetails {
			template,
			assisting_server,
			room_version_id,
		})
	}

	/// Convert a membership template to a PDU object.
	fn fill_membership_event_template(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		room_version_rules: &RoomVersionRules,
		mut template: MembershipEventTemplate,
		mut content: RoomMemberEventContent,
	) -> (OwnedEventId, CanonicalJsonObject) {
		// We need to fill out the fields listed in https://spec.matrix.org/v1.19/rooms/v12/#event-format-1

		if room_version_rules
			.signatures
			.check_join_authorised_via_users_server
			&& matches!(content.membership, MembershipState::Join)
		{
			content.join_authorized_via_users_server =
				template.content.join_authorized_via_users_server.take();
		}

		let mut event_object =
			to_canonical_object(template).expect("should be able to serialize template");

		let content = to_canonical_object(content).expect("should be able to serialize content");

		let origin_server_ts = ruma::Int::try_from(utils::millis_since_unix_epoch())
			.expect("should be able to convert timestamp to js int");

		// This will replace the existing `content` key from the template's
		// `content` field.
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

		event_object.insert("event_id".to_owned(), event_id.to_string().into());

		(event_id, event_object)
	}

	/// Validate state events provided by a remote server when sending a knock
	/// or receiving an invite.
	///
	/// This function will check that:
	/// - all state events are full PDUs, not stripped state
	/// - all state events comply with the room version format
	/// - the create event is present
	/// - the create event passes state-independent auth checks
	///
	/// The create event and its ID are returned. It may be safely
	/// added as an outlier.
	pub async fn validate_remote_membership_state(
		&self,
		state: &[RawStrippedState],
		room_id: &RoomId,
		room_version_rules: &RoomVersionRules,
	) -> Result<RemoteMembershipState> {
		#[derive(Deserialize)]
		struct MFederate {
			#[serde(rename = "m.federate")]
			mfederate: Option<bool>,
		}

		trace!(?state, "Validating remote membership state");

		let mut state_map =
			HashMap::<(String, String), (OwnedEventId, CanonicalJsonObject)>::new();

		// First we need to parse each PDU and check its signatures to find the
		// create event. We need the create event to do the format check.
		for (index, event) in state.iter().enumerate() {
			let RawStrippedState::Pdu(event) = event else {
				return Err!(Request(InvalidParam(
					"Object in remote membership state (index {index}) is not a PDU"
				)));
			};

			let (event_room_id, event_id, event) = self
				.services
				.event_handler
				.parse_incoming_pdu(event, Some(room_version_rules))
				.await
				.map_err(|err| {
					err!(Request(InvalidParam(
						"PDU in remote membership state (index {index}) is malformed: {err}"
					)))
				})?;

			if event_room_id != room_id {
				return Err!(Request(InvalidParam(
					"PDU in remote membership state (index {index}) belongs to the wrong room"
				)));
			}

			self.services
				.server_keys
				.verify_event_json(&event, room_version_rules)
				.await
				.map_err(|err| {
					err!(Request(InvalidParam(
						"PDU in remote membership state (index {index}) failed signature \
						 verification: {err}"
					)))
				})?;

			let event_type = event
				.get_as_required_string("type", "type")
				.expect("field should exist if parse_incoming_pdu returned ok");

			let Some(state_key) = event.get_as_required_string("state_key", "state_key").ok()
			else {
				return Err!(Request(InvalidParam(
					"PDU in remote membership state (index {index}) is not a state event"
				)));
			};

			if state_map
				.insert((event_type.to_owned(), state_key.to_owned()), (event_id, event.clone()))
				.is_some()
			{
				return Err!(Request(InvalidParam(
					"Multiple PDUs present in remote membership state for the same state key \
					 ({event_type}, {state_key})"
				)));
			}
		}

		let Some(create_event) = state_map
			.get(&(StateEventType::RoomCreate.to_string(), String::new()))
			.and_then(|(id, event)| Pdu::from_id_val(id, event.clone()).ok())
		else {
			return Err!(Request(InvalidParam(
				"Remote membership state does not include a valid create event"
			)));
		};

		// Now we can do the format check. We do this before the create event
		// checks in case the create event fails the format check.
		for (key, (event_id, event)) in &state_map {
			event_handler::Service::pdu_format_check_1(
				event,
				room_version_rules,
				create_event.event_id(),
			)
			.map_err(|err| {
				err!(Request(InvalidParam(
					"Remote membership state event {event_id} ({key:?}) violates the room event \
					 format: {err}"
				)))
			})?;
		}

		if !state_res::auth_check(
			room_version_rules,
			&create_event,
			|_, _| async {
				unreachable!("No state should be fetched when processing a lone create event");
			},
			&create_event,
		)
		.await
		.unwrap_or_default()
		{
			return Err!(Request(InvalidParam(
				"Create event in remote membership state is not authorized"
			)));
		}

		let can_federate = create_event.get_content::<MFederate>()?.mfederate;

		if !can_federate.unwrap_or(true) {
			return Err!(Request(InvalidParam(
				"Remote membership state is for a room with federation disabled"
			)));
		}

		trace!(?create_event, "Remote membership state is valid");

		Ok(RemoteMembershipState {
			create_event_id: create_event.event_id().to_owned(),
			create_event: create_event.into_canonical_object(),
		})
	}

	/// Insert a remote server's signature into an event.
	///
	/// Returns Ok(true) if the remote provided a signature and Ok(false)
	/// otherwise.
	async fn insert_remote_signature(
		&self,
		event: &mut CanonicalJsonObject,
		event_id: &EventId,
		assisting_server: &ServerName,
		raw_remote_signed_event: &RawValue,
		room_version_rules: &RoomVersionRules,
	) -> Result<bool> {
		// TODO: it looks like nothing ever reads Pdu::signatures, so we
		// don't need to take a &mut Pdu for this function.

		let (remote_signed_event_id, _) =
			gen_event_id_canonical_json(raw_remote_signed_event, room_version_rules).map_err(
				|err| {
					err!(BadServerResponse(error!(
						"Assisting server {assisting_server} provided bad JSON for its \
						 self-signed event: {err}"
					)))
				},
			)?;

		if remote_signed_event_id != event_id {
			return Err!(BadServerResponse(error!(
				"Assisting server {assisting_server} provided a self-signed event that was not \
				 the event we sent it."
			)));
		}

		let mut remote_signed_event: CanonicalJsonObject =
			serde_json::from_str(raw_remote_signed_event.get()).map_err(|err| {
				err!(BadServerResponse(error!(
					"Assisting server {assisting_server} provided a malformed self-signed \
					 event: {err}"
				)))
			})?;

		self.services
			.server_keys
			.verify_event_json(&remote_signed_event, room_version_rules)
			.await
			.map_err(|err| {
				err!(BadServerResponse(
					"Assisting server {assisting_server}'s signature on its self-signed event \
					 could not be verified: {err}"
				))
			})?;

		let signatures = remote_signed_event
			.get_as_required_object_mut("signatures", "signatures")
			.expect("event should be well-formed");

		if let Some(remote_signatures) = signatures.remove(assisting_server.as_str()) {
			let CanonicalJsonValue::Object(remote_signatures) = remote_signatures else {
				panic!("signatures should be an object");
			};

			event
				.get_mut("signatures")
				.expect("event should be well-formed")
				.as_object_mut()
				.expect("event should be well-formed")
				.insert(assisting_server.to_string(), remote_signatures.into());

			Ok(true)
		} else {
			Ok(false)
		}
	}
}

#[derive(Debug, Deserialize, Serialize)]
struct MembershipEventTemplate {
	content: MembershipEventTemplateContent,
	auth_events: Vec<OwnedEventId>,
	prev_events: Vec<OwnedEventId>,
	depth: ruma::Int,
}

#[derive(Debug, Deserialize, Serialize)]
struct MembershipEventTemplateContent {
	#[serde(rename = "join_authorised_via_users_server")]
	join_authorized_via_users_server: Option<OwnedUserId>,
}

struct RemoteMembershipTemplateDetails {
	template: MembershipEventTemplate,
	assisting_server: OwnedServerName,
	room_version_id: RoomVersionId,
}

struct RemoteMembershipEvent {
	assisting_server: OwnedServerName,
	event_id: OwnedEventId,
	event: CanonicalJsonObject,
	room_version_rules: RoomVersionRules,
}

trait MembershipEventTemplateRequest:
	OutgoingRequest<IncomingResponse: MembershipEventTemplateResponse>
{
	fn create_request(
		room_id: OwnedRoomId,
		user_id: OwnedUserId,
		supported_room_versions: Vec<RoomVersionId>,
	) -> Self;
}

trait MembershipEventTemplateResponse: IncomingResponse {
	fn decompose_response(self) -> (Option<RoomVersionId>, Box<RawValue>);
}

pub struct RemoteMembershipState {
	pub create_event_id: OwnedEventId,
	pub create_event: CanonicalJsonObject,
}
