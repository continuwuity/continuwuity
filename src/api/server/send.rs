use std::{
	collections::{BTreeMap, HashMap},
	time::{Duration, Instant},
};

use axum::extract::State;
use conduwuit::{
	Err, Error, Result,
	config::experiments::ToggledExperiment,
	debug, debug_error, debug_warn, err, error,
	metrics::KeyValue,
	result::LogErr,
	trace,
	utils::{
		IterStream, millis_since_unix_epoch,
		stream::{BroadbandExt, TryBroadbandExt, automatic_width},
	},
	warn,
};
use conduwuit_service::{
	Services,
	sending::{EDU_LIMIT, PDU_LIMIT},
};
use futures::{FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt};
use http::StatusCode;
use itertools::Itertools;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId,
	ServerName, UserId,
	api::{
		error::{ErrorKind, LimitExceededErrorData},
		federation::transactions::{
			edu::{
				DeviceListUpdateContent, DirectDeviceContent, Edu, PresenceContent,
				PresenceUpdate, ReceiptContent, ReceiptData, ReceiptMap, SigningKeyUpdateContent,
				TypingContent,
			},
			send_transaction_message,
		},
	},
	events::{
		TimelineEventType,
		receipt::{ReceiptEvent, ReceiptEventContent, ReceiptType},
	},
	serde::Raw,
	to_device::DeviceIdOrAllDevices,
};
use service::{
	rooms::event_handler::{DagBuilderTree, build_local_dag},
	transactions::{FederationTxnState, TransactionError, TxnKey, WrappedTransactionResponse},
};
use tokio::sync::watch::{Receiver, Sender};
use tracing::{Instrument, instrument};

use crate::Ruma;

type ResolvedMap = BTreeMap<OwnedEventId, Result>;
type Pdu = (OwnedRoomId, OwnedEventId, CanonicalJsonObject);

/// # `PUT /_matrix/federation/v1/send/{txnId}`
///
/// Push EDUs and PDUs to this server.
pub(crate) async fn send_transaction_message_route(
	State(services): State<crate::State>,
	body: Ruma<send_transaction_message::v1::Request>,
) -> Result<send_transaction_message::v1::Response> {
	if body.identity != body.body.origin {
		return Err!(Request(Forbidden(
			"Not allowed to send transactions on behalf of other servers"
		)));
	}

	if body.pdus.len() > PDU_LIMIT {
		return Err!(Request(Forbidden(
			"Not allowed to send more than {PDU_LIMIT} PDUs in one transaction"
		)));
	}

	if body.edus.len() > EDU_LIMIT {
		return Err!(Request(Forbidden(
			"Not allowed to send more than {EDU_LIMIT} EDUs in one transaction"
		)));
	}

	let txn_key = (body.identity.clone(), body.transaction_id.clone());

	// Atomically check cache, join active, or start new transaction
	match services
		.transactions
		.get_or_start_federation_txn(txn_key.clone())?
	{
		| FederationTxnState::Cached(response) => {
			// Already responded
			Ok(response)
		},
		| FederationTxnState::Active(receiver) => {
			// Another thread is processing
			wait_for_result(receiver).await
		},
		| FederationTxnState::Started { receiver, sender } => {
			// We're the first, spawn the processing task
			services.server.runtime().spawn(
				process_inbound_transaction(services, body, txn_key, sender)
					.instrument(tracing::Span::current()),
			);
			// and wait for it
			wait_for_result(receiver).await
		},
	}
}

async fn wait_for_result(
	mut recv: Receiver<WrappedTransactionResponse>,
) -> Result<send_transaction_message::v1::Response> {
	if tokio::time::timeout(Duration::from_secs(50), recv.changed())
		.await
		.is_err()
	{
		// Took too long, return 429 to encourage the sender to try again
		return Err(Error::BadRequest(
			ErrorKind::LimitExceeded(LimitExceededErrorData::new()),
			"Transaction is being still being processed. Please try again later.",
		));
	}
	let value = recv.borrow_and_update();
	match value.clone() {
		| Some(Ok(response)) => Ok(response),
		| Some(Err(err)) => Err(transaction_error_to_response(&err)),
		| None => Err(Error::Request(
			ErrorKind::Unknown,
			"Transaction processing failed unexpectedly".into(),
			StatusCode::INTERNAL_SERVER_ERROR,
		)),
	}
}

#[instrument(
	name="transaction"
	skip_all,
	fields(
		id = ?body.transaction_id.as_str(),
		origin = ?body.identity
	)
)]
async fn process_inbound_transaction(
	services: crate::State,
	body: Ruma<send_transaction_message::v1::Request>,
	txn_key: TxnKey,
	sender: Sender<WrappedTransactionResponse>,
) {
	let txn_start_time = Instant::now();
	let pdus = body.pdus.iter().stream().broad_filter_map(|pdu| async {
		match services
			.rooms
			.event_handler
			.parse_incoming_pdu(pdu, None)
			.await
		{
			| Ok(pdu) => Some(pdu),
			| Err(error) => {
				services
					.server
					.metrics
					.instruments
					.federation_incoming_pdus
					.add(1, &[
						KeyValue::new("type", pdu_type_label(raw_pdu_type(pdu).as_deref())),
						KeyValue::new("outcome", "unparsable"),
					]);
				let queued = services
					.rooms
					.event_handler
					.queue_pending_join_pdu(&body.identity, pdu.clone());
				if !queued && !error.is_not_found() {
					warn!("Could not parse incoming PDU: {error}");
				}
				None
			},
		}
	});

	let edus = body
		.edus
		.iter()
		.map(|edu| edu.json().get())
		.map(serde_json::from_str)
		.filter_map(Result::ok)
		.stream();

	debug!(pdus = body.pdus.len(), edus = body.edus.len(), "Processing transaction",);
	// We have an additional panic catch here because if there's a panic in the
	// handle, the sender will effectively become defederated until restart
	// after never being removed from the tracking map. Ideally the handle
	// function doesn't panic, but when has "ideally" ever worked for us.
	let handle_result =
		std::panic::AssertUnwindSafe(handle(&services, &body.identity, pdus, edus))
			.catch_unwind()
			.map_err(Error::from_panic)
			.await;
	let outcome = if matches!(handle_result, Ok(Ok(_))) {
		"success"
	} else {
		"failure"
	};
	services
		.server
		.metrics
		.instruments
		.federation_incoming_transaction_duration
		.record(txn_start_time.elapsed().as_secs_f64(), &[KeyValue::new("outcome", outcome)]);
	let results = match handle_result {
		| Ok(Ok(results)) => results,
		| Ok(Err(err)) => {
			fail_federation_txn(services, &txn_key, &sender, err);
			return;
		},
		| Err(err) => {
			error!(error=?err, "Fatal error while processing incoming transaction");
			fail_federation_txn(services, &txn_key, &sender, TransactionError::Unexpected);
			return;
		},
	};

	for (id, result) in &results {
		if let Err(e) = result {
			match e {
				| Error::BadRequest(
					ErrorKind::Forbidden | ErrorKind::InvalidParam | ErrorKind::BadJson,
					..,
				) => {
					debug_warn!("Incoming PDU {id} failed: {e:?}");
				},
				| _ => debug_error!("Incoming PDU {id} failed: {e:?}"),
			}
		}
	}

	debug!(
		pdus = body.pdus.len(),
		edus = body.edus.len(),
		elapsed = ?txn_start_time.elapsed(),
		"Finished processing transaction"
	);

	let response = send_transaction_message::v1::Response::new(
		results
			.into_iter()
			.map(|(e, r)| (e, r.map_err(error::sanitized_message)))
			.collect(),
	);

	services
		.transactions
		.finish_federation_txn(txn_key, sender, response);
}

/// Handles a failed federation transaction by sending the error through
/// the channel and cleaning up the transaction state. This allows waiters to
/// receive an appropriate error response.
fn fail_federation_txn(
	services: crate::State,
	txn_key: &TxnKey,
	sender: &Sender<WrappedTransactionResponse>,
	err: TransactionError,
) {
	debug!("Transaction failed: {err}");

	// Remove from active state so the transaction can be retried
	services.transactions.remove_federation_txn(txn_key);

	// Send the error to any waiters
	if let Err(e) = sender.send(Some(Err(err))) {
		debug_warn!("Failed to send transaction error to receivers: {e}");
	}
}

/// Converts a TransactionError into an appropriate HTTP error response.
fn transaction_error_to_response(err: &TransactionError) -> Error {
	match err {
		| TransactionError::ShuttingDown => Error::Request(
			ErrorKind::Unknown,
			"Server is shutting down, please retry later".into(),
			StatusCode::SERVICE_UNAVAILABLE,
		),
		| TransactionError::Unexpected => Error::Request(
			ErrorKind::Unknown,
			err.to_string().into(),
			StatusCode::INTERNAL_SERVER_ERROR,
		),
	}
}
async fn handle(
	services: &Services,
	origin: &ServerName,
	pdus: impl Stream<Item = Pdu> + Send,
	edus: impl Stream<Item = Edu> + Send,
) -> std::result::Result<ResolvedMap, TransactionError> {
	// Group PDUs by room for parallel processing
	let pdus = pdus
		.collect()
		.map(|mut pdus: Vec<_>| {
			pdus.sort_by(|(room_a, ..), (room_b, ..)| room_a.cmp(room_b));
			pdus.into_iter()
				.into_grouping_map_by(|(room_id, ..)| room_id.clone())
				.collect()
		})
		.await;

	// Evaluate rooms in parallel
	let results: ResolvedMap = pdus
		.into_iter()
		.try_stream()
		.broad_and_then(|(room_id, pdus): (_, Vec<_>)| {
			handle_room(services, origin, room_id, pdus.into_iter())
				.map_ok(Vec::into_iter)
				.map_ok(IterStream::try_stream)
		})
		.try_flatten()
		.try_collect()
		.boxed()
		.await?;

	// Evaluate EDUs after PDUs in case some of the PDUs then forbid some EDUs.
	edus.for_each_concurrent(automatic_width(), |edu| handle_edu(services, origin, edu))
		.boxed()
		.await;

	Ok(results)
}

async fn handle_room(
	services: &Services,
	origin: &ServerName,
	room_id: OwnedRoomId,
	pdus: impl Iterator<Item = Pdu> + Send,
) -> std::result::Result<Vec<(OwnedEventId, Result)>, TransactionError> {
	let arrived = millis_since_unix_epoch();
	let _room_lock = services
		.rooms
		.event_handler
		.mutex_federation
		.lock(room_id.as_str())
		.await;

	let room_id = &room_id;
	let mut pdu_map: HashMap<OwnedEventId, CanonicalJsonObject> = pdus
		.into_iter()
		.map(|(_, event_id, value)| (event_id, value))
		.collect();
	// Try to sort PDUs by their dependencies, but fall back to arbitrary order
	// on failure (e.g., cycles). This is best-effort; proper ordering is the
	// sender's responsibility.
	let sorted_event_ids = build_local_dag(&pdu_map, DagBuilderTree::PrevEvents)
		.await
		.unwrap_or_else(|e| {
			debug_warn!("Failed to build local DAG for room {room_id}: {e}");
			pdu_map.keys().cloned().collect()
		});
	let mut results = Vec::with_capacity(sorted_event_ids.len());
	for event_id in sorted_event_ids {
		let value = pdu_map
			.remove(&event_id)
			.expect("sorted event IDs must be from the original map");
		services
			.server
			.check_running()
			.map_err(|_| TransactionError::ShuttingDown)?;
		let event_type = KeyValue::new(
			"type",
			pdu_type_label(value.get("type").and_then(CanonicalJsonValue::as_str)),
		);
		let origin_server_ts = value
			.get("origin_server_ts")
			.and_then(CanonicalJsonValue::as_integer)
			.and_then(|ts| u64::try_from(i64::from(ts)).ok());

		let start = Instant::now();
		let result = services
			.rooms
			.event_handler
			.handle_incoming_pdu(origin, room_id, &event_id, value, false)
			.boxed()
			.await
			.map(|_| ());

		let outcome = KeyValue::new("outcome", match &result {
			| Ok(()) => "accepted",
			| Err(Error::BadRequest(ErrorKind::Forbidden, ..)) => "forbidden",
			| Err(Error::BadRequest(ErrorKind::InvalidParam | ErrorKind::BadJson, ..)) =>
				"invalid",
			| Err(_) => "error",
		});
		let instruments = &services.server.metrics.instruments;
		instruments
			.federation_incoming_pdu_duration
			.record(start.elapsed().as_secs_f64(), std::slice::from_ref(&outcome));
		if let (Ok(()), Some(ts)) = (&result, origin_server_ts) {
			let lag = arrived.saturating_sub(ts);
			instruments
				.federation_incoming_pdu_lag
				.record(Duration::from_millis(lag).as_secs_f64(), &[]);
		}
		instruments
			.federation_incoming_pdus
			.add(1, &[event_type, outcome]);

		results.push((event_id, result));
	}
	Ok(results)
}

async fn handle_edu(services: &Services, origin: &ServerName, edu: Edu) {
	let edu_type = match &edu {
		| Edu::Presence(_) => "m.presence",
		| Edu::Receipt(_) => "m.receipt",
		| Edu::Typing(_) => "m.typing",
		| Edu::DeviceListUpdate(_) => "m.device_list_update",
		| Edu::DirectToDevice(_) => "m.direct_to_device",
		| Edu::SigningKeyUpdate(_) => "m.signing_key_update",
		| _ => "other",
	};
	let start = Instant::now();
	match edu {
		| Edu::Presence(presence) if services.server.config.allow_incoming_presence =>
			handle_edu_presence(services, origin, presence).await,

		| Edu::Receipt(receipt) if services.server.config.allow_incoming_read_receipts =>
			handle_edu_receipt(services, origin, receipt).await,

		| Edu::Typing(typing) if services.server.config.allow_incoming_typing =>
			handle_edu_typing(services, origin, typing).await,

		| Edu::DeviceListUpdate(content) =>
			handle_edu_device_list_update(services, origin, content).await,

		| Edu::DirectToDevice(content) =>
			handle_edu_direct_to_device(services, origin, content).await,

		| Edu::SigningKeyUpdate(content) =>
			handle_edu_signing_key_update(services, origin, content).await,

		| Edu::_Custom(ref _custom) => debug_warn!(?edu, "received custom/unknown EDU"),

		| _ => trace!(?edu, "skipped"),
	}

	let edu_type = [KeyValue::new("type", edu_type)];
	let instruments = &services.server.metrics.instruments;
	instruments
		.federation_incoming_edu_duration
		.record(start.elapsed().as_secs_f64(), &edu_type);
	instruments.federation_incoming_edus.add(1, &edu_type);
}

/// Known event types, or `other`, so remote servers cannot create new
/// attribute values.
fn pdu_type_label(event_type: Option<&str>) -> String {
	match event_type.map(TimelineEventType::from) {
		| Some(TimelineEventType::_Custom(_)) | None => "other".to_owned(),
		| Some(event_type) => event_type.to_string(),
	}
}

fn raw_pdu_type(pdu: &serde_json::value::RawValue) -> Option<String> {
	#[derive(serde::Deserialize)]
	struct Typed {
		#[serde(rename = "type")]
		kind: Option<String>,
	}

	serde_json::from_str::<Typed>(pdu.get()).ok()?.kind
}

async fn handle_edu_presence(
	services: &Services,
	origin: &ServerName,
	presence: PresenceContent,
) {
	presence
		.push
		.into_iter()
		.stream()
		.for_each_concurrent(automatic_width(), |update| {
			handle_edu_presence_update(services, origin, update)
		})
		.await;
}

async fn handle_edu_presence_update(
	services: &Services,
	origin: &ServerName,
	update: PresenceUpdate,
) {
	if update.user_id.server_name() != origin {
		debug_warn!(
			%update.user_id, %origin,
			"received presence EDU for user not belonging to origin"
		);
		return;
	}

	if services.config.experiments.msc4495.is_enabled()
		&& let Some(stream_id) = update.stream_id
	{
		let stream_id: i64 = stream_id.into();

		let current_recipients = services
			.presence
			.get_recipients(&update.user_id)
			.await
			.unwrap_or_default();

		match update.prev_id {
			| None => {
				if current_recipients.stream_id != stream_id {
					// We don't know this stream ID, fetch the full list from
					// the origin
					services
						.presence
						.fetch_and_store_remote_recipients(&update.user_id)
						.await
						.ok();
				}
				// Otherwise, stream ID matches our last known ID for this user,
				// no changes needed
			},

			// Incremental update
			| Some(prev_id) if current_recipients.stream_id == i64::from(prev_id) => {
				// Stream ID matches our last known ID for this user, apply the
				// incremental update
				services
					.presence
					.apply_recipients_delta(&update.user_id, stream_id, update.recipients)
					.await
					.ok();
			},

			| Some(_prev_id) => {
				// Stream ID does not match our last known ID for this user, we
				// have desynced. Fetch the full list from the origin.
				services
					.presence
					.fetch_and_store_remote_recipients(&update.user_id)
					.await
					.ok();
			},
		}
	} else {
		// The sending server is not using MSC4495, we distribute presence to
		// all local users

		// In the case that a remote server disabled Selective Presence, we
		// remove this user's recipients tracking data so we can share with
		// all local users again.
		if services.presence.has_recipients(&update.user_id).await {
			services.presence.remove_recipients(&update.user_id);
		}
	}

	services
		.presence
		.set_presence(
			&update.user_id,
			&update.presence,
			Some(update.currently_active),
			Some(update.last_active_ago),
			update.status_msg.clone(),
		)
		.await
		.log_err()
		.ok();
}

async fn handle_edu_receipt(services: &Services, origin: &ServerName, receipt: ReceiptContent) {
	receipt
		.receipts
		.into_iter()
		.stream()
		.for_each_concurrent(automatic_width(), |(room_id, room_updates)| {
			handle_edu_receipt_room(services, origin, room_id, room_updates)
		})
		.await;
}

async fn handle_edu_receipt_room(
	services: &Services,
	origin: &ServerName,
	room_id: OwnedRoomId,
	room_updates: ReceiptMap,
) {
	if services
		.rooms
		.event_handler
		.acl_check(origin, &room_id)
		.await
		.is_err()
	{
		debug_warn!(
			%origin, %room_id,
			"received read receipt EDU from ACL'd server"
		);
		return;
	}

	let room_id = &room_id;
	room_updates
		.read
		.into_iter()
		.stream()
		.for_each_concurrent(automatic_width(), |(user_id, user_updates)| async move {
			handle_edu_receipt_room_user(services, origin, room_id, &user_id, user_updates).await;
		})
		.await;
}

async fn handle_edu_receipt_room_user(
	services: &Services,
	origin: &ServerName,
	room_id: &RoomId,
	user_id: &UserId,
	user_updates: ReceiptData,
) {
	if user_id.server_name() != origin {
		debug_warn!(
			%user_id, %origin,
			"received read receipt EDU for user not belonging to origin"
		);
		return;
	}

	if !services
		.rooms
		.state_cache
		.server_in_room(origin, room_id)
		.await
	{
		debug_warn!(
			%user_id, %room_id, %origin,
			"received read receipt EDU from server who does not have a member in the room",
		);
		return;
	}

	let data = &user_updates.data;
	for event_id in user_updates.event_ids {
		let user_data = [(user_id.to_owned(), data.clone())];
		let receipts = [(ReceiptType::Read, BTreeMap::from(user_data))];
		let content = [(event_id, BTreeMap::from(receipts))];
		services
			.rooms
			.read_receipt
			.readreceipt_update(
				user_id,
				room_id,
				ReceiptEvent::new(room_id.to_owned(), ReceiptEventContent::from_iter(content)),
			)
			.await;
	}
}

async fn handle_edu_typing(services: &Services, origin: &ServerName, typing: TypingContent) {
	if typing.user_id.server_name() != origin {
		debug_warn!(
			%typing.user_id, %origin,
			"received typing EDU for user not belonging to origin"
		);
		return;
	}

	if services
		.rooms
		.event_handler
		.acl_check(typing.user_id.server_name(), &typing.room_id)
		.await
		.is_err()
	{
		debug_warn!(
			%typing.user_id, %typing.room_id, %origin,
			"received typing EDU for ACL'd user's server"
		);
		return;
	}

	if !services
		.rooms
		.state_cache
		.is_joined(&typing.user_id, &typing.room_id)
		.await
	{
		debug_warn!(
			%typing.user_id, %typing.room_id, %origin,
			"received typing EDU for user not in room"
		);
		return;
	}

	if typing.typing {
		let secs = services.server.config.typing_federation_timeout_s;
		let timeout = millis_since_unix_epoch().saturating_add(secs.saturating_mul(1000));

		services
			.rooms
			.typing
			.typing_add(&typing.user_id, &typing.room_id, timeout)
			.await
			.log_err()
			.ok();
	} else {
		services
			.rooms
			.typing
			.typing_remove(&typing.user_id, &typing.room_id)
			.await
			.log_err()
			.ok();
	}
}

async fn handle_edu_device_list_update(
	services: &Services,
	origin: &ServerName,
	content: DeviceListUpdateContent,
) {
	let DeviceListUpdateContent { user_id, .. } = content;

	if user_id.server_name() != origin {
		debug_warn!(
			%user_id, %origin,
			"received device list update EDU for user not belonging to origin"
		);
		return;
	}

	services.users.mark_device_key_update(&user_id).await;
}

async fn handle_edu_direct_to_device(
	services: &Services,
	origin: &ServerName,
	content: DirectDeviceContent,
) {
	let DirectDeviceContent {
		ref sender,
		ref ev_type,
		ref message_id,
		messages,
		..
	} = content;

	if sender.server_name() != origin {
		debug_warn!(
			%sender, %origin,
			"received direct to device EDU for user not belonging to origin"
		);
		return;
	}

	// Check if this is a new transaction id
	if services
		.transactions
		.get_client_txn(sender, None, message_id)
		.await
		.is_ok()
	{
		return;
	}

	// process messages concurrently for different users
	let ev_type = ev_type.to_string();
	messages
		.into_iter()
		.stream()
		.broad_filter_map(|(target_user_id, map)| async move {
			services
				.users
				.status(&target_user_id)
				.await
				.is_active()
				.then_some((target_user_id, map))
		})
		.for_each_concurrent(automatic_width(), |(target_user_id, map)| {
			handle_edu_direct_to_device_user(services, target_user_id, sender, &ev_type, map)
		})
		.await;

	// Save transaction id with empty data
	services
		.transactions
		.add_client_txnid(sender, None, message_id, &[]);
}

async fn handle_edu_direct_to_device_user<Event: Send + Sync>(
	services: &Services,
	target_user_id: OwnedUserId,
	sender: &UserId,
	ev_type: &str,
	map: BTreeMap<DeviceIdOrAllDevices, Raw<Event>>,
) {
	for (target_device_id_maybe, event) in map {
		let Ok(event) = event
			.deserialize_as()
			.map_err(|e| err!(Request(InvalidParam(error!("To-Device event is invalid: {e}")))))
		else {
			continue;
		};

		handle_edu_direct_to_device_event(
			services,
			&target_user_id,
			sender,
			target_device_id_maybe,
			ev_type,
			event,
		)
		.await;
	}
}

async fn handle_edu_direct_to_device_event(
	services: &Services,
	target_user_id: &UserId,
	sender: &UserId,
	target_device_id_maybe: DeviceIdOrAllDevices,
	ev_type: &str,
	event: serde_json::Value,
) {
	match target_device_id_maybe {
		| DeviceIdOrAllDevices::DeviceId(ref target_device_id) => {
			services
				.users
				.add_to_device_event(sender, target_user_id, target_device_id, ev_type, event)
				.await;
		},

		| DeviceIdOrAllDevices::AllDevices => {
			services
				.users
				.all_device_ids(target_user_id)
				.for_each(async |target_device_id| {
					services
						.users
						.add_to_device_event(
							sender,
							target_user_id,
							&target_device_id,
							ev_type,
							event.clone(),
						)
						.await;
				})
				.await;
		},
	}
}

async fn handle_edu_signing_key_update(
	services: &Services,
	origin: &ServerName,
	content: SigningKeyUpdateContent,
) {
	let SigningKeyUpdateContent {
		user_id, master_key, self_signing_key, ..
	} = content;

	if user_id.server_name() != origin {
		debug_warn!(
			%user_id, %origin,
			"received signing key update EDU from server that does not belong to user's server"
		);
		return;
	}

	services
		.users
		.add_cross_signing_keys(&user_id, &master_key, &self_signing_key, &None, true)
		.await
		.log_err()
		.ok();
}
