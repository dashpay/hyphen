//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's socket.io endpoint, served at `/socket.io/`.
//!
//! Insight runs inside a host that puts socket.io 2 on the same port as the
//! HTTP routes, at the root of the site. The Insight UI and other clients
//! load the client script from it, connect, subscribe to rooms and are told
//! of transactions and blocks as the node announces them. This module speaks
//! that protocol, so an unmodified `socket.io-client` 2.x keeps working when
//! the host behind the name becomes this daemon:
//!
//! - [`wire`] holds the two text formats, engine.io protocol 3 and the
//!   socket.io protocol 4 inside it;
//! - [`session`] is one connection, [`transport`] the HTTP and websocket
//!   requests that carry it;
//! - [`bus`] keeps who subscribed to what, [`announce`] reads a transaction
//!   the way Insight's library does, [`feed`] turns the node's ZMQ messages
//!   into events;
//! - [`rpc`] answers the `message` event, a remote call into the host;
//! - [`client`] serves the client script the host serves.
//!
//! Everything a client can observe was taken from the live service
//! (socket.io 2.5.0, engine.io 3.6) or, where probing it was not safe, from
//! the same release of the server library run locally and from the sources
//! of the host. `contrib/doc/insight-api.md` says which is which.
//!
//! The implementation is written out here rather than taken from a crate
//! because the point is to send the bytes the original sends: the fields of
//! the handshake, the session cookie, the CORS headers, the error bodies.

mod announce;
mod bus;
mod client;
mod feed;
#[cfg(test)]
mod harness;
#[cfg(test)]
mod http_tests;
mod rpc;
mod session;
mod transport;
mod wire;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use axum::routing::any;
use axum::Router;
use serde_json::Value;

pub(crate) use announce::AddressVersions;
pub(crate) use feed::{fanout_loop, Feed};

use self::bus::{Tables, Topic};
use self::session::{Ended, PendingBinary, Phase, Session, Transport};
use self::wire::{EnginePacket, EngineType, SocketPacket};
use crate::insight::num::js_number;
use crate::rest::AppState;

/// The path socket.io is attached at. Everything below it is the endpoint's.
pub(crate) const ROUTE_PREFIX: &str = "/socket.io/";

/// The most connections kept at once. The reference server has no bound;
/// this one keeps a flood of handshakes from growing without end. A
/// handshake past it is answered `503`.
const MAX_SESSIONS: usize = 50_000;

/// Routes for the socket.io endpoint. They are merged at the root of the
/// site, beside `/api/v1` and `/insight-api`.
pub(crate) fn router(state: AppState) -> Router {
  Router::new()
    .route(ROUTE_PREFIX, any(transport::endpoint))
    .route("/socket.io/{*rest}", any(transport::endpoint))
    .with_state(state)
}

/// Everything the endpoint's requests share: the open connections and their
/// subscriptions.
#[derive(Debug)]
pub(crate) struct SocketHub {
  sessions: Mutex<HashMap<String, Arc<Session>>>,
  tables: Mutex<Tables>,
  /// Counts handshakes; its low three bytes end every session id.
  sequence: AtomicU32,
  versions: AddressVersions,
  /// Set while the daemon shuts down: no new connections.
  stopped: AtomicBool,
}

impl SocketHub {
  /// An endpoint for a network with these address versions.
  pub(crate) fn new(versions: AddressVersions) -> Self {
    Self {
      sessions: Mutex::new(HashMap::new()),
      tables: Mutex::new(Tables::default()),
      sequence: AtomicU32::new(0),
      versions,
      stopped: AtomicBool::new(false),
    }
  }

  fn sessions(&self) -> MutexGuard<'_, HashMap<String, Arc<Session>>> {
    self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
  }

  fn tables(&self) -> MutexGuard<'_, Tables> {
    self.tables.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// A session id as the reference server makes them: twelve random bytes
  /// and a three-byte counter, in the URL-safe base64 alphabet.
  fn new_sid(&self) -> Option<String> {
    let mut bytes = [0u8; 15];
    getrandom::fill(&mut bytes[..12]).ok()?;
    let count = self.sequence.fetch_add(1, Ordering::Relaxed);
    bytes[12..].copy_from_slice(&count.to_be_bytes()[1..]);
    Some(base64_url(&bytes))
  }

  /// Open a session. `None` when the endpoint takes no more.
  fn open(&self, transport: Transport) -> Option<Arc<Session>> {
    if self.stopped.load(Ordering::Relaxed) {
      return None;
    }
    let sid = self.new_sid()?;
    let session = Arc::new(Session::new(sid.clone(), transport));
    let mut sessions = self.sessions();
    if sessions.len() >= MAX_SESSIONS || sessions.contains_key(&sid) {
      return None;
    }
    sessions.insert(sid, Arc::clone(&session));
    Some(session)
  }

  fn find(&self, sid: &str) -> Option<Arc<Session>> {
    self.sessions().get(sid).cloned()
  }

  /// End a session and forget it. Whatever waits on it is told.
  fn end(&self, session: &Arc<Session>, how: Ended) {
    {
      let mut inner = session.lock();
      if matches!(inner.phase, Phase::Closed(_)) {
        return;
      }
      inner.phase = Phase::Closed(how);
      inner.discard_waiting();
      inner.binary = None;
    }
    session.rouse();
    self.forget(session);
  }

  /// Drop a finished session from the tables.
  fn forget(&self, session: &Arc<Session>) {
    self.tables().leave(&session.sid);
    self.sessions().remove(&session.sid);
  }

  /// Close a session from the socket.io side, as the reference server does
  /// for a client whose packets it cannot read. Over polling the close has
  /// to be carried by a poll; with none waiting, the session lingers until
  /// the next one or the close timeout.
  fn close_from_above(&self, session: &Arc<Session>) {
    let at_once = {
      let mut inner = session.lock();
      if inner.phase != Phase::Open {
        return;
      }
      let at_once = inner.transport == Transport::WebSocket || inner.polling;
      if !at_once {
        inner.phase = Phase::Closing {
          since: Instant::now(),
        };
        inner.binary = None;
      }
      at_once
    };
    if at_once {
      self.end(session, Ended::ByServer);
    } else {
      self.tables().leave(&session.sid);
    }
  }

  /// End the sessions that went quiet. Called about once a second.
  pub(crate) fn sweep(&self, now: Instant) {
    let overdue: Vec<Arc<Session>> = self
      .sessions()
      .values()
      .filter(|session| session.overdue(now))
      .cloned()
      .collect();
    for session in overdue {
      self.end(&session, Ended::ByServer);
    }
  }

  /// Take connections again after a restart of the feed.
  pub(crate) fn resume(&self) {
    self.stopped.store(false, Ordering::Relaxed);
  }

  /// Close every connection and take no new ones: the daemon is going down,
  /// and a held poll or an open websocket would keep its listener waiting.
  pub(crate) fn stop(&self) {
    self.stopped.store(true, Ordering::Relaxed);
    let all: Vec<Arc<Session>> = self.sessions().values().cloned().collect();
    for session in all {
      self.end(&session, Ended::ByServer);
    }
  }

  /// Whether any connection is subscribed to anything.
  pub(crate) fn has_subscribers(&self) -> bool {
    self.tables().has_subscribers()
  }

  fn end_all(&self, sessions: Vec<Arc<Session>>) {
    for session in sessions {
      tracing::debug!(sid = %session.sid, "Insight socket client stopped reading; closing it");
      self.end(&session, Ended::ByServer);
    }
  }

  /// Announce a transaction the node published on `rawtx`.
  pub(crate) fn transaction(&self, raw: &[u8]) {
    if !self.has_subscribers() {
      return;
    }
    let announced = announce::announce(raw, self.versions);
    let full = self
      .tables()
      .transaction(&hex::encode(raw), announced.as_ref());
    self.end_all(full);
  }

  /// Announce a transaction the node published on `rawtxlock`.
  pub(crate) fn transaction_lock(&self, raw: &[u8]) {
    if !self.has_subscribers() {
      return;
    }
    let announced = announce::announce(raw, self.versions);
    let full = self
      .tables()
      .transaction_lock(&hex::encode(raw), announced.as_ref());
    self.end_all(full);
  }

  /// Announce a block by its hash as it is displayed.
  pub(crate) fn block(&self, hash: &str) {
    let full = self.tables().block(hash);
    self.end_all(full);
  }

  /// Queue a packet for one session, ending it if it cannot take more.
  fn push(&self, session: &Arc<Session>, packet: Arc<str>) {
    if !session.push(packet) {
      self.end(session, Ended::ByServer);
    }
  }

  /// Handle one engine.io packet that arrived on a session's transport.
  async fn receive(&self, state: &AppState, session: &Arc<Session>, packet: EnginePacket) {
    if session.lock().phase != Phase::Open {
      return;
    }
    // Any packet shows the client is alive.
    session.heard();
    match packet {
      EnginePacket::Text {
        kind: EngineType::Ping,
        ..
      } => self.push(session, Arc::from("3")),
      EnginePacket::Text {
        kind: EngineType::Message,
        data,
      } => self.message(state, session, &data).await,
      EnginePacket::Binary {
        kind: Some(EngineType::Message),
      } => self.attachment(state, session).await,
      _ => {}
    }
  }

  /// Handle the data of one `message` packet: a socket.io packet.
  async fn message(&self, state: &AppState, session: &Arc<Session>, data: &str) {
    // A message with nothing in it, or text in the middle of a binary event:
    // the reference decoder throws, and the server closes the connection.
    if data.is_empty() || session.lock().binary.is_some() {
      return self.close_from_above(session);
    }
    let packet = match wire::decode_socket(data) {
      Ok(packet) => packet,
      Err(rejected) => {
        tracing::debug!(sid = %session.sid, reason = rejected.0, "closing Insight socket client");
        return self.close_from_above(session);
      }
    };
    match packet {
      SocketPacket::Connect { nsp } => {
        // Only the root namespace exists. A query string is not part of
        // the name.
        let name = nsp.split(['?', '#']).next().unwrap_or_default();
        if name == "/" {
          session.lock().joined = true;
        } else {
          self.push(
            session,
            Arc::from(format!(r#"44{name},"Invalid namespace""#)),
          );
        }
      }
      SocketPacket::Disconnect { nsp } if nsp == "/" => {
        let was_joined = std::mem::take(&mut session.lock().joined);
        if was_joined {
          self.tables().leave(&session.sid);
        }
      }
      SocketPacket::Event { nsp, id, args } if nsp == "/" => {
        self.event(state, session, id, args).await;
      }
      SocketPacket::Binary {
        nsp,
        id,
        attachments,
        event,
      } => {
        session.lock().binary = Some(PendingBinary {
          due: attachments,
          id,
          event: event.filter(|_| nsp == "/"),
        });
      }
      _ => {}
    }
  }

  /// Count one binary attachment; the event it completes is handled with
  /// its placeholders left in place, since no event here takes bytes.
  async fn attachment(&self, state: &AppState, session: &Arc<Session>) {
    let counted = {
      let mut inner = session.lock();
      match inner.binary.as_mut() {
        None => None,
        Some(pending) => {
          pending.due = pending.due.saturating_sub(1);
          let complete = pending.due == 0;
          Some(if complete { inner.binary.take() } else { None })
        }
      }
    };
    // Bytes that belong to no event: the reference decoder throws.
    let Some(complete) = counted else {
      return self.close_from_above(session);
    };
    if let Some(PendingBinary {
      id,
      event: Some(args),
      ..
    }) = complete
    {
      self.event(state, session, id, args).await;
    }
  }

  /// Handle one event of the root namespace: the host listens to
  /// `subscribe`, `unsubscribe` and `message`.
  async fn event(
    &self,
    state: &AppState,
    session: &Arc<Session>,
    id: Option<f64>,
    args: Vec<Value>,
  ) {
    if !session.lock().joined {
      return;
    }
    let Some(Value::String(name)) = args.first() else {
      return;
    };
    let params = Params {
      values: args.get(1..).unwrap_or_default(),
      callback: id.is_some(),
    };
    match name.as_str() {
      "subscribe" => self.subscribe(session, &params),
      "unsubscribe" => self.unsubscribe(session, &params),
      "message" => {
        // The host answers through the callback, which the client must
        // have asked for right after the message.
        let (Arg::Value(message), Arg::Callback, Some(id)) = (params.get(0), params.get(1), id)
        else {
          return;
        };
        if let Some(response) = rpc::answer(state, message).await {
          self.push(
            session,
            Arc::from(format!("43{}[{response}]", js_number(id))),
          );
        }
      }
      // The host's own listener for the end of a connection hears a client
      // that emits the name, and drops what the connection subscribed to.
      "disconnect" => self.tables().leave(&session.sid),
      _ => {}
    }
  }

  fn subscribe(&self, session: &Arc<Session>, params: &Params<'_>) {
    let Arg::Value(Value::String(name)) = params.get(0) else {
      return;
    };
    let Some(topic) = Topic::named(name) else {
      return;
    };
    if topic != Topic::AddressTxid {
      return self.tables().subscribe(session, topic);
    }
    let addresses: Vec<&str> = listed(params.get(1))
      .into_iter()
      .filter_map(Value::as_str)
      .filter(|address| bus::is_address(address, self.versions))
      .collect();
    self.tables().subscribe_addresses(session, addresses);
  }

  fn unsubscribe(&self, session: &Arc<Session>, params: &Params<'_>) {
    let Arg::Value(Value::String(name)) = params.get(0) else {
      return;
    };
    let Some(topic) = Topic::named(name) else {
      return;
    };
    if topic != Topic::AddressTxid {
      return self.tables().unsubscribe(session, topic);
    }
    let addresses = params.get(1);
    if addresses.is_falsy() {
      return self.tables().unsubscribe_all_addresses(session);
    }
    let addresses: Vec<&str> = listed(addresses)
      .into_iter()
      .filter_map(Value::as_str)
      .collect();
    self.tables().unsubscribe_addresses(session, addresses);
  }
}

/// What the host's handler finds in one of its parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Arg<'a> {
  Value(&'a Value),
  /// The acknowledgement callback, which socket.io appends to the arguments
  /// when the client asked for one. The Insight UI asks with every emit, so
  /// `subscribe` with one argument is handed the callback as its second.
  Callback,
  Missing,
}

impl Arg<'_> {
  /// Whether JavaScript counts the value as false.
  fn is_falsy(&self) -> bool {
    match self {
      Self::Missing => true,
      Self::Callback => false,
      Self::Value(value) => match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number == 0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(_) | Value::Object(_) => false,
      },
    }
  }
}

/// The arguments of an event after its name.
#[derive(Debug)]
struct Params<'a> {
  values: &'a [Value],
  callback: bool,
}

impl<'a> Params<'a> {
  fn get(&self, position: usize) -> Arg<'a> {
    match self.values.get(position) {
      Some(value) => Arg::Value(value),
      None if self.callback && position == self.values.len() => Arg::Callback,
      None => Arg::Missing,
    }
  }
}

/// The elements the host's loops walk over: those of a list, or of an object
/// that has a `length` and numbered members. Anything else has none.
fn listed(arg: Arg<'_>) -> Vec<&Value> {
  match arg {
    Arg::Value(Value::Array(items)) => items.iter().collect(),
    Arg::Value(Value::Object(members)) => {
      let length = members
        .get("length")
        .and_then(Value::as_f64)
        .unwrap_or_default();
      members
        .iter()
        .filter(|(index, _)| {
          index
            .parse::<u32>()
            .is_ok_and(|number| f64::from(number) < length && number.to_string() == **index)
        })
        .map(|(_, value)| value)
        .collect()
    }
    _ => Vec::new(),
  }
}

/// Base64 in the URL-safe alphabet, for input whose length is a multiple of
/// three, which needs no padding.
fn base64_url(bytes: &[u8]) -> String {
  const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
  let mut text = String::with_capacity(bytes.len() / 3 * 4);
  for group in bytes.chunks_exact(3) {
    let bits = u32::from(group[0]) << 16 | u32::from(group[1]) << 8 | u32::from(group[2]);
    for shift in [18, 12, 6, 0] {
      text.push(char::from(ALPHABET[(bits >> shift) as usize & 63]));
    }
  }
  text
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use serde_json::json;

  use super::announce::tests::{recorded, recorded_notice, MAINNET};
  use super::session::{Phase, Session, Transport};
  use super::wire::{EnginePacket, EngineType};
  use super::{base64_url, Arg, Params, SocketHub};

  fn hub() -> Arc<SocketHub> {
    Arc::new(SocketHub::new(MAINNET))
  }

  fn open(hub: &SocketHub) -> Arc<Session> {
    hub
      .open(Transport::Polling { jsonp: None })
      .expect("session")
  }

  fn waiting(session: &Session) -> Vec<String> {
    session
      .lock()
      .drain()
      .iter()
      .map(|packet| packet.to_string())
      .collect()
  }

  /// Hand the hub one socket.io packet from a client.
  async fn say(hub: &SocketHub, session: &Arc<Session>, packet: &str) {
    hub
      .receive(
        &crate::tests::app_state(),
        session,
        EnginePacket::Text {
          kind: EngineType::Message,
          data: packet.to_owned(),
        },
      )
      .await;
  }

  #[test]
  fn session_ids_look_like_the_reference_servers() {
    let hub = hub();
    let first = hub.new_sid().expect("sid");
    let second = hub.new_sid().expect("sid");
    // Twenty characters: the live service's "wU_PIhQkK9DOuETEAZnw".
    assert_eq!(first.len(), 20);
    assert!(first
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    // The counter is the tail: the first id of a server ends in "AAAA".
    assert!(first.ends_with("AAAA"));
    assert!(second.ends_with("AAAB"));
    assert_ne!(first[..16], second[..16]);
    assert_eq!(base64_url(&[0xfb, 0xff, 0xbf]), "-_-_");
  }

  #[tokio::test]
  async fn the_uis_subscribe_joins_the_inv_room() {
    let hub = hub();
    let session = open(&hub);
    // What the Insight UI sends: every emit asks for an acknowledgement.
    say(&hub, &session, r#"20["subscribe","inv"]"#).await;
    say(&hub, &session, r#"21["subscribe","sync"]"#).await;
    // Nothing is acknowledged and nothing is said about the unknown room.
    assert!(waiting(&session).is_empty());

    let (raw, tx, _) = recorded().remove(0);
    hub.transaction(&raw);
    assert_eq!(waiting(&session), [format!(r#"42["tx",{tx}]"#)]);
    hub.block("000000000000001c00b833020bc19a230abb102d455abb84b84d78bb8c5b83d5");
    assert_eq!(
      waiting(&session),
      // A frame of the live service, 2026-12-09.
      [r#"42["block","000000000000001c00b833020bc19a230abb102d455abb84b84d78bb8c5b83d5"]"#]
    );

    say(&hub, &session, r#"27["unsubscribe","inv"]"#).await;
    hub.transaction(&raw);
    hub.block("00");
    assert!(waiting(&session).is_empty());
  }

  #[tokio::test]
  async fn recorded_transactions_reach_every_room_as_the_live_service_sent_them() {
    let hub = hub();
    let session = open(&hub);
    for room in ["inv", "dashd/rawtransaction", "dashd/transactionlock"] {
      say(&hub, &session, &format!(r#"2["subscribe","{room}"]"#)).await;
    }
    for (raw, tx, txlock) in recorded() {
      let raw_hex = hex::encode(&raw);
      hub.transaction(&raw);
      assert_eq!(
        waiting(&session),
        [
          format!(r#"42["tx",{tx}]"#),
          format!(r#"42["dashd/rawtransaction","{raw_hex}"]"#),
        ]
      );
      if let Some(txlock) = txlock {
        hub.transaction_lock(&raw);
        assert_eq!(
          waiting(&session),
          [
            format!(r#"42["txlock",{txlock}]"#),
            format!(r#"42["dashd/transactionlock","{raw_hex}"]"#),
          ]
        );
      }
    }
  }

  #[tokio::test]
  async fn address_subscriptions_take_a_list_of_addresses() {
    let hub = hub();
    let session = open(&hub);
    let (raw, _, _) = recorded().remove(0);
    let txid = "4307a10f58365dd262ef68037c557fcf39d7d6debc3b3f77a9d024fa054271fd";
    let signer = "XyL7sVa4t5cJhmddeWmkVmttT4fr636e6x";
    let paid = "Xc2TKj4ZfAnLEu1m9w1idZryboVVqDxqZS";

    // The UI's call, with the acknowledgement it always asks for. Entries
    // that are no address of this network are skipped.
    say(
      &hub,
      &session,
      &format!(r#"24["subscribe","dashd/addresstxid",["{paid}","nope",5,null,"{signer}"]]"#),
    )
    .await;
    hub.transaction(&raw);
    assert_eq!(
      waiting(&session),
      [
        format!(r#"42["dashd/addresstxid",{{"address":"{signer}","txid":"{txid}"}}]"#),
        format!(r#"42["dashd/addresstxid",{{"address":"{paid}","txid":"{txid}"}}]"#),
      ]
    );

    say(
      &hub,
      &session,
      &format!(r#"25["unsubscribe","dashd/addresstxid",["{signer}"]]"#),
    )
    .await;
    hub.transaction(&raw);
    assert_eq!(waiting(&session).len(), 1);

    // Without a list, every address goes. The callback in the list's place
    // is not "without a list".
    say(&hub, &session, r#"26["unsubscribe","dashd/addresstxid"]"#).await;
    hub.transaction(&raw);
    assert_eq!(waiting(&session).len(), 1);
    say(&hub, &session, r#"2["unsubscribe","dashd/addresstxid"]"#).await;
    hub.transaction(&raw);
    assert!(waiting(&session).is_empty());
    assert!(!hub.has_subscribers());
  }

  #[tokio::test]
  async fn the_recorded_address_notice_is_sent_as_the_live_service_sent_it() {
    let hub = hub();
    let session = open(&hub);
    let (raw, subscribed, notices) = recorded_notice();
    // The recording's own subscription: six addresses that earlier block
    // rewards had paid, of which this reward pays one.
    let list = serde_json::to_string(&subscribed).expect("list");
    say(
      &hub,
      &session,
      &format!(r#"23["subscribe","dashd/addresstxid",{list}]"#),
    )
    .await;
    hub.transaction(&raw);
    let expected: Vec<String> = notices
      .iter()
      .map(|notice| format!(r#"42["dashd/addresstxid",{notice}]"#))
      .collect();
    assert_eq!(expected.len(), 1);
    assert_eq!(waiting(&session), expected);
  }

  #[tokio::test]
  async fn addresses_must_come_as_a_list() {
    let hub = hub();
    let session = open(&hub);
    let address = "XyL7sVa4t5cJhmddeWmkVmttT4fr636e6x";
    for params in [
      format!(r#""{address}""#),
      "true".to_owned(),
      "7".to_owned(),
      format!(r#"{{"0":"{address}"}}"#),
    ] {
      say(
        &hub,
        &session,
        &format!(r#"2["subscribe","dashd/addresstxid",{params}]"#),
      )
      .await;
      assert!(!hub.has_subscribers(), "{params}");
    }
    // An object that numbers its members and says how many is a list to
    // JavaScript.
    say(
      &hub,
      &session,
      &format!(r#"2["subscribe","dashd/addresstxid",{{"length":1,"0":"{address}"}}]"#),
    )
    .await;
    assert!(hub.has_subscribers());
  }

  #[tokio::test]
  async fn a_ping_is_answered_with_a_pong() {
    let hub = hub();
    let session = open(&hub);
    hub
      .receive(
        &crate::tests::app_state(),
        &session,
        EnginePacket::Text {
          kind: EngineType::Ping,
          data: String::new(),
        },
      )
      .await;
    assert_eq!(waiting(&session), ["3"]);
  }

  #[tokio::test]
  async fn the_message_event_is_answered_through_its_acknowledgement() {
    let hub = hub();
    let session = open(&hub);
    say(
      &hub,
      &session,
      r#"25["message",{"method":"nope","params":[]}]"#,
    )
    .await;
    assert_eq!(
      waiting(&session),
      // The reference server's frame for the same call.
      [r#"435[{"error":{"message":"Method Not Found"}}]"#]
    );
    // Without a callback there is nobody to answer.
    say(
      &hub,
      &session,
      r#"2["message",{"method":"nope","params":[]}]"#,
    )
    .await;
    say(&hub, &session, r#"26["message"]"#).await;
    say(&hub, &session, r#"27["message",{"method":"nope"},"extra"]"#).await;
    assert!(waiting(&session).is_empty());
    assert_eq!(session.lock().phase, Phase::Open);
  }

  #[tokio::test]
  async fn another_namespace_is_refused_by_name() {
    let hub = hub();
    let session = open(&hub);
    say(&hub, &session, "0/chat").await;
    say(&hub, &session, "0/chat?token=1,").await;
    assert_eq!(
      waiting(&session),
      // The reference server's frames.
      [
        r#"44/chat,"Invalid namespace""#,
        r#"44/chat,"Invalid namespace""#
      ]
    );
    // Events for a namespace nobody is in go nowhere.
    say(&hub, &session, r#"2/chat,["subscribe","inv"]"#).await;
    assert!(!hub.has_subscribers());
  }

  #[tokio::test]
  async fn leaving_the_namespace_drops_subscriptions_until_the_client_returns() {
    let hub = hub();
    let session = open(&hub);
    say(&hub, &session, r#"2["subscribe","inv"]"#).await;
    say(&hub, &session, "1").await;
    assert!(!hub.has_subscribers());
    say(&hub, &session, r#"2["subscribe","inv"]"#).await;
    assert!(!hub.has_subscribers());
    say(&hub, &session, "0").await;
    assert!(waiting(&session).is_empty());
    say(&hub, &session, r#"2["subscribe","inv"]"#).await;
    assert!(hub.has_subscribers());
    assert_eq!(session.lock().phase, Phase::Open);
  }

  #[tokio::test]
  async fn packets_the_reference_decoder_rejects_close_the_connection() {
    for packet in ["", r#"2{"a":1}"#, "2[", "0true", r#"1["x"]"#] {
      let hub = hub();
      let session = open(&hub);
      say(&hub, &session, r#"2["subscribe","inv"]"#).await;
      say(&hub, &session, packet).await;
      // No poll is waiting, so the close waits for the next one.
      assert!(
        matches!(session.lock().phase, Phase::Closing { .. }),
        "{packet:?}"
      );
      assert!(!hub.has_subscribers(), "{packet:?}");
      // Nothing more is read from it.
      say(&hub, &session, r#"2["subscribe","inv"]"#).await;
      assert!(!hub.has_subscribers(), "{packet:?}");
    }
  }

  #[tokio::test]
  async fn packets_that_mean_nothing_are_ignored() {
    let hub = hub();
    let session = open(&hub);
    for packet in [
      "9",
      "x",
      "2",
      "27",
      "2[5]",
      r#"2["unknown event",1]"#,
      r#"2["subscribe"]"#,
      r#"2["subscribe",5]"#,
      r#"2["subscribe",["inv"]]"#,
      r#"20["subscribe"]"#,
      "30[]",
      r#"4"error""#,
    ] {
      say(&hub, &session, packet).await;
      assert_eq!(session.lock().phase, Phase::Open, "{packet:?}");
      assert!(!hub.has_subscribers(), "{packet:?}");
    }
    assert!(waiting(&session).is_empty());
  }

  #[tokio::test]
  async fn a_binary_event_is_handled_once_its_attachments_arrived() {
    let hub = hub();
    let session = open(&hub);
    let state = crate::tests::app_state();
    say(
      &hub,
      &session,
      r#"51-["subscribe","inv",{"_placeholder":true,"num":0}]"#,
    )
    .await;
    assert!(!hub.has_subscribers());
    hub
      .receive(
        &state,
        &session,
        EnginePacket::Binary {
          kind: Some(EngineType::Message),
        },
      )
      .await;
    assert!(hub.has_subscribers());
    // Bytes nobody announced close the connection.
    hub
      .receive(
        &state,
        &session,
        EnginePacket::Binary {
          kind: Some(EngineType::Message),
        },
      )
      .await;
    assert!(matches!(session.lock().phase, Phase::Closing { .. }));
  }

  #[tokio::test]
  async fn ending_a_session_forgets_it_and_its_subscriptions() {
    let hub = hub();
    let session = open(&hub);
    say(&hub, &session, r#"2["subscribe","dashd/hashblock"]"#).await;
    assert!(hub.find(&session.sid).is_some());
    hub.end(&session, super::Ended::ByClient);
    assert!(hub.find(&session.sid).is_none());
    assert!(!hub.has_subscribers());
  }

  #[tokio::test]
  async fn a_stopped_hub_closes_everything_and_takes_nothing_new() {
    let hub = hub();
    let session = open(&hub);
    hub.stop();
    assert_eq!(session.lock().phase, Phase::Closed(super::Ended::ByServer));
    assert!(hub.open(Transport::WebSocket).is_none());
    hub.resume();
    assert!(hub.open(Transport::WebSocket).is_some());
  }

  #[test]
  fn the_callback_takes_the_place_after_the_last_argument() {
    let values = [json!("inv")];
    let with = Params {
      values: &values,
      callback: true,
    };
    assert_eq!(with.get(0), Arg::Value(&values[0]));
    assert_eq!(with.get(1), Arg::Callback);
    assert_eq!(with.get(2), Arg::Missing);
    let without = Params {
      values: &values,
      callback: false,
    };
    assert_eq!(without.get(1), Arg::Missing);
    assert!(without.get(1).is_falsy());
    assert!(!with.get(1).is_falsy());
    for (value, falsy) in [
      (json!(null), true),
      (json!(false), true),
      (json!(0), true),
      (json!(""), true),
      (json!([]), false),
      (json!({}), false),
      (json!("0"), false),
      (json!(1), false),
    ] {
      assert_eq!(Arg::Value(&value).is_falsy(), falsy, "{value}");
    }
  }
}
