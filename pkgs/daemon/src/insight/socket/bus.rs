//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Who hears what: the subscription tables behind `subscribe` and
//! `unsubscribe`, and the packets each event becomes.
//!
//! Insight's host keeps one bus per connection and one list of buses per
//! event. The names a client may subscribe to are the ones its two services
//! publish:
//!
//! - `inv`, Insight's own room, which carries `tx`, `txlock` and `block`;
//! - `dashd/rawtransaction`, `dashd/transactionlock` and `dashd/hashblock`,
//!   the node service's, each carrying an event of its own name;
//! - `dashd/addresstxid`, subscribed with a list of addresses.
//!
//! Subscribing to `inv` or to an address twice changes nothing. Subscribing
//! to one of the other three twice delivers each event twice, and one
//! `unsubscribe` takes one of them away again: the host's list has no check
//! for a bus that is already in it. That is kept, up to [`MAX_REPEATS`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Serialize;

use super::announce::{AddressVersions, Announcement};
use super::session::Session;

/// How often one connection can be subscribed to the same node event. The
/// host has no limit; without one here a client could have every event sent
/// to it any number of times.
pub(super) const MAX_REPEATS: u8 = 16;
/// How many addresses one connection can subscribe to. The host has no
/// limit.
pub(super) const MAX_ADDRESSES: usize = 50_000;

/// The names a client can pass to `subscribe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Topic {
  Inv,
  RawTransaction,
  TransactionLock,
  HashBlock,
  AddressTxid,
}

impl Topic {
  /// The topic of a room name. Names are compared exactly; any other is no
  /// room, and subscribing to it does nothing.
  pub(super) fn named(name: &str) -> Option<Self> {
    Some(match name {
      "inv" => Self::Inv,
      "dashd/rawtransaction" => Self::RawTransaction,
      "dashd/transactionlock" => Self::TransactionLock,
      "dashd/hashblock" => Self::HashBlock,
      "dashd/addresstxid" => Self::AddressTxid,
      _ => return None,
    })
  }
}

#[derive(Debug)]
struct Subscriber {
  session: Arc<Session>,
  inv: bool,
  raw_transaction: u8,
  transaction_lock: u8,
  hash_block: u8,
  addresses: HashSet<String>,
}

impl Subscriber {
  fn new(session: Arc<Session>) -> Self {
    Self {
      session,
      inv: false,
      raw_transaction: 0,
      transaction_lock: 0,
      hash_block: 0,
      addresses: HashSet::new(),
    }
  }

  fn is_idle(&self) -> bool {
    !self.inv
      && self.raw_transaction == 0
      && self.transaction_lock == 0
      && self.hash_block == 0
      && self.addresses.is_empty()
  }
}

/// Every connection's subscriptions.
#[derive(Debug, Default)]
pub(super) struct Tables {
  subscribers: HashMap<String, Subscriber>,
  by_address: HashMap<String, Vec<Arc<Session>>>,
}

/// Whether `text` is an address of this network, as the library's
/// `Address.isValid` decides for a string. Only the exact canonical text is
/// kept: the library would accept one with spaces around it, but files it
/// under that spelling, which no transaction ever matches.
pub(super) fn is_address(text: &str, versions: AddressVersions) -> bool {
  base58ck::decode_check(text).is_ok_and(|payload| {
    payload.len() == 21 && (payload[0] == versions.p2pkh || payload[0] == versions.p2sh)
  })
}

impl Tables {
  fn entry(&mut self, session: &Arc<Session>) -> &mut Subscriber {
    self
      .subscribers
      .entry(session.sid.clone())
      .or_insert_with(|| Subscriber::new(Arc::clone(session)))
  }

  /// Subscribe a connection to a topic that takes no parameters.
  pub(super) fn subscribe(&mut self, session: &Arc<Session>, topic: Topic) {
    let subscriber = self.entry(session);
    let bump = |count: &mut u8| *count = count.saturating_add(1).min(MAX_REPEATS);
    match topic {
      Topic::Inv => subscriber.inv = true,
      Topic::RawTransaction => bump(&mut subscriber.raw_transaction),
      Topic::TransactionLock => bump(&mut subscriber.transaction_lock),
      Topic::HashBlock => bump(&mut subscriber.hash_block),
      Topic::AddressTxid => {}
    }
  }

  /// Undo one `subscribe` to a topic that takes no parameters.
  pub(super) fn unsubscribe(&mut self, session: &Arc<Session>, topic: Topic) {
    let Some(subscriber) = self.subscribers.get_mut(&session.sid) else {
      return;
    };
    match topic {
      Topic::Inv => subscriber.inv = false,
      Topic::RawTransaction => {
        subscriber.raw_transaction = subscriber.raw_transaction.saturating_sub(1);
      }
      Topic::TransactionLock => {
        subscriber.transaction_lock = subscriber.transaction_lock.saturating_sub(1);
      }
      Topic::HashBlock => subscriber.hash_block = subscriber.hash_block.saturating_sub(1),
      Topic::AddressTxid => {}
    }
    self.forget_if_idle(&session.sid);
  }

  /// Subscribe a connection to addresses. The caller has checked them.
  pub(super) fn subscribe_addresses<'a>(
    &mut self,
    session: &Arc<Session>,
    addresses: impl IntoIterator<Item = &'a str>,
  ) {
    for address in addresses {
      let subscriber = self.entry(session);
      if subscriber.addresses.len() >= MAX_ADDRESSES
        || !subscriber.addresses.insert(address.to_owned())
      {
        continue;
      }
      self
        .by_address
        .entry(address.to_owned())
        .or_default()
        .push(Arc::clone(session));
    }
    self.forget_if_idle(&session.sid);
  }

  /// Unsubscribe a connection from the named addresses.
  pub(super) fn unsubscribe_addresses<'a>(
    &mut self,
    session: &Arc<Session>,
    addresses: impl IntoIterator<Item = &'a str>,
  ) {
    for address in addresses {
      let known = self
        .subscribers
        .get_mut(&session.sid)
        .is_some_and(|subscriber| subscriber.addresses.remove(address));
      if known {
        self.detach(address, &session.sid);
      }
    }
    self.forget_if_idle(&session.sid);
  }

  /// Unsubscribe a connection from every address it has.
  pub(super) fn unsubscribe_all_addresses(&mut self, session: &Arc<Session>) {
    let addresses = self
      .subscribers
      .get_mut(&session.sid)
      .map(|subscriber| std::mem::take(&mut subscriber.addresses))
      .unwrap_or_default();
    for address in &addresses {
      self.detach(address, &session.sid);
    }
    self.forget_if_idle(&session.sid);
  }

  /// Drop everything a connection is subscribed to: what the host does when
  /// a socket disconnects.
  pub(super) fn leave(&mut self, sid: &str) {
    if let Some(subscriber) = self.subscribers.remove(sid) {
      for address in &subscriber.addresses {
        self.detach(address, sid);
      }
    }
  }

  fn detach(&mut self, address: &str, sid: &str) {
    if let Some(sessions) = self.by_address.get_mut(address) {
      sessions.retain(|session| session.sid != sid);
      if sessions.is_empty() {
        self.by_address.remove(address);
      }
    }
  }

  fn forget_if_idle(&mut self, sid: &str) {
    if self.subscribers.get(sid).is_some_and(Subscriber::is_idle) {
      self.subscribers.remove(sid);
    }
  }

  /// Tell subscribers about a transaction the node announced. `announced`
  /// is `None` for bytes Insight's library would not read; those still go
  /// out raw. Returns the sessions that could not take more.
  pub(super) fn transaction(
    &self,
    raw_hex: &str,
    announced: Option<&Announcement>,
  ) -> Vec<Arc<Session>> {
    let mut full = Vec::new();
    // The order of the host: its own room first, then the raw bytes, then
    // the addresses.
    if let Some(announced) = announced {
      let packet = event_raw("tx", &announced.tx);
      self.each(&mut full, &packet, |subscriber| u8::from(subscriber.inv));
    }
    let packet = event("dashd/rawtransaction", &raw_hex);
    self.each(&mut full, &packet, |subscriber| subscriber.raw_transaction);
    if let Some(announced) = announced {
      for address in &announced.addresses {
        let Some(sessions) = self.by_address.get(address) else {
          continue;
        };
        let packet = event(
          "dashd/addresstxid",
          &AddressTxid {
            address,
            txid: &announced.txid,
          },
        );
        for session in sessions {
          deliver(&mut full, session, &packet);
        }
      }
    }
    full
  }

  /// Tell subscribers that a transaction was locked by InstantSend.
  pub(super) fn transaction_lock(
    &self,
    raw_hex: &str,
    announced: Option<&Announcement>,
  ) -> Vec<Arc<Session>> {
    let mut full = Vec::new();
    if let Some(announced) = announced {
      let packet = event_raw("txlock", &announced.txlock);
      self.each(&mut full, &packet, |subscriber| u8::from(subscriber.inv));
    }
    let packet = event("dashd/transactionlock", &raw_hex);
    self.each(&mut full, &packet, |subscriber| subscriber.transaction_lock);
    full
  }

  /// Tell subscribers about a new block, by its hash as it is displayed.
  pub(super) fn block(&self, hash: &str) -> Vec<Arc<Session>> {
    let mut full = Vec::new();
    let packet = event("block", &hash);
    self.each(&mut full, &packet, |subscriber| u8::from(subscriber.inv));
    let packet = event("dashd/hashblock", &hash);
    self.each(&mut full, &packet, |subscriber| subscriber.hash_block);
    full
  }

  /// Queue `packet` for every subscriber, as often as `times` says.
  fn each(
    &self,
    full: &mut Vec<Arc<Session>>,
    packet: &Arc<str>,
    times: impl Fn(&Subscriber) -> u8,
  ) {
    for subscriber in self.subscribers.values() {
      for _ in 0..times(subscriber) {
        deliver(full, &subscriber.session, packet);
      }
    }
  }

  /// Whether any connection is subscribed to anything.
  pub(super) fn has_subscribers(&self) -> bool {
    !self.subscribers.is_empty()
  }

  #[cfg(test)]
  pub(super) fn is_empty(&self) -> bool {
    self.subscribers.is_empty() && self.by_address.is_empty()
  }
}

fn deliver(full: &mut Vec<Arc<Session>>, session: &Arc<Session>, packet: &Arc<str>) {
  if !session.push(Arc::clone(packet)) && !full.iter().any(|known| Arc::ptr_eq(known, session)) {
    full.push(Arc::clone(session));
  }
}

#[derive(Debug, Serialize)]
struct AddressTxid<'a> {
  address: &'a str,
  txid: &'a str,
}

/// The engine.io packet of one socket.io event with one argument: `4` for a
/// message, `2` for an event, then the name and the argument as an array.
fn event<T: Serialize>(name: &str, argument: &T) -> Arc<str> {
  let argument = serde_json::to_string(argument).unwrap_or_else(|_| "null".to_owned());
  event_raw(name, &argument)
}

/// The same for an argument that is JSON text already.
fn event_raw(name: &str, argument: &str) -> Arc<str> {
  Arc::from(format!(r#"42["{name}",{argument}]"#))
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::super::announce::tests::MAINNET;
  use super::super::announce::Announcement;
  use super::super::session::{Session, Transport};
  use super::{is_address, Tables, Topic, MAX_REPEATS};

  fn session(sid: &str) -> Arc<Session> {
    Arc::new(Session::new(
      sid.to_owned(),
      Transport::Polling { jsonp: None },
    ))
  }

  fn waiting(session: &Session) -> Vec<String> {
    session
      .lock()
      .drain()
      .iter()
      .map(|packet| packet.to_string())
      .collect()
  }

  const ADDRESS: &str = "XyL7sVa4t5cJhmddeWmkVmttT4fr636e6x";
  const OTHER: &str = "XnkkX1S7gdUUULfGgMRr3NzYoyzYVLav61";

  fn announced() -> Announcement {
    Announcement {
      txid: "aa11".to_owned(),
      tx: r#"{"txid":"aa11","valueOut":1.5,"vout":[],"isRBF":false,"txlock":false}"#.to_owned(),
      txlock: r#"{"txid":"aa11","valueOut":1.5,"vout":[],"isRBF":false,"txlock":true}"#.to_owned(),
      addresses: vec![ADDRESS.to_owned(), OTHER.to_owned()],
    }
  }

  #[test]
  fn room_names_are_exact() {
    assert_eq!(Topic::named("inv"), Some(Topic::Inv));
    assert_eq!(Topic::named("dashd/addresstxid"), Some(Topic::AddressTxid));
    // The room the Insight UI still asks for, which no service publishes.
    assert_eq!(Topic::named("sync"), None);
    assert_eq!(Topic::named("Inv"), None);
    assert_eq!(Topic::named("inv "), None);
    assert_eq!(Topic::named("tx"), None);
  }

  #[test]
  fn the_inv_room_carries_tx_txlock_and_block() {
    let mut tables = Tables::default();
    let member = session("a");
    let outsider = session("b");
    tables.subscribe(&member, Topic::Inv);
    tables.subscribe(&member, Topic::Inv);
    tables.subscribe(&outsider, Topic::HashBlock);

    assert!(tables.transaction("0100", Some(&announced())).is_empty());
    assert!(tables
      .transaction_lock("0100", Some(&announced()))
      .is_empty());
    assert!(tables.block("00ab").is_empty());
    // The frames are the ones the reference server wrote for these events.
    assert_eq!(
      waiting(&member),
      [
        r#"42["tx",{"txid":"aa11","valueOut":1.5,"vout":[],"isRBF":false,"txlock":false}]"#,
        r#"42["txlock",{"txid":"aa11","valueOut":1.5,"vout":[],"isRBF":false,"txlock":true}]"#,
        r#"42["block","00ab"]"#,
      ]
    );
    assert_eq!(waiting(&outsider), [r#"42["dashd/hashblock","00ab"]"#]);

    tables.unsubscribe(&member, Topic::Inv);
    tables.transaction("0100", Some(&announced()));
    assert!(waiting(&member).is_empty());
  }

  #[test]
  fn node_events_repeat_once_per_subscription() {
    let mut tables = Tables::default();
    let client = session("a");
    tables.subscribe(&client, Topic::RawTransaction);
    tables.subscribe(&client, Topic::RawTransaction);
    tables.transaction("0100", Some(&announced()));
    assert_eq!(
      waiting(&client),
      [
        r#"42["dashd/rawtransaction","0100"]"#,
        r#"42["dashd/rawtransaction","0100"]"#
      ]
    );
    tables.unsubscribe(&client, Topic::RawTransaction);
    tables.transaction("0100", None);
    assert_eq!(waiting(&client), [r#"42["dashd/rawtransaction","0100"]"#]);
    tables.unsubscribe(&client, Topic::RawTransaction);
    tables.unsubscribe(&client, Topic::RawTransaction);
    tables.transaction("0100", None);
    assert!(waiting(&client).is_empty());
    assert!(tables.is_empty());

    for _ in 0..100 {
      tables.subscribe(&client, Topic::TransactionLock);
    }
    tables.transaction_lock("0100", None);
    assert_eq!(waiting(&client).len(), usize::from(MAX_REPEATS));
  }

  #[test]
  fn a_connection_hears_its_events_in_the_hosts_order() {
    let mut tables = Tables::default();
    let client = session("a");
    tables.subscribe_addresses(&client, [OTHER, ADDRESS, ADDRESS]);
    tables.subscribe(&client, Topic::RawTransaction);
    tables.subscribe(&client, Topic::Inv);
    tables.transaction("0100", Some(&announced()));
    assert_eq!(
      waiting(&client),
      [
        r#"42["tx",{"txid":"aa11","valueOut":1.5,"vout":[],"isRBF":false,"txlock":false}]"#
          .to_owned(),
        r#"42["dashd/rawtransaction","0100"]"#.to_owned(),
        // One per address, in the transaction's order of addresses.
        format!(r#"42["dashd/addresstxid",{{"address":"{ADDRESS}","txid":"aa11"}}]"#),
        format!(r#"42["dashd/addresstxid",{{"address":"{OTHER}","txid":"aa11"}}]"#),
      ]
    );
  }

  #[test]
  fn bytes_insight_cannot_read_go_out_raw_only() {
    let mut tables = Tables::default();
    let client = session("a");
    tables.subscribe(&client, Topic::Inv);
    tables.subscribe(&client, Topic::RawTransaction);
    tables.subscribe(&client, Topic::TransactionLock);
    tables.transaction("ff", None);
    tables.transaction_lock("ff", None);
    assert_eq!(
      waiting(&client),
      [
        r#"42["dashd/rawtransaction","ff"]"#,
        r#"42["dashd/transactionlock","ff"]"#
      ]
    );
  }

  #[test]
  fn addresses_can_be_dropped_one_by_one_or_all_at_once() {
    let mut tables = Tables::default();
    let client = session("a");
    let other = session("b");
    tables.subscribe_addresses(&client, [ADDRESS, OTHER]);
    tables.subscribe_addresses(&other, [ADDRESS]);
    tables.unsubscribe_addresses(&client, [ADDRESS, "never subscribed"]);
    tables.transaction("0100", Some(&announced()));
    assert_eq!(waiting(&client).len(), 1);
    assert_eq!(waiting(&other).len(), 1);

    tables.unsubscribe_all_addresses(&client);
    tables.transaction("0100", Some(&announced()));
    assert!(waiting(&client).is_empty());
    assert_eq!(waiting(&other).len(), 1);

    tables.leave("b");
    assert!(tables.is_empty());
  }

  #[test]
  fn leaving_drops_every_subscription() {
    let mut tables = Tables::default();
    let client = session("a");
    tables.subscribe(&client, Topic::Inv);
    tables.subscribe(&client, Topic::HashBlock);
    tables.subscribe_addresses(&client, [ADDRESS]);
    tables.leave("a");
    assert!(tables.is_empty());
    tables.block("00ab");
    tables.transaction("0100", Some(&announced()));
    assert!(waiting(&client).is_empty());
  }

  #[test]
  fn a_session_that_cannot_take_more_is_reported_once() {
    let mut tables = Tables::default();
    let client = session("a");
    tables.subscribe(&client, Topic::RawTransaction);
    tables.subscribe(&client, Topic::RawTransaction);
    // Three megabytes a packet: two fit under the bound, a third does not.
    let huge = "ab".repeat(1_500_000);
    assert!(tables.transaction(&huge, None).is_empty());
    let full = tables.transaction(&huge, None);
    assert_eq!(full.len(), 1);
    assert!(Arc::ptr_eq(&full[0], &client));
  }

  #[test]
  fn only_addresses_of_the_network_count() {
    assert!(is_address(ADDRESS, MAINNET));
    assert!(is_address("7WD3kgabJQ8VjXgg1htoEQJ1CWEfdQZF4e", MAINNET));
    // A testnet address, a bad checksum, a padded one, and no address.
    assert!(!is_address("yLnHpSGCbFxLVxrbVPMNXsCkzw4SBXvn2e", MAINNET));
    assert!(!is_address("XyL7sVa4t5cJhmddeWmkVmttT4fr636e6y", MAINNET));
    assert!(!is_address(" XyL7sVa4t5cJhmddeWmkVmttT4fr636e6x", MAINNET));
    assert!(!is_address("", MAINNET));
    assert!(!is_address("inv", MAINNET));
  }
}
