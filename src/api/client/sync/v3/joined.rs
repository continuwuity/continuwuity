use std::collections::{BTreeMap, HashSet};

use conduwuit::{
	Result, at, debug_warn, err, extract_variant,
	matrix::{
		Event,
		pdu::{PduCount, PduEvent, sticky},
	},
	result::LogErr,
	trace,
	utils::{
		BoolExt, IterStream, ReadyExt, TryFutureExtExt,
		math::ruma_from_u64,
		stream::{TryIgnore, WidebandExt},
	},
	warn,
};
use conduwuit_service::{Services, rooms::read_receipt::pack_receipts};
use futures::{
	FutureExt, StreamExt, TryFutureExt,
	future::{OptionFuture, join, join3, join4, try_join, try_join3},
};
use ruma::{
	MilliSecondsSinceUnixEpoch, OwnedRoomId, OwnedUserId, RoomId, UserId,
	api::client::sync::sync_events::{
		UnreadNotificationsCount,
		v3::{
			Ephemeral, JoinedRoom, RoomAccountData, RoomSummary, State as RoomState, StateEvents,
			Sticky, Timeline,
		},
	},
	assign,
	events::{
		StateEventType,
		TimelineEventType::*,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	serde::Raw,
	uint,
};
use service::{account_data::AnyRawAccountDataEvent, rooms::short::ShortStateHash};
use tokio::pin;

use super::{load_timeline, share_encrypted_room};
use crate::client::{
	TimelinePdus, ignored_filter, is_ignored_pdu,
	sync::v3::{
		DEFAULT_TIMELINE_LIMIT, DeviceListUpdates, SyncContext, prepare_lazily_loaded_members,
		state::{build_state_incremental, build_state_initial},
	},
};

/// Generate the sync response for a room the user is joined to.
#[tracing::instrument(
	name = "joined",
	level = "debug",
	skip_all,
	fields(
		room_id = %room_id,
		syncing_user = %sync_context.syncing_user,
	),
)]
pub(super) async fn load_joined_room(
	services: &Services,
	sync_context: SyncContext<'_>,
	ref room_id: OwnedRoomId,
) -> Result<JoinedRoom> {
	/*
	Building a sync response involves many steps which all depend on each other.
	To parallelize the process as much as possible, each step is divided into its own function,
	and `join*` functions are used to perform steps in parallel which do not depend on each other.
	*/

	let (
		account_data,
		ephemeral,
		StateAndTimeline {
			state_events,
			timeline,
			sticky,
			summary,
			notification_counts,
		},
	) = try_join3(
		build_account_data(services, sync_context, room_id),
		build_ephemeral(services, sync_context, room_id),
		build_state_and_timeline(services, sync_context, room_id),
	)
	.boxed()
	.await?;

	if !timeline.is_empty() || !state_events.is_empty() {
		trace!(
			"syncing {} timeline events (limited = {}) and {} state events",
			timeline.events.len(),
			timeline.limited,
			state_events.len()
		);
	}

	let state_events =
		StateEvents::with_events(state_events.into_iter().map(Event::into_format).collect());

	let joined_room = assign!(JoinedRoom::new(), {
		account_data,
		summary: summary.unwrap_or_default(),
		unread_notifications: notification_counts.unwrap_or_default(),
		timeline,
		state: if sync_context.use_state_after {
			RoomState::After(state_events)
		} else {
			RoomState::Before(state_events)
		},
		ephemeral,
		sticky,
		unread_thread_notifications: BTreeMap::new(),
	});

	Ok(joined_room)
}

/// Collect changes to the syncing user's account data events.
#[tracing::instrument(level = "debug", skip_all)]
async fn build_account_data(
	services: &Services,
	SyncContext {
		syncing_user,
		last_sync_end_count,
		current_count,
		..
	}: SyncContext<'_>,
	room_id: &RoomId,
) -> Result<RoomAccountData> {
	let account_data_changes = services
		.account_data
		.changes_since(Some(room_id), syncing_user, last_sync_end_count, Some(current_count))
		.ready_filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Room))
		.collect()
		.await;

	Ok(assign!(RoomAccountData::new(), { events: account_data_changes }))
}

/// Collect new ephemeral events.
#[tracing::instrument(level = "debug", skip_all)]
async fn build_ephemeral(
	services: &Services,
	SyncContext { syncing_user, last_sync_end_count, .. }: SyncContext<'_>,
	room_id: &RoomId,
) -> Result<Ephemeral> {
	// note: some of the futures below are boxed. this is because, without the
	// box, rustc produces over thirty inscrutable errors in `mod.rs` at the
	// call-site of `load_joined_room`. I don't know why boxing them fixes this
	// -- it seems to be related to the async closures and borrowing from the
	// sync context.

	// collect updates to read receipts
	let receipt_events = services
		.rooms
		.read_receipt
		.readreceipts_since(room_id, last_sync_end_count)
		.filter_map(async |(read_user, _, edu)| {
			let is_ignored = services
				.users
				.user_is_ignored(&read_user, syncing_user)
				.await;

			// filter out read receipts for ignored users
			is_ignored.or_some(edu)
		})
		.collect::<Vec<_>>()
		.boxed();

	// collect the updated list of typing users, if it's changed
	let typing_event = async {
		let should_send_typing_event = match last_sync_end_count {
			| Some(last_sync_end_count) => {
				match services.rooms.typing.last_typing_update(room_id).await {
					| Ok(last_typing_update) => {
						// update the typing list if the users typing have
						// changed since the last sync
						last_typing_update > last_sync_end_count
					},
					| Err(err) => {
						warn!("Error checking last typing update: {}", err);
						return None;
					},
				}
			},
			// always update the typing list on an initial sync
			| None => true,
		};

		if should_send_typing_event {
			let event = services
				.rooms
				.typing
				.typings_event_for_user(room_id, syncing_user)
				.await;

			if let Ok(event) = event {
				return Some(
					Raw::new(&event)
						.expect("typing event should be valid")
						.cast(),
				);
			}
		}

		None
	};

	// collect the syncing user's private-read marker, if it's changed
	let private_read_event = async {
		let should_send_private_read = match last_sync_end_count {
			| Some(last_sync_end_count) => {
				let last_privateread_update = services
					.rooms
					.read_receipt
					.last_privateread_update(syncing_user, room_id)
					.await;

				// update the marker if it's changed since the last sync
				last_privateread_update > last_sync_end_count
			},
			// always update the marker on an initial sync
			| None => true,
		};

		if should_send_private_read {
			services
				.rooms
				.read_receipt
				.private_read_get(room_id, syncing_user)
				.await
				.ok()
		} else {
			None
		}
	};

	let (receipt_events, typing_event, private_read_event) =
		join3(receipt_events, typing_event, private_read_event).await;

	let mut all_receipts = receipt_events;
	all_receipts.extend(private_read_event);

	let mut edus = Vec::new();
	if !all_receipts.is_empty() {
		edus.push(pack_receipts(all_receipts.into_iter()).cast());
	}
	edus.extend(typing_event);

	Ok(assign!(Ephemeral::new(), { events: edus }))
}

/// A struct to hold the state events, timeline, and other data which is
/// computed from them.
struct StateAndTimeline {
	state_events: Vec<PduEvent>,
	timeline: Timeline,
	sticky: Sticky,
	summary: Option<RoomSummary>,
	notification_counts: Option<UnreadNotificationsCount>,
}

async fn build_sticky_events(
	services: &Services,
	sync_context: SyncContext<'_>,
	room_id: &RoomId,
	timeline: &TimelinePdus,
	joined_since_last_sync: bool,
) -> Sticky {
	let SyncContext {
		syncing_user,
		last_sync_end_count,
		current_count,
		..
	} = sync_context;

	let timeline_event_ids: HashSet<_> =
		timeline.pdus.iter().map(|(_, pdu)| &pdu.event_id).collect();
	let now = u64::from(MilliSecondsSinceUnixEpoch::now().get());

	// on join the client needs every unexpired sticky event, not just the ones
	// since its last sync
	let since = (!joined_since_last_sync)
		.then_some(last_sync_end_count)
		.flatten()
		.map(PduCount::Normal);

	// nothing older than this can still be sticky, so the walk back never goes
	// far
	let oldest_sticky_ts = now.saturating_sub(sticky::MAX_DURATION_MS);

	let mut events = Vec::new();
	let pdus = services
		.rooms
		.timeline
		.pdus_rev(room_id, Some(PduCount::Normal(current_count).saturating_add(1)))
		.ignore_err();

	pin!(pdus);
	while let Some((count, mut pdu)) = pdus.next().await {
		if since.is_some_and(|since| count <= since)
			|| u64::from(pdu.origin_server_ts) < oldest_sticky_ts
		{
			break;
		}

		let is_sticky = pdu
			.sticky
			.as_deref()
			.is_some_and(|sticky| sticky::is_sticky(pdu.origin_server_ts, sticky, now));

		if !is_sticky
			|| timeline_event_ids.contains(&pdu.event_id)
			|| is_ignored_pdu(services, &pdu, syncing_user)
				.await
				.unwrap_or(true)
		{
			continue;
		}

		let ctx = services
			.rooms
			.state_accessor
			.get_unsigned_context(&pdu, Some(sync_context.syncing_user))
			.await;
		pdu.set_unsigned(Some(ctx)).log_err().ok();
		if let Err(e) = services
			.rooms
			.pdu_metadata
			.add_bundled_aggregations_to_pdu(syncing_user, &mut pdu)
			.await
		{
			debug_warn!("Failed to add bundled aggregations to sticky event: {e}");
		}
		events.push(Event::into_format(pdu));
	}

	events.reverse();

	assign!(Sticky::new(), { events })
}

/// Compute changes to the room's state and timeline.
#[tracing::instrument(level = "debug", skip_all)]
async fn build_state_and_timeline(
	services: &Services,
	sync_context: SyncContext<'_>,
	room_id: &RoomId,
) -> Result<StateAndTimeline> {
	let (shortstatehashes, timeline) = try_join(
		fetch_shortstatehashes(services, sync_context, room_id),
		build_timeline(services, sync_context, room_id),
	)
	.await?;

	let (notification_counts, joined_since_last_sync) = try_join(
		build_notification_counts(services, sync_context, room_id, &timeline),
		check_joined_since_last_sync(services, shortstatehashes, sync_context),
	)
	.await?;
	let sticky =
		build_sticky_events(services, sync_context, room_id, &timeline, joined_since_last_sync)
			.await;

	let state_events = build_state_events(
		services,
		sync_context,
		room_id,
		shortstatehashes,
		&timeline,
		joined_since_last_sync,
	)
	.await?;

	// the timeline should always include at least one PDU if the syncing user
	// joined since the last sync, that being the syncing user's join event. if
	// it's empty something is wrong.
	if joined_since_last_sync && timeline.pdus.is_empty() {
		debug_warn!("timeline for newly joined room is empty");
	}

	let summary = build_room_summary(
		services,
		sync_context,
		room_id,
		shortstatehashes,
		&timeline,
		&state_events,
		joined_since_last_sync,
	)
	.await?;

	// the token which may be passed to the messages endpoint to backfill room
	// history
	let prev_batch = timeline.pdus.front().map(at!(0));

	// note: we always indicate a limited timeline if the syncing user just
	// joined the room, to indicate to the client that it should request
	// backfill (and to copy Synapse's behavior). for federated room joins, the
	// `timeline` will usually only include the syncing user's join event.
	let limited = timeline.limited || joined_since_last_sync;

	// filter out ignored events from the timeline and convert the PDUs into
	// Ruma's AnySyncTimelineEvent type
	let filtered_timeline = timeline
		.pdus
		.into_iter()
		.stream()
		.wide_filter_map(|item| ignored_filter(services, item, sync_context.syncing_user))
		.map(at!(1))
		.map(Event::into_format)
		.collect::<Vec<_>>()
		.await;

	Ok(StateAndTimeline {
		state_events,
		timeline: assign!(Timeline::new(), {
			limited,
			prev_batch: prev_batch.as_ref().map(ToString::to_string),
			events: filtered_timeline,
		}),
		sticky,
		summary,
		notification_counts,
	})
}

/// Shortstatehashes necessary to compute what state events to sync.
#[derive(Clone, Copy)]
struct ShortStateHashes {
	/// The current state of the syncing room.
	current_shortstatehash: ShortStateHash,
	/// The state of the syncing room at the end of the last sync.
	last_sync_end_shortstatehash: Option<ShortStateHash>,
}

/// Fetch the current_shortstatehash and last_sync_end_shortstatehash.
#[tracing::instrument(level = "debug", skip_all)]
async fn fetch_shortstatehashes(
	services: &Services,
	SyncContext { last_sync_end_count, .. }: SyncContext<'_>,
	room_id: &RoomId,
) -> Result<ShortStateHashes> {
	// the room state currently.
	// TODO: this should be the room state as of `current_count`, but there's no
	// way to get that right now.
	let current_shortstatehash = services
		.rooms
		.state
		.get_room_shortstatehash(room_id)
		.map_err(|_| err!(Database(error!("Room {room_id} has no state"))))
		.await?;

	// The room state as of the end of the last sync.
	// This will be None if we are doing an initial sync.
	let last_sync_end_shortstatehash =
		OptionFuture::from(last_sync_end_count.map(async |last_sync_end_count| {
			pin! {
				let pdus = services
					.rooms
					.timeline
					.pdus(room_id, Some(PduCount::Normal(last_sync_end_count)))
					.ignore_err();
			}

			match pdus.next().await {
				| Some((_, pdu_after_last_sync_end)) => {
					trace!(?pdu_after_last_sync_end.event_id, "pdu at last sync end");

					if pdu_after_last_sync_end.kind == RoomCreate {
						// Room create events have no previous state
						None
					} else {
						Some(
							services
								.rooms
								.state_accessor
								.pdu_shortstatehash(&pdu_after_last_sync_end.event_id)
								.await
								.map_err(|err| {
									err!("Last sync end PDU has no shortstatehash: {err}")
								}),
						)
					}
				},
				| None => {
					// No events have been sent since the last sync, or we just
					// joined this room
					None
				},
			}
		}))
		.await
		.flatten()
		.transpose()?;

	Ok(ShortStateHashes {
		current_shortstatehash,
		last_sync_end_shortstatehash,
	})
}

/// Fetch recent timeline events.
#[tracing::instrument(level = "debug", skip_all)]
async fn build_timeline(
	services: &Services,
	sync_context: SyncContext<'_>,
	room_id: &RoomId,
) -> Result<TimelinePdus> {
	let SyncContext {
		syncing_user,
		last_sync_end_count,
		current_count,
		filter,
		..
	} = sync_context;

	/*
	determine the maximum number of events to return in this sync.
	if the sync filter specifies a limit, that will be used, otherwise
	`DEFAULT_TIMELINE_LIMIT` will be used. `DEFAULT_TIMELINE_LIMIT` will also be
	used if the limit is somehow greater than usize::MAX.
	*/
	let timeline_limit = filter
		.room
		.timeline
		.limit
		.and_then(|limit| limit.try_into().ok())
		.unwrap_or(DEFAULT_TIMELINE_LIMIT);

	load_timeline(
		services,
		syncing_user,
		room_id,
		last_sync_end_count.map(PduCount::Normal),
		Some(PduCount::Normal(current_count)),
		timeline_limit,
	)
	.await
}

/// Calculate the state events to sync.
async fn build_state_events(
	services: &Services,
	sync_context: SyncContext<'_>,
	room_id: &RoomId,
	shortstatehashes: ShortStateHashes,
	timeline: &TimelinePdus,
	joined_since_last_sync: bool,
) -> Result<Vec<PduEvent>> {
	let SyncContext {
		syncing_user,
		last_sync_end_count,
		full_state,
		use_state_after,
		..
	} = sync_context;

	let ShortStateHashes {
		current_shortstatehash,
		last_sync_end_shortstatehash,
	} = shortstatehashes;

	if timeline.pdus.is_empty() {
		// If the timeline is empty there can't possibly be any changes to the
		// state
		return Ok(vec![]);
	}

	// the user IDs of members whose membership needs to be sent to the client,
	// if lazy-loading is enabled.
	let lazily_loaded_members =
		prepare_lazily_loaded_members(services, sync_context, room_id, timeline.senders()).await;

	// compute the state delta between the previous sync and this sync.
	match (last_sync_end_count, last_sync_end_shortstatehash) {
		/*
		if `last_sync_end_count` is Some (meaning this is an incremental sync), and `last_sync_end_shortstatehash`
		is Some (meaning the syncing user didn't just join this room for the first time ever), and `full_state` is false,
		and the user didn't just join the room since the last sync, then use `build_state_incremental`.
		*/
		| (Some(_), Some(last_sync_end_shortstatehash))
			if !full_state && !joined_since_last_sync =>
			build_state_incremental(
				services,
				syncing_user,
				last_sync_end_shortstatehash,
				current_shortstatehash,
				timeline,
				use_state_after,
				lazily_loaded_members.as_ref(),
			)
			.boxed()
			.await,
		/*
		otherwise use `build_state_initial`. note that this branch will be taken if the user joined this room since the last sync
		for the first time ever, because in that case we have no `last_sync_end_shortstatehash` and can't correctly calculate
		the state using the incremental sync algorithm.
		*/
		| _ =>
			build_state_initial(
				services,
				syncing_user,
				current_shortstatehash,
				timeline,
				use_state_after,
				lazily_loaded_members.as_ref(),
			)
			.boxed()
			.await,
	}
}

/// Compute the number of unread notifications in this room.
#[tracing::instrument(level = "debug", skip_all)]
async fn build_notification_counts(
	services: &Services,
	SyncContext { syncing_user, last_sync_end_count, .. }: SyncContext<'_>,
	room_id: &RoomId,
	timeline: &TimelinePdus,
) -> Result<Option<UnreadNotificationsCount>> {
	// determine whether to actually update the notification counts
	let should_send_notification_counts = async {
		// if we're going to sync some timeline events, the notification count
		// has definitely changed to include them
		if !timeline.pdus.is_empty() {
			return true;
		}

		// if this is an initial sync, we need to send notification counts
		// because the client doesn't know what they are yet
		let Some(last_sync_end_count) = last_sync_end_count else {
			return true;
		};

		let last_notification_read = services
			.rooms
			.user
			.last_notification_read(syncing_user, room_id)
			.await;

		// if the syncing user has read the events we sent during the last sync,
		// we need to send a new notification count on this sync.
		if last_notification_read > last_sync_end_count {
			return true;
		}

		// otherwise, nothing's changed.
		false
	};

	if should_send_notification_counts.await {
		let (notification_count, highlight_count) = join(
			services
				.rooms
				.user
				.notification_count(syncing_user, room_id)
				.map(TryInto::try_into)
				.unwrap_or(uint!(0)),
			services
				.rooms
				.user
				.highlight_count(syncing_user, room_id)
				.map(TryInto::try_into)
				.unwrap_or(uint!(0)),
		)
		.await;

		trace!(%notification_count, %highlight_count, "syncing new notification counts");

		Ok(Some(assign!(UnreadNotificationsCount::new(), {
			notification_count: Some(notification_count),
			highlight_count: Some(highlight_count),
		})))
	} else {
		Ok(None)
	}
}

/// Check if the syncing user joined the room since their last incremental sync.
#[tracing::instrument(level = "debug", skip_all)]
async fn check_joined_since_last_sync(
	services: &Services,
	ShortStateHashes { last_sync_end_shortstatehash, .. }: ShortStateHashes,
	SyncContext { syncing_user, .. }: SyncContext<'_>,
) -> Result<bool> {
	let Some(last_sync_end_shortstatehash) = last_sync_end_shortstatehash else {
		// For initial syncs always return false, since there's no "last sync"
		// for the user to have joined since.
		return Ok(false);
	};

	// Fetch the syncing user's membership event during the last sync.
	let membership_during_previous_sync = services
		.rooms
		.state_accessor
		.state_get_content(
			last_sync_end_shortstatehash,
			&StateEventType::RoomMember,
			syncing_user.as_str(),
		)
		.await
		.inspect_err(|_| debug_warn!("User has no previous membership"))
		.ok();

	// TODO: If the requesting user got state-reset out of the room, this
	// will be `true` when it shouldn't be. this function should never be called
	// in that situation, but it may be if the membership cache didn't get
	// updated. the root cause of this needs to be addressed
	let joined_since_last_sync =
		membership_during_previous_sync.is_none_or(|content: RoomMemberEventContent| {
			content.membership != MembershipState::Join
		});

	if joined_since_last_sync {
		trace!("user joined since last sync");
	}

	Ok(joined_since_last_sync)
}

/// Build the `summary` field of the room object, which includes
/// the number of joined and invited users and the room's heroes.
#[tracing::instrument(level = "debug", skip_all)]
async fn build_room_summary(
	services: &Services,
	SyncContext { syncing_user, .. }: SyncContext<'_>,
	room_id: &RoomId,
	ShortStateHashes { current_shortstatehash, .. }: ShortStateHashes,
	timeline: &TimelinePdus,
	state_events: &[PduEvent],
	joined_since_last_sync: bool,
) -> Result<Option<RoomSummary>> {
	// determine whether any events in the state or timeline are membership
	// events.
	let are_syncing_membership_events = timeline
		.pdus
		.iter()
		.map(|(_, pdu)| pdu)
		.chain(state_events.iter())
		.any(|event| event.kind == RoomMember);

	/*
	we only need to send an updated room summary if:
	1. there are membership events in the state or timeline, because they might have changed the
	   membership counts or heroes, or
	2. the syncing user just joined this room, which usually implies #1 because their join event should be in the timeline.
	*/
	if !(are_syncing_membership_events || joined_since_last_sync) {
		return Ok(None);
	}

	let joined_member_count = services
		.rooms
		.state_cache
		.room_joined_count(room_id)
		.unwrap_or(0);

	let invited_member_count = services
		.rooms
		.state_cache
		.room_invited_count(room_id)
		.unwrap_or(0);

	let has_name = services
		.rooms
		.state_accessor
		.state_contains_type(current_shortstatehash, &StateEventType::RoomName);

	let has_canonical_alias = services
		.rooms
		.state_accessor
		.state_contains_type(current_shortstatehash, &StateEventType::RoomCanonicalAlias);

	let (joined_member_count, invited_member_count, has_name, has_canonical_alias) =
		join4(joined_member_count, invited_member_count, has_name, has_canonical_alias).await;

	// only send heroes if the room has neither a name nor a canonical alias
	let heroes = if !(has_name || has_canonical_alias) {
		Some(build_heroes(services, room_id, syncing_user, current_shortstatehash).await)
	} else {
		None
	};

	trace!(
		%joined_member_count,
		%invited_member_count,
		heroes_length = heroes.as_ref().map(HashSet::len),
		"syncing updated summary"
	);

	Ok(Some(assign!(RoomSummary::new(), {
		heroes: heroes
			.map_or_default(|heroes| heroes.into_iter().collect()),
		joined_member_count: Some(ruma_from_u64(joined_member_count)),
		invited_member_count: Some(ruma_from_u64(invited_member_count)),
	})))
}

/// Fetch the user IDs to include in the `m.heroes` property of the room
/// summary.
async fn build_heroes(
	services: &Services,
	room_id: &RoomId,
	syncing_user: &UserId,
	current_shortstatehash: ShortStateHash,
) -> HashSet<OwnedUserId> {
	const MAX_HERO_COUNT: usize = 5;

	// fetch joined members from the state cache first
	let joined_members_stream = services.rooms.state_cache.room_members(room_id);

	// then fetch invited members
	let invited_members_stream = services.rooms.state_cache.room_members_invited(room_id);

	// then as a last resort fetch every membership event
	let all_members_stream = services
		.rooms
		.short
		.multi_get_statekey_from_short(
			services
				.rooms
				.state_accessor
				.state_full_shortids(current_shortstatehash)
				.ignore_err()
				.ready_filter_map(|(key, _)| Some(key)),
		)
		.ignore_err()
		.ready_filter_map(|(event_type, state_key)| {
			if event_type == StateEventType::RoomMember {
				state_key.to_string().try_into().ok()
			} else {
				None
			}
		});

	joined_members_stream
		.chain(invited_members_stream)
		.chain(all_members_stream)
		// the hero list should never include the syncing user
		.ready_filter(|user_id| user_id != syncing_user)
		.take(MAX_HERO_COUNT)
		.collect()
		.await
}

/// Collect updates to users' device lists for E2EE in a joined room.
#[tracing::instrument(level = "debug", skip_all, fields(%room_id))]
pub(super) async fn load_device_list_updates(
	services: &Services,
	sync_context: SyncContext<'_>,
	room_id: &RoomId,
) -> Result<DeviceListUpdates> {
	let SyncContext {
		syncing_user,
		last_sync_end_count,
		current_count,
		..
	} = sync_context;

	let mut device_list_updates = DeviceListUpdates::new();

	// initial syncs don't include device updates, and rooms which aren't
	// encrypted don't affect them, so return early in either of those cases
	if last_sync_end_count.is_none()
		|| !services
			.rooms
			.state_accessor
			.is_encrypted_room(room_id)
			.await
	{
		return Ok(device_list_updates);
	}

	// add users with changed keys to the `changed` list
	services
		.users
		.room_keys_changed(room_id, last_sync_end_count, Some(current_count))
		.map(at!(0))
		.ready_for_each(|user_id| {
			device_list_updates.changed.insert(user_id);
		})
		.await;

	let shortstatehashes = fetch_shortstatehashes(services, sync_context, room_id).await?;
	let ShortStateHashes {
		current_shortstatehash,
		last_sync_end_shortstatehash,
	} = shortstatehashes;

	if check_joined_since_last_sync(services, shortstatehashes, sync_context).await? {
		// the syncing user now shares an encrypted room with every member
		services
			.rooms
			.state_cache
			.room_members(room_id)
			.ready_for_each(|user_id| {
				device_list_updates.changed.insert(user_id);
			})
			.await;
	} else if let Some(last_sync_end_shortstatehash) = last_sync_end_shortstatehash
		&& last_sync_end_shortstatehash != current_shortstatehash
	{
		// add users who now share encrypted rooms to `changed` and
		// users who no longer share encrypted rooms to `left`
		let state_added = services
			.rooms
			.state_accessor
			.state_added((last_sync_end_shortstatehash, current_shortstatehash))
			.await?;

		for (shortstatekey, _) in state_added {
			let Ok((StateEventType::RoomMember, state_key)) = services
				.rooms
				.short
				.get_statekey_from_short(shortstatekey)
				.await
			else {
				continue;
			};

			let Ok(user_id) = OwnedUserId::try_from(state_key.as_str()) else {
				continue;
			};

			let Ok(content): Result<RoomMemberEventContent> = services
				.rooms
				.state_accessor
				.state_get_content(
					current_shortstatehash,
					&StateEventType::RoomMember,
					user_id.as_str(),
				)
				.await
			else {
				continue;
			};

			{
				use MembershipState::*;

				if matches!(content.membership, Leave | Join) {
					let shares_encrypted_room =
						share_encrypted_room(services, syncing_user, &user_id, Some(room_id))
							.await;
					match content.membership {
						| Leave if !shares_encrypted_room => {
							device_list_updates.left.insert(user_id);
						},
						| Join if shares_encrypted_room => {
							device_list_updates.changed.insert(user_id);
						},
						| _ => (),
					}
				}
			}
		}
	}

	if !device_list_updates.is_empty() {
		trace!(
			changed = device_list_updates.changed.len(),
			left = device_list_updates.left.len(),
			"syncing device list updates"
		);
	}

	Ok(device_list_updates)
}
