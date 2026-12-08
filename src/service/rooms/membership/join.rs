use std::{
	collections::{HashMap, HashSet},
	iter::once,
	sync::Arc,
};

use conduwuit::{
	Err, Event, Pdu, Result, debug, debug_warn, defer, err, error, info,
	matrix::{StateKey, event::gen_event_id_canonical_json},
	pdu::PartialPdu,
	state_res, trace,
	utils::{IterStream, ReadyExt, TryFutureExtExt as _, to_canonical_object},
	warn,
};
use futures::{FutureExt, StreamExt, TryFutureExt, join};
use ruma::{
	OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, ServerName, ServerSignatures, UserId,
	api::federation::membership::{create_join_event, prepare_join_event},
	assign,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room::{AllowRule, JoinRule, Restricted, RoomMembership},
};
use serde::Deserialize;

use crate::{
	impl_membership_event_template_route,
	rooms::{
		membership::RemoteMembershipEvent,
		state::RoomMutexGuard,
		state_compressor::{CompressedState, HashSetCompressStateEvent},
		timeline::pdu_fits,
	},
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

impl super::Service {
	/// Join a local user to a room.
	pub async fn join_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		additional_vias: HashSet<OwnedServerName>,
	) -> Result<OwnedRoomId> {
		assert!(self.services.globals.user_is_local(sender_user), "user should be local");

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

		let servers = self
			.collect_remote_membership_vias(
				sender_user,
				room_id,
				&current_membership,
				additional_vias,
			)
			.await;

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

		self.join_remote_room(sender_user, room_id, reason, servers)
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
		servers: HashSet<OwnedServerName>,
	) -> Result {
		info!(?servers, "Asking candidate servers to provide a join event");

		let (displayname, avatar_url) = join!(
			self.services.users.displayname(sender_user).ok(),
			self.services.users.avatar_url(sender_user).ok(),
		);

		let content = assign!(RoomMemberEventContent::new(MembershipState::Join), {
			displayname, avatar_url, reason,
		});

		let RemoteMembershipEvent {
			assisting_server,
			event_id: join_event_id,
			event: mut join_event,
			room_version_rules,
		} = self
			.request_remote_membership_event::<prepare_join_event::v1::Request>(
				sender_user,
				room_id,
				servers,
				content,
			)
			.await?;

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

		info!(?assisting_server, ?join_event_id, "Asking assisting server to send join event");

		let send_join_response = match self
			.services
			.sending
			.send_slow_federation_request(
				&assisting_server,
				create_join_event::v2::Request::new(
					room_id.to_owned(),
					join_event_id.clone(),
					self.services
						.sending
						.convert_to_outgoing_federation_event(join_event.clone())
						.await,
				),
			)
			.await
		{
			| Ok(response) => response,
			| Err(e) => {
				error!(
					?assisting_server,
					?join_event_id,
					"Assisting server failed to send join event: {e}"
				);
				return Err(e);
			},
		};

		info!("Assisting server successfully sent join event");

		// If the room we're joining is restricted, the assisting server will
		// include a copy of the join event, signed by itself, in the response.
		// We need to copy that signature into our version of the join event.
		if let Some(raw_remote_signed_join_event) = &send_join_response.room_state.event {
			debug!("Including assisting server's join event signature");

			let (remote_signed_join_event_id, _) =
				gen_event_id_canonical_json(raw_remote_signed_join_event, &room_version_rules)
					.map_err(|err| {
						err!(BadServerResponse(error!(
							"Assisting server {assisting_server} provided bad JSON for its \
							 self-signed join event: {err}"
						)))
					})?;

			if remote_signed_join_event_id != join_event_id {
				return Err!(BadServerResponse(error!(
					"Assisting server {assisting_server} provided a self-signed event that was \
					 not our join event."
				)));
			}

			let RemoteSelfSignedJoinEvent { mut signatures } =
				match serde_json::from_str(raw_remote_signed_join_event.get()) {
					| Ok(event) => event,
					| Err(err) => {
						return Err!(BadServerResponse(error!(
							"Assisting server {assisting_server} provided a malformed \
							 self-signed join event: {err}"
						)));
					},
				};

			if let Some(remote_signatures) = signatures.remove(&assisting_server) {
				let remote_signatures = to_canonical_object(remote_signatures)
					.expect("should be able to convert remote signatures to object");

				join_event
					.get_mut("signatures")
					.expect("event should be well-formed")
					.as_object_mut()
					.expect("event should be well-formed")
					.insert(assisting_server.to_string(), remote_signatures.into());
			} else {
				warn!(
					"Assisting server {assisting_server} did not provide its own signature on \
					 this join event, our join may fail to authorize."
				);
			}
		}

		self.services.short.get_or_create_shortroomid(room_id).await;

		let join_pdu = Pdu::from_id_val(&join_event_id, join_event.clone())
			.expect("event should be well-formed");

		info!("Acquiring room servers' signing keys");
		let resp_events = &send_join_response.room_state;
		let resp_state = &resp_events.state;
		let resp_auth = &resp_events.auth_chain;
		self.services
			.server_keys
			.get_events_keys(resp_auth.iter().chain(resp_state.iter()), &room_version_rules)
			.await;

		info!("Importing room's state events");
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
						"Dropping incoming PDU {event_id} in room {room_id} from room join \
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

		info!("Importing join event's auth chain");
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

		info!("Checking that our join event is authorized");
		let fetch_state = &state;
		let state_fetch = |k: StateEventType, s: StateKey| async move {
			let shortstatekey = self.services.short.get_shortstatekey(&k, &s).await.ok()?;

			let event_id = fetch_state.get(&shortstatekey)?;
			self.services.timeline.get_pdu(event_id).await.ok()
		};

		let Some(create_event) = state_fetch(StateEventType::RoomCreate, "".into()).await else {
			let in_auth_chain = send_join_auth_chain
				.iter()
				.any(|(t, s)| t == "m.room.create" && s.is_empty());

			if in_auth_chain {
				return Err!(BadServerResponse(error!(
					"m.room.create event is missing from room state events, but it was present \
					 in the join event's auth chain"
				)));
			}

			return Err!(BadServerResponse(error!(
				"m.room.create event is missing from room state events"
			)));
		};

		drop(send_join_auth_chain);

		let auth_check = state_res::event_auth::auth_check(
			&room_version_rules,
			&join_pdu,
			|k, s| state_fetch(k.clone(), s.into()),
			&create_event,
		)
		.await
		.map_err(|e| {
			err!(Request(Forbidden(error!("Failed to authorize our own join event: {e:?}"))))
		})?;

		if !auth_check {
			return Err!(Request(Forbidden(
				"Our join event is not authorized according to {assisting_server} (try again?)"
			)));
		}

		let resident_before = self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await;

		let cork = self.services.db.cork_and_flush();
		info!("Compressing imported room state");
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

		debug!("Updating pre-join room state");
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
			.progress_extremities(&join_pdu)
			.await?;
		let statehash_after_join = self
			.services
			.state
			.append_to_state(&join_pdu, room_id)
			.await?;

		info!("Saving our join event");
		self.services
			.timeline
			.append_pdu(&join_pdu, join_event, room_id)
			.await;
		self.services
			.metadata
			.maybe_set_mindepth(room_id, join_pdu.depth.into())
			.await;

		info!("Saving final room state");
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
				.replace_forward_extremities(room_id, once(join_pdu.event_id()), &state_lock)
				.await;
		}
		drop(cork);

		self.services.sync.wake_all_joined(room_id).await;
		self.services
			.event_handler
			.process_pending_join_pdus(room_id)
			.await;

		info!(?assisting_server, "Joined room over federation");

		Ok(())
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
		conditions: &Restricted,
	) -> JoinConditionResult {
		// A room with no conditions can't be joined by anyone.
		if conditions.allow.is_empty() {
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

#[derive(Deserialize)]
struct RemoteSelfSignedJoinEvent {
	signatures: ServerSignatures,
}

impl_membership_event_template_route!(prepare_join_event::v1);
