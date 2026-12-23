use std::{
	collections::{HashMap, HashSet},
	fmt::Write,
	iter::once,
	time::{Instant, SystemTime},
};

use conduwuit::{
	Err, Result, at, debug_error, err, info,
	matrix::{
		Event, StateKey,
		pdu::{PduEvent, PduId, RawPduId},
	},
	state_res::EventTypeExt,
	trace, utils,
	utils::{
		stream::{BroadbandExt, IterStream, ReadyExt},
		string::EMPTY,
		to_canonical_object,
	},
	warn,
};
use futures::{FutureExt, StreamExt, TryStreamExt};
use lettre::message::Mailbox;
use resolvematrix::{
	resolution::ResolvedDestination,
	server::{MatrixResolver, MatrixResolverBuilder},
};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId,
	OwnedRoomOrAliasId, OwnedServerName, OwnedUserId, RoomId, RoomVersionId, UInt,
	api::federation::event::get_room_state,
	events::{AnyStateEvent, StateEventType},
	serde::Raw,
};
use service::rooms::{
	short::{ShortEventId, ShortRoomId},
	state_compressor::HashSetCompressStateEvent,
};
use tracing_subscriber::EnvFilter;

use crate::PAGE_SIZE;

#[derive(Clone, Copy, Eq, PartialEq)]
enum NodeStatus {
	Normal(bool),
	SoftFailed(bool),
	Rejected(bool),
}

struct AuthChild {
	node_id: String,
	event_id: OwnedEventId,
	depth: UInt,
	ts: UInt,
	first_seen: bool,
	pdu: Option<PduEvent>,
}

fn render_node(
	graph: &mut String,
	node_id: &str,
	event_id: &EventId,
	name: &str,
	status: NodeStatus,
) -> Result {
	let evt_str = event_id.to_string();

	let status_label = match status {
		| NodeStatus::Normal(false) => format!("{evt_str}: {name}"),
		| NodeStatus::Normal(true) => format!("{evt_str}: {name} (missing locally)"),
		| NodeStatus::SoftFailed(false) => format!("{evt_str}: {name} (soft-failed)"),
		| NodeStatus::SoftFailed(true) =>
			format!("{evt_str}: {name} (soft-failed & missing locally)"),
		| NodeStatus::Rejected(false) => format!("{evt_str}: {name} (rejected)"),
		| NodeStatus::Rejected(true) => format!("{evt_str}: {name} (rejected & missing locally)"),
	};

	writeln!(graph, "{node_id}[\"{}\"]", status_label.as_str())?;

	match status {
		| NodeStatus::Rejected(_) => writeln!(graph, "class {node_id} rejected;")?,
		| NodeStatus::SoftFailed(_) => writeln!(graph, "class {node_id} soft_failed;")?,
		| NodeStatus::Normal(_) => {},
	}

	Ok(())
}

impl crate::Context<'_> {
	pub(super) async fn echo(&self, message: Vec<String>) -> Result {
		let message = message.join(" ");
		self.write_str(&message).await
	}

	pub(super) async fn get_auth_chain(&self, event_id: OwnedEventId) -> Result {
		let Ok(event) = self.services.rooms.timeline.get_pdu_json(&event_id).await else {
			return Err!("Event not found.");
		};

		let room_id_str = event
			.get("room_id")
			.and_then(CanonicalJsonValue::as_str)
			.ok_or_else(|| err!(Database("Invalid event in database")))?;

		let room_id = <&RoomId>::try_from(room_id_str)
			.map_err(|_| err!(Database("Invalid room id field in event in database")))?;

		let start = Instant::now();
		let count = self
			.services
			.rooms
			.auth_chain
			.event_ids_iter(room_id, once(event_id.as_ref()))
			.ready_filter_map(Result::ok)
			.count()
			.await;

		let elapsed = start.elapsed();
		let out = format!("Loaded auth chain with length {count} in {elapsed:?}");

		self.write_str(&out).await
	}

	pub(super) async fn show_auth_chain(&self, event_id: OwnedEventId) -> Result {
		let node_status = async |event_id: &EventId, missing: bool| -> NodeStatus {
			if self
				.services
				.rooms
				.pdu_metadata
				.is_event_rejected(event_id)
				.await
			{
				NodeStatus::Rejected(missing)
			} else if self
				.services
				.rooms
				.pdu_metadata
				.is_event_soft_failed(event_id)
				.await
			{
				NodeStatus::SoftFailed(missing)
			} else {
				NodeStatus::Normal(missing)
			}
		};

		let Ok(root) = self.services.rooms.timeline.get_pdu(&event_id).await else {
			return Err!("Event not found.");
		};

		let mut graph = String::from(
			"```mermaid\n%% This is a mermaid graph. You can plug this output into\n\
		%% https://mermaid.live/edit to visualise it on-the-fly.\nflowchart TD\n\
		classDef rejected fill:#ffe5e5,stroke:#cc0000,stroke-width:2px,color:#000;\n\
		classDef soft_failed fill:#fff6cc,stroke:#c9a400,stroke-width:2px,color:#000;\n"
		);

		let mut node_ids: HashMap<OwnedEventId, String> = HashMap::new();
		let mut cached_events: HashMap<OwnedEventId, PduEvent> =
			HashMap::from([(event_id.clone(), root.clone())]);
		let mut scheduled: HashSet<OwnedEventId> = HashSet::from([event_id.clone()]);
		let mut visited: HashSet<OwnedEventId> = HashSet::new();
		let mut stack = vec![root];
		let mut next_node_id = 0_usize;

		let node_id_for = |event_id: &OwnedEventId,
		                   node_ids: &mut HashMap<OwnedEventId, String>,
		                   next_node_id: &mut usize| {
			node_ids
				.entry(event_id.clone())
				.or_insert_with(|| {
					let id = format!("n{}", *next_node_id);
					*next_node_id = next_node_id.saturating_add(1);
					id
				})
				.clone()
		};
		let node_name = |e: &PduEvent| {
			if let Some(state_key) = e.state_key() {
				format!("{},'{}'", e.event_type(), state_key)
			} else {
				format!("{}", e.event_type())
			}
		};

		while let Some(event) = stack.pop() {
			let current_event_id = event.event_id().to_owned();
			if !visited.insert(current_event_id.clone()) {
				continue;
			}

			let current_node_id =
				node_id_for(&current_event_id, &mut node_ids, &mut next_node_id);
			let current_status = node_status(&current_event_id, false).await;

			render_node(
				&mut graph,
				&current_node_id,
				&current_event_id,
				&node_name(&event),
				current_status,
			)?;

			let mut children = Vec::with_capacity(event.auth_events.len());
			for auth_event_id in event.auth_events().rev() {
				let auth_event_id = auth_event_id.to_owned();
				let auth_node_id = node_id_for(&auth_event_id, &mut node_ids, &mut next_node_id);
				writeln!(graph, "{current_node_id} --> {auth_node_id}")?;

				let first_seen = scheduled.insert(auth_event_id.clone());
				let auth_pdu = if let Some(auth_pdu) = cached_events.get(&auth_event_id) {
					// NOTE: events might be referenced multiple times (like the
					// create event) so this saves some cheeky db lookup
					// time
					Some(auth_pdu.clone())
				} else if first_seen {
					match self.services.rooms.timeline.get_pdu(&auth_event_id).await {
						| Ok(auth_event) => {
							cached_events.insert(auth_event_id.clone(), auth_event.clone());
							Some(auth_event)
						},
						| Err(_) => None,
					}
				} else {
					None
				};

				// NOTE: Depth is used as the primary sorting key here, even
				// though it has no bearing on state resolution or anything.
				// Timestamp is used as a tiebreaker, failing back to
				// lexicographical comparison.
				let (depth, ts) = auth_pdu
					.as_ref()
					.map_or((UInt::MAX, UInt::MAX), |pdu| (pdu.depth, pdu.origin_server_ts));

				children.push(AuthChild {
					node_id: auth_node_id,
					event_id: auth_event_id,
					depth,
					ts,
					first_seen,
					pdu: auth_pdu,
				});
			}

			children.sort_by(|a, b| {
				a.depth
					.cmp(&b.depth)
					.then(a.ts.cmp(&b.ts))
					.then(a.event_id.as_str().cmp(b.event_id.as_str()))
			});

			for child in children.into_iter().rev() {
				if !child.first_seen {
					continue;
				}

				if let Some(child_pdu) = child.pdu {
					// We have this PDU so will want to traverse it.
					stack.push(child_pdu);
				} else {
					// We don't have this PDU locally so we can't traverse its
					// auth events, but we can still render it as a node.
					render_node(
						&mut graph,
						&child.node_id,
						&child.event_id,
						"",
						node_status(&child.event_id, true).await,
					)?;
				}
			}
		}

		graph.push_str("```\n");
		self.write_str(&graph).await
	}

	pub(super) async fn parse_pdu(&self) -> Result {
		if self.body.len() < 2
			|| !self.body[0].trim().starts_with("```")
			|| self.body.last().unwrap_or(&EMPTY).trim() != "```"
		{
			return Err!("Expected code block in command body. Add --help for details.");
		}

		let string = self.body[1..self.body.len().saturating_sub(1)].join("\n");
		let room_version_rules = RoomVersionId::V12.rules().unwrap();

		match serde_json::from_str(&string) {
			| Err(e) => return Err!("Invalid json in command body: {e}"),
			| Ok(value) => match ruma::signatures::reference_hash(&value, &room_version_rules) {
				| Err(e) => return Err!("Could not parse PDU JSON: {e:?}"),
				| Ok(hash) => {
					let event_id = EventId::parse(format!("${hash}"));
					match serde_json::from_value::<PduEvent>(serde_json::to_value(value)?) {
						| Err(e) =>
							return Err!("EventId: {event_id:?}\nCould not parse event: {e}"),
						| Ok(pdu) => write!(self, "EventId: {event_id:?}\n{pdu:#?}"),
					}
				},
			},
		}
		.await
	}

	pub(super) async fn get_pdu(&self, event_id: OwnedEventId) -> Result {
		let mut outlier = false;
		let mut pdu_json = self
			.services
			.rooms
			.timeline
			.get_non_outlier_pdu_json(&event_id)
			.await;

		if pdu_json.is_err() {
			outlier = true;
			pdu_json = self.services.rooms.timeline.get_pdu_json(&event_id).await;
		}
		let rejected = self
			.services
			.rooms
			.pdu_metadata
			.is_event_rejected(&event_id)
			.await;
		let soft_failed = self
			.services
			.rooms
			.pdu_metadata
			.is_event_soft_failed(&event_id)
			.await;

		match pdu_json {
			| Err(_) => return Err!("PDU not found locally."),
			| Ok(json) => {
				let text = serde_json::to_string_pretty(&json)?;
				let msg = if rejected {
					"Rejected PDU:"
				} else if soft_failed {
					"Soft-failed PDU:"
				} else if outlier {
					"Outlier PDU:"
				} else {
					"PDU:"
				};
				write!(self, "{msg}\n```json\n{text}\n```")
			},
		}
		.await
	}

	pub(super) async fn get_short_pdu(
		&self,
		shortroomid: ShortRoomId,
		shorteventid: ShortEventId,
	) -> Result {
		let pdu_id: RawPduId = PduId {
			shortroomid,
			shorteventid: shorteventid.into(),
		}
		.into();

		let pdu_json = self
			.services
			.rooms
			.timeline
			.get_pdu_json_from_id(&pdu_id)
			.await;

		match pdu_json {
			| Err(_) => return Err!("PDU not found locally."),
			| Ok(json) => {
				let json_text = serde_json::to_string_pretty(&json)?;
				write!(self, "```json\n{json_text}\n```")
			},
		}
		.await
	}

	pub(super) async fn get_remote_pdu_list(
		&self,
		server: OwnedServerName,
		force: bool,
	) -> Result {
		if !self.services.server.config.federation.enable {
			return Err!("Federation is disabled on this homeserver.",);
		}

		if server == self.services.globals.server_name() {
			return Err!(
				"Not allowed to send federation requests to ourselves. Please use `get-pdu` for \
				 fetching local PDUs from the database.",
			);
		}

		if self.body.len() < 2
			|| !self.body[0].trim().starts_with("```")
			|| self.body.last().unwrap_or(&EMPTY).trim() != "```"
		{
			return Err!("Expected code block in command body. Add --help for details.",);
		}

		let list = self
			.body
			.iter()
			.collect::<Vec<_>>()
			.drain(1..self.body.len().saturating_sub(1))
			.filter_map(|pdu| EventId::parse(pdu).ok())
			.collect::<Vec<_>>();

		let mut failed_count: usize = 0;
		let mut success_count: usize = 0;

		for event_id in list {
			if force {
				match self.get_remote_pdu(event_id.clone(), server.clone()).await {
					| Err(e) => {
						failed_count = failed_count.saturating_add(1);
						self.services
							.admin
							.send_text(&format!("Failed to get remote PDU, ignoring error: {e}"))
							.await;

						warn!("Failed to get remote PDU, ignoring error: {e}");
					},
					| _ => {
						success_count = success_count.saturating_add(1);
					},
				}
			} else {
				self.get_remote_pdu(event_id.clone(), server.clone())
					.await?;
				success_count = success_count.saturating_add(1);
			}
		}

		let out = format!(
			"Fetched {success_count} remote PDUs successfully with {failed_count} failures"
		);

		self.write_str(&out).await
	}

	pub(super) async fn get_remote_pdu(
		&self,
		event_id: OwnedEventId,
		server: OwnedServerName,
	) -> Result {
		if !self.services.server.config.federation.enable {
			return Err!("Federation is disabled on this homeserver.");
		}

		if server == self.services.globals.server_name() {
			return Err!(
				"Not allowed to send federation requests to ourselves. Please use `get-pdu` for \
				 fetching local PDUs.",
			);
		}

		match self
			.services
			.sending
			.send_federation_request(
				&server,
				ruma::api::federation::event::get_event::v1::Request::new(event_id.clone()),
			)
			.await
		{
			| Err(e) => {
				return Err!(
					"Remote server did not have PDU or failed sending request to remote server: \
					 {e}"
				);
			},
			| Ok(response) => {
				let json: CanonicalJsonObject = serde_json::from_str(response.pdu.get())
					.map_err(|e| {
						warn!(
							"Requested event ID {event_id} from server but failed to convert \
							 from RawValue to CanonicalJsonObject (malformed event/response?): \
							 {e}"
						);
						err!(Request(Unknown(
							"Received response from server but failed to parse PDU"
						)))
					})?;

				trace!("Attempting to parse PDU: {:?}", &response.pdu);
				let _parsed_pdu = {
					let parsed_result = self
						.services
						.rooms
						.event_handler
						.parse_incoming_pdu(&response.pdu, None)
						.boxed()
						.await;

					let (event_id, value, room_id) = match parsed_result {
						| Ok(t) => t,
						| Err(e) => {
							warn!("Failed to parse PDU: {e}");
							info!("Full PDU: {:?}", &response.pdu);
							return Err!(
								"Failed to parse PDU remote server {server} sent us: {e}"
							);
						},
					};

					vec![(event_id, value, room_id)]
				};

				let text = serde_json::to_string_pretty(&json)?;
				let msg = "Got PDU from specified server:";
				write!(self, "{msg}. Event body:\n```json\n{text}\n```")
			},
		}
		.await
	}

	pub(super) async fn get_state_at(&self, event_id: OwnedEventId) -> Result {
		self.bail_restricted()?;

		let shortstatehash = self
			.services
			.rooms
			.state_accessor
			.pdu_shortstatehash(&event_id)
			.await?;

		let state_ids: Vec<OwnedEventId> = self
			.services
			.rooms
			.state_accessor
			.state_full_ids(shortstatehash)
			.map(at!(1))
			.collect()
			.await;

		let mut pdus: HashMap<(StateEventType, StateKey), CanonicalJsonObject> = state_ids
			.iter()
			.try_stream::<conduwuit::Error>()
			.and_then(|id| async {
				let pdu_json = self.services.rooms.timeline.get_pdu_json(id).await?;
				let event_type = pdu_json
					.get("type")
					.and_then(CanonicalJsonValue::as_str)
					.expect("event type must be present in events");
				let state_key = pdu_json
					.get("state_key")
					.and_then(CanonicalJsonValue::as_str)
					.expect("state keys must be present for events in the room state");
				Ok(((event_type.into(), state_key.into()), pdu_json))
			})
			.try_collect()
			.await?;

		let pdu = self.services.rooms.timeline.get_pdu(&event_id).await?;
		if let Some(state_key) = pdu.state_key() {
			pdus.insert(pdu.kind().with_state_key(state_key), to_canonical_object(pdu)?);
		}

		let json =
			serde_json::to_string_pretty(&pdus.values().collect::<Vec<_>>()).map_err(|e| {
				err!(Database(
					"Failed to convert room state events to pretty JSON, possible invalid room \
					 state events in our database {e}",
				))
			})?;

		let out = format!("```json\n{json}\n```");
		self.write_str(&out).await
	}

	pub(super) async fn get_room_state(&self, room: OwnedRoomOrAliasId) -> Result {
		self.bail_restricted()?;

		let room_id = self.services.rooms.alias.resolve(&room).await?;
		let room_state: Vec<Raw<AnyStateEvent>> = self
			.services
			.rooms
			.state_accessor
			.room_state_full_pdus(&room_id)
			.map_ok(Event::into_format)
			.try_collect()
			.await?;

		if room_state.is_empty() {
			return Err!("Unable to find room state in our database (vector is empty)",);
		}

		let json = serde_json::to_string_pretty(&room_state).map_err(|e| {
			err!(Database(
				"Failed to convert room state events to pretty JSON, possible invalid room \
				 state events in our database {e}",
			))
		})?;

		let out = format!("```json\n{json}\n```");
		self.write_str(&out).await
	}

	pub(super) async fn ping(&self, server: OwnedServerName) -> Result {
		if server == self.services.globals.server_name() {
			return Err!("Not allowed to send federation requests to ourselves.");
		}

		let timer = tokio::time::Instant::now();

		match self
			.services
			.sending
			.send_unauthenticated_request(
				&server,
				ruma::api::federation::discovery::get_server_version::v1::Request::new(),
			)
			.await
		{
			| Err(e) => {
				return Err!("Failed sending federation request to specified server:\n\n{e}");
			},
			| Ok(response) => {
				let ping_time = timer.elapsed();
				let json_text_res = serde_json::to_string_pretty(&response.server);

				let out = if let Ok(json) = json_text_res {
					format!("Got response which took {ping_time:?} time:\n```json\n{json}\n```")
				} else {
					format!("Got non-JSON response which took {ping_time:?} time:\n{response:?}")
				};

				write!(self, "{out}")
			},
		}
		.await
	}

	pub(super) async fn force_device_list_updates(&self) -> Result {
		// Force E2EE device list updates for all users
		self.services
			.users
			.stream_local_users()
			.for_each(async |user_id| self.services.users.mark_device_key_update(&user_id).await)
			.await;

		write!(self, "Marked all devices for all users as having new keys to update").await
	}

	pub(super) async fn change_log_level(&self, filter: Option<String>, reset: bool) -> Result {
		let handles = &["console"];

		if reset {
			let old_filter_layer = match EnvFilter::try_new(&self.services.server.config.log) {
				| Ok(s) => s,
				| Err(e) => return Err!("Log level from config appears to be invalid now: {e}"),
			};

			match self
				.services
				.server
				.log
				.reload
				.reload(&old_filter_layer, Some(handles))
			{
				| Err(e) => {
					return Err!("Failed to modify and reload the global tracing log level: {e}");
				},
				| Ok(()) => {
					let value = &self.services.server.config.log;
					let out =
						format!("Successfully changed log level back to config value {value}");
					return self.write_str(&out).await;
				},
			}
		}

		if let Some(filter) = filter {
			let new_filter_layer = match EnvFilter::try_new(filter) {
				| Ok(s) => s,
				| Err(e) => return Err!("Invalid log level filter specified: {e}"),
			};

			match self
				.services
				.server
				.log
				.reload
				.reload(&new_filter_layer, Some(handles))
			{
				| Ok(()) => {
					return self.write_str("Successfully changed log level").await;
				},
				| Err(e) => {
					return Err!("Failed to modify and reload the global tracing log level: {e}");
				},
			}
		}

		Err!("No log level was specified.")
	}

	pub(super) async fn verify_json(&self) -> Result {
		if self.body.len() < 2
			|| !self.body[0].trim().starts_with("```")
			|| self.body.last().unwrap_or(&"").trim() != "```"
		{
			return Err!("Expected code block in command body. Add --help for details.");
		}

		let string = self.body[1..self.body.len().checked_sub(1).unwrap()].join("\n");
		let room_version_rules = RoomVersionId::V12.rules().unwrap();

		match serde_json::from_str::<CanonicalJsonObject>(&string) {
			| Err(e) => return Err!("Invalid json: {e}"),
			| Ok(value) => match self
				.services
				.server_keys
				.verify_event_json(&value, &room_version_rules)
				.await
			{
				| Err(e) => return Err!("Signature verification failed: {e}"),
				| Ok(_) => write!(self, "Signature correct"),
			},
		}
		.await
	}

	pub(super) async fn verify_pdu(&self, event_id: OwnedEventId) -> Result {
		use ruma::signatures::Verified;

		let mut event = self.services.rooms.timeline.get_pdu_json(&event_id).await?;
		let room_version_rules = RoomVersionId::V12.rules().unwrap();

		event.remove("event_id");
		let msg = match self
			.services
			.server_keys
			.verify_event_json(&event, &room_version_rules)
			.await
		{
			| Err(e) => return Err(e),
			| Ok(Verified::Signatures) => "signatures OK, but content hash failed (redaction).",
			| Ok(Verified::All) => "signatures and hashes OK.",
		};

		self.write_str(msg).await
	}

	#[tracing::instrument(skip(self), level = "info")]
	pub(super) async fn first_pdu_in_room(&self, room_id: OwnedRoomId) -> Result {
		self.bail_restricted()?;

		if !self
			.services
			.rooms
			.state_cache
			.server_in_room(&self.services.server.name, &room_id)
			.await
		{
			return Err!(
				"We are not participating in the room / we don't know about the room ID.",
			);
		}

		let first_pdu = self
			.services
			.rooms
			.timeline
			.first_pdu_in_room(&room_id)
			.await
			.map_err(|_| err!(Database("Failed to find the first PDU in database")))?;

		let out = format!("{first_pdu:?}");
		self.write_str(&out).await
	}

	#[tracing::instrument(skip(self), level = "info")]
	pub(super) async fn latest_pdu_in_room(&self, room_id: OwnedRoomId) -> Result {
		self.bail_restricted()?;

		if !self
			.services
			.rooms
			.state_cache
			.server_in_room(&self.services.server.name, &room_id)
			.await
		{
			return Err!(
				"We are not participating in the room / we don't know about the room ID."
			);
		}

		let latest_pdu = self
			.services
			.rooms
			.timeline
			.latest_pdu_in_room(&room_id)
			.await
			.map_err(|_| err!(Database("Failed to find the latest PDU in database")))?;

		let out = format!("{latest_pdu:?}");
		self.write_str(&out).await
	}

	#[tracing::instrument(skip(self), level = "info")]
	pub(super) async fn force_set_room_state_from_server(
		&self,
		room_id: OwnedRoomId,
		server_name: OwnedServerName,
		at_event: Option<OwnedEventId>,
	) -> Result {
		self.bail_restricted()?;

		if !self
			.services
			.rooms
			.state_cache
			.server_in_room(&self.services.server.name, &room_id)
			.await
		{
			return Err!(
				"We are not participating in the room / we don't know about the room ID."
			);
		}

		let at_event_id = match at_event {
			| Some(event_id) => event_id,
			| None => self
				.services
				.rooms
				.timeline
				.latest_pdu_in_room(&room_id)
				.await
				.map_err(|_| err!(Database("Failed to find the latest PDU in database")))?
				.event_id()
				.to_owned(),
		};

		let room_version = self.services.rooms.state.get_room_version(&room_id).await?;
		let room_version_rules = room_version.rules().unwrap();

		let mut state: HashMap<u64, OwnedEventId> = HashMap::new();

		let remote_state_response = self
			.services
			.sending
			.send_federation_request(
				&server_name,
				get_room_state::v1::Request::new(at_event_id, room_id.clone()),
			)
			.await?;

		for pdu in remote_state_response.pdus.clone() {
			match self
				.services
				.rooms
				.event_handler
				.parse_incoming_pdu(&pdu, Some(&room_version_rules))
				.await
			{
				| Ok(t) => t,
				| Err(e) => {
					warn!("Could not parse PDU, ignoring: {e}");
					continue;
				},
			};
		}

		info!("Going through room_state response PDUs");
		for result in remote_state_response.pdus.iter().map(|pdu| {
			self.services
				.server_keys
				.verify_event_json_no_fetch_add_event_id(pdu, &room_version_rules)
		}) {
			let Ok((event_id, value)) = result.await else {
				continue;
			};

			let pdu = PduEvent::from_id_val(&event_id, value.clone()).map_err(|e| {
				debug_error!(
					"Invalid PDU in fetching remote room state PDUs response: {value:#?}"
				);
				err!(BadServerResponse(debug_error!("Invalid PDU in send_join response: {e:?}")))
			})?;

			self.services
				.rooms
				.outlier
				.add_pdu_outlier(&event_id, &value);

			if let Some(state_key) = &pdu.state_key {
				let shortstatekey = self
					.services
					.rooms
					.short
					.get_or_create_shortstatekey(&pdu.kind.to_string().into(), state_key)
					.await;

				state.insert(shortstatekey, pdu.event_id.clone());
				self.services
					.rooms
					.pdu_metadata
					.clear_pdu_markers(pdu.event_id());
			}
		}

		info!("Going through auth_chain response");
		for result in remote_state_response.auth_chain.iter().map(|pdu| {
			self.services
				.server_keys
				.verify_event_json_no_fetch_add_event_id(pdu, &room_version_rules)
		}) {
			let Ok((event_id, value)) = result.await else {
				continue;
			};

			self.services
				.rooms
				.outlier
				.add_pdu_outlier(&event_id, &value);
			self.services
				.rooms
				.pdu_metadata
				.clear_pdu_markers(&event_id);
		}

		info!("Resolving new room state");
		let new_room_state = self
			.services
			.rooms
			.event_handler
			.resolve_state(&room_id, &room_version_rules, state)
			.await?;

		info!("Compressing new room state");
		let HashSetCompressStateEvent {
			shortstatehash: short_state_hash,
			added,
			removed,
		} = self
			.services
			.rooms
			.state_compressor
			.save_state(room_id.clone().as_ref(), new_room_state)
			.await?;

		let state_lock = self.services.rooms.state.mutex.lock(&*room_id).await;

		info!("Forcing new room state");
		self.services
			.rooms
			.state
			.force_state(room_id.clone().as_ref(), short_state_hash, added, removed, &state_lock)
			.await?;

		info!("Updating joined counts for room");
		self.services
			.rooms
			.state_cache
			.update_joined_count(&room_id)
			.await;

		self.write_str("Successfully forced the room state from the requested remote server.")
			.await
	}

	pub(super) async fn resolve_true_destination(
		&self,
		server_name: OwnedServerName,
		no_cache: bool,
	) -> Result {
		if !self.services.server.config.federation.enable {
			return Err!("Federation is disabled on this homeserver.",);
		}

		if server_name == self.services.server.name {
			return Err!(
				"Not allowed to send federation requests to ourselves. Please use `get-pdu` for \
				 fetching local PDUs.",
			);
		}

		let resolver: &MatrixResolver = if no_cache {
			&MatrixResolverBuilder::new()
				.dangerous_tls_accept_invalid_certs(self.services.server.config.allow_invalid_tls_certificates_yes_i_know_what_the_fuck_i_am_doing_with_this_and_i_know_this_is_insecure)
				.http_client(self.services.client.matrix_http_client.clone())
				.dns_resolver(self.services.client.dns_resolver.clone())
				.build()?
		} else {
			&self.services.client.matrix_resolver
		};

		let actual = resolver.resolve_server(server_name.as_str()).await?;

		let destination = match actual.destination {
			| ResolvedDestination::Literal(addr) => addr.to_string(),
			| ResolvedDestination::Named(host, port) => format!("{host}:{port}"),
		};

		let msg = format!(
			"Destination: {}\nHostname URI (SNI): {}\nIs override?: {}\nResolution step: {}",
			destination, actual.host, actual.is_override, actual.resolution_step
		);
		self.write_str(&msg).await
	}

	pub(super) async fn memory_stats(&self, opts: Option<String>) -> Result {
		const OPTS: &str = "abcdefghijklmnopqrstuvwxyz";

		let mut mapped_opts: String = OPTS
			.chars()
			.filter(|&c| {
				let allow_any = opts.as_ref().is_some_and(|opts| opts == "*");

				let allow = allow_any || opts.as_ref().is_some_and(|opts| opts.contains(c));

				!allow
			})
			.collect();

		if opts.as_ref().is_some_and(|opts| opts.contains('J')) {
			mapped_opts.push('J');
		}

		let stats = conduwuit::alloc::memory_stats(&mapped_opts).unwrap_or_default();

		self.write_str("```\n").await?;
		self.write_str(&stats).await?;
		self.write_str("\n```").await?;
		Ok(())
	}

	#[cfg(tokio_unstable)]

	pub(super) async fn runtime_metrics(&self) -> Result {
		let out = self.services.server.metrics.runtime_metrics().map_or_else(
			|| "Runtime metrics are not available.".to_owned(),
			|metrics| {
				format!(
					"```rs\nnum_workers: {}\nnum_alive_tasks: {}\nglobal_queue_depth: {}\n```",
					metrics.num_workers(),
					metrics.num_alive_tasks(),
					metrics.global_queue_depth()
				)
			},
		);

		self.write_str(&out).await
	}

	#[cfg(not(tokio_unstable))]
	pub(super) async fn runtime_metrics(&self) -> Result {
		self.write_str("Runtime metrics require building with `tokio_unstable`.")
			.await
	}

	#[cfg(tokio_unstable)]

	pub(super) async fn runtime_interval(&self) -> Result {
		let out = self.services.server.metrics.runtime_interval().map_or_else(
			|| "Runtime metrics are not available.".to_owned(),
			|metrics| format!("```rs\n{metrics:#?}\n```"),
		);

		self.write_str(&out).await
	}

	#[cfg(not(tokio_unstable))]
	pub(super) async fn runtime_interval(&self) -> Result {
		self.write_str("Runtime metrics require building with `tokio_unstable`.")
			.await
	}

	pub(super) async fn time(&self) -> Result {
		let now = SystemTime::now();
		let now = utils::time::rfc2822_from_system_time(now);

		self.write_str(&now).await
	}

	pub(super) async fn database_stats(
		&self,
		property: Option<String>,
		map: Option<String>,
	) -> Result {
		let map_name = map.as_ref().map_or(EMPTY, String::as_str);
		let property = property.unwrap_or_else(|| "rocksdb.stats".to_owned());
		self.services
			.db
			.iter()
			.filter(|&(&name, _)| map_name.is_empty() || map_name == name)
			.try_stream()
			.try_for_each(|(&name, map)| {
				let res = map.property(&property).expect("invalid property");
				writeln!(self, "##### {name}:\n```\n{}\n```", res.trim())
			})
			.await
	}

	pub(super) async fn database_files(&self, map: Option<String>, level: Option<i32>) -> Result {
		let mut files: Vec<_> = self.services.db.db.file_list().collect::<Result<_>>()?;

		files.sort_by_key(|f| f.name.clone());

		writeln!(self, "| lev  | sst  | keys | dels | size | column |").await?;
		writeln!(self, "| ---: | :--- | ---: | ---: | ---: | :---   |").await?;
		files
			.into_iter()
			.filter(|file| {
				map.as_deref()
					.is_none_or(|map| map == file.column_family_name)
			})
			.filter(|file| level.as_ref().is_none_or(|&level| level == file.level))
			.try_stream()
			.try_for_each(|file| {
				writeln!(
					self,
					"| {} | {:<13} | {:7}+ | {:4}- | {:9} | {} |",
					file.level,
					file.name,
					file.num_entries,
					file.num_deletions,
					file.size,
					file.column_family_name,
				)
			})
			.await
	}

	pub(super) async fn trim_memory(&self) -> Result {
		conduwuit::alloc::trim(None)?;

		writeln!(self, "done").await
	}

	pub(super) async fn send_test_email(&self) -> Result {
		self.bail_restricted()?;

		let mailer = self.services.mailer.expect_mailer()?;
		let Some(sender) = self.sender else {
			return Err!("No sender user provided in context");
		};

		let Some(email) = self
			.services
			.threepid
			.get_email_for_localpart(sender.localpart())
			.await
		else {
			return Err!("{} has no associated email address", sender);
		};

		mailer
			.send(Mailbox::new(None, email.clone()), service::mailer::messages::Test)
			.await?;

		self.write_str(&format!("Test email successfully sent to {email}"))
			.await?;

		Ok(())
	}

	pub(super) async fn rooms_by_extremity_count(&self, page: Option<usize>) -> Result {
		let page = page.unwrap_or(1);
		// My Giant Chain:tm:
		let mapped: HashMap<OwnedRoomId, u64> = self
			.services
			.rooms
			.state
			.all_forward_extremities()
			.ready_fold(HashMap::new(), move |mut map, (room_id, _)| {
				let count: u64 = map.get(&room_id).copied().unwrap_or(0);
				map.insert(room_id, count.saturating_add(1));
				map
			})
			.await
			.into_iter()
			.filter_map(|(room_id, count)| (count >= 2).then_some((room_id, count)))
			.collect();
		if mapped.is_empty() {
			return Err!("No more rooms.");
		}

		let mut rooms = mapped.keys().collect::<Vec<_>>();
		rooms.sort_by_key(|room_id| {
			mapped
				.get(*room_id)
				.copied()
				.expect("keys must have values")
		});
		rooms.reverse();

		let body = rooms
			.into_iter()
			.stream()
			.skip(page.saturating_sub(1).saturating_mul(PAGE_SIZE))
			.take(PAGE_SIZE)
			.map(|room_id| {
				format!(
					"{room_id}: {}",
					mapped.get(room_id).copied().expect("keys must have values")
				)
			})
			.collect::<Vec<_>>()
			.await;

		self.write_str(&format!(
			"Rooms by extremity count ({}):\n```\n{}\n```",
			body.len(),
			body.join("\n")
		))
		.await
	}

	pub(super) async fn room_extremities(&self, room_id: OwnedRoomId) -> Result {
		let mut extremities = self
			.services
			.rooms
			.state
			.get_forward_extremities(&room_id)
			.broad_filter_map(|event_id| async move {
				self.services.rooms.timeline.get_pdu(&event_id).await.ok()
			})
			.collect::<Vec<_>>()
			.await;
		extremities.sort_by_key(|pdu| (pdu.depth, pdu.origin_server_ts));
		if extremities.is_empty() {
			return Err!("No room extremities.");
		}
		self.write_str("| Event ID | Kind | Sender | Timestamp | Depth |\n")
			.await?;
		self.write_str("| -------- | ---- | ------ | --------- | ----- |\n")
			.await?;
		for pdu in extremities {
			let url = format!(
				"https://matrix.to/#/{}/{}?via={}",
				room_id,
				pdu.event_id(),
				self.services.server.name
			);
			self.write_str(&format!(
				"| [`{}`]({url}) | `{}` | `{}` | `{}` | `{}` |\n",
				pdu.event_id(),
				pdu.kind(),
				pdu.sender(),
				pdu.origin_server_ts,
				pdu.depth
			))
			.await?;
		}

		Ok(())
	}

	pub(super) async fn servers_in_backoff(
		&self,
		room_id: Option<OwnedRoomId>,
		name: Option<OwnedServerName>,
	) -> Result {
		let backoff_map = self.services.federation.remote_health();

		if backoff_map.is_empty() {
			return self.write_str("No servers are currently in backoff.").await;
		}

		let stale_map = self.services.federation.stale_destinations();

		if let Some(specific_server_name) = name {
			let entry = backoff_map.get(&specific_server_name);
			return match entry {
				| Some((retries, next_retry)) =>
					self.write_str(&format!(
						"{specific_server_name}: {retries} retries, next retry at {next_retry}"
					))
					.await,
				| None =>
					self.write_str(&format!("Server {specific_server_name} is not in backoff."))
						.await,
			};
		}

		self.write_str("| Server Name | Retries | Next connection attempt | Is stale |\n")
			.await?;
		self.write_str("| ----------- | ------- | ----------------------- | -------- |\n")
			.await?;

		if let Some(specific_room) = room_id {
			let mut servers_in_room =
				self.services.rooms.state_cache.room_servers(&specific_room);
			while let Some(server_name) = servers_in_room.next().await {
				let Some((retries, retry_at)) = backoff_map.get(&server_name) else { continue };
				let is_stale = if stale_map.contains(&server_name) { "Yes" } else { "No" };
				self.write_str(&format!(
					"| {server_name} | {retries} | {retry_at} | {is_stale} |\n"
				))
				.await?;
			}

			return Ok(());
		}

		for (server_name, (retries, retry_at)) in &backoff_map {
			let is_stale = if stale_map.contains(server_name) { "Yes" } else { "No" };
			self.write_str(&format!("| {server_name} | {retries} | {retry_at} | {is_stale} |\n"))
				.await?;
		}

		Ok(())
	}

	pub(super) async fn recalculate_presence_recipients(&self, user_id: OwnedUserId) -> Result {
		match self
			.services
			.presence
			.calculate_and_persist_recipient_users(&user_id)
			.await
		{
			| Some((stream_id, delta)) => {
				self.write_str(&format!(
					"Recalculated presence recipients for {user_id} at stream ID {stream_id}."
				))
				.await?;
				self.write_str(&format!("Delta:\n{delta:#?}")).await?;
			},
			| None => {
				self.write_str(&format!("No changes to presence recipients for {user_id}."))
					.await?;
			},
		}

		Ok(())
	}
}
