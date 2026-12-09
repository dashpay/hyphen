//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The requests that carry a session: the two transports of engine.io 3.
//!
//! Long polling is a `GET` the server holds until it has something to send
//! and a `POST` for what the client sends, both naming the session in `sid`.
//! A websocket carries one packet per frame. A client usually starts with
//! polling and then asks a websocket to take the session over: it sends a
//! probe on the new connection, waits for the answer, lets its last poll
//! finish and sends `upgrade`.
//!
//! Status codes, bodies and headers are the reference server's: the errors
//! as JSON with a code, `ok` for a `POST`, the session id again as an `io`
//! cookie on every polling response, and the CORS headers it sets itself.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::header::{
  HeaderMap, HeaderName, HeaderValue, ACCESS_CONTROL_ALLOW_CREDENTIALS,
  ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_ORIGIN, CONNECTION, CONTENT_TYPE, ORIGIN,
  SET_COOKIE, UPGRADE, USER_AGENT,
};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};

use super::client;
use super::session::{
  Ended, Phase, PollStep, Session, Transport, PING_INTERVAL, PING_TIMEOUT, UPGRADE_TIMEOUT,
};
use super::wire::{self, EnginePacket, EngineType, Payload};
use super::SocketHub;
use crate::rest::AppState;

/// The largest request body and websocket message taken, as in the
/// reference server.
const MAX_BODY: usize = 1_000_000;
/// How often a websocket that is trying to take a session over looks
/// whether the session is still there.
const UPGRADE_RECHECK: Duration = Duration::from_secs(1);

/// The reference server's error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
  UnknownTransport,
  UnknownSid,
  BadHandshakeMethod,
  BadRequest,
}

impl Refusal {
  fn code(self) -> u8 {
    match self {
      Self::UnknownTransport => 0,
      Self::UnknownSid => 1,
      Self::BadHandshakeMethod => 2,
      Self::BadRequest => 3,
    }
  }

  fn message(self) -> &'static str {
    match self {
      Self::UnknownTransport => "Transport unknown",
      Self::UnknownSid => "Session ID unknown",
      Self::BadHandshakeMethod => "Bad handshake method",
      Self::BadRequest => "Bad request",
    }
  }
}

/// The parts of the query string the endpoint reads. The protocol version
/// in `EIO` is not among them: the reference server does not look at it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Query {
  /// `None` when missing, repeated or not a transport.
  transport: Option<Named>,
  sid: Option<String>,
  /// Asks for script responses; only its digits are used.
  jsonp: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
  Polling,
  WebSocket,
}

impl Query {
  fn read(query: Option<&str>) -> Self {
    let mut transports = Vec::new();
    let mut sids = Vec::new();
    let mut jsonps = Vec::new();
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
      match name.as_ref() {
        "transport" => transports.push(value.into_owned()),
        "sid" => sids.push(value.into_owned()),
        "j" => jsonps.push(value.into_owned()),
        _ => {}
      }
    }
    let transport = match transports.as_slice() {
      [one] if one == "polling" => Some(Named::Polling),
      [one] if one == "websocket" => Some(Named::WebSocket),
      _ => None,
    };
    // A repeated parameter is a list to the reference server, which no
    // session is filed under.
    let sid = Some(sids.join(",")).filter(|sid| !sid.is_empty());
    let jsonp = match jsonps.as_slice() {
      [one] => Some(one.chars().filter(char::is_ascii_digit).collect()),
      _ => None,
    };
    Self {
      transport,
      sid,
      jsonp,
    }
  }
}

/// What a response depends on besides the session: who asked.
#[derive(Debug, Clone, Default)]
struct Caller {
  origin: Option<HeaderValue>,
  /// Old Internet Explorer is sent a header that switches its XSS filter
  /// off.
  explorer: bool,
}

impl Caller {
  fn of(headers: &HeaderMap) -> Self {
    let origin = headers
      .get(ORIGIN)
      .filter(|value| !value.is_empty())
      .cloned();
    let explorer = headers
      .get(USER_AGENT)
      .and_then(|value| value.to_str().ok())
      .is_some_and(|agent| agent.contains(";MSIE") || agent.contains("Trident/"));
    Self { origin, explorer }
  }

  /// The CORS headers of the XHR transport and of the error answers: the
  /// caller's origin with credentials, or any origin.
  fn cors(&self, headers: &mut HeaderMap) {
    match &self.origin {
      Some(origin) => {
        headers.insert(
          ACCESS_CONTROL_ALLOW_CREDENTIALS,
          HeaderValue::from_static("true"),
        );
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
      }
      None => {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
      }
    }
  }

  /// The headers every response of the polling transport carries.
  fn polling(&self, headers: &mut HeaderMap, sid: &str, jsonp: bool) {
    if !jsonp {
      self.cors(headers);
    }
    if self.explorer {
      headers.insert(
        HeaderName::from_static("x-xss-protection"),
        HeaderValue::from_static("0"),
      );
    }
    if let Ok(cookie) =
      HeaderValue::from_str(&format!("io={sid}; Path=/; HttpOnly; SameSite=Strict"))
    {
      headers.insert(SET_COOKIE, cookie);
    }
  }
}

fn refuse(refusal: Refusal, caller: &Caller) -> Response {
  let body = format!(
    r#"{{"code":{},"message":"{}"}}"#,
    refusal.code(),
    refusal.message()
  );
  let mut response = (StatusCode::BAD_REQUEST, body).into_response();
  let headers = response.headers_mut();
  headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
  caller.cors(headers);
  response
}

/// How the reference server turns away a websocket handshake: a plain `400`
/// with the reason as text, and the connection closed.
fn abort(message: &'static str) -> Response {
  let mut response = (StatusCode::BAD_REQUEST, message).into_response();
  let headers = response.headers_mut();
  headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
  headers.insert(CONNECTION, HeaderValue::from_static("close"));
  response
}

fn empty(status: StatusCode) -> Response {
  status.into_response()
}

/// The `open` packet: the session id, what the transport can be upgraded
/// to, and the two heartbeat times in milliseconds.
fn open_packet(sid: &str, upgrades: &str) -> String {
  format!(
    r#"0{{"sid":"{sid}","upgrades":[{upgrades}],"pingInterval":{},"pingTimeout":{}}}"#,
    PING_INTERVAL.as_millis(),
    PING_TIMEOUT.as_millis()
  )
}

/// Answer a poll with packets.
fn payload(
  session: &Session,
  jsonp: Option<&str>,
  caller: &Caller,
  packets: &[Arc<str>],
) -> Response {
  let body = wire::encode_payload(packets.iter().map(AsRef::as_ref));
  let body = match jsonp {
    Some(index) => script(index, &body),
    None => body,
  };
  let mut response = body.into_response();
  let headers = response.headers_mut();
  headers.insert(
    CONTENT_TYPE,
    HeaderValue::from_static("text/plain; charset=UTF-8"),
  );
  caller.polling(headers, &session.sid, jsonp.is_some());
  response
}

/// A payload as the script the JSONP transport sends: a call of the client's
/// numbered callback with the payload as a string.
fn script(index: &str, body: &str) -> String {
  // Two characters that are legal in JSON end a line in JavaScript. They
  // are named by number: written out, they would end a line here as well.
  let separators = [0x2028u32, 0x2029].map(|code| char::from_u32(code).unwrap_or(' '));
  let text = serde_json::to_string(body)
    .unwrap_or_else(|_| "\"\"".to_owned())
    .replace(separators[0], "\\u2028")
    .replace(separators[1], "\\u2029");
  format!("___eio[{index}]({text});")
}

/// The payload inside the form body the JSONP transport posts: the `d`
/// field, with the client's escaped line breaks turned back.
fn unwrap_form(body: &str) -> Option<String> {
  let data = url::form_urlencoded::parse(body.as_bytes())
    .find(|(name, _)| name == "d")
    .map(|(_, value)| value.into_owned())?;
  let mut text = String::with_capacity(data.len());
  let mut rest = data.as_str();
  while let Some(at) = rest.find('\\') {
    text.push_str(&rest[..at]);
    let tail = &rest[at..];
    if let Some(after) = tail.strip_prefix("\\\\n") {
      text.push_str("\\n");
      rest = after;
    } else if let Some(after) = tail.strip_prefix("\\n") {
      text.push('\n');
      rest = after;
    } else {
      text.push('\\');
      rest = &tail[1..];
    }
  }
  text.push_str(rest);
  Some(text)
}

/// Every request below `/socket.io/`.
///
/// The answers follow the reference server: the client script and its map
/// by path, then the engine.io checks in its order (transport, session,
/// method), then the transport's own handling. With the endpoint switched
/// off (`[live] enable_stream`), the path does not exist.
pub(super) async fn endpoint(
  State(state): State<AppState>,
  upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
  request: Request,
) -> Response {
  let Some(hub) = state.insight_socket.clone() else {
    return empty(StatusCode::NOT_FOUND);
  };
  let (parts, body) = request.into_parts();
  if let Some(response) = client::serve(parts.uri.path(), &parts.headers) {
    return response;
  }
  let query = Query::read(parts.uri.query());
  let caller = Caller::of(&parts.headers);

  let wants_upgrade = parts.headers.contains_key(UPGRADE)
    && parts
      .headers
      .get(CONNECTION)
      .and_then(|value| value.to_str().ok())
      .is_some_and(|value| value.to_ascii_lowercase().contains("upgrade"));
  if wants_upgrade {
    return websocket(hub, state, &query, upgrade);
  }

  let Some(transport) = query.transport else {
    return refuse(Refusal::UnknownTransport, &caller);
  };
  let Some(sid) = &query.sid else {
    if parts.method != Method::GET {
      return refuse(Refusal::BadHandshakeMethod, &caller);
    }
    // A websocket session cannot begin with a plain request.
    if transport != Named::Polling {
      return refuse(Refusal::BadRequest, &caller);
    }
    return handshake(&hub, query.jsonp, &caller);
  };
  let Some(session) = hub.find(sid) else {
    return refuse(Refusal::UnknownSid, &caller);
  };
  let jsonp = match &session.lock().transport {
    Transport::Polling { jsonp } if transport == Named::Polling => jsonp.clone(),
    _ => return refuse(Refusal::BadRequest, &caller),
  };

  if parts.method == Method::GET {
    poll(&hub, &session, jsonp.as_deref(), &caller).await
  } else if parts.method == Method::POST {
    let binary = parts
      .headers
      .get(CONTENT_TYPE)
      .is_some_and(|value| value == "application/octet-stream");
    data(
      &hub,
      &state,
      &session,
      jsonp.is_some(),
      binary,
      &caller,
      body,
    )
    .await
  } else if parts.method == Method::OPTIONS && jsonp.is_none() {
    let mut response = empty(StatusCode::OK);
    let headers = response.headers_mut();
    caller.polling(headers, &session.sid, false);
    headers.insert(
      ACCESS_CONTROL_ALLOW_HEADERS,
      HeaderValue::from_static("Content-Type"),
    );
    response
  } else {
    empty(StatusCode::INTERNAL_SERVER_ERROR)
  }
}

/// Begin a session over polling: the answer is its first payload, the
/// `open` packet and socket.io's connect to the root namespace.
fn handshake(hub: &SocketHub, jsonp: Option<String>, caller: &Caller) -> Response {
  let Some(session) = hub.open(Transport::Polling {
    jsonp: jsonp.clone(),
  }) else {
    return empty(StatusCode::SERVICE_UNAVAILABLE);
  };
  let packets = [
    Arc::from(open_packet(&session.sid, r#""websocket""#)),
    Arc::from("40"),
  ];
  payload(&session, jsonp.as_deref(), caller, &packets)
}

/// Ends a session whose request went away before it was answered: the
/// reference server calls that a transport error.
struct Abandoned<'a> {
  hub: &'a SocketHub,
  session: &'a Arc<Session>,
  answered: bool,
}

impl Drop for Abandoned<'_> {
  fn drop(&mut self) {
    if !self.answered {
      self.hub.end(self.session, Ended::ByServer);
    }
  }
}

/// Hold a poll until there is something to send.
async fn poll(
  hub: &SocketHub,
  session: &Arc<Session>,
  jsonp: Option<&str>,
  caller: &Caller,
) -> Response {
  let overlap = std::mem::replace(&mut session.lock().polling, true);
  if overlap {
    // Two polls at once: the session ends, and this one fails.
    hub.end(session, Ended::ByServer);
    return empty(StatusCode::INTERNAL_SERVER_ERROR);
  }
  let mut guard = Abandoned {
    hub,
    session,
    answered: false,
  };
  let (packets, last) = loop {
    let notified = session.wake().notified();
    tokio::pin!(notified);
    // Listen before looking, so that nothing queued in between is missed.
    notified.as_mut().enable();
    let step = session.lock().poll_step();
    match step {
      PollStep::Send { packets, last } => break (packets, last),
      PollStep::Wait {
        release_after: None,
      } => notified.await,
      PollStep::Wait {
        release_after: Some(wait),
      } => {
        if tokio::time::timeout(wait, notified).await.is_err() {
          let mut inner = session.lock();
          if inner.probed && inner.phase == Phase::Open {
            // Let the client go, so it can finish moving to the websocket.
            let mut packets = inner.drain();
            if packets.is_empty() {
              packets.push(Arc::from("6"));
            }
            break (packets, false);
          }
        }
      }
    }
  };
  guard.answered = true;
  session.lock().polling = false;
  if last {
    hub.forget(session);
  }
  payload(session, jsonp, caller, &packets)
}

/// Take what a client posts: a payload of packets.
async fn data(
  hub: &SocketHub,
  state: &AppState,
  session: &Arc<Session>,
  jsonp: bool,
  binary: bool,
  caller: &Caller,
  body: Body,
) -> Response {
  let overlap = std::mem::replace(&mut session.lock().posting, true);
  if overlap {
    hub.end(session, Ended::ByServer);
    return empty(StatusCode::INTERNAL_SERVER_ERROR);
  }
  let mut guard = Abandoned {
    hub,
    session,
    answered: false,
  };
  let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
    // More than the limit: the session ends with it.
    drop(guard);
    return empty(StatusCode::PAYLOAD_TOO_LARGE);
  };
  let decoded = decode(&bytes, jsonp, binary);
  let mut closed = false;
  for packet in decoded.packets {
    if matches!(
      packet,
      EnginePacket::Text {
        kind: EngineType::Close,
        ..
      }
    ) {
      hub.end(session, Ended::ByClient);
      closed = true;
      break;
    }
    hub.receive(state, session, packet).await;
  }
  if decoded.malformed && !closed {
    hub.end(session, Ended::ByServer);
  }
  guard.answered = true;
  session.lock().posting = false;

  let mut response = "ok".into_response();
  let headers = response.headers_mut();
  // The reference server's choice, to keep some browsers from offering the
  // answer as a download.
  headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
  caller.polling(headers, &session.sid, jsonp);
  response
}

fn decode(bytes: &Bytes, jsonp: bool, binary: bool) -> Payload {
  if binary {
    return wire::decode_binary_payload(bytes);
  }
  let text = String::from_utf8_lossy(bytes);
  if jsonp {
    // A form without the field is read as nothing at all.
    return unwrap_form(&text).map_or_else(Payload::default, |text| wire::decode_payload(&text));
  }
  wire::decode_payload(&text)
}

/// Answer a websocket handshake: a new session, or the upgrade of one.
fn websocket(
  hub: Arc<SocketHub>,
  state: AppState,
  query: &Query,
  upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
  let Some(transport) = query.transport else {
    return abort(Refusal::UnknownTransport.message());
  };
  let session = match &query.sid {
    Some(sid) => match hub.find(sid) {
      Some(session) => Some(session),
      None => return abort(Refusal::UnknownSid.message()),
    },
    None => None,
  };
  let Ok(upgrade) = upgrade else {
    return abort("Bad Request");
  };
  let upgrade = upgrade.max_message_size(MAX_BODY).max_frame_size(MAX_BODY);
  if transport != Named::WebSocket {
    // The reference server completes the handshake and hangs up.
    return upgrade.on_upgrade(|mut socket| async move {
      let _ = socket.send(Message::Close(None)).await;
    });
  }
  match session {
    Some(session) => upgrade.on_upgrade(move |socket| take_over(hub, state, session, socket)),
    None => {
      let Some(session) = hub.open(Transport::WebSocket) else {
        return empty(StatusCode::SERVICE_UNAVAILABLE);
      };
      // A websocket has nothing to be upgraded to.
      session.push(Arc::from(open_packet(&session.sid, "")));
      session.push(Arc::from("40"));
      upgrade.on_upgrade(move |socket| run(hub, state, session, socket))
    }
  }
}

/// Let a websocket take over a polling session, if the client completes the
/// exchange in time: `2probe`, answered `3probe`, then `5`.
async fn take_over(
  hub: Arc<SocketHub>,
  state: AppState,
  session: Arc<Session>,
  mut socket: WebSocket,
) {
  let allowed = {
    let mut inner = session.lock();
    let allowed = inner.phase == Phase::Open
      && !inner.upgrading
      && !inner.upgraded
      && inner.transport != Transport::WebSocket;
    if allowed {
      inner.upgrading = true;
    }
    allowed
  };
  if !allowed {
    let _ = socket.send(Message::Close(None)).await;
    return;
  }

  let deadline = tokio::time::Instant::now() + UPGRADE_TIMEOUT;
  let completed = loop {
    if session.lock().phase != Phase::Open {
      break false;
    }
    let now = tokio::time::Instant::now();
    if now >= deadline {
      break false;
    }
    let wait = deadline.min(now + UPGRADE_RECHECK);
    let Ok(frame) = tokio::time::timeout_at(wait, socket.recv()).await else {
      continue;
    };
    match frame {
      Some(Ok(Message::Text(text))) => match text.as_str() {
        "2probe" => {
          if socket.send(Message::Text("3probe".into())).await.is_err() {
            break false;
          }
          session.lock().probed = true;
          session.rouse();
        }
        "5" => break true,
        _ => break false,
      },
      Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
      _ => break false,
    }
  };

  let switched = {
    let mut inner = session.lock();
    inner.upgrading = false;
    inner.probed = false;
    let switched = completed && inner.phase == Phase::Open;
    if switched {
      inner.upgraded = true;
      inner.transport = Transport::WebSocket;
      // The polling transport is closed under a poll that still waits.
      inner.dismiss_poll = inner.polling;
    }
    switched
  };
  session.rouse();
  if switched {
    run(hub, state, session, socket).await;
  } else {
    let _ = socket.send(Message::Close(None)).await;
  }
}

/// Carry a session over a websocket until either side ends it.
async fn run(hub: Arc<SocketHub>, state: AppState, session: Arc<Session>, mut socket: WebSocket) {
  loop {
    let notified = session.wake().notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let (packets, over) = {
      let mut inner = session.lock();
      (inner.drain(), inner.phase != Phase::Open)
    };
    for packet in packets {
      if socket
        .send(Message::Text(packet.as_ref().into()))
        .await
        .is_err()
      {
        return hub.end(&session, Ended::ByClient);
      }
    }
    if over {
      let _ = socket.send(Message::Close(None)).await;
      return;
    }
    tokio::select! {
      () = &mut notified => {}
      frame = socket.recv() => match frame {
        Some(Ok(Message::Text(text))) => match wire::decode_packet(text.as_str()) {
          Some(packet) => hub.receive(&state, &session, packet).await,
          // The reference server ends a session on a packet it cannot read.
          None => hub.end(&session, Ended::ByServer),
        },
        Some(Ok(Message::Binary(bytes))) => {
          hub.receive(&state, &session, wire::decode_binary_packet(&bytes)).await;
        }
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
        Some(Ok(Message::Close(_)) | Err(_)) | None => {
          return hub.end(&session, Ended::ByClient);
        }
      },
    }
  }
}

#[cfg(test)]
mod tests {
  use super::{open_packet, script, unwrap_form, Named, Query};

  #[test]
  fn the_open_packet_is_the_live_services() {
    // Recorded 2026-12-09 from the polling handshake.
    assert_eq!(
      open_packet("wU_PIhQkK9DOuETEAZnw", r#""websocket""#),
      r#"0{"sid":"wU_PIhQkK9DOuETEAZnw","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}"#
    );
    // Recorded the same day from a session that began on a websocket.
    assert_eq!(
      open_packet("Sgk5klSC4PuHaJXYAarT", ""),
      r#"0{"sid":"Sgk5klSC4PuHaJXYAarT","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#
    );
  }

  #[test]
  fn the_query_names_transport_and_session() {
    let query = Query::read(Some("EIO=3&transport=polling&t=Rec0001"));
    assert_eq!(query.transport, Some(Named::Polling));
    assert_eq!(query.sid, None);
    assert_eq!(query.jsonp, None);
    let query = Query::read(Some("EIO=3&transport=websocket&sid=wU_PIhQkK9DOuETEAZnw"));
    assert_eq!(query.transport, Some(Named::WebSocket));
    assert_eq!(query.sid.as_deref(), Some("wU_PIhQkK9DOuETEAZnw"));
    // An empty session id is no session id.
    assert_eq!(Query::read(Some("transport=polling&sid=")).sid, None);
    for unknown in [
      None,
      Some(""),
      Some("transport=flashsocket"),
      Some("transport=Polling"),
      Some("transport=polling&transport=polling"),
    ] {
      assert_eq!(Query::read(unknown).transport, None, "{unknown:?}");
    }
    assert_eq!(
      Query::read(Some("transport=polling&j=3x7"))
        .jsonp
        .as_deref(),
      Some("37")
    );
  }

  #[test]
  fn a_script_response_calls_the_numbered_callback() {
    assert_eq!(script("3", "2:40"), r#"___eio[3]("2:40");"#);
    assert_eq!(script("", "1:3"), r#"___eio[]("1:3");"#);
    let separator = char::from_u32(0x2028).expect("character");
    assert_eq!(
      script("0", &format!("3:4{separator}\"")),
      format!("___eio[0](\"3:4{}\\\"\");", ["\\", "u2028"].concat())
    );
  }

  #[test]
  fn a_posted_form_gives_back_its_payload() {
    assert_eq!(unwrap_form("d=1%3A2").as_deref(), Some("1:2"));
    assert_eq!(unwrap_form("x=1"), None);
    // The client writes a line break as backslash-n and a real backslash-n
    // with two backslashes.
    assert_eq!(
      unwrap_form(r"d=a%5Cnb%5C%5Cnc%5Cd").as_deref(),
      Some("a\nb\\nc\\d")
    );
  }
}
