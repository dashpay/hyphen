//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! From the node's ZMQ topics to socket events.
//!
//! Insight's host listens to three topics and passes each message on once:
//! `rawtx` becomes `tx`, `dashd/rawtransaction` and `dashd/addresstxid`,
//! `rawtxlock` becomes `txlock` and `dashd/transactionlock`, `hashblock`
//! becomes `block` and `dashd/hashblock`. The node publishes `rawtx` for a
//! transaction entering its mempool and again for every transaction of a
//! block it connects, so the host remembers the last few thousand messages
//! and drops repeats. A block's reward transaction is never a repeat: it is
//! announced with every block, just before the block itself.
//!
//! The daemon reads the same topics, except that a connected block reaches
//! it on the `sequence` topic.
//!
//! One thing differs from Insight by necessity. Insight answers every HTTP
//! request by asking the node, which knows a transaction before it announces
//! it. Here the HTTP routes answer from the mempool view and the index,
//! which learn of it a moment later, and of a block up to one ingest poll
//! later. A client that hears `block` and at once asks for the block must
//! find it. So an event is held back until the routes can answer for it,
//! within the limits below, and then sent whether they can or not.

use std::collections::{HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyphen_db::HyDbHash;
use lru::LruCache;
use tokio::sync::broadcast;

use super::SocketHub;
use crate::lifecycle::Lifecycle;
use crate::live::state::LiveState;
use crate::sources::{SequenceEvent, ZmqEvent};
use crate::utils::{self, HashEndian};

/// How many transactions, locks and blocks the host remembers having passed
/// on.
const KNOWN_TRANSACTIONS: usize = 5_000;
const KNOWN_LOCKS: usize = 5_000;
const KNOWN_BLOCKS: usize = 50;

/// How long a mempool transaction waits for the mempool view to hold it.
const MEMPOOL_WAIT: Duration = Duration::from_secs(3);
/// How long a block, and a transaction announced with it, waits for the
/// index. An index that is further behind than this is syncing; nothing it
/// serves is current then, with or without the event.
const BLOCK_WAIT: Duration = Duration::from_secs(30);
/// How long a transaction waits to learn whether it belongs to the mempool
/// or to a block. The node says so within the same burst of messages.
const UNPLACED_WAIT: Duration = Duration::from_secs(2);
/// The most events held at once; older ones go out early past this.
const MAX_HELD: usize = 20_000;
/// How often held events are looked at again.
const TICK: Duration = Duration::from_millis(250);
/// Housekeeping of connections runs on every fourth tick.
const SWEEP_EVERY: u32 = 4;

/// What the feed loop needs besides the events.
#[derive(Debug, Clone)]
pub(crate) struct Feed {
  pub(crate) hub: Arc<SocketHub>,
  pub(crate) db: hyphen_db::HyphenDb,
  pub(crate) live_state: Arc<LiveState>,
  /// The mempool view is kept, so a transaction can wait for it.
  pub(crate) mempool_enabled: bool,
  /// Mirrors `live.enable_islock`: with it off the HTTP routes report no
  /// lock, and the socket announces none.
  pub(crate) islock_enabled: bool,
}

/// Where a transaction was announced from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placed {
  /// Not known yet.
  Nowhere,
  Mempool,
  /// With the block of this hash, in serialized byte order.
  Block([u8; 32]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
  /// `txid` is `None` for bytes that do not decode; they are passed on as
  /// they are and wait for nothing.
  Transaction {
    raw: Vec<u8>,
    txid: Option<[u8; 32]>,
    placed: Placed,
  },
  Lock {
    raw: Vec<u8>,
    txid: Option<[u8; 32]>,
  },
  Block {
    hash: [u8; 32],
  },
}

#[derive(Debug)]
struct Held {
  item: Item,
  since: Instant,
}

/// The events that came in and have not gone out yet, and the memory of
/// what was passed on before.
#[derive(Debug)]
struct Pipeline {
  held: VecDeque<Held>,
  known_transactions: LruCache<[u8; 32], ()>,
  known_locks: LruCache<[u8; 32], ()>,
  known_blocks: LruCache<[u8; 32], ()>,
  /// Mempool admissions whose transaction has not arrived yet.
  admitted: LruCache<[u8; 32], ()>,
  /// Blocks the index is known to hold.
  indexed: HashSet<[u8; 32]>,
  islock_enabled: bool,
  mempool_enabled: bool,
}

fn cache(size: usize) -> LruCache<[u8; 32], ()> {
  LruCache::new(NonZeroUsize::new(size).unwrap_or(NonZeroUsize::MIN))
}

fn digest(bytes: &[u8]) -> [u8; 32] {
  bitcoin_hashes::sha256d::Hash::hash(bytes).to_byte_array()
}

/// `true` when `key` was not in `known` before.
fn first_time(known: &mut LruCache<[u8; 32], ()>, key: [u8; 32]) -> bool {
  if known.get(&key).is_some() {
    return false;
  }
  known.put(key, ());
  true
}

impl Pipeline {
  fn new(mempool_enabled: bool, islock_enabled: bool) -> Self {
    Self {
      held: VecDeque::new(),
      known_transactions: cache(KNOWN_TRANSACTIONS),
      known_locks: cache(KNOWN_LOCKS),
      known_blocks: cache(KNOWN_BLOCKS),
      admitted: cache(KNOWN_TRANSACTIONS),
      indexed: HashSet::new(),
      islock_enabled,
      mempool_enabled,
    }
  }

  fn hold(&mut self, item: Item, now: Instant) {
    self.held.push_back(Held { item, since: now });
  }

  /// Take in one message of the node.
  fn take(&mut self, event: ZmqEvent, now: Instant) {
    match event {
      ZmqEvent::RawTx { tx, .. } => {
        if !first_time(&mut self.known_transactions, digest(&tx)) {
          return;
        }
        let txid = crate::consensus::txid(&tx).ok();
        let placed = match txid {
          Some(txid) if self.admitted.pop(&txid).is_some() => Placed::Mempool,
          _ => Placed::Nowhere,
        };
        self.hold(
          Item::Transaction {
            raw: tx,
            txid,
            placed,
          },
          now,
        );
      }
      ZmqEvent::RawTxLock { tx, .. } if self.islock_enabled => {
        if !first_time(&mut self.known_locks, digest(&tx)) {
          return;
        }
        let txid = crate::consensus::txid(&tx).ok();
        self.hold(Item::Lock { raw: tx, txid }, now);
      }
      ZmqEvent::Sequence {
        event: SequenceEvent::TxAdded { txid, .. },
        ..
      } => {
        let waiting = self.held.iter_mut().find_map(|held| match &mut held.item {
          Item::Transaction {
            txid: Some(held_txid),
            placed,
            ..
          } if *held_txid == txid && *placed == Placed::Nowhere => Some(placed),
          _ => None,
        });
        match waiting {
          Some(placed) => *placed = Placed::Mempool,
          None => {
            self.admitted.put(txid, ());
          }
        }
      }
      ZmqEvent::Sequence {
        event: SequenceEvent::BlockConnected { hash },
        ..
      } => {
        // The node announces a block's transactions just before the block.
        // What is still unplaced then came with it.
        for held in &mut self.held {
          if let Item::Transaction { placed, .. } = &mut held.item {
            if *placed == Placed::Nowhere {
              *placed = Placed::Block(hash);
            }
          }
        }
        if first_time(&mut self.known_blocks, hash) {
          self.hold(Item::Block { hash }, now);
        }
      }
      _ => {}
    }
  }

  /// The blocks that held events wait for and the index is not yet known to
  /// hold.
  fn awaited_blocks(&self) -> Vec<[u8; 32]> {
    let mut hashes = Vec::new();
    for held in &self.held {
      let hash = match &held.item {
        Item::Block { hash } => *hash,
        Item::Transaction {
          placed: Placed::Block(hash),
          ..
        } => *hash,
        _ => continue,
      };
      if !self.indexed.contains(&hash) && !hashes.contains(&hash) {
        hashes.push(hash);
      }
    }
    hashes
  }

  fn note_indexed(&mut self, hash: [u8; 32]) {
    // Bounded by what can be awaited: forget the rest once nothing waits.
    if self.indexed.len() > KNOWN_BLOCKS {
      self.indexed.clear();
    }
    self.indexed.insert(hash);
  }

  /// Take out, in order, every event that may go out now. `pending` says
  /// whether the mempool view holds a transaction.
  fn release(&mut self, now: Instant, pending: impl Fn(&[u8; 32]) -> bool) -> Vec<Item> {
    let overflow = self.held.len().saturating_sub(MAX_HELD);
    let mut out = Vec::new();
    let mut kept = VecDeque::with_capacity(self.held.len());
    // Transactions that stay held in this pass: their locks stay behind them.
    let mut staying: HashSet<[u8; 32]> = HashSet::new();
    for (position, held) in std::mem::take(&mut self.held).into_iter().enumerate() {
      let age = now.saturating_duration_since(held.since);
      let ready = position < overflow
        || match &held.item {
          Item::Transaction { txid: None, .. } | Item::Lock { txid: None, .. } => true,
          Item::Transaction {
            txid: Some(txid),
            placed,
            ..
          } => match placed {
            Placed::Mempool => !self.mempool_enabled || pending(txid) || age >= MEMPOOL_WAIT,
            Placed::Block(hash) => self.indexed.contains(hash) || age >= BLOCK_WAIT,
            Placed::Nowhere => (self.mempool_enabled && pending(txid)) || age >= UNPLACED_WAIT,
          },
          Item::Lock {
            txid: Some(txid), ..
          } => !staying.contains(txid),
          Item::Block { hash } => self.indexed.contains(hash) || age >= BLOCK_WAIT,
        };
      if ready {
        out.push(held.item);
      } else {
        if let Item::Transaction {
          txid: Some(txid), ..
        } = &held.item
        {
          staying.insert(*txid);
        }
        kept.push_back(held);
      }
    }
    self.held = kept;
    out
  }
}

fn send(hub: &SocketHub, item: Item) {
  match item {
    Item::Transaction { raw, .. } => hub.transaction(&raw),
    Item::Lock { raw, .. } => hub.transaction_lock(&raw),
    Item::Block { hash } => hub.block(&utils::view_hex(&hash, HashEndian::Ser)),
  }
}

/// Pass the node's events on to the socket's subscribers, and keep its
/// connections tidy, until shutdown. Every connection is closed on the way
/// out.
pub(crate) async fn fanout_loop(
  mut rx: broadcast::Receiver<ZmqEvent>,
  feed: Feed,
  lifecycle: Arc<Lifecycle>,
) {
  let hub = Arc::clone(&feed.hub);
  hub.resume();
  let mut pipeline = Pipeline::new(feed.mempool_enabled, feed.islock_enabled);
  let pending = |txid: &[u8; 32]| feed.live_state.mempool_tx(txid).is_some();
  let mut shutdown = lifecycle.subscribe();
  let mut tick = tokio::time::interval(TICK);
  tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  let mut ticks = 0u32;
  while lifecycle.running() {
    tokio::select! {
      received = rx.recv() => match received {
        Ok(event) => {
          // With nobody subscribed there is nothing to hold or send; the
          // memory of what was announced is still kept, so that a client
          // that joins later is not told of old transactions as new.
          pipeline.take(event, Instant::now());
          if !hub.has_subscribers() {
            pipeline.held.clear();
          }
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
          tracing::warn!(skipped, "Insight socket feed lagged behind ZMQ source");
        }
        Err(broadcast::error::RecvError::Closed) => break,
      },
      _ = tick.tick() => {
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(SWEEP_EVERY) {
          hub.sweep(Instant::now());
        }
        for hash in pipeline.awaited_blocks() {
          match feed.db.blocks().height_for_hash(HyDbHash(hash)).await {
            Ok(Some(_)) => pipeline.note_indexed(hash),
            Ok(None) => {}
            Err(error) => tracing::debug!(%error, "Insight socket feed could not read the index"),
          }
        }
      }
      _ = shutdown.changed() => break,
    }
    for item in pipeline.release(Instant::now(), pending) {
      send(&hub, item);
    }
  }
  hub.stop();
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use super::{Item, Pipeline, Placed, BLOCK_WAIT, MEMPOOL_WAIT, UNPLACED_WAIT};
  use crate::sources::zmq::test_wire;
  use crate::sources::{SequenceEvent, ZmqEvent};

  fn raw_tx() -> ZmqEvent {
    ZmqEvent::RawTx {
      tx: test_wire::raw_tx(),
      sequence: 1,
    }
  }

  fn lock() -> ZmqEvent {
    ZmqEvent::RawTxLock {
      tx: test_wire::raw_tx(),
      sequence: 2,
    }
  }

  fn txid() -> [u8; 32] {
    crate::consensus::txid(&test_wire::raw_tx()).expect("txid")
  }

  fn added() -> ZmqEvent {
    test_wire::sequence(test_wire::RAW_TX_DISPLAY_TXID, b'A', Some(1), 3)
  }

  fn block(byte: u8) -> ZmqEvent {
    ZmqEvent::Sequence {
      event: SequenceEvent::BlockConnected { hash: [byte; 32] },
      sequence: 4,
    }
  }

  fn kinds(items: &[Item]) -> Vec<&'static str> {
    items
      .iter()
      .map(|item| match item {
        Item::Transaction { .. } => "tx",
        Item::Lock { .. } => "lock",
        Item::Block { .. } => "block",
      })
      .collect()
  }

  const NOT_PENDING: fn(&[u8; 32]) -> bool = |_| false;
  const PENDING: fn(&[u8; 32]) -> bool = |_| true;

  #[test]
  fn a_mempool_transaction_goes_out_once_the_mempool_view_holds_it() {
    for raw_first in [true, false] {
      let mut pipeline = Pipeline::new(true, true);
      let now = Instant::now();
      if raw_first {
        pipeline.take(raw_tx(), now);
        pipeline.take(added(), now);
      } else {
        pipeline.take(added(), now);
        pipeline.take(raw_tx(), now);
      }
      assert!(pipeline.release(now, NOT_PENDING).is_empty());
      assert_eq!(kinds(&pipeline.release(now, PENDING)), ["tx"]);
      assert!(pipeline.release(now, PENDING).is_empty());
    }
  }

  #[test]
  fn a_mempool_transaction_goes_out_after_the_wait_whatever_the_view_says() {
    let mut pipeline = Pipeline::new(true, true);
    let now = Instant::now();
    pipeline.take(raw_tx(), now);
    pipeline.take(added(), now);
    let almost = now + MEMPOOL_WAIT - Duration::from_millis(1);
    assert!(pipeline.release(almost, NOT_PENDING).is_empty());
    assert_eq!(
      kinds(&pipeline.release(now + MEMPOOL_WAIT, NOT_PENDING)),
      ["tx"]
    );
  }

  #[test]
  fn without_a_mempool_view_an_admitted_transaction_goes_out_at_once() {
    let mut pipeline = Pipeline::new(false, true);
    let now = Instant::now();
    pipeline.take(raw_tx(), now);
    assert!(pipeline.release(now, NOT_PENDING).is_empty());
    pipeline.take(added(), now);
    assert_eq!(kinds(&pipeline.release(now, NOT_PENDING)), ["tx"]);
  }

  #[test]
  fn a_repeated_message_is_passed_on_once() {
    let mut pipeline = Pipeline::new(false, true);
    let now = Instant::now();
    for _ in 0..3 {
      pipeline.take(raw_tx(), now);
      pipeline.take(lock(), now);
      pipeline.take(block(7), now);
    }
    let late = now + BLOCK_WAIT;
    assert_eq!(
      kinds(&pipeline.release(late, NOT_PENDING)),
      ["tx", "lock", "block"]
    );
    pipeline.take(raw_tx(), late);
    pipeline.take(block(7), late);
    assert!(pipeline.release(late + BLOCK_WAIT, NOT_PENDING).is_empty());
  }

  #[test]
  fn a_block_and_its_transactions_wait_for_the_index() {
    let mut pipeline = Pipeline::new(true, true);
    let now = Instant::now();
    // The reward transaction, then the block that holds it.
    pipeline.take(raw_tx(), now);
    pipeline.take(block(7), now);
    assert_eq!(
      pipeline.held[0].item,
      Item::Transaction {
        raw: test_wire::raw_tx(),
        txid: Some(txid()),
        placed: Placed::Block([7; 32]),
      }
    );
    assert_eq!(pipeline.awaited_blocks(), [[7; 32]]);
    // Not even the wait of an unplaced transaction lets it go early.
    assert!(pipeline
      .release(now + UNPLACED_WAIT, NOT_PENDING)
      .is_empty());

    pipeline.note_indexed([7; 32]);
    assert!(pipeline.awaited_blocks().is_empty());
    assert_eq!(
      kinds(&pipeline.release(now + UNPLACED_WAIT, NOT_PENDING)),
      ["tx", "block"]
    );
  }

  #[test]
  fn an_index_that_stays_behind_does_not_hold_a_block_forever() {
    let mut pipeline = Pipeline::new(true, true);
    let now = Instant::now();
    pipeline.take(raw_tx(), now);
    pipeline.take(block(7), now);
    let almost = now + BLOCK_WAIT - Duration::from_millis(1);
    assert!(pipeline.release(almost, NOT_PENDING).is_empty());
    assert_eq!(
      kinds(&pipeline.release(now + BLOCK_WAIT, NOT_PENDING)),
      ["tx", "block"]
    );
  }

  #[test]
  fn a_lock_never_overtakes_its_transaction() {
    let mut pipeline = Pipeline::new(true, true);
    let now = Instant::now();
    pipeline.take(raw_tx(), now);
    pipeline.take(added(), now);
    pipeline.take(lock(), now);
    assert!(pipeline.release(now, NOT_PENDING).is_empty());
    assert_eq!(kinds(&pipeline.release(now, PENDING)), ["tx", "lock"]);

    // A lock whose transaction went out long ago waits for nothing.
    let mut pipeline = Pipeline::new(true, true);
    pipeline.take(lock(), now);
    assert_eq!(kinds(&pipeline.release(now, NOT_PENDING)), ["lock"]);
  }

  #[test]
  fn locks_are_dropped_when_the_islock_capability_is_off() {
    let mut pipeline = Pipeline::new(true, false);
    let now = Instant::now();
    pipeline.take(lock(), now);
    assert!(pipeline.held.is_empty());
  }

  #[test]
  fn a_transaction_nobody_places_goes_out_after_a_short_wait() {
    let mut pipeline = Pipeline::new(false, true);
    let now = Instant::now();
    pipeline.take(raw_tx(), now);
    assert!(pipeline.release(now, NOT_PENDING).is_empty());
    assert_eq!(
      kinds(&pipeline.release(now + UNPLACED_WAIT, NOT_PENDING)),
      ["tx"]
    );
  }

  #[test]
  fn bytes_that_do_not_decode_are_passed_on_at_once() {
    let mut pipeline = Pipeline::new(true, true);
    let now = Instant::now();
    pipeline.take(
      ZmqEvent::RawTx {
        tx: vec![0xff; 4],
        sequence: 1,
      },
      now,
    );
    assert_eq!(kinds(&pipeline.release(now, NOT_PENDING)), ["tx"]);
  }
}
