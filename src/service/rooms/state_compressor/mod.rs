mod compressed_state;
mod layered_state;
#[cfg(test)]
mod tests;

use std::{
	collections::HashMap,
	fmt::{Debug, Write},
	mem::size_of,
	sync::Arc,
};

use async_trait::async_trait;
use conduwuit::{
	Result, SyncMutex,
	arrayvec::ArrayVec,
	at, checked, err, expected, utils,
	utils::{bytes, math::usize_from_f64, stream::IterStream},
};
use database::Map;
use futures::{Stream, StreamExt};
use lru_cache::LruCache;
use ruma::{EventId, RoomId};

use self::compressed_state::merge_diff_layers;
pub use self::{
	compressed_state::CompressedState,
	layered_state::{LayeredState, LayeredStateIter},
};
use crate::{
	Dep, globals, rooms,
	rooms::short::{ShortEventId, ShortId, ShortStateHash, ShortStateKey},
};

pub struct Service {
	pub stateinfo_cache: SyncMutex<StateInfoLruCache>,
	db: Data,
	services: Services,
}

struct Services {
	globals: Dep<globals::Service>,
	short: Dep<rooms::short::Service>,
	state: Dep<rooms::state::Service>,
}

struct Data {
	shortstatehash_statediff: Arc<Map>,
}

#[derive(Clone)]
struct StateDiff {
	parent: Option<ShortStateHash>,
	added: CompressedState,
	removed: CompressedState,
}

#[derive(Clone, Debug, Default)]
pub struct ShortStateInfo {
	pub shortstatehash: ShortStateHash,
	pub added: CompressedState,
	pub removed: CompressedState,
}

#[derive(Clone, Default)]
pub struct HashSetCompressStateEvent {
	pub shortstatehash: ShortStateHash,
	pub added: CompressedState,
	pub removed: CompressedState,
}

type StateInfoLruCache = LruCache<ShortStateHash, LayeredState>;

pub type CompressedStateEvent = [u8; 2 * size_of::<ShortId>()];

#[async_trait]
impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		let config = &args.server.config;
		let cache_capacity =
			f64::from(config.stateinfo_cache_capacity) * config.cache_capacity_modifier;
		Ok(Arc::new(Self {
			stateinfo_cache: LruCache::new(usize_from_f64(cache_capacity)?).into(),
			db: Data {
				shortstatehash_statediff: args.db["shortstatehash_statediff"].clone(),
			},
			services: Services {
				globals: args.depend::<globals::Service>("globals"),
				short: args.depend::<rooms::short::Service>("rooms::short"),
				state: args.depend::<rooms::state::Service>("rooms::state"),
			},
		}))
	}

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let (cache_len, ents) = {
			let cache = self.stateinfo_cache.lock();
			let ents = cache
				.iter()
				.map(at!(1))
				.flat_map(|layered| layered.layers().iter())
				.fold(HashMap::new(), |mut ents, ssi| {
					for cs in &[&ssi.added, &ssi.removed] {
						if let Some(ptr) = cs.alloc_ptr() {
							ents.insert(ptr, cs.byte_size());
						}
					}

					ents
				});

			(cache.len(), ents)
		};

		let ents_len = ents.len();
		let bytes = ents.values().copied().fold(0_usize, usize::saturating_add);

		let bytes = bytes::pretty(bytes);
		writeln!(out, "stateinfo_cache: {cache_len} {ents_len} ({bytes})")?;

		Ok(())
	}

	async fn clear_cache(&self) { self.stateinfo_cache.lock().clear(); }

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Returns a stack with info on shortstatehash, added diff and removed diff
	/// for the selected shortstatehash and each parent layer.
	pub async fn load_shortstatehash_info(
		&self,
		shortstatehash: ShortStateHash,
	) -> Result<LayeredState> {
		if let Some(r) = self.stateinfo_cache.lock().get_mut(&shortstatehash) {
			return Ok(r.clone());
		}

		let stack = self.new_shortstatehash_info(shortstatehash).await?;

		self.cache_shortstatehash_info(shortstatehash, stack.clone())
			.await?;

		Ok(stack)
	}

	/// Caches the layered state diff stack for a shortstatehash.
	fn cache_shortstatehash_info(
		&self,
		shortstatehash: ShortStateHash,
		stack: LayeredState,
	) -> impl Future<Output = Result> {
		self.stateinfo_cache.lock().insert(shortstatehash, stack);

		std::future::ready(Ok(()))
	}

	/// Builds a new layered state diff stack without cloning full room state.
	async fn new_shortstatehash_info(
		&self,
		shortstatehash: ShortStateHash,
	) -> Result<LayeredState> {
		let StateDiff { parent, added, removed } = self.get_statediff(shortstatehash).await?;

		let layer = ShortStateInfo { shortstatehash, added, removed };

		let Some(parent) = parent else {
			return Ok(LayeredState::from_single(layer));
		};

		let parent_stack = Box::pin(self.load_shortstatehash_info(parent)).await?;

		Ok(parent_stack.with_layer(layer))
	}

	/// Compresses the input state event stream
	pub fn compress_state_events<'a, I>(
		&'a self,
		state: I,
	) -> impl Stream<Item = CompressedStateEvent> + Send + 'a
	where
		I: Iterator<Item = (&'a ShortStateKey, &'a EventId)> + Clone + Debug + Send + 'a,
	{
		let event_ids = state.clone().map(at!(1));

		let short_event_ids = self
			.services
			.short
			.multi_get_or_create_shorteventid(event_ids);

		state
			.stream()
			.map(at!(0))
			.zip(short_event_ids)
			.map(|(shortstatekey, shorteventid)| {
				compress_state_event(*shortstatekey, shorteventid)
			})
	}

	/// Compresses a single state event by creating a short event ID for it.
	pub async fn compress_state_event(
		&self,
		shortstatekey: ShortStateKey,
		event_id: &EventId,
	) -> CompressedStateEvent {
		let shorteventid = self
			.services
			.short
			.get_or_create_shorteventid(event_id)
			.await;

		compress_state_event(shortstatekey, shorteventid)
	}

	/// Creates a new shortstatehash that often is just a diff to an already
	/// existing shortstatehash and therefore very efficient.
	///
	/// There are multiple layers of diffs. The bottom layer 0 always contains
	/// the full state. Layer 1 contains diffs to states of layer 0, layer 2
	/// diffs to layer 1 and so on. If layer n > 0 grows too big, it will be
	/// combined with layer n-1 to create a new diff on layer n-1 that's
	/// based on layer n-2. If that layer is also too big, it will recursively
	/// fix above layers too.
	///
	/// * `shortstatehash` - Shortstatehash of this state
	/// * `statediffnew` - Added to base. Each vec is shortstatekey+shorteventid
	/// * `statediffremoved` - Removed from base. Each vec is
	///   shortstatekey+shorteventid
	/// * `diff_to_sibling` - Approximately how much the diff grows each time
	///   for this layer
	/// * `parent_states` - A stack with info on shortstatehash, added diff and
	///   removed diff for each parent layer
	pub fn save_state_from_diff(
		&self,
		shortstatehash: ShortStateHash,
		statediffnew: CompressedState,
		statediffremoved: CompressedState,
		diff_to_sibling: usize,
		parent_states: &[ShortStateInfo],
	) -> Result {
		let statediffnew_len = statediffnew.len();
		let statediffremoved_len = statediffremoved.len();
		let diffsum = checked!(statediffnew_len + statediffremoved_len)?;

		if parent_states.len() > 3 {
			// Number of layers
			// Too many layers, we have to go deeper
			let (parent, rest) = parent_states
				.split_last()
				.expect("parent must have a state");

			let (parent_new, parent_removed) = merge_diff_layers(
				&parent.added,
				&parent.removed,
				&statediffnew,
				&statediffremoved,
			);

			self.save_state_from_diff(shortstatehash, parent_new, parent_removed, diffsum, rest)?;

			return Ok(());
		}

		let Some((parent, rest)) = parent_states.split_last() else {
			// There is no parent layer, create a new state
			self.save_statediff(shortstatehash, &StateDiff {
				parent: None,
				added: statediffnew,
				removed: statediffremoved,
			});

			return Ok(());
		};

		// Else we have two options.
		// 1. We add the current diff on top of the parent layer.
		// 2. We replace a layer above

		let parent_added_len = parent.added.len();
		let parent_removed_len = parent.removed.len();
		let parent_diff = checked!(parent_added_len + parent_removed_len)?;

		if checked!(diffsum * diffsum)? >= checked!(2 * diff_to_sibling * parent_diff)? {
			// Diff too big, we replace above layer(s)
			let (parent_new, parent_removed) = merge_diff_layers(
				&parent.added,
				&parent.removed,
				&statediffnew,
				&statediffremoved,
			);

			self.save_state_from_diff(shortstatehash, parent_new, parent_removed, diffsum, rest)?;
		} else {
			// Diff small enough, we add diff as layer on top of parent
			self.save_statediff(shortstatehash, &StateDiff {
				parent: Some(parent.shortstatehash),
				added: statediffnew,
				removed: statediffremoved,
			});
		}

		Ok(())
	}

	/// Returns the new shortstatehash, and the state diff from the previous
	/// room state
	pub async fn save_state(
		&self,
		room_id: &RoomId,
		new_state_ids_compressed: CompressedState,
	) -> Result<HashSetCompressStateEvent> {
		let previous_shortstatehash = self
			.services
			.state
			.get_room_shortstatehash(room_id)
			.await
			.ok();

		let state_hash =
			utils::calculate_hash(new_state_ids_compressed.iter().map(|bytes| &bytes[..]));

		let existing = self
			.services
			.short
			.get_shortstatehash(&state_hash)
			.await
			.ok();

		if let Some(shortstatehash) = existing
			&& Some(shortstatehash) == previous_shortstatehash
		{
			return Ok(HashSetCompressStateEvent { shortstatehash, ..Default::default() });
		}

		let states_parents = if let Some(p) = previous_shortstatehash {
			self.load_shortstatehash_info(p).await.unwrap_or_default()
		} else {
			LayeredState::empty()
		};

		let (statediffnew, statediffremoved) =
			states_parents.diff_from_full(&new_state_ids_compressed);

		let new_shortstatehash = if let Some(existing) = existing {
			existing
		} else {
			let new_shortstatehash = self.services.globals.next_count()?;
			self.save_state_from_diff(
				new_shortstatehash,
				statediffnew.clone(),
				statediffremoved.clone(),
				2, // every state change is 2 event changes on average
				states_parents.layers(),
			)?;
			self.services
				.short
				.set_shortstatehash(&state_hash, new_shortstatehash);
			new_shortstatehash
		};

		Ok(HashSetCompressStateEvent {
			shortstatehash: new_shortstatehash,
			added: statediffnew,
			removed: statediffremoved,
		})
	}

	/// Gets the diff uin by the shortstatehash. The diff is a set of added and
	/// removed
	async fn get_statediff(&self, shortstatehash: ShortStateHash) -> Result<StateDiff> {
		const BUFSIZE: usize = size_of::<ShortStateHash>();
		const STRIDE: usize = size_of::<ShortStateHash>();

		let value = self
			.db
			.shortstatehash_statediff
			.aqry::<BUFSIZE, _>(&shortstatehash)
			.await
			.map_err(|e| {
				err!(Database("Failed to find StateDiff from short {shortstatehash:?}: {e}"))
			})?;

		let parent_bytes = value
			.get(0..size_of::<u64>())
			.ok_or_else(|| err!(Database("Truncated StateDiff for short {shortstatehash:?}")))?;
		let parent = utils::u64_from_bytes(parent_bytes)
			.ok()
			.take_if(|parent| *parent != 0);

		debug_assert!(value.len().is_multiple_of(STRIDE), "value not aligned to stride");
		let max_entries = value.len().saturating_sub(STRIDE) / (2 * STRIDE);

		let mut add_mode = true;
		let mut added = Vec::with_capacity(max_entries);
		let mut removed = Vec::new();
		let mut added_sorted = true;
		let mut removed_sorted = true;

		let mut i = STRIDE;
		while let Some(v) = value.get(i..expected!(i + 2 * STRIDE)) {
			if add_mode && v.starts_with(&0_u64.to_be_bytes()) {
				add_mode = false;
				i = expected!(i + STRIDE);
				continue;
			}
			let ev: CompressedStateEvent = v.try_into()?;
			if add_mode {
				if let Some(prev) = added.last()
					&& *prev >= ev
				{
					added_sorted = false;
				}
				added.push(ev);
			} else {
				if let Some(prev) = removed.last()
					&& *prev >= ev
				{
					removed_sorted = false;
				}
				removed.push(ev);
			}
			i = expected!(i + 2 * STRIDE);
		}

		let added = if added_sorted {
			CompressedState::from_sorted_vec(added)
		} else {
			CompressedState::from_unsorted(added)
		};
		let removed = if removed_sorted {
			CompressedState::from_sorted_vec(removed)
		} else {
			CompressedState::from_unsorted(removed)
		};

		Ok(StateDiff { parent, added, removed })
	}

	/// Stores a new state diff with a shortstatehash.
	fn save_statediff(&self, shortstatehash: ShortStateHash, diff: &StateDiff) {
		const STRIDE: usize = size_of::<ShortStateHash>();

		let mut value = Vec::<u8>::with_capacity(
			1_usize
				.saturating_add(usize::from(!diff.removed.is_empty()))
				.saturating_add(diff.added.len().saturating_mul(2))
				.saturating_add(diff.removed.len().saturating_mul(2))
				.saturating_mul(STRIDE),
		);

		let parent = diff.parent.unwrap_or(0_u64);
		value.extend_from_slice(&parent.to_be_bytes());

		for new in diff.added.iter() {
			value.extend_from_slice(&new[..]);
		}

		if !diff.removed.is_empty() {
			value.extend_from_slice(&0_u64.to_be_bytes());
			for removed in diff.removed.iter() {
				value.extend_from_slice(&removed[..]);
			}
		}

		self.db
			.shortstatehash_statediff
			.insert(&shortstatehash.to_be_bytes(), &value);
	}
}

/// Compresses a single state event.
#[must_use]
pub(crate) fn compress_state_event(
	shortstatekey: ShortStateKey,
	shorteventid: ShortEventId,
) -> CompressedStateEvent {
	const SIZE: usize = size_of::<CompressedStateEvent>();

	let mut v = ArrayVec::<u8, SIZE>::new();
	v.extend(shortstatekey.to_be_bytes());
	v.extend(shorteventid.to_be_bytes());
	v.as_ref()
		.try_into()
		.expect("failed to create CompressedStateEvent")
}

/// Parses a compressed state event identifier into a (ssh, short eventid)
/// tuple.
#[must_use]
pub fn parse_compressed_state_event(
	compressed_event: CompressedStateEvent,
) -> (ShortStateKey, ShortEventId) {
	use utils::u64_from_u8;

	let shortstatekey = u64_from_u8(&compressed_event[0..size_of::<ShortStateKey>()]);
	let shorteventid = u64_from_u8(&compressed_event[size_of::<ShortStateKey>()..]);

	(shortstatekey, shorteventid)
}
