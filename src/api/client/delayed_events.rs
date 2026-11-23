use axum::extract::State;
use conduwuit::{Err, Result};
use ruma::{
	api::client::delayed_events::{
		get_delayed_event, schedule_delayed_event,
		update_delayed_event::{self, UpdateAction},
	},
	events::TimelineEventType,
	signatures::MAX_PDU_BYTES,
};
use serde_json::{Map as JsonMap, Value as JsonValue};
use service::rooms::delayed_events::NewDelayedEvent;

use crate::{Ruma, client_ip::ClientIp};

/// The largest content we accept for a delayed event, leaving 4 KiB of the PDU
/// size limit for the rest of the event (IDs, hashes, signatures, etc).
const MAX_CONTENT_BYTES: usize = MAX_PDU_BYTES - 4096;

/// # `PUT /_matrix/client/v3/rooms/{roomId}/delayed_event/{eventType}/{txnId}`
///
/// Schedules an event to be sent into a room after a delay.
pub(crate) async fn schedule_delayed_event_route(
	State(services): State<crate::State>,
	ClientIp(client_ip): ClientIp,
	body: Ruma<schedule_delayed_event::v3::Request>,
) -> Result<schedule_delayed_event::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let sender_device = body.identity.sender_device();

	if services.users.is_suspended(sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	services
		.users
		.update_device_last_seen(sender_user, sender_device, client_ip)
		.await;

	let Some(max_delay) = services.rooms.delayed_events.max_delay() else {
		return Err!(Request(Forbidden("Delayed events are disabled on this server.")));
	};

	if body.delay_ms.is_zero() {
		return Err!(Request(BadJson("delay_ms must be greater than 0.")));
	}

	if body.delay_ms > max_delay {
		return Err!(Request(DelayTooLarge(
			"The requested delay exceeds the maximum of {}ms.",
			max_delay.as_millis()
		)));
	}

	if serde_json::from_str::<JsonMap<String, JsonValue>>(body.content.json().get()).is_err() {
		return Err!(Request(BadJson("The event content must be a JSON object.")));
	}

	// The full PDU is size checked again when it is sent.
	if body.content.json().get().len() > MAX_CONTENT_BYTES {
		return Err!(Request(TooLarge(
			"The event content exceeds the maximum of {MAX_CONTENT_BYTES} bytes."
		)));
	}

	// Auth is checked again when the event is sent
	let is_own_membership = body.event_type == TimelineEventType::RoomMember
		&& body.state_key.as_deref() == Some(sender_user.as_str());
	if !is_own_membership
		&& !services
			.rooms
			.state_cache
			.is_joined(sender_user, &body.room_id)
			.await
	{
		return Err!(Request(Forbidden("You are not joined to this room.")));
	}

	let timestamp =
		if body.identity.is_appservice() || services.admin.user_is_admin(sender_user).await {
			body.timestamp
		} else {
			None
		};

	let body = body.body;
	let delay_id = services
		.rooms
		.delayed_events
		.schedule(sender_user, sender_device, &body.txn_id, NewDelayedEvent {
			room_id: body.room_id,
			event_type: body.event_type,
			state_key: body.state_key,
			content: body.content,
			delay: body.delay_ms,
			timestamp,
			sticky_duration_ms: body.sticky_duration_ms,
		})
		.await?;

	Ok(schedule_delayed_event::v3::Response::new(delay_id))
}

/// # `POST /_matrix/client/v1/delayed_events/{delayId}/{action}`
///
/// Restarts, sends or cancels a scheduled delayed event.
pub(crate) async fn update_delayed_event_route(
	State(services): State<crate::State>,
	body: Ruma<update_delayed_event::v1::Request>,
) -> Result<update_delayed_event::v1::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let update_delayed_event::v1::Request { delay_id, action, .. } = body.body;

	// Cancelling is still allowed, since it only stops activity.
	if action != UpdateAction::Cancel && services.users.is_suspended(sender_user).await? {
		return Err!(Request(UserSuspended("You cannot perform this action while suspended.")));
	}

	services
		.rooms
		.delayed_events
		.update(sender_user, &delay_id, action)
		.await?;

	Ok(update_delayed_event::v1::Response::new())
}

/// # `GET /_matrix/client/v1/delayed_events/{delayId}`
///
/// Returns a scheduled or finalized delayed event.
pub(crate) async fn get_delayed_event_route(
	State(services): State<crate::State>,
	body: Ruma<get_delayed_event::v1::Request>,
) -> Result<get_delayed_event::v1::Response> {
	let sender_user = body.identity.expect_sender_user()?;

	let delayed_event = services
		.rooms
		.delayed_events
		.get(sender_user, &body.delay_id)
		.await?;

	Ok(get_delayed_event::v1::Response::new(delayed_event))
}
