use axum::extract::State;
use conduwuit::{
	Err, Error, Result, at,
	config::experiments::ToggledExperiment,
	debug_warn,
	matrix::{
		event::{Event, Matches},
		pdu::PduCount,
	},
	ref_at,
	utils::{
		IterStream, ReadyExt,
		result::LogErr,
		stream::{BroadbandExt, TryIgnore, WidebandExt},
	},
};
use conduwuit_service::{
	Services,
	rooms::{
		lazy_loading,
		lazy_loading::{MemberSet, Options},
		timeline::PdusIterItem,
	},
};
use futures::{FutureExt, StreamExt, TryFutureExt, future::OptionFuture, pin_mut};
use ruma::{
	EventId, RoomId, UserId,
	api::{
		Direction,
		client::{filter::RoomEventFilter, message::get_message_events},
		error::{ErrorKind, SenderIgnoredErrorData},
	},
	assign,
	events::{
		AnyStateEvent, StateEventType, SyncEphemeralRoomEvent,
		TimelineEventType::{self, *},
		ignored_user_list::IgnoredUserMode,
		receipt::ReceiptEventContent,
	},
	serde::Raw,
};
use ruminuwuity::invite_permission_config::FilterLevel;

use crate::{Ruma, client_ip::ClientIp};

/// list of safe and common non-state events to ignore if the user is ignored
const IGNORED_MESSAGE_TYPES: &[TimelineEventType] = &[
	Audio,
	CallInvite,
	Emote,
	File,
	Image,
	KeyVerificationStart,
	Location,
	PollStart,
	UnstablePollStart,
	Beacon,
	Reaction,
	RoomEncrypted,
	RoomMessage,
	Sticker,
	Video,
	Voice,
	CallNotify,
];

const LIMIT_MAX: usize = 100;
const LIMIT_DEFAULT: usize = 10;

/// # `GET /_matrix/client/r0/rooms/{roomId}/messages`
///
/// Allows paginating through room history.
///
/// - Only works if the user is joined (TODO: always allow, but only show events
///   where the user was joined, depending on `history_visibility`)
pub(crate) async fn get_message_events_route(
	State(services): State<crate::State>,
	ClientIp(client_ip): ClientIp, // NOTE: Required for updating device metadata
	body: Ruma<get_message_events::v3::Request>,
) -> Result<get_message_events::v3::Response> {
	let sender_user = body.identity.expect_sender_user()?;
	let sender_device = body.identity.sender_device();
	let room_id = &body.room_id;
	let filter = &body.filter;

	services
		.users
		.update_device_last_seen(sender_user, sender_device, client_ip)
		.await;

	if !services.rooms.metadata.exists(room_id).await {
		return Err!(Request(Forbidden("Room does not exist to this server")));
	}

	let from: PduCount = body
		.from
		.as_deref()
		.map(str::parse)
		.transpose()?
		.unwrap_or_else(|| match body.dir {
			| Direction::Forward => PduCount::min(),
			| Direction::Backward => PduCount::max(),
		});

	let to: Option<PduCount> = body.to.as_deref().map(str::parse).transpose()?;

	let limit: usize = body
		.limit
		.try_into()
		.unwrap_or(LIMIT_DEFAULT)
		.min(LIMIT_MAX);

	if matches!(body.dir, Direction::Backward) {
		services
			.rooms
			.timeline
			.backfill_if_required(room_id, from)
			.boxed()
			.await
			.log_err()
			.ok();
	}

	let it = match body.dir {
		| Direction::Forward => services
			.rooms
			.timeline
			.pdus(room_id, Some(from))
			.ignore_err()
			.boxed(),

		| Direction::Backward => services
			.rooms
			.timeline
			.pdus_rev(room_id, Some(from))
			.ignore_err()
			.boxed(),
	};

	let events: Vec<_> = it
		.ready_take_while(|(count, _)| Some(*count) != to)
		.ready_filter_map(|item| event_filter(item, filter))
		.wide_filter_map(|item| ignored_filter(&services, item, sender_user))
		.wide_filter_map(|item| visibility_filter(&services, item, sender_user))
		.take(limit)
		.then(async |mut pdu| {
			let ctx = services
				.rooms
				.timeline
				.get_unsigned_context(&pdu.1, Some(sender_user))
				.await;
			pdu.1.set_unsigned(Some(ctx)).log_err().ok();
			if let Err(e) = services
				.rooms
				.pdu_metadata
				.add_bundled_aggregations_to_pdu(sender_user, &mut pdu.1)
				.await
			{
				debug_warn!("Failed to add bundled aggregations: {e}");
			}
			pdu
		})
		.collect()
		.await;

	let lazy_loading_context = lazy_loading::Context {
		user_id: sender_user,
		device_id: sender_device,
		room_id,
		token: Some(from.into_unsigned()),
		options: Some(&filter.lazy_load_options),
	};

	let witness: OptionFuture<_> = filter
		.lazy_load_options
		.is_enabled()
		.then(|| lazy_loading_witness(&services, &lazy_loading_context, events.iter()))
		.into();

	let state = witness
		.map(Option::into_iter)
		.map(|option| option.flat_map(MemberSet::into_iter))
		.map(IterStream::stream)
		.into_stream()
		.flatten()
		.broad_filter_map(|user_id| async move {
			get_member_event(&services, room_id, &user_id).await
		})
		.collect()
		.await;

	let next_token = events.last().map(at!(0));

	let chunk = events
		.into_iter()
		.map(at!(1))
		.map(Event::into_format)
		.collect();

	Ok(assign!(get_message_events::v3::Response::new(), {
		start: from.to_string(),
		end: next_token.as_ref().map(PduCount::to_string),
		chunk: chunk,
		state: state,
	}))
}

pub(crate) async fn lazy_loading_witness<'a, I>(
	services: &Services,
	lazy_loading_context: &lazy_loading::Context<'_>,
	events: I,
) -> MemberSet
where
	I: Iterator<Item = &'a PdusIterItem> + Clone + Send,
{
	let chunk_event_ids: std::collections::HashSet<&EventId> =
		events.clone().map(|(_, event)| event.event_id()).collect();

	let receipts = services
		.rooms
		.read_receipt
		.readreceipts_since(lazy_loading_context.room_id, None);

	pin_mut!(receipts);
	let receipt_users = receipts.ready_filter_map(|(user_id, _, raw)| {
		let event =
			serde_json::from_str::<SyncEphemeralRoomEvent<ReceiptEventContent>>(raw.json().get())
				.ok()?;
		event
			.content
			.keys()
			.any(|id| chunk_event_ids.contains(&**id))
			.then_some(user_id)
	});

	let witness: MemberSet = events
		.stream()
		.map(ref_at!(1))
		.map(Event::sender)
		.map(ToOwned::to_owned)
		.chain(receipt_users)
		.collect()
		.await;

	services
		.rooms
		.lazy_loading
		.retain_lazy_members(witness, lazy_loading_context)
		.await
}

async fn get_member_event(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
) -> Option<Raw<AnyStateEvent>> {
	services
		.rooms
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomMember, user_id.as_str())
		.map_ok(Event::into_format)
		.await
		.ok()
}

#[inline]
pub(crate) async fn ignored_filter(
	services: &Services,
	item: PdusIterItem,
	user_id: &UserId,
) -> Option<PdusIterItem> {
	let (_, ref pdu) = item;

	is_ignored_pdu(services, pdu, user_id)
		.await
		.unwrap_or(true)
		.eq(&false)
		.then_some(item)
}

/// Determine whether a PDU should be ignored for a given recipient user.
/// Returns True if this PDU should be ignored, returns False otherwise.
///
/// The error SenderIgnored is returned if the sender or the sender's server is
/// ignored by the relevant user. If the error cannot be returned to the user,
/// it should equate to a true value (i.e. ignored).
#[inline]
pub(crate) async fn is_ignored_pdu<Pdu>(
	services: &Services,
	event: &Pdu,
	recipient_user: &UserId,
) -> Result<bool>
where
	Pdu: Event + Send + Sync,
{
	// exclude Synapse's dummy events from bloating up response bodies. clients
	// don't need to see this.
	if !services.config.send_dummy_events_to_clients
		&& event.kind().to_string() == "org.matrix.dummy_event"
	{
		return Ok(true);
	}

	let sender_user = event.sender();
	let type_ignored = IGNORED_MESSAGE_TYPES.contains(event.kind());
	let server_ignored = services
		.moderation
		.is_remote_server_ignored(sender_user.server_name());

	if !type_ignored {
		// We cannot safely ignore this type
		return Ok(false);
	}

	if server_ignored {
		// the sender's server is ignored, so ignore this event
		return if services.config.experiments.msc4406.is_enabled() {
			Err(Error::BadRequest(
				ErrorKind::SenderIgnored(SenderIgnoredErrorData::new()),
				"The sender's server is ignored by this server.",
			))
		} else {
			Err!(Request(NotFound("This event's sender's homeserver is ignored by this server.")))
		};
	}

	let user_ignore_mode = services
		.users
		.user_ignore_mode(sender_user, recipient_user, event.room_id())
		.await;

	match user_ignore_mode {
		| None | Some(IgnoredUserMode::Soft) => Ok(false),
		| _ => {
			// the recipient of this PDU has the sender ignored, and we're not
			// configured to send ignored messages to clients
			if services.config.experiments.msc4406.is_enabled() {
				Err(Error::BadRequest(
					ErrorKind::SenderIgnored(SenderIgnoredErrorData::with_sender(
						event.sender().to_owned(),
					)),
					"You have ignored this sender.",
				))
			} else {
				Err!(Request(NotFound("You have ignored the sender of this event.")))
			}
		},
	}
}

#[inline]
pub(crate) async fn visibility_filter(
	services: &Services,
	item: PdusIterItem,
	user_id: &UserId,
) -> Option<PdusIterItem> {
	let (_, pdu) = &item;

	services
		.rooms
		.state_accessor
		.user_can_see_event(user_id, &pdu.room_id_or_hash(), pdu.event_id())
		.await
		.then_some(item)
}

#[inline]
pub(crate) fn event_filter(item: PdusIterItem, filter: &RoomEventFilter) -> Option<PdusIterItem> {
	let (_, pdu) = &item;
	filter.matches(pdu).then_some(item)
}

#[inline]
pub(crate) async fn is_ignored_invite(
	services: &Services,
	recipient_user: &UserId,
	room_id: &RoomId,
) -> bool {
	let Ok(sender_user) = services
		.rooms
		.state_cache
		.invite_sender(recipient_user, room_id)
		.await
	else {
		// the invite may have been sent before the invite_sender table existed.
		// assume it's not ignored
		return false;
	};

	services
		.users
		.invite_filter_level(&sender_user, recipient_user)
		.await
		== FilterLevel::Ignore
}
