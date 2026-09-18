use std::{collections::HashMap, iter::once, sync::Arc};

use conduwuit::{
	Err, Event, Pdu, Result, Server, debug, debug_info, debug_warn, defer, err, error, info,
	matrix::{
		StateKey,
		event::{gen_event_id, gen_event_id_canonical_json},
	},
	pdu::PartialPdu,
	trace,
	utils::{self, IterStream, ReadyExt, to_canonical_object},
	warn,
};
use database::Database;
use futures::{FutureExt, StreamExt, TryFutureExt, join};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedRoomId, OwnedServerName, OwnedUserId, RoomId,
	RoomVersionId, ServerName, UserId,
	api::{
		error::{ErrorKind, IncompatibleRoomVersionErrorData},
		federation,
	},
	canonical_json::to_canonical_value,
	events::{
		StateEventType, StaticEventContent,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room::{AllowRule, JoinRule, RoomMembership},
};

use crate::{
	Dep, antispam, globals,
	rooms::{
		event_handler, metadata, outlier, pdu_metadata, short,
		state::{self, RoomMutexGuard},
		state_accessor, state_cache,
		state_compressor::{self, CompressedState, HashSetCompressStateEvent},
		timeline::{self, pdu_fits},
	},
	sending, server_keys, sync, users,
};

#[derive(PartialEq, Eq)]
pub enum JoinConditionResult {
	/// The local server verified that the user satisfies at least one join
	/// condition.
	Satisfied,
	/// The local server verified that the user does not satisfy any join
	/// conditions.
	Unsatisfied,
	/// The local server could not check all join conditions.
	UnableToAuthorizeJoin,
}

#[derive(Copy, Clone, Debug)]
pub enum JoinConditionEntity<'id> {
	User(&'id UserId),
	Server(&'id ServerName),
}

impl<'id> From<&'id UserId> for JoinConditionEntity<'id> {
	fn from(value: &'id UserId) -> Self { Self::User(value) }
}

impl<'id> From<&'id ServerName> for JoinConditionEntity<'id> {
	fn from(value: &'id ServerName) -> Self { Self::Server(value) }
}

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
	/// Join a local user to a room.
	pub async fn join_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		servers: &[OwnedServerName],
	) -> Result<OwnedRoomId> {
		assert!(self.services.globals.user_is_local(sender_user), "user should be local");

		let servers: Vec<_> = servers
			.iter()
			.filter(|server| !self.services.globals.server_is_ours(server))
			.collect();

		let state_lock = self.services.state.mutex.lock(room_id).await;

		let server_in_room = self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await;

		// Only check our known membership if we're already in the room.
		// See: https://forgejo.ellis.link/continuwuation/continuwuity/issues/855
		let current_membership = if server_in_room {
			self.services
				.state_accessor
				.get_member(room_id, sender_user)
				.await
				.ok()
				.map_or(MembershipState::Leave, |content| content.membership)
		} else {
			MembershipState::Leave
		};

		if current_membership == MembershipState::Join {
			return Ok(room_id.to_owned());
		} else if current_membership == MembershipState::Ban {
			return Err!(Request(Forbidden("You are banned from this room.")));
		}

		if let Err(e) = self
			.services
			.antispam
			.user_may_join_room(
				sender_user.to_owned(),
				room_id.to_owned(),
				self.services
					.state_cache
					.is_invited(sender_user, room_id)
					.await,
			)
			.await
		{
			warn!("Antispam prevented user {} from joining room {}: {}", sender_user, room_id, e);
			return Err!(Request(Forbidden("You are not allowed to join this room.")));
		} else if self.services.antispam.check_all_joins() {
			if self
				.services
				.antispam
				.meowlnir_accept_make_join(room_id.to_owned(), sender_user.to_owned())
				.await
				!= JoinConditionResult::Satisfied
			{
				warn!("Antispam prevented user {} from joining room {}", sender_user, room_id);
				return Err!(Request(Forbidden("Antispam rejected join request.")));
			}
		}

		if !server_in_room && servers.is_empty() {
			return Err!(Request(NotFound(
				"No servers were provided to assist in joining the room remotely, and we are \
				 not already participating in the room."
			)));
		}

		if server_in_room {
			// Try to join the room locally.
			match self
				.join_local_room(
					sender_user,
					room_id,
					current_membership,
					reason.clone(),
					&state_lock,
				)
				.boxed()
				.await
			{
				| Ok(()) => {
					// We were able to authorize a local join.
					info!("Joined room locally");
					return Ok(room_id.to_owned());
				},
				| Err(err) => {
					// We couldn't authorize a local join, probably because it's
					// restricted and we couldn't satisfy
					// the join rules ourselves.
					if servers.is_empty() {
						return Err(err);
					}
					info!(?err, "Failed to join room locally, trying over federation instead");
				},
			}
		}

		drop(state_lock);
		// If we aren't participating in the room, or failed to join locally,
		// try to join over federation.
		self.join_remote_room(sender_user, room_id, reason, &servers)
			.boxed()
			.await?;

		Ok(room_id.to_owned())
	}

	#[tracing::instrument(skip_all, fields(%sender_user, %room_id), name = "join_local", level = "info")]
	async fn join_local_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		current_membership: MembershipState,
		reason: Option<String>,
		state_lock: &RoomMutexGuard,
	) -> Result {
		info!("Joining room locally");

		let (room_version, join_rules) = join!(
			self.services.state.get_room_version(room_id),
			self.services.state_accessor.get_join_rules(room_id),
		);

		let room_version = room_version?;
		let room_version_rules = room_version.rules().unwrap();

		let mut auth_user: Option<OwnedUserId> = None;

		if !matches!(current_membership, MembershipState::Invite | MembershipState::Knock)
			&& let JoinRule::Restricted(conditions) | JoinRule::KnockRestricted(conditions) =
				&join_rules
		{
			if room_version_rules.authorization.restricted_join_rule {
				// This is a restricted room, check if we can complete the join
				// requirements locally.
				if self
					.evaluate_join_conditions(room_id, sender_user.into(), conditions)
					.await
					== JoinConditionResult::Satisfied
				{
					// Try to find an authorizing user. If we can't find one,
					// the local join will fail to authorize and we'll fall back
					// to federation.
					auth_user = self
						.select_authorizing_user(room_id, sender_user, state_lock)
						.await
						.ok();
				}
			}
		}

		let mut content = RoomMemberEventContent::new(MembershipState::Join);
		content.displayname = self.services.users.displayname(sender_user).await.ok();
		content.avatar_url = self.services.users.avatar_url(sender_user).await.ok();
		content.reason.clone_from(&reason);
		content.join_authorized_via_users_server = auth_user;

		self.services
			.timeline
			.build_and_append_pdu(
				PartialPdu::state(sender_user.to_string(), &content),
				sender_user,
				Some(room_id),
				state_lock,
			)
			.await?;

		Ok(())
	}

	#[tracing::instrument(skip_all, fields(%sender_user, %room_id), name = "join_remote_room", level = "info")]
	async fn join_remote_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		servers: &[&OwnedServerName],
	) -> Result {
		// public so the admin command force-join-room-remotely works
		info!("Joining {room_id} over federation.");

		let (make_join_response, remote_server) = self
			.make_join_request(sender_user, room_id, servers)
			.await?;

		info!("make_join finished");

		let room_version = make_join_response.room_version.unwrap_or(RoomVersionId::V1);
		let room_version_rules = room_version
			.rules()
			.expect("room version should have defined rules");

		if !self.services.server.supported_room_version(&room_version) {
			// How did we get here?
			return Err!(BadServerResponse(
				"Remote room version {room_version} is not supported"
			));
		}

		let mut join_event_stub: CanonicalJsonObject =
			serde_json::from_str(make_join_response.event.get()).map_err(|e| {
				err!(BadServerResponse(warn!(
					"Invalid make_join event json received from server: {e:?}"
				)))
			})?;

		let join_authorized_via_users_server = {
			if room_version_rules
				.signatures
				.check_join_authorised_via_users_server
			{
				join_event_stub
					.get("content")
					.map(|s| {
						s.as_object()?
							.get("join_authorised_via_users_server")?
							.as_str()
					})
					.and_then(|s| OwnedUserId::try_from(s.unwrap_or_default()).ok())
			} else {
				None
			}
		};

		join_event_stub.insert(
			"origin_server_ts".to_owned(),
			CanonicalJsonValue::Integer(
				utils::millis_since_unix_epoch()
					.try_into()
					.expect("Timestamp is valid js_int value"),
			),
		);

		let mut join_content = RoomMemberEventContent::new(MembershipState::Join);
		join_content.displayname = self.services.users.displayname(sender_user).await.ok();
		join_content.avatar_url = self.services.users.avatar_url(sender_user).await.ok();
		join_content.reason = reason;
		join_content
			.join_authorized_via_users_server
			.clone_from(&join_authorized_via_users_server);

		join_event_stub.insert(
			"content".to_owned(),
			to_canonical_value(join_content).expect("event is valid, we just created it"),
		);

		// Remove event id if it exists
		join_event_stub.remove("event_id");

		// In order to create a compatible ref hash (EventID) the `hashes` field
		// needs to be present
		self.services
			.server_keys
			.hash_and_sign_event(&mut join_event_stub, &room_version_rules)?;

		// Generate event id
		let event_id = gen_event_id(&join_event_stub, &room_version_rules)?;

		// Add event_id back
		join_event_stub
			.insert("event_id".to_owned(), CanonicalJsonValue::String(event_id.clone().into()));

		// It has enough fields to be called a proper event now
		let mut join_event = join_event_stub;
		let send_join_request = federation::membership::create_join_event::v2::Request::new(
			room_id.to_owned(),
			event_id.clone(),
			self.services
				.sending
				.convert_to_outgoing_federation_event(join_event.clone())
				.await,
		);

		// NOTE: send_join can take a long time to respond, but from the point
		// of view of other servers, we may already have finished joining.
		// This means they sometimes end up sending PDUs to us that we aren't
		// yet ready to accept, and consequently drop. Holding the mutex over
		// the room while processing mitigates this.
		let _room_lock = self
			.services
			.event_handler
			.mutex_federation
			.lock(room_id.as_str())
			.await;
		self.services.event_handler.begin_remote_join(room_id);
		defer! {{ self.services.event_handler.cancel_remote_join(room_id); }}
		info!("Asking {remote_server} for send_join in room {room_id}");
		let send_join_response = match self
			.services
			.sending
			.send_slow_federation_request(&remote_server, send_join_request)
			.await
		{
			| Ok(response) => response,
			| Err(e) => {
				error!("send_join failed: {e}");
				return Err(e);
			},
		};

		info!("send_join finished");

		if join_authorized_via_users_server.is_some() {
			if let Some(signed_raw) = &send_join_response.room_state.event {
				debug_info!(
					"There is a signed event with join_authorized_via_users_server. This room \
					 is probably using restricted joins. Adding signature to our event"
				);

				let (signed_event_id, signed_value) =
					gen_event_id_canonical_json(signed_raw, &room_version_rules).map_err(
						|e| {
							err!(Request(BadJson(warn!(
								"Could not convert event to canonical JSON: {e}"
							))))
						},
					)?;

				if signed_event_id != event_id {
					return Err!(Request(BadJson(warn!(
						%signed_event_id, %event_id,
						"Server {remote_server} sent event with wrong event ID"
					))));
				}

				match signed_value["signatures"]
					.as_object()
					.ok_or_else(|| {
						err!(BadServerResponse(warn!(
							"Server {remote_server} sent invalid signatures type"
						)))
					})
					.and_then(|e| {
						e.get(remote_server.as_str()).ok_or_else(|| {
							err!(BadServerResponse(warn!(
								"Server {remote_server} did not send its signature for a \
								 restricted room"
							)))
						})
					}) {
					| Ok(signature) => {
						join_event
							.get_mut("signatures")
							.expect("we created a valid pdu")
							.as_object_mut()
							.expect("we created a valid pdu")
							.insert(remote_server.to_string(), signature.clone());
					},
					| Err(e) => {
						warn!(
							"Server {remote_server} sent invalid signature in send_join \
							 signatures for event {signed_value:?}: {e:?}",
						);
					},
				}
			}
		}

		self.services.short.get_or_create_shortroomid(room_id).await;

		info!("Parsing join event");
		let parsed_join_pdu = Pdu::from_id_val(&event_id, join_event.clone())
			.map_err(|e| err!(BadServerResponse("Invalid join event PDU: {e:?}")))?;

		info!("Acquiring server signing keys for response events");
		let resp_events = &send_join_response.room_state;
		let resp_state = &resp_events.state;
		let resp_auth = &resp_events.auth_chain;
		self.services
			.server_keys
			.get_events_keys(resp_auth.iter().chain(resp_state.iter()), &room_version_rules)
			.await;

		info!("Going through send_join response room_state");
		let cork = self.services.db.cork_and_flush();
		let state = send_join_response
			.room_state
			.state
			.iter()
			.stream()
			.then(|pdu| {
				self.services
					.server_keys
					.verify_event_json_no_fetch_add_event_id(pdu, &room_version_rules)
					.inspect_err(|e| {
						debug_warn!(
							"Could not validate send_join response room_state event: {e:?}"
						);
					})
					.inspect(|_| {
						debug!("Completed validating send_join response room_state event");
					})
			})
			.ready_filter_map(Result::ok)
			.fold(HashMap::new(), |mut state, (event_id, value)| async move {
				let pdu = match Pdu::from_id_val(&event_id, value.clone()) {
					| Ok(pdu) => pdu,
					| Err(e) => {
						warn!("Invalid PDU in send_join response: {e:?}: {value:#?}");
						return state;
					},
				};
				if !pdu_fits(&value) {
					warn!(
						"dropping incoming PDU {event_id} in room {room_id} from room join \
						 because it exceeds 65535 bytes or is otherwise too large."
					);
					return state;
				}
				self.services.outlier.add_pdu_outlier(&event_id, &value);
				self.services.pdu_metadata.clear_pdu_markers(&event_id);
				if let Some(state_key) = &pdu.state_key {
					let shortstatekey = self
						.services
						.short
						.get_or_create_shortstatekey(&pdu.kind.to_string().into(), state_key)
						.await;

					state.insert(shortstatekey, pdu.event_id.clone());
				}
				state
			})
			.await;

		drop(cork);

		info!("Going through send_join response auth_chain");
		let cork = self.services.db.cork_and_flush();
		let send_join_auth_chain = send_join_response
			.room_state
			.auth_chain
			.iter()
			.stream()
			.then(|pdu| {
				self.services
					.server_keys
					.verify_event_json_no_fetch_add_event_id(pdu, &room_version_rules)
			})
			.ready_filter_map(Result::ok)
			.ready_fold(Vec::new(), |mut chain, (event_id, value)| {
				trace!(%event_id, "Adding PDU as an outlier from send_join auth_chain");
				self.services.outlier.add_pdu_outlier(&event_id, &value);
				self.services.pdu_metadata.clear_pdu_markers(&event_id);
				let state_key = value
					.get("state_key")
					.and_then(|s| s.as_str())
					.unwrap_or_default()
					.to_owned();
				let event_type = value
					.get("type")
					.and_then(|s| s.as_str())
					.unwrap_or_default()
					.to_owned();
				chain.push((event_type, state_key));
				chain
			})
			.await;

		drop(cork);

		debug!("Running send_join auth check");
		let fetch_state = &state;
		let state_fetch = |k: StateEventType, s: StateKey| {
			let shortstatekey = self
				.services
				.short
				.get_shortstatekey_blocking(&k, &s)
				.ok()?;

			let event_id = fetch_state.get(&shortstatekey)?;
			self.services.timeline.get_pdu_blocking(event_id).ok()
		};
		if state_fetch(StateEventType::RoomCreate, "".into()).is_none() {
			let in_auth_chain = send_join_auth_chain
				.iter()
				.any(|(t, s)| t == "m.room.create" && s.is_empty());
			return Err!(BadServerResponse(debug_error!(
				?state,
				"bad response from {remote_server}: m.room.create event is missing from \
				 send_join state{}",
				if in_auth_chain {
					", but it was found in the auth_chain"
				} else {
					""
				}
			)));
		}
		drop(send_join_auth_chain);

		// TODO: These calls should be in a thread to avoid blocking the main
		// event loop.
		ruma::state_res::check_state_independent_auth_rules(
			&room_version.rules().unwrap().authorization,
			&parsed_join_pdu,
			|event_id| self.services.timeline.get_pdu_blocking(event_id).ok(),
		)
		.map_err(|e| {
			err!(Request(Forbidden(
				"Join event returned by {remote_server} is not self-authorised (try again?): {e}"
			)))
		})?;
		ruma::state_res::check_state_dependent_auth_rules(
			&room_version.rules().unwrap().authorization,
			&parsed_join_pdu,
			|k, s| state_fetch(k.clone(), s.into()),
		)
		.map_err(|e| {
			err!(Request(Forbidden(
				"Join event returned by {remote_server} is not self-authorised (try again?): {e}"
			)))
		})?;

		let resident_before = self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await;

		let cork = self.services.db.cork_and_flush();
		info!("Compressing state from send_join");
		let compressed: CompressedState = self
			.services
			.state_compressor
			.compress_state_events(state.iter().map(|(ssk, eid)| (ssk, eid.as_ref())))
			.collect()
			.await;

		debug!("Saving compressed state");
		let HashSetCompressStateEvent {
			shortstatehash: statehash_before_join,
			added,
			removed,
		} = self
			.services
			.state_compressor
			.save_state(room_id, Arc::new(compressed))
			.await?;

		debug!("Forcing state for new room");
		let state_lock = self.services.state.mutex.lock(room_id).await;
		self.services
			.state
			.force_state(room_id, statehash_before_join, added, removed, &state_lock)
			.await?;

		debug!("Updating joined counts for new room");
		self.services.state_cache.update_joined_count(room_id).await;

		// We append to state before appending the pdu, so we don't have a
		// moment in time with the pdu without it's state. This is okay
		// because append_pdu can't fail.
		self.services
			.timeline
			.progress_extremities(&parsed_join_pdu)
			.await?;
		let statehash_after_join = self
			.services
			.state
			.append_to_state(&parsed_join_pdu, room_id)
			.await?;

		info!("Appending new room join event");
		self.services
			.timeline
			.append_pdu(&parsed_join_pdu, join_event, room_id)
			.await;
		self.services
			.metadata
			.maybe_set_mindepth(room_id, parsed_join_pdu.depth.into())
			.await;

		info!("Setting final room state for new room");
		// We set the room state after inserting the pdu, so that we never have
		// a moment in time where events in the current room state do not
		// exist
		self.services
			.state
			.set_room_state(room_id, statehash_after_join, &state_lock);
		if !resident_before {
			// NOTE: We replace local extremities for this room if we were not a
			// resident before. We might be doing a remote join to satisfy
			// restricted join rules, so we don't want to do this if we're
			// already a resident. Otherwise, we want to replace our forward
			// extremities whole-sale in case we were desynced.
			info!("Replacing local forward extremities");
			self.services
				.state
				.replace_forward_extremities(
					room_id,
					once(parsed_join_pdu.event_id()),
					&state_lock,
				)
				.await;
		}
		drop(cork);

		self.services.sync.wake_all_joined(room_id).await;
		self.services
			.event_handler
			.process_pending_join_pdus(room_id)
			.await;

		Ok(())
	}

	async fn make_join_request(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		servers: &[&OwnedServerName],
	) -> Result<(federation::membership::prepare_join_event::v1::Response, OwnedServerName)> {
		let mut make_join_counter: usize = 1;

		for remote_server in servers {
			if self.services.globals.server_is_ours(remote_server) {
				continue;
			}
			info!(
				"Asking {remote_server} for make_join (attempt {make_join_counter}/{})",
				servers.len()
			);

			let mut request = federation::membership::prepare_join_event::v1::Request::new(
				room_id.to_owned(),
				sender_user.to_owned(),
			);
			request.ver = self.services.server.supported_room_versions().collect();

			let make_join_response = self
				.services
				.sending
				.send_federation_request(remote_server, request)
				.await;

			trace!("make_join response: {:?}", make_join_response);
			make_join_counter = make_join_counter.saturating_add(1);

			match make_join_response {
				| Ok(response) => {
					info!("Received make_join response from {remote_server}");
					if let Err(e) = validate_remote_member_event_stub(
						&MembershipState::Join,
						sender_user,
						room_id,
						&to_canonical_object(&response.event)?,
					) {
						warn!("make_join response from {remote_server} failed validation: {e}");
						continue;
					}
					return Ok((response, (*remote_server).clone()));
				},
				| Err(e) => match e.kind() {
					| ErrorKind::UnableToAuthorizeJoin => {
						info!(
							"{remote_server} was unable to verify the joining user satisfied \
							 restricted join requirements: {e}. Will continue trying."
						);
					},
					| ErrorKind::UnableToGrantJoin => {
						info!(
							"{remote_server} believes the joining user satisfies restricted \
							 join rules, but is unable to authorise a join for us. Will \
							 continue trying."
						);
					},
					| ErrorKind::IncompatibleRoomVersion(IncompatibleRoomVersionErrorData {
						room_version,
						..
					}) => {
						warn!(
							"{remote_server} reports the room we are trying to join is \
							 v{room_version}, which we do not support."
						);
						return Err(e);
					},
					| ErrorKind::Forbidden => {
						warn!("{remote_server} refuses to let us join: {e}.");
						return Err(e);
					},
					| ErrorKind::NotFound => {
						info!(
							"{remote_server} does not know about {room_id}: {e}. Will continue \
							 trying."
						);
					},
					| _ => {
						info!("{remote_server} failed to make_join: {e}. Will continue trying.");
					},
				},
			}
		}
		info!("All {} servers were unable to assist in joining {room_id} :(", servers.len());
		Err!(BadServerResponse("No server available to assist in joining."))
	}

	/// Attempts to find a user who is able to issue an invite in the target
	/// room.
	pub async fn select_authorizing_user<'a>(
		&self,
		room_id: &'a RoomId,
		user_id: &'a UserId,
		state_lock: &'a RoomMutexGuard,
	) -> Result<OwnedUserId> {
		let candidates = self.services.state_cache.local_users_in_room(room_id);

		let mut candidates = std::pin::pin!(candidates);

		while let Some(candidate) = candidates.next().await {
			if self
				.services
				.state_accessor
				.user_can_invite(room_id, &candidate, user_id, state_lock)
				.await
			{
				return Ok(candidate);
			}
		}

		Err!(Request(UnableToGrantJoin(
			"No user on this server is able to assist in joining."
		)))
	}

	/// Checks whether the given user can join the given room via a restricted
	/// join.
	pub async fn evaluate_join_conditions(
		&self,
		room_id: &RoomId,
		entity: JoinConditionEntity<'_>,
		conditions: &ruma::room::Restricted,
	) -> JoinConditionResult {
		if conditions.allow.is_empty() {
			// This will never be authorisable, return forbidden.
			return JoinConditionResult::Unsatisfied;
		}

		let mut unable_to_authorize = false;

		for rule in &conditions.allow {
			match self.evaluate_allow_rule(room_id, entity, rule).await {
				| JoinConditionResult::Satisfied => {
					// This allow rule is satisfied, the user can join.
					return JoinConditionResult::Satisfied;
				},
				| JoinConditionResult::Unsatisfied => {
					// This allow rule is not satisfied, but the user might be
					// able to join if they satisfy another
					// rule. Keep checking.
					continue;
				},
				| JoinConditionResult::UnableToAuthorizeJoin => {
					// We couldn't check this allow rule, but the user might be
					// able to join if they satisfy another
					// rule. Keep checking.
					unable_to_authorize = true;
					continue;
				},
			}
		}

		if unable_to_authorize {
			// We couldn't conclusively determine if the user satisfies some
			// rules.
			JoinConditionResult::UnableToAuthorizeJoin
		} else {
			// We determined that the user does not satisfy any rules.
			JoinConditionResult::Unsatisfied
		}
	}

	async fn evaluate_allow_rule(
		&self,
		room_id: &RoomId,
		entity: JoinConditionEntity<'_>,
		rule: &AllowRule,
	) -> JoinConditionResult {
		match rule {
			| AllowRule::RoomMembership(RoomMembership { room_id: condition_room, .. }) => {
				if self
					.services
					.state_cache
					.server_in_room(self.services.globals.server_name(), condition_room)
					.await
				{
					let is_joined_to_condition_room = match entity {
						| JoinConditionEntity::User(user_id) =>
							self.services
								.state_cache
								.is_joined(user_id, condition_room)
								.await,
						| JoinConditionEntity::Server(server) =>
							self.services
								.state_cache
								.server_in_room(server, condition_room)
								.await,
					};

					if is_joined_to_condition_room {
						debug!(
							?entity,
							?room_id,
							?condition_room,
							"Entity may join via membership"
						);
						JoinConditionResult::Satisfied
					} else {
						JoinConditionResult::Unsatisfied
					}
				} else {
					JoinConditionResult::UnableToAuthorizeJoin
				}
			},
			| other if other.rule_type() == "fi.mau.spam_checker" => {
				if let JoinConditionEntity::User(user_id) = entity {
					self.services
						.antispam
						.meowlnir_accept_make_join(room_id.to_owned(), user_id.to_owned())
						.await
				} else {
					// We can't currently check server names against the spam
					// checker, so we just assume that they
					// can't access the room for now.
					JoinConditionResult::Unsatisfied
				}
			},
			| unknown => {
				debug!(
					?entity,
					?room_id,
					rule_type = unknown.rule_type(),
					"Could not check unknown allow rule"
				);
				JoinConditionResult::UnableToAuthorizeJoin
			},
		}
	}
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
