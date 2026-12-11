//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The order the node leaves equal keys in.
//!
//! The node sorts unspent outputs by height, and mempool entries by time,
//! with its C++ library's `std::sort`. That sort is not stable: where two
//! entries share a key, their order is whatever the algorithm happens to
//! leave, and Insight passes it on. A client that compares answers sees it,
//! so this module repeats the algorithm step for step: introsort with a
//! median-of-three pivot down to runs of sixteen, a heap sort when the
//! recursion runs too deep, and one insertion pass at the end.
//!
//! Checked against the live service: the recorded unspent outputs of two
//! addresses, 360 of them with many shared heights, come out in the recorded
//! order for both orders of the two addresses (`insight/addr.rs` tests). The
//! heap sort is reached only by input built to defeat the pivot choice and
//! is not covered by a recorded answer.

/// A sort key and the position of its entry in the caller's list.
pub(super) type Keyed = (i64, usize);

/// Runs at most this long are left to the final insertion pass.
const SMALL_RUN: usize = 16;

fn less(a: &Keyed, b: &Keyed) -> bool {
  a.0 < b.0
}

/// Sort `items` by key, leaving equal keys in the order the node does.
pub(super) fn std_sort(items: &mut [Keyed]) {
  let len = items.len();
  if len == 0 {
    return;
  }
  // Twice the floor of the binary logarithm of the length.
  let depth = 2 * (usize::BITS - 1 - len.leading_zeros());
  introsort(items, 0, len, depth);
  if len > SMALL_RUN {
    insertion_sort(items, SMALL_RUN);
    for at in SMALL_RUN..len {
      insert_leftwards(items, at);
    }
  } else {
    insertion_sort(items, len);
  }
}

/// Partition `[first, last)` until every run is short, recursing into the
/// right part and looping on the left.
fn introsort(items: &mut [Keyed], first: usize, mut last: usize, mut depth: u32) {
  while last - first > SMALL_RUN {
    if depth == 0 {
      heap_sort(&mut items[first..last]);
      return;
    }
    depth -= 1;
    let middle = first + (last - first) / 2;
    median_to_first(items, first, first + 1, middle, last - 1);
    let cut = partition(items, first + 1, last, first);
    introsort(items, cut, last, depth);
    last = cut;
  }
}

/// Swap the median of the entries at `a`, `b` and `c` into `target`.
fn median_to_first(items: &mut [Keyed], target: usize, a: usize, b: usize, c: usize) {
  let pick = if less(&items[a], &items[b]) {
    if less(&items[b], &items[c]) {
      b
    } else if less(&items[a], &items[c]) {
      c
    } else {
      a
    }
  } else if less(&items[a], &items[c]) {
    a
  } else if less(&items[b], &items[c]) {
    c
  } else {
    b
  };
  items.swap(target, pick);
}

/// Split `[first, last)` around the entry at `pivot`, which sits just before
/// the range. Returns the first position of the right part.
///
/// The scans need no bounds in the original: the pivot is a median of three,
/// so each scan meets an entry that stops it. The bounds here change nothing
/// for such input and keep a mistake from reading outside the range.
fn partition(items: &mut [Keyed], mut first: usize, mut last: usize, pivot: usize) -> usize {
  let end = last;
  loop {
    while first < end && less(&items[first], &items[pivot]) {
      first += 1;
    }
    last -= 1;
    while last > pivot && less(&items[pivot], &items[last]) {
      last -= 1;
    }
    if first >= last {
      return first;
    }
    items.swap(first, last);
    first += 1;
  }
}

/// Insertion sort of the first `end` entries.
fn insertion_sort(items: &mut [Keyed], end: usize) {
  for at in 1..end {
    if less(&items[at], &items[0]) {
      let value = items[at];
      items.copy_within(0..at, 1);
      items[0] = value;
    } else {
      insert_leftwards(items, at);
    }
  }
}

/// Move the entry at `at` left past every entry with a greater key.
fn insert_leftwards(items: &mut [Keyed], mut at: usize) {
  let value = items[at];
  while at > 0 && less(&value, &items[at - 1]) {
    items[at] = items[at - 1];
    at -= 1;
  }
  items[at] = value;
}

/// Heap sort, as the library's partial sort over a whole range does it.
fn heap_sort(items: &mut [Keyed]) {
  let len = items.len();
  if len < 2 {
    return;
  }
  let mut parent = (len - 2) / 2;
  loop {
    let value = items[parent];
    sift(items, parent, len, value);
    if parent == 0 {
      break;
    }
    parent -= 1;
  }
  let mut end = len;
  while end > 1 {
    end -= 1;
    let value = items[end];
    items[end] = items[0];
    sift(items, 0, end, value);
  }
}

/// Place `value` into the heap of the first `len` entries, starting from the
/// hole at `hole`: walk the hole down along the larger children, then walk
/// `value` back up to where it belongs.
fn sift(items: &mut [Keyed], mut hole: usize, len: usize, value: Keyed) {
  let top = hole;
  let mut child = hole;
  while child < (len - 1) / 2 {
    child = 2 * (child + 1);
    if less(&items[child], &items[child - 1]) {
      child -= 1;
    }
    items[hole] = items[child];
    hole = child;
  }
  if len.is_multiple_of(2) && child == (len - 2) / 2 {
    child = 2 * (child + 1);
    items[hole] = items[child - 1];
    hole = child - 1;
  }
  while hole > top {
    let parent = (hole - 1) / 2;
    if !less(&items[parent], &value) {
      break;
    }
    items[hole] = items[parent];
    hole = parent;
  }
  items[hole] = value;
}

#[cfg(test)]
mod tests {
  use super::{heap_sort, std_sort, Keyed};

  /// A fixed pseudo-random sequence of keys with many repeats.
  fn keys(count: usize, spread: i64) -> Vec<Keyed> {
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    (0..count)
      .map(|at| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        ((seed % spread as u64) as i64, at)
      })
      .collect()
  }

  fn assert_sorted(items: &[Keyed], count: usize) {
    assert_eq!(items.len(), count);
    assert!(items.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    let mut seen: Vec<usize> = items.iter().map(|item| item.1).collect();
    seen.sort_unstable();
    assert_eq!(seen, (0..count).collect::<Vec<_>>(), "every entry once");
  }

  #[test]
  fn sorts_by_key_and_keeps_every_entry() {
    for (count, spread) in [
      (0, 1),
      (1, 1),
      (2, 1),
      (16, 4),
      (17, 4),
      (100, 7),
      (1000, 50),
      (5000, 3),
    ] {
      let mut items = keys(count, spread);
      std_sort(&mut items);
      assert_sorted(&items, count);
    }
  }

  #[test]
  fn short_lists_keep_equal_keys_in_their_order() {
    // Up to sixteen entries only the insertion pass runs, and that is stable.
    let mut items: Vec<Keyed> = vec![(5, 0), (3, 1), (5, 2), (3, 3), (1, 4), (5, 5)];
    std_sort(&mut items);
    assert_eq!(items, vec![(1, 4), (3, 1), (3, 3), (5, 0), (5, 2), (5, 5)]);
  }

  #[test]
  fn long_lists_do_not_keep_equal_keys_in_their_order() {
    // The point of the module: a stable sort would be a different answer.
    let mut items = keys(360, 40);
    let mut stable = items.clone();
    stable.sort_by_key(|item| item.0);
    std_sort(&mut items);
    assert_ne!(items, stable);
  }

  #[test]
  fn the_heap_sort_sorts() {
    for (count, spread) in [(2, 2), (3, 2), (17, 5), (64, 9), (501, 40)] {
      let mut items = keys(count, spread);
      heap_sort(&mut items);
      assert_sorted(&items, count);
    }
  }
}
