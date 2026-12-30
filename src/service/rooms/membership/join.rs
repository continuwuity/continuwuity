use std::{
	collections::{HashMap, HashSet},
	iter::once,
	sync::Arc,
};

use conduwuit::{
	Err, Event, Pdu, Result, debug, debug_warn, defer, err, error, info,
	matrix::StateKey,
	pdu::PartialPdu,
	state_res, trace,
	utils::{IterStream, ReadyExt},
	warn,
};
use futures::{FutureExt, StreamExt, TryFutureExt};
use ruma::{
	OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, ServerName, UserId,
	api::federation::membership::{create_join_event, prepare_join_event},
	assign,
	events::{StateEventType, room::member::MembershipState},
	room::{AllowRule, JoinRule, Restricted, RoomMembership},
};
use serde_json::value::RawValue;

use crate::rooms::{
	membership::{
		MembershipEventTemplateRequest, MembershipEventTemplateResponse, RemoteMembershipEvent,
		RemoteMembershipTemplateDetails,
	},
	state::RoomMutexGuard,
	state_compressor::{CompressedState, HashSetCompressStateEvent},
	timeline::pdu_fits,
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

/// Whether or not the local server can potentially authorize
/// a join to a room.
pub enum LocalJoinAuth {
	/// The local server can authorize the join, potentially
	/// with an authorizing user.
	Authorized(Option<OwnedUserId>),
	/// The local server cannot authorize the join.
	UnableToAuthorizeJoin,
	/// The local server knows that the joining user is authorized
	/// to join the room, but cannot grant their join request.
	UnableToGrantJoin,
}

impl super::Service {
	/// Join a local user to a room.
	#[tracing::instrument(skip(self, additional_vias), level = "info")]
	pub async fn join_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		additional_vias: HashSet<OwnedServerName>,
	) -> Result {
		assert!(self.services.globals.user_is_local(sender_user), "user should be local");

		let state_lock = self.services.state.mutex.lock(room_id).await;

		let server_in_room = self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await;

		let current_membership = self
			.services
			.state_cache
			.user_membership(sender_user, room_id)
			.await
			.unwrap_or(MembershipState::Leave);

		if let Err(err) = self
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
			info!("Join blocked by antispam service: {err}");
			return Err!(Request(Forbidden("You are not allowed to join this room.")));
		}

		let local_join_auth = if server_in_room {
			Some(
				self.can_authorize_join(sender_user, room_id, &current_membership, &state_lock)
					.await?,
			)
		} else {
			None
		};

		let servers = self
			.collect_remote_membership_vias(
				sender_user,
				room_id,
				&current_membership,
				additional_vias,
			)
			.await;

		if let Some(local_join_auth) = local_join_auth {
			// If we're a resident of the room, try to join locally.

			self.join_local_room(
				sender_user,
				room_id,
				reason,
				local_join_auth,
				servers,
				&state_lock,
			)
			.await?;
		} else {
			// If we aren't a resident of the room, try to join over federation.

			drop(state_lock);

			if servers.is_empty() {
				return Err!(Request(NotFound(
					"No servers could be found to assist with joining this room."
				)));
			}

			self.join_remote_room(sender_user, room_id, reason, servers)
				.boxed()
				.await
				.inspect_err(|err| error!("Failed to join room over federation: {err}"))?;
		}

		Ok(())
	}

	/// Check if we can create an authorized join event for `sender_user` to
	/// `room_id` based off of `sender_user`'s membership and `room_id`'s join
	/// rules.
	///
	/// This function assumes we are already a resident of `room_id`.
	pub async fn can_authorize_join(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		current_membership: &MembershipState,
		state_lock: &RoomMutexGuard,
	) -> Result<LocalJoinAuth> {
		if self.services.antispam.check_all_joins() {
			if self
				.services
				.antispam
				.meowlnir_accept_make_join(room_id.to_owned(), sender_user.to_owned())
				.await
				!= JoinConditionResult::Satisfied
			{
				info!("Local join blocked by antispam");
				return Err!(Request(Forbidden(
					"Your request to join has been flagged as spam."
				)));
			}
		}

		match current_membership {
			| MembershipState::Invite | MembershipState::Join => {
				// We can always authorize a local join if the user is invited
				// or joined, without any authorizing user.
				info!("Local join is authorized, user is invited or joined already");
				Ok(LocalJoinAuth::Authorized(None))
			},
			| MembershipState::Leave => {
				// If the user is left, we might need an authorizing user
				// depending on the join conditions.

				let join_rules = self.services.state_accessor.get_join_rules(room_id).await;

				match join_rules {
					| JoinRule::Restricted(conditions)
					| JoinRule::KnockRestricted(conditions) => {
						// We might be able to authorize a local join if the
						// room is restricted.

						match self
							.evaluate_join_conditions(room_id, sender_user.into(), &conditions)
							.await
						{
							| JoinConditionResult::Satisfied => {
								// The user satisfies the join conditions, we
								// need an authorizing user.

								if let Some(auth_user) = self
									.select_authorizing_user(room_id, sender_user, state_lock)
									.await
								{
									info!(
										?auth_user,
										"Local join to restricted room is authorized"
									);
									Ok(LocalJoinAuth::Authorized(Some(auth_user)))
								} else {
									Ok(LocalJoinAuth::UnableToGrantJoin)
								}
							},
							| JoinConditionResult::Unsatisfied => {
								// The user does not satisfy the join
								// conditions.
								Err!(Request(Forbidden(
									"You do not satisfy this room's join conditions."
								)))
							},
							| JoinConditionResult::UnableToAuthorizeJoin => {
								// We couldn't check the join conditions.
								info!(
									"Local join is not authorized, we couldn't check all join \
									 conditions"
								);
								Ok(LocalJoinAuth::UnableToAuthorizeJoin)
							},
						}
					},
					| JoinRule::Public => {
						// We can always authorize a local join if the room is
						// public, without any authorizing user.
						info!("Local join to public room is authorized");
						Ok(LocalJoinAuth::Authorized(None))
					},
					| JoinRule::Invite => {
						// Users need invites to join private rooms.
						Err!(Request(Forbidden("This room is invite-only.")))
					},
					| other => {
						// We can't authorize joins to rooms with join rules we
						// don't recognize.
						info!(join_rule = ?other, "Local join is not authorized, we don't support this join rule");
						Ok(LocalJoinAuth::UnableToAuthorizeJoin)
					},
				}
			},
			| MembershipState::Knock => {
				// Users cannot join rooms they're knocking on.
				Err!(Request(Forbidden("You are knocking on this room.")))
			},
			| MembershipState::Ban => {
				// Users cannot join rooms they're banned from.
				Err!(Request(Forbidden("You are banned from this room.")))
			},
			| other => {
				// We don't know the user's membership, so we can't help them
				// join.

				if self.services.globals.user_is_local(sender_user) {
					// How did we get here?
					error!(membership = ?other, "Local user has unsupported membership state in a room");
					Err!(Request(Forbidden(
						"Your membership state is not supported by this server."
					)))
				} else {
					info!(membership = ?other, "Local join is not authorized, we don't support this membership");
					Ok(LocalJoinAuth::UnableToAuthorizeJoin)
				}
			},
		}
	}

	/// Join a room that we are a resident of.
	#[tracing::instrument(skip_all, name = "join_remote_room", level = "info")]
	async fn join_local_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		local_join_auth: LocalJoinAuth,
		servers: HashSet<OwnedServerName>,
		state_lock: &RoomMutexGuard,
	) -> Result {
		let room_version_id = self
			.services
			.state
			.get_room_version(room_id)
			.await
			.expect("room should exist");

		let room_version_rules = room_version_id
			.rules()
			.expect("room version should have known rules");

		let auth_user = match local_join_auth {
			| LocalJoinAuth::Authorized(auth_user) => auth_user,
			| _ => {
				if servers.is_empty() {
					return Err!(Request(NotFound(
						"This room is restricted, but no servers could be found to assist with \
						 joining."
					)));
				}

				info!(
					?servers,
					"Asking candidate servers to provide a restricted join authorizing user"
				);

				let RemoteMembershipTemplateDetails {
					template,
					assisting_server,
					room_version_id: remote_room_version_id,
				} = self
					.fetch_remote_membership_template::<prepare_join_event::v1::Request>(
						sender_user,
						room_id,
						servers,
					)
					.await?;

				if room_version_id != remote_room_version_id {
					return Err!(BadServerResponse(error!(
						"Assisting server {assisting_server} returned the wrong room version: \
						 expected {room_version_id}, got {remote_room_version_id}"
					)));
				}

				let Some(auth_user) = template.content.join_authorized_via_users_server else {
					return Err!(BadServerResponse(error!(
						"Assisting server {assisting_server} did not provide a restricted join \
						 authorizing user."
					)));
				};

				Some(auth_user)
			},
		};

		info!(?auth_user, "Performing local join");

		let content = assign!(
			self.create_member_event_content_with_profile(MembershipState::Join, sender_user, reason).await,
			{ join_authorized_via_users_server: auth_user.clone() }
		);

		let (join_event, mut join_event_json) = self
			.services
			.timeline
			.create_hash_and_sign_event(
				PartialPdu::state(sender_user.to_string(), &content),
				sender_user,
				Some(room_id),
				state_lock,
			)
			.await
			.inspect_err(|err| error!("Failed to prepare local join event: {err}"))?;

		if let Some(auth_user) = auth_user
			&& !self.services.globals.user_is_local(&auth_user)
		{
			let auth_server = auth_user.server_name();

			info!(
				?auth_server,
				"Requesting auth user server's signature on this restricted join"
			);

			let send_join_response = self
				.services
				.sending
				.send_slow_federation_request(
					auth_server,
					assign!(
						create_join_event::v2::Request::new(
							room_id.to_owned(),
							join_event.event_id().to_owned(),
							self.services
								.sending
								.convert_to_outgoing_federation_event(join_event_json.clone())
								.await,
						),
						// Since we discard the entire response body except for the signature,
						// let's ask the remote to omit members so it can at least
						// prepare the response a little bit faster.
						{ omit_members: true }
					),
				)
				.await
				.map_err(|err| {
					err!(BadServerResponse(
						"Assisting server {auth_server} failed to sign restricted join event: \
						 {err}"
					))
				})?;

			let Some(raw_remote_signed_join_event) = send_join_response.room_state.event else {
				return Err!(BadServerResponse(
					"Assisting server {auth_server} did not provide a signed event."
				));
			};

			if !self
				.insert_remote_signature(
					&mut join_event_json,
					join_event.event_id(),
					auth_server,
					&raw_remote_signed_join_event,
					&room_version_rules,
				)
				.await?
			{
				return Err!(BadServerResponse(
					"Assisting server {auth_server} did not provide its signature on our join \
					 event."
				));
			}
		}

		self.services
			.timeline
			.append_local_pdu(join_event, join_event_json, state_lock)
			.await
			.inspect_err(|err| error!("Failed to send local join event: {err}"))?;

		info!("Successfully joined room locally");

		Ok(())
	}

	/// Join a room that we are not a resident of.
	#[tracing::instrument(skip_all, name = "join_remote_room", level = "info")]
	async fn join_remote_room(
		&self,
		sender_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		servers: HashSet<OwnedServerName>,
	) -> Result {
		info!(?servers, "Asking candidate servers to provide a join event");

		let content = self
			.create_member_event_content_with_profile(MembershipState::Join, sender_user, reason)
			.await;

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

		let send_join_response = self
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
			.map_err(|err| {
				err!(BadServerResponse(
					"Assisting server {assisting_server} failed to send join event: {err}"
				))
			})?;

		info!("Assisting server successfully sent join event");

		if let Some(raw_remote_signed_join_event) = &send_join_response.room_state.event {
			// If the room we're joining is restricted, the assisting server
			// will include a copy of the join event, signed by itself, in the
			// response. We need to copy that signature into our version of the
			// join event.

			self.insert_remote_signature(
				&mut join_event,
				&join_event_id,
				&assisting_server,
				raw_remote_signed_join_event,
				&room_version_rules,
			)
			.await?;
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

		info!(?assisting_server, "Successfully joined room over federation");

		Ok(())
	}

	/// Attempts to find a user who is able to issue an invite in the target
	/// room.
	pub async fn select_authorizing_user<'a>(
		&self,
		room_id: &'a RoomId,
		user_id: &'a UserId,
		state_lock: &'a RoomMutexGuard,
	) -> Option<OwnedUserId> {
		let candidates = self.services.state_cache.local_users_in_room(room_id);

		let mut candidates = std::pin::pin!(candidates);

		while let Some(candidate) = candidates.next().await {
			if self
				.services
				.state_accessor
				.user_can_invite(room_id, &candidate, user_id, state_lock)
				.await
			{
				return Some(candidate);
			}
		}

		None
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

impl MembershipEventTemplateRequest for prepare_join_event::v1::Request {
	fn create_request(
		room_id: OwnedRoomId,
		user_id: OwnedUserId,
		supported_room_versions: Vec<ruma::RoomVersionId>,
	) -> Self {
		assign!(Self::new(room_id, user_id), { ver: supported_room_versions })
	}
}

impl MembershipEventTemplateResponse for prepare_join_event::v1::Response {
	fn decompose_response(self) -> (Option<ruma::RoomVersionId>, Box<RawValue>) {
		(self.room_version, self.event)
	}
}
