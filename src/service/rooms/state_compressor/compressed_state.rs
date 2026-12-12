use std::{cmp::Ordering, mem::size_of_val, ops::Deref, sync::Arc};

use crate::rooms::{
	short::ShortStateKey,
	state_compressor::{CompressedStateEvent, compress_state_event},
};

/// Immutable, sorted, deduplicated set of compressed state events stored in a
/// single contiguous allocation behind an `Arc` when non-empty.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompressedState(Option<Arc<[CompressedStateEvent]>>);

impl Deref for CompressedState {
	type Target = [CompressedStateEvent];

	#[inline]
	fn deref(&self) -> &Self::Target { self.0.as_deref().unwrap_or(&[]) }
}

impl CompressedState {
	#[inline]
	#[must_use]
	pub const fn empty() -> Self { Self(None) }

	#[inline]
	#[must_use]
	pub fn from_single(event: CompressedStateEvent) -> Self { Self(Some(Arc::from([event]))) }

	#[must_use]
	pub(super) fn from_sorted_vec(events: Vec<CompressedStateEvent>) -> Self {
		if events.is_empty() {
			return Self(None);
		}

		debug_assert!(
			events.windows(2).all(|w| w[0] < w[1]),
			"CompressedState events must be strictly sorted and deduplicated"
		);

		Self(Some(Arc::from(events)))
	}

	#[must_use]
	pub fn from_unsorted(mut events: Vec<CompressedStateEvent>) -> Self {
		if events.is_empty() {
			return Self(None);
		}

		events.sort_unstable();
		events.dedup();

		Self(Some(Arc::from(events)))
	}

	#[inline]
	#[must_use]
	pub fn contains(&self, event: &CompressedStateEvent) -> bool {
		self.0
			.as_deref()
			.is_some_and(|s| s.binary_search(event).is_ok())
	}

	/// Looks up the compressed state event for `shortstatekey` in O(log N).
	#[inline]
	#[must_use]
	pub fn get_by_shortstatekey(
		&self,
		shortstatekey: ShortStateKey,
	) -> Option<CompressedStateEvent> {
		let slice = self.0.as_deref()?;
		let start = compress_state_event(shortstatekey, 0);
		let end = compress_state_event(shortstatekey, u64::MAX);
		let idx = slice.partition_point(|ev| *ev < start);

		let found = slice.get(idx).copied().filter(|ev| *ev <= end);
		debug_assert!(
			found.is_none() || slice.get(idx.saturating_add(1)).is_none_or(|ev| *ev > end),
			"CompressedState must contain at most one event per shortstatekey"
		);

		found
	}

	#[inline]
	#[must_use]
	pub(super) fn alloc_ptr(&self) -> Option<*const CompressedStateEvent> {
		self.0.as_deref().map(<[_]>::as_ptr)
	}

	#[inline]
	#[must_use]
	pub(super) fn byte_size(&self) -> usize { self.0.as_deref().map_or(0, size_of_val) }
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
