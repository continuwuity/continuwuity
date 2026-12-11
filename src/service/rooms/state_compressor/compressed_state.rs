use std::{cmp::Ordering, mem::size_of_val, ops::Deref, sync::Arc};

use crate::rooms::{
	short::ShortStateKey,
	state_compressor::{CompressedStateEvent, compress_state_event},
};

/// Immutable, sorted, deduplicated set of compressed state events stored in a
/// single contiguous allocation behind an `Arc`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompressedState(Arc<[CompressedStateEvent]>);

impl Deref for CompressedState {
	type Target = [CompressedStateEvent];

	#[inline]
	fn deref(&self) -> &Self::Target { &self.0 }
}

impl CompressedState {
	#[inline]
	#[must_use]
	pub fn empty() -> Self { Self::default() }

	#[inline]
	#[must_use]
	pub fn from_single(event: CompressedStateEvent) -> Self { Self(Arc::from([event])) }

	#[must_use]
	pub(super) fn from_sorted_vec(events: Vec<CompressedStateEvent>) -> Self {
		debug_assert!(
			events.windows(2).all(|w| w[0] < w[1]),
			"CompressedState events must be strictly sorted and deduplicated"
		);

		Self(Arc::from(events))
	}

	#[must_use]
	pub fn from_unsorted(mut events: Vec<CompressedStateEvent>) -> Self {
		events.sort_unstable();
		events.dedup();

		Self(Arc::from(events))
	}

	#[inline]
	#[must_use]
	pub fn contains(&self, event: &CompressedStateEvent) -> bool {
		self.0.binary_search(event).is_ok()
	}

	/// Looks up the compressed state event for `shortstatekey` in O(log N).
	#[inline]
	#[must_use]
	pub fn get_by_shortstatekey(
		&self,
		shortstatekey: ShortStateKey,
	) -> Option<CompressedStateEvent> {
		let start = compress_state_event(shortstatekey, 0);
		let end = compress_state_event(shortstatekey, u64::MAX);
		let idx = self.0.partition_point(|ev| *ev < start);

		let found = self.0.get(idx).copied().filter(|ev| *ev <= end);
		debug_assert!(
			found.is_none() || self.0.get(idx.saturating_add(1)).is_none_or(|ev| *ev > end),
			"CompressedState must contain at most one event per shortstatekey"
		);

		found
	}

	/// Returns elements present in `self` that are not present in `other`.
	#[must_use]
	pub fn difference(&self, other: &Self) -> Vec<CompressedStateEvent> {
		sorted_difference(&self.0, &other.0)
	}

	/// Computes `(new \ old, old \ new)` in a single linear pass.
	#[must_use]
	pub fn diff_pair(old: &Self, new: &Self) -> (Self, Self) {
		let mut added = Vec::new();
		let mut removed = Vec::new();
		let mut old_iter = old.iter().copied().peekable();
		let mut new_iter = new.iter().copied().peekable();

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

		(Self::from_sorted_vec(added), Self::from_sorted_vec(removed))
	}

	#[inline]
	#[must_use]
	pub(super) fn alloc_ptr(&self) -> *const CompressedStateEvent { self.0.as_ptr() }

	#[inline]
	#[must_use]
	pub(super) fn byte_size(&self) -> usize { size_of_val(&*self.0) }
}

/// Returns elements in `lhs` that are not in `rhs`, preserving sorted order.
pub(super) fn sorted_difference(
	lhs: &[CompressedStateEvent],
	rhs: &[CompressedStateEvent],
) -> Vec<CompressedStateEvent> {
	let mut out = Vec::new();
	let mut a = lhs.iter().copied().peekable();
	let mut b = rhs.iter().copied().peekable();

	while let (Some(&av), Some(&bv)) = (a.peek(), b.peek()) {
		match av.cmp(&bv) {
			| Ordering::Less => {
				out.push(av);
				a.next();
			},
			| Ordering::Greater => {
				b.next();
			},
			| Ordering::Equal => {
				a.next();
				b.next();
			},
		}
	}

	out.extend(a);
	out
}

/// Returns the sorted, deduplicated union of two sorted slices.
pub(super) fn sorted_union(
	lhs: &[CompressedStateEvent],
	rhs: &[CompressedStateEvent],
) -> Vec<CompressedStateEvent> {
	let mut out = Vec::with_capacity(lhs.len().saturating_add(rhs.len()));
	let mut a = lhs.iter().copied().peekable();
	let mut b = rhs.iter().copied().peekable();

	while let (Some(&av), Some(&bv)) = (a.peek(), b.peek()) {
		match av.cmp(&bv) {
			| Ordering::Less => {
				out.push(av);
				a.next();
			},
			| Ordering::Greater => {
				out.push(bv);
				b.next();
			},
			| Ordering::Equal => {
				out.push(av);
				a.next();
				b.next();
			},
		}
	}

	out.extend(a);
	out.extend(b);
	out
}

/// Applies `(added, removed)` to `base`, returning `(base ∪ added) \ removed`.
pub(super) fn apply_diff(
	base: &CompressedState,
	added: &CompressedState,
	removed: &CompressedState,
) -> CompressedState {
	let merged = sorted_union(base, added);
	let result = sorted_difference(&merged, removed);

	CompressedState::from_sorted_vec(result)
}

/// Collapses a child diff `(child_added, child_removed)` onto a parent diff
/// `(parent_added, parent_removed)`, cancelling out reciprocal changes.
pub(super) fn merge_diff_layers(
	parent_added: &CompressedState,
	parent_removed: &CompressedState,
	child_added: &CompressedState,
	child_removed: &CompressedState,
) -> (CompressedState, CompressedState) {
	debug_assert!(
		child_added.iter().all(|ev| !child_removed.contains(ev)),
		"child diff must not both add and remove the same event"
	);

	let kept_parent_added = sorted_difference(parent_added, child_removed);
	let effective_child_added = sorted_difference(child_added, parent_removed);
	let merged_added = sorted_union(&kept_parent_added, &effective_child_added);

	let kept_parent_removed = sorted_difference(parent_removed, child_added);
	let effective_child_removed = sorted_difference(child_removed, parent_added);
	let merged_removed = sorted_union(&kept_parent_removed, &effective_child_removed);

	(
		CompressedState::from_sorted_vec(merged_added),
		CompressedState::from_sorted_vec(merged_removed),
	)
}
