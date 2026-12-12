use std::{cmp::Ordering, slice, sync::Arc};

use conduwuit::smallvec::{SmallVec, smallvec};

use crate::rooms::{
	short::ShortStateKey,
	state_compressor::{CompressedState, CompressedStateEvent, ShortStateInfo},
};

/// A stack of diff layers (base layer 0 plus up to 3 diff layers) backed by a
/// single `Arc` slice, allowing O(1) cache-hit clones and direct queries
/// without materializing a full-state copy per `ShortStateHash`.
#[derive(Clone, Debug, Default)]
pub struct LayeredState(Arc<[ShortStateInfo]>);

impl<'a> IntoIterator for &'a LayeredState {
	type IntoIter = LayeredStateIter<'a>;
	type Item = CompressedStateEvent;

	#[inline]
	fn into_iter(self) -> Self::IntoIter { self.iter() }
}

impl LayeredState {
	#[inline]
	#[must_use]
	pub fn empty() -> Self { Self::default() }

	#[inline]
	#[must_use]
	pub fn layers(&self) -> &[ShortStateInfo] { &self.0 }

	#[inline]
	#[must_use]
	pub(super) fn from_single(layer: ShortStateInfo) -> Self { Self(Arc::from([layer])) }

	#[must_use]
	pub(super) fn with_layer(&self, layer: ShortStateInfo) -> Self {
		let mut layers = Vec::with_capacity(self.0.len().saturating_add(1));
		layers.extend(self.0.iter().cloned());
		layers.push(layer);

		Self(Arc::from(layers))
	}

	/// Looks up the active compressed state event for `shortstatekey` by
	/// walking layers top-down.
	///
	/// Assumes well-formed state diffs where each layer has at most one event
	/// per `shortstatekey` and any removal for `shortstatekey` removes the
	/// active event from lower layers.
	#[must_use]
	pub fn get_by_shortstatekey(
		&self,
		shortstatekey: ShortStateKey,
	) -> Option<CompressedStateEvent> {
		for (idx, layer) in self.0.iter().enumerate().rev() {
			if let Some(ev) = layer.added.get_by_shortstatekey(shortstatekey)
				&& !layer.removed.contains(&ev)
			{
				return Some(ev);
			}
			if layer.removed.get_by_shortstatekey(shortstatekey).is_some() {
				debug_assert!(
					self.0
						.iter()
						.enumerate()
						.take(idx)
						.all(|(lower_idx, lower)| {
							lower.added.get_by_shortstatekey(shortstatekey).is_none_or(
								|lower_ev| {
									self.0
										.get(lower_idx..=idx)
										.unwrap_or_default()
										.iter()
										.any(|l| l.removed.contains(&lower_ev))
								},
							)
						}),
					"removal for shortstatekey must remove any active event from lower layers"
				);
				return None;
			}
		}

		None
	}

	/// Returns true if `event` is present in the effective state represented by
	/// this layer stack.
	#[must_use]
	pub fn contains_event(&self, event: &CompressedStateEvent) -> bool {
		for layer in self.0.iter().rev() {
			if layer.removed.contains(event) {
				return false;
			}
			if layer.added.contains(event) {
				return true;
			}
		}

		false
	}

	/// Iterates over all live compressed state events in ascending sorted
	/// order without allocating a materialized state set.
	#[must_use]
	pub fn iter(&self) -> LayeredStateIter<'_> {
		match self.0.as_ref() {
			| [] => LayeredStateIter::Empty,
			| [single] if single.removed.is_empty() =>
				LayeredStateIter::Single(single.added.iter()),
			| layers => LayeredStateIter::Multi {
				layers,
				add_pos: smallvec![0; layers.len()],
				rem_pos: smallvec![0; layers.len()],
			},
		}
	}

	/// Returns events present in `other` that are not present in `self`, in
	/// ascending sorted order.
	///
	/// When `self` and `other` share a common ancestor in their layer stacks,
	/// only the diff layers above that ancestor are inspected.
	#[must_use]
	pub fn diff_added(&self, other: &Self) -> Vec<CompressedStateEvent> {
		let common = self
			.0
			.iter()
			.zip(other.0.iter())
			.take_while(|(a, b)| a.shortstatehash == b.shortstatehash)
			.count();

		debug_assert!(
			self.0
				.iter()
				.zip(other.0.iter())
				.take(common)
				.all(|(a, b)| {
					((a.added.len() == b.added.len()
						&& a.added.alloc_ptr() == b.added.alloc_ptr())
						|| a.added == b.added)
						&& ((a.removed.len() == b.removed.len()
							&& a.removed.alloc_ptr() == b.removed.alloc_ptr())
							|| a.removed == b.removed)
				}),
			"layers with matching shortstatehash must have identical diffs"
		);

		if common > 0 {
			if common == self.0.len() && common == other.0.len() {
				return Vec::new();
			}

			let mut candidates = Vec::new();
			for layer in other.0.get(common..).unwrap_or_default() {
				candidates.extend_from_slice(&layer.added);
			}
			for layer in self.0.get(common..).unwrap_or_default() {
				candidates.extend_from_slice(&layer.removed);
			}

			candidates.sort_unstable();
			candidates.dedup();
			candidates.retain(|ev| other.contains_event(ev) && !self.contains_event(ev));

			return candidates;
		}

		let mut out = Vec::new();
		let mut a = self.iter().peekable();
		let mut b = other.iter().peekable();

		while let (Some(&av), Some(&bv)) = (a.peek(), b.peek()) {
			match bv.cmp(&av) {
				| Ordering::Less => {
					out.push(bv);
					b.next();
				},
				| Ordering::Greater => {
					a.next();
				},
				| Ordering::Equal => {
					a.next();
					b.next();
				},
			}
		}

		out.extend(b);
		out
	}

	/// Computes `(new_state \ self, self \ new_state)` in a single linear pass.
	#[must_use]
	pub fn diff_from_full(
		&self,
		new_state: &CompressedState,
	) -> (CompressedState, CompressedState) {
		if self.0.is_empty() {
			return (new_state.clone(), CompressedState::empty());
		}

		let mut added = Vec::new();
		let mut removed = Vec::new();
		let mut old_iter = self.iter().peekable();
		let mut new_iter = new_state.iter().copied().peekable();

		while let (Some(&o), Some(&n)) = (old_iter.peek(), new_iter.peek()) {
			match n.cmp(&o) {
				| Ordering::Less => {
					added.push(n);
					new_iter.next();
				},
				| Ordering::Greater => {
					removed.push(o);
					old_iter.next();
				},
				| Ordering::Equal => {
					old_iter.next();
					new_iter.next();
				},
			}
		}

		added.extend(new_iter);
		removed.extend(old_iter);

		(
			CompressedState::from_sorted_vec(added),
			CompressedState::from_sorted_vec(removed),
		)
	}
}

pub enum LayeredStateIter<'a> {
	Empty,
	Single(slice::Iter<'a, CompressedStateEvent>),
	Multi {
		layers: &'a [ShortStateInfo],
		add_pos: SmallVec<[usize; 4]>,
		rem_pos: SmallVec<[usize; 4]>,
	},
}

impl Iterator for LayeredStateIter<'_> {
	type Item = CompressedStateEvent;

	fn next(&mut self) -> Option<Self::Item> {
		match self {
			| Self::Empty => None,
			| Self::Single(iter) => iter.next().copied(),
			| Self::Multi { layers, add_pos, rem_pos } => loop {
				let mut min_event: Option<CompressedStateEvent> = None;
				for (layer, &pos) in layers.iter().zip(add_pos.iter()) {
					if let Some(&ev) = layer.added.get(pos) {
						min_event = Some(match min_event {
							| Some(cur) => cur.min(ev),
							| None => ev,
						});
					}
				}

				let ev = min_event?;

				let mut max_add_layer = 0_usize;
				for (idx, (layer, pos)) in layers.iter().zip(add_pos.iter_mut()).enumerate() {
					if layer.added.get(*pos) == Some(&ev) {
						*pos = pos.saturating_add(1);
						max_add_layer = idx;
					}
				}

				let mut is_removed = false;
				for (layer, rpos) in layers.iter().zip(rem_pos.iter_mut()).skip(max_add_layer) {
					while let Some(&rev) = layer.removed.get(*rpos) {
						match rev.cmp(&ev) {
							| Ordering::Less => *rpos = rpos.saturating_add(1),
							| Ordering::Equal => {
								*rpos = rpos.saturating_add(1);
								is_removed = true;
								break;
							},
							| Ordering::Greater => break,
						}
					}
				}

				if !is_removed {
					return Some(ev);
				}
			},
		}
	}

	fn size_hint(&self) -> (usize, Option<usize>) {
		match self {
			| Self::Empty => (0, Some(0)),
			| Self::Single(iter) => iter.size_hint(),
			| Self::Multi { layers, add_pos, rem_pos } => {
				let upper =
					layers
						.iter()
						.zip(add_pos.iter())
						.fold(0_usize, |acc, (layer, &pos)| {
							acc.saturating_add(layer.added.len().saturating_sub(pos))
						});
				let removed =
					layers
						.iter()
						.zip(rem_pos.iter())
						.fold(0_usize, |acc, (layer, &pos)| {
							acc.saturating_add(layer.removed.len().saturating_sub(pos))
						});
				let base_remaining = layers
					.first()
					.zip(add_pos.first())
					.map_or(0, |(layer, &pos)| layer.added.len().saturating_sub(pos));
				let lower = base_remaining.saturating_sub(removed);

				(lower, Some(upper))
			},
		}
	}
}
