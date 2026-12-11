use std::collections::BTreeSet;

use super::{
	CompressedState, CompressedStateEvent, LayeredState, ShortStateInfo, compress_state_event,
	compressed_state::merge_diff_layers,
};

fn ev(key: u64, event: u64) -> CompressedStateEvent { compress_state_event(key, event) }

fn cs(events: &[CompressedStateEvent]) -> CompressedState {
	CompressedState::from_unsorted(events.to_vec())
}

fn layer(
	hash: u64,
	added: &[CompressedStateEvent],
	removed: &[CompressedStateEvent],
) -> ShortStateInfo {
	ShortStateInfo {
		shortstatehash: hash,
		added: cs(added),
		removed: cs(removed),
	}
}

/// Reference implementation matching the original materialized BTreeSet logic.
fn materialize(state: &LayeredState) -> BTreeSet<CompressedStateEvent> {
	let mut full = BTreeSet::new();
	for l in state.layers() {
		full.extend(l.added.iter().copied());
		for r in l.removed.iter() {
			full.remove(r);
		}
	}
	full
}

#[test]
fn compressed_state_sorted_dedup_and_lookup() {
	let state = cs(&[ev(3, 30), ev(1, 10), ev(2, 20), ev(1, 10)]);
	assert_eq!(
		state.as_ref(),
		&[ev(1, 10), ev(2, 20), ev(3, 30)],
		"should be sorted and deduped"
	);
	assert!(state.contains(&ev(2, 20)), "existing event should be found");
	assert!(!state.contains(&ev(2, 21)), "different event id should not match");
	assert_eq!(state.get_by_shortstatekey(1), Some(ev(1, 10)), "key 1 should match");
	assert_eq!(state.get_by_shortstatekey(3), Some(ev(3, 30)), "key 3 should match");
	assert_eq!(state.get_by_shortstatekey(4), None, "absent key should return None");
}

#[test]
fn merge_diff_layers_cancels_reciprocal_changes() {
	let parent_added = cs(&[ev(1, 11), ev(2, 21)]);
	let parent_removed = cs(&[ev(1, 10), ev(3, 30)]);

	// Child reverts key 1 back to 10 (adds 10, removes 11), deletes key 2's 21,
	// re-adds key 3's 30, and adds brand new key 4's 40.
	let child_added = cs(&[ev(1, 10), ev(3, 30), ev(4, 40)]);
	let child_removed = cs(&[ev(1, 11), ev(2, 21)]);

	let (merged_added, merged_removed) =
		merge_diff_layers(&parent_added, &parent_removed, &child_added, &child_removed);

	assert_eq!(merged_added.as_ref(), &[ev(4, 40)], "only net-new additions should remain");
	assert!(merged_removed.is_empty(), "all parent removals were cancelled or absorbed");
}

#[test]
fn layered_state_queries_and_iter_match_materialized() {
	// Base: keys 1..=5
	let l0 = LayeredState::from_single(layer(
		100,
		&[ev(1, 10), ev(2, 20), ev(3, 30), ev(4, 40), ev(5, 50)],
		&[],
	));
	// Layer 1: replace key 2 (20->21), remove key 3 (30), replace key 4
	// (40->41)
	let l1 =
		l0.with_layer(layer(101, &[ev(2, 21), ev(4, 41)], &[ev(2, 20), ev(3, 30), ev(4, 40)]));
	// Layer 2: re-add key 3 with new event (31), add key 6 (60)
	let l2 = l1.with_layer(layer(102, &[ev(3, 31), ev(6, 60)], &[]));
	// Layer 3: revert key 4 back to original (40), remove key 5 (50)
	let l3 = l2.with_layer(layer(103, &[ev(4, 40)], &[ev(4, 41), ev(5, 50)]));

	for state in [&LayeredState::empty(), &l0, &l1, &l2, &l3] {
		let expected = materialize(state);
		let expected_vec: Vec<_> = expected.iter().copied().collect();
		let mut iter = state.iter();
		let mut actual = Vec::new();
		loop {
			let remaining = expected_vec.len().saturating_sub(actual.len());
			let (lower, upper) = iter.size_hint();
			assert!(
				lower <= remaining,
				"size_hint lower bound ({lower}) exceeded remaining ({remaining})"
			);
			assert!(
				upper.is_some_and(|u| remaining <= u),
				"size_hint upper bound ({upper:?}) below remaining ({remaining})"
			);
			let Some(ev) = iter.next() else {
				break;
			};
			actual.push(ev);
		}
		assert_eq!(actual, expected_vec, "iter() must match materialized BTreeSet");

		for key in 0..=7_u64 {
			let expected_for_key = expected
				.iter()
				.copied()
				.find(|e| super::parse_compressed_state_event(*e).0 == key);
			assert_eq!(
				state.get_by_shortstatekey(key),
				expected_for_key,
				"get_by_shortstatekey({key}) must match materialized state"
			);
		}

		for event in [
			ev(1, 10),
			ev(2, 20),
			ev(2, 21),
			ev(3, 30),
			ev(3, 31),
			ev(4, 40),
			ev(4, 41),
			ev(5, 50),
			ev(6, 60),
			ev(7, 70),
		] {
			assert_eq!(
				state.contains_event(&event),
				expected.contains(&event),
				"contains_event must match materialized state"
			);
		}
	}
}

#[test]
fn layered_state_diff_added_all_paths() {
	let base =
		LayeredState::from_single(layer(1, &[ev(1, 10), ev(2, 20), ev(3, 30), ev(4, 40)], &[]));
	let child_a = base
		.with_layer(layer(2, &[ev(2, 21)], &[ev(2, 20), ev(3, 30)]))
		.with_layer(layer(3, &[ev(5, 50)], &[]));
	let child_b = base
		.with_layer(layer(2, &[ev(2, 21)], &[ev(2, 20), ev(3, 30)]))
		.with_layer(layer(4, &[ev(3, 30), ev(6, 60)], &[ev(4, 40)]));
	let unrelated = LayeredState::from_single(layer(99, &[ev(1, 10), ev(2, 22), ev(7, 70)], &[]))
		.with_layer(layer(100, &[ev(4, 40)], &[ev(7, 70)]));

	let states = [&LayeredState::empty(), &base, &child_a, &child_b, &unrelated];
	for a in states {
		let mat_a = materialize(a);
		for b in states {
			let mat_b = materialize(b);
			let expected: Vec<_> = mat_b.difference(&mat_a).copied().collect();
			assert_eq!(
				a.diff_added(b),
				expected,
				"diff_added must match BTreeSet::difference for all ancestor relationships"
			);
		}
	}
}

#[test]
fn layered_state_diff_from_full() {
	let layered = LayeredState::from_single(layer(1, &[ev(1, 10), ev(2, 20), ev(3, 30)], &[]))
		.with_layer(layer(2, &[ev(2, 21), ev(4, 40)], &[ev(2, 20), ev(3, 30)]));

	let new_full = cs(&[ev(1, 10), ev(2, 22), ev(5, 50)]);

	let (added, removed) = layered.diff_from_full(&new_full);

	let old_mat = materialize(&layered);
	let new_mat: BTreeSet<_> = new_full.iter().copied().collect();
	let expected_added: Vec<_> = new_mat.difference(&old_mat).copied().collect();
	let expected_removed: Vec<_> = old_mat.difference(&new_mat).copied().collect();

	assert_eq!(added.as_ref(), expected_added.as_slice(), "diff_from_full added mismatch");
	assert_eq!(removed.as_ref(), expected_removed.as_slice(), "diff_from_full removed mismatch");

	let (empty_added, empty_removed) = LayeredState::empty().diff_from_full(&new_full);
	assert_eq!(empty_added, new_full, "empty layered state should treat all events as added");
	assert!(empty_removed.is_empty(), "empty layered state should have no removals");
}
