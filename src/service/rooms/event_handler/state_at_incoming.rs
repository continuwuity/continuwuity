use std::{borrow::Borrow, collections::HashMap, iter::Iterator};

use conduwuit::{
	Result, debug, debug_error, err, error, trace,
	utils::stream::{BroadbandExt, IterStream, TryBroadbandExt, TryWidebandExt},
};
use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future::try_join};
use ruma::{
	OwnedEventId, RoomId,
	room_version_rules::RoomVersionRules,
	state_res::{Event, StateMap, utils::event_id_set::EventIdSet},
};

use crate::rooms::short::ShortStateHash;

#[cfg(test)]
mod tests;

impl super::Service {
	/// Resolves the state before the incoming event.
	///
	/// If we do not know enough information to resolve the state, `Ok(None)` is
	/// returned, and the caller will have to figure it out some other way (e.g.
	/// by fetching the state from a remote server).
	pub(super) async fn state_before_incoming<Pdu>(
		&self,
		incoming_pdu: &Pdu,
		room_version_rules: &RoomVersionRules,
	) -> Result<Option<HashMap<u64, OwnedEventId>>>
	where
		Pdu: Event<Id = OwnedEventId> + Send + Sync,
	{
		if incoming_pdu.prev_events().count() == 1 {
			self.state_before_incoming_degree_one(incoming_pdu).await
		} else {
			self.state_before_incoming_resolved(incoming_pdu, room_version_rules)
				.await
		}
	}

	/// Determines the state before the incoming pdu, when it has only one prev
	/// event. This is a special case that does not require state resolution.
	#[tracing::instrument(name = "state", level = "debug", skip_all)]
	async fn state_before_incoming_degree_one<Pdu>(
		&self,
		incoming_pdu: &Pdu,
	) -> Result<Option<HashMap<u64, OwnedEventId>>>
	where
		Pdu: Event<Id = OwnedEventId> + Send + Sync,
	{
		let prev_event = incoming_pdu
			.prev_events()
			.next()
			.expect("at least one prev_event");

		let Ok(prev_event_sstatehash) = self
			.services
			.state_accessor
			.pdu_shortstatehash(prev_event)
			.await
		else {
			trace!("No shortstatehash for {prev_event}, cannot calculate one-degree state.");
			return Ok(None);
		};

		let mut state: HashMap<_, _> = self
			.services
			.state_accessor
			.state_full_ids(prev_event_sstatehash)
			.collect()
			.await;

		debug!("Using cached state");
		let prev_pdu = self
			.services
			.timeline
			.get_pdu(prev_event)
			.await
			.map_err(|e| {
				err!(Database("Could not find prev event, but we know the state: {e:?}"))
			})?;

		if let Some(state_key) = &prev_pdu.state_key {
			let shortstatekey = self
				.services
				.short
				.get_or_create_shortstatekey(&prev_pdu.kind.to_string().into(), state_key)
				.await;

			state.insert(shortstatekey, prev_event.to_owned());
			// Now it's the state at the pdu
		}

		debug_assert!(!state.is_empty(), "should be returning None for empty HashMap result");

		Ok(Some(state))
	}

	/// Resolves the state before the incoming pdu across all of its prev
	/// events. If we do not know enough information to resolve the state,
	/// `Ok(None)` is returned, and the caller will have to figure it out some
	/// other way (e.g. by fetching the state from a remote server).
	#[tracing::instrument(name = "state", level = "debug", skip_all)]
	async fn state_before_incoming_resolved<Pdu>(
		&self,
		incoming_pdu: &Pdu,
		room_version_rules: &RoomVersionRules,
	) -> Result<Option<HashMap<u64, OwnedEventId>>>
	where
		Pdu: Event<Id = OwnedEventId> + Send + Sync,
	{
		if incoming_pdu.prev_events().count() == 0 {
			return Ok(None);
		}
		trace!("Calculating extremity statehashes...");
		let prev_eventids = incoming_pdu.prev_events().collect::<Vec<_>>();
		let Ok(extremity_sstatehashes) = prev_eventids
			.into_iter()
			.try_stream()
			.broad_and_then(|prev_eventid| {
				self.services
					.timeline
					.get_pdu(prev_eventid)
					.map_ok(move |prev_event| (prev_eventid, prev_event))
			})
			.broad_and_then(|(prev_eventid, prev_event)| {
				self.services
					.state_accessor
					.pdu_shortstatehash(prev_eventid)
					.map_ok(move |sstatehash| (sstatehash, prev_event))
			})
			.try_collect::<Vec<_>>()
			.inspect_err(|e| debug_error!("failed to calculate N-degree short state hashes: {e}"))
			.await
		else {
			return Ok(None);
		};

		trace!("Calculating fork states...");
		let room_id = incoming_pdu.room_id().unwrap();
		let (fork_states, auth_chain_sets): (Vec<StateMap<_>>, Vec<EventIdSet<_>>) =
			extremity_sstatehashes
				.into_iter()
				.try_stream()
				.wide_and_then(|(sstatehash, prev_event)| {
					self.state_at_incoming_fork(room_id, sstatehash, prev_event)
				})
				.try_collect()
				.map_ok(Vec::into_iter)
				.map_ok(Iterator::unzip)
				.await?;

		let Ok(new_state) = self
			.state_resolution(room_version_rules, fork_states.as_slice(), auth_chain_sets)
			.inspect_err(|e| error!("State resolution failed: {e:?}"))
		else {
			return Ok(None);
		};

		new_state
			.into_iter()
			.stream()
			.broad_then(|((event_type, state_key), event_id)| async move {
				self.services
					.short
					.get_or_create_shortstatekey(&event_type, &state_key)
					.map(move |shortstatekey| (shortstatekey, event_id))
					.await
			})
			.collect()
			.map(Some)
			.map(Ok)
			.await
	}

	/// Determines the state at an incoming fork (aka the state at a prev
	/// event), returning the resolved state and its associated auth chain.
	async fn state_at_incoming_fork<Pdu>(
		&self,
		room_id: &RoomId,
		sstatehash: ShortStateHash,
		prev_event: Pdu,
	) -> Result<(StateMap<OwnedEventId>, EventIdSet<OwnedEventId>)>
	where
		Pdu: Event<Id = OwnedEventId>,
	{
		let mut leaf_state: HashMap<_, _> = self
			.services
			.state_accessor
			.state_full_ids(sstatehash)
			.collect()
			.await;

		if let Some(state_key) = prev_event.state_key() {
			let shortstatekey = self
				.services
				.short
				.get_or_create_shortstatekey(
					&prev_event.event_type().to_string().into(),
					state_key,
				)
				.await;

			let event_id = prev_event.event_id();
			leaf_state.insert(shortstatekey, event_id.to_owned());
			// Now it's the state after the pdu
		}

		let auth_chain = self
			.services
			.auth_chain
			.event_ids_iter(room_id, leaf_state.values().map(Borrow::borrow))
			.try_collect();

		let fork_state = leaf_state
			.iter()
			.stream()
			.broad_then(|(k, id)| {
				self.services
					.short
					.get_statekey_from_short(*k)
					.map_ok(|(ty, sk)| ((ty, sk.to_string()), id.clone()))
			})
			.try_collect::<StateMap<OwnedEventId>>();

		try_join(fork_state, auth_chain).await
	}
}
