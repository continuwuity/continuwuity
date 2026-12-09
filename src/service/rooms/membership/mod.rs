use std::{collections::HashSet, fmt::Debug, sync::Arc};

use conduwuit::{
	Err, Result, Server,
	matrix::event::gen_event_id,
	utils::{self, ReadyExt, TryFutureExtExt, to_canonical_object},
};
use database::Database;
use ruma::{
	CanonicalJsonObject, OwnedEventId, OwnedRoomId, OwnedServerName, OwnedUserId, RoomId,
	RoomVersionId, ServerSignatures, UserId,
	api::{
		IncomingResponse, OutgoingRequest, federation::authentication, path_builder::PathBuilder,
	},
	assign,
	events::{
		StateEventType, StaticEventContent,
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
mod leave;

pub use join::{JoinConditionEntity, JoinConditionResult};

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
		self.services
			.state_cache
			.servers_invite_via(room_id)
			.ready_for_each(|server| {
				candidate_servers.insert(server);
			})
			.await;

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
		let response = self
			.services
			.sending
			.send_federation_request_candidates_mapped(
				destinations,
				Route::create_request(room_id.to_owned(), sender_user.to_owned()),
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
				return Err!(Request(Forbidden(error!("No server could assist: {errors:#?}"))));
			},
		};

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

		Ok(RemoteMembershipEvent {
			assisting_server,
			event_id,
			event,
			room_version_rules,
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

		(event_id, event_object)
	}
}

#[derive(Deserialize, Serialize)]
struct MembershipEventTemplate {
	content: MembershipEventTemplateContent,
	auth_events: Vec<OwnedEventId>,
	prev_events: Vec<OwnedEventId>,
	depth: ruma::Int,
}

#[derive(Deserialize, Serialize)]
struct MembershipEventTemplateContent {
	join_authorized_via_users_server: Option<OwnedUserId>,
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
	fn create_request(room_id: OwnedRoomId, user_id: OwnedUserId) -> Self;
}

trait MembershipEventTemplateResponse: IncomingResponse {
	fn decompose_response(self) -> (Option<RoomVersionId>, Box<RawValue>);
}

#[macro_export]
macro_rules! impl_membership_event_template_route {
	($($module:tt)+) => {
		impl $crate::rooms::membership::MembershipEventTemplateRequest for $($module)+::Request {
			fn create_request(room_id: ruma::OwnedRoomId, user_id: ruma::OwnedUserId) -> Self {
				Self::new(room_id, user_id)
			}
		}

		impl $crate::rooms::membership::MembershipEventTemplateResponse for $($module)+::Response {
			fn decompose_response(self) -> (Option<ruma::RoomVersionId>, Box<serde_json::value::RawValue>) {
				(self.room_version, self.event)
			}
		}
	};
}

#[derive(Deserialize)]
struct RemoteSelfSignedEvent {
	signatures: ServerSignatures,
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
