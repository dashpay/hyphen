//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The polling transport, request by request, through the daemon's router.
//!
//! Expected statuses, headers and bodies are those of the live service where
//! it was recorded (the handshake, a ping and its pong, a close), and of the
//! same release of the reference server run locally for the rest.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use tower::ServiceExt as _;

use super::announce::tests::MAINNET;
use super::SocketHub;
use crate::api_metrics::ApiServerMetrics;

const ENDPOINT: &str = "/socket.io/?EIO=3&transport=polling";

struct Site {
  app: Router,
  hub: Arc<SocketHub>,
}

fn site() -> Site {
  let hub = Arc::new(SocketHub::new(MAINNET));
  let mut state = crate::tests::app_state();
  state.insight_socket = Some(Arc::clone(&hub));
  Site {
    app: crate::rest::router(state, Arc::new(ApiServerMetrics::default()), None),
    hub,
  }
}

struct Answer {
  status: StatusCode,
  headers: HeaderMap,
  body: String,
}

impl Answer {
  fn header(&self, name: &str) -> Option<&str> {
    self
      .headers
      .get(name)
      .map(|value| value.to_str().expect("header text"))
  }
}

async fn send(
  app: &Router,
  method: &str,
  uri: &str,
  headers: &[(&str, &str)],
  body: &str,
) -> Answer {
  let mut request = Request::builder().method(method).uri(uri);
  for (name, value) in headers {
    request = request.header(*name, *value);
  }
  let request = request.body(Body::from(body.to_owned())).expect("request");
  let response = app.clone().oneshot(request).await.expect("response");
  let status = response.status();
  let headers = response.headers().clone();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
    .await
    .expect("body");
  Answer {
    status,
    headers,
    body: String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
  }
}

async fn get(app: &Router, uri: &str) -> Answer {
  send(app, "GET", uri, &[], "").await
}

async fn post(app: &Router, uri: &str, body: &str) -> Answer {
  send(
    app,
    "POST",
    uri,
    &[("content-type", "text/plain;charset=UTF-8")],
    body,
  )
  .await
}

/// Open a session and return the path of its later requests.
async fn connect(app: &Router) -> String {
  let answer = get(app, ENDPOINT).await;
  assert_eq!(answer.status, StatusCode::OK);
  let sid = answer
    .body
    .split_once(r#""sid":""#)
    .and_then(|(_, rest)| rest.split_once('"'))
    .map(|(sid, _)| sid.to_owned())
    .expect("sid");
  format!("{ENDPOINT}&sid={sid}")
}

/// A poll that is expected to be held: run it beside the test.
fn held(app: &Router, uri: &str) -> tokio::task::JoinHandle<Answer> {
  let app = app.clone();
  let uri = uri.to_owned();
  tokio::spawn(async move { get(&app, &uri).await })
}

async fn settle() {
  tokio::time::sleep(Duration::from_millis(50)).await;
}

async fn finish(poll: tokio::task::JoinHandle<Answer>) -> Answer {
  tokio::time::timeout(Duration::from_secs(5), poll)
    .await
    .expect("the poll should be answered")
    .expect("poll task")
}

#[tokio::test]
async fn the_handshake_is_the_live_services() {
  let site = site();
  let answer = get(&site.app, &format!("{ENDPOINT}&t=Rec0001")).await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(
    answer.header("content-type"),
    Some("text/plain; charset=UTF-8")
  );
  assert_eq!(answer.header("access-control-allow-origin"), Some("*"));
  assert_eq!(answer.header("access-control-allow-credentials"), None);

  // The live body, 2026-12-09, was
  // 97:0{"sid":"wU_PIhQkK9DOuETEAZnw","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}2:40
  let (head, tail) = answer.body.split_at(r#"97:0{"sid":""#.len());
  assert_eq!(head, r#"97:0{"sid":""#);
  let (sid, tail) = tail.split_at(20);
  assert!(sid
    .chars()
    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
  assert_eq!(
    tail,
    r#"","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}2:40"#
  );
  // And its cookie: io=wU_PIhQkK9DOuETEAZnw; Path=/; HttpOnly; SameSite=Strict
  assert_eq!(
    answer.header("set-cookie"),
    Some(format!("io={sid}; Path=/; HttpOnly; SameSite=Strict").as_str())
  );
}

#[tokio::test]
async fn a_caller_with_an_origin_is_allowed_by_name_with_credentials() {
  let site = site();
  let origin = [("origin", "https://insight.example")];
  let answer = send(&site.app, "GET", ENDPOINT, &origin, "").await;
  assert_eq!(
    answer.header("access-control-allow-origin"),
    Some("https://insight.example")
  );
  assert_eq!(
    answer.header("access-control-allow-credentials"),
    Some("true")
  );
  let answer = send(&site.app, "GET", "/socket.io/", &origin, "").await;
  assert_eq!(answer.status, StatusCode::BAD_REQUEST);
  assert_eq!(
    answer.header("access-control-allow-origin"),
    Some("https://insight.example")
  );
}

#[tokio::test]
async fn a_ping_is_ok_and_the_pong_comes_with_the_next_poll() {
  let site = site();
  let session = connect(&site.app).await;
  // Recorded from the live service: "ok" as text/html, then "1:3".
  let answer = post(&site.app, &session, "1:2").await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(answer.body, "ok");
  assert_eq!(answer.header("content-type"), Some("text/html"));
  assert_eq!(answer.header("access-control-allow-origin"), Some("*"));
  assert!(answer
    .header("set-cookie")
    .is_some_and(|cookie| cookie.starts_with("io=")));

  let answer = get(&site.app, &session).await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(answer.body, "1:3");
  assert_eq!(
    answer.header("content-type"),
    Some("text/plain; charset=UTF-8")
  );
}

#[tokio::test]
async fn a_poll_is_held_until_an_event_arrives() {
  let site = site();
  let session = connect(&site.app).await;
  // The Insight UI's first request after the handshake.
  let answer = post(&site.app, &session, r#"22:420["subscribe","inv"]"#).await;
  assert_eq!(answer.body, "ok");

  let poll = held(&site.app, &session);
  settle().await;
  assert!(!poll.is_finished());
  site
    .hub
    .block("000000000000001c00b833020bc19a230abb102d455abb84b84d78bb8c5b83d5");
  let answer = finish(poll).await;
  assert_eq!(
    answer.body,
    r#"78:42["block","000000000000001c00b833020bc19a230abb102d455abb84b84d78bb8c5b83d5"]"#
  );

  // What arrives between two polls waits for the next, in one payload.
  site.hub.block("aa");
  site.hub.block("bb");
  let answer = get(&site.app, &session).await;
  assert_eq!(answer.body, r#"16:42["block","aa"]16:42["block","bb"]"#);
}

#[tokio::test]
async fn several_packets_in_one_post_are_all_taken() {
  let site = site();
  let session = connect(&site.app).await;
  // As socket.io-client batches the emits of one tick.
  let body = concat!(
    r#"23:421["subscribe","sync"]"#,
    r#"34:422["subscribe","dashd/hashblock"]"#,
    "1:2"
  );
  assert_eq!(post(&site.app, &session, body).await.body, "ok");
  site.hub.block("aa");
  let answer = get(&site.app, &session).await;
  assert_eq!(answer.body, r#"1:326:42["dashd/hashblock","aa"]"#);
}

#[tokio::test]
async fn a_client_that_closes_releases_its_poll_with_a_noop() {
  let site = site();
  let session = connect(&site.app).await;
  let poll = held(&site.app, &session);
  settle().await;
  let answer = post(&site.app, &session, "1:1").await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(answer.body, "ok");
  assert_eq!(finish(poll).await.body, "1:6");

  // The session is gone: the reference server's error, as JSON.
  let answer = get(&site.app, &session).await;
  assert_eq!(answer.status, StatusCode::BAD_REQUEST);
  assert_eq!(answer.header("content-type"), Some("application/json"));
  assert_eq!(answer.header("access-control-allow-origin"), Some("*"));
  assert_eq!(answer.body, r#"{"code":1,"message":"Session ID unknown"}"#);
  let answer = post(&site.app, &session, "1:2").await;
  assert_eq!(answer.body, r#"{"code":1,"message":"Session ID unknown"}"#);
}

#[tokio::test]
async fn requests_the_engine_refuses_get_its_error_codes() {
  let site = site();
  for (method, uri, body) in [
    (
      "GET",
      "/socket.io/",
      r#"{"code":0,"message":"Transport unknown"}"#,
    ),
    (
      "GET",
      "/socket.io/?EIO=3&transport=flashsocket",
      r#"{"code":0,"message":"Transport unknown"}"#,
    ),
    (
      "GET",
      "/socket.io/anything/below?transport=nope",
      r#"{"code":0,"message":"Transport unknown"}"#,
    ),
    (
      "GET",
      "/socket.io/?EIO=3&transport=polling&sid=nobody",
      r#"{"code":1,"message":"Session ID unknown"}"#,
    ),
    (
      "POST",
      ENDPOINT,
      r#"{"code":2,"message":"Bad handshake method"}"#,
    ),
    (
      "OPTIONS",
      ENDPOINT,
      r#"{"code":2,"message":"Bad handshake method"}"#,
    ),
    (
      "GET",
      "/socket.io/?EIO=3&transport=websocket",
      r#"{"code":3,"message":"Bad request"}"#,
    ),
  ] {
    let answer = send(&site.app, method, uri, &[], "").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{method} {uri}");
    assert_eq!(answer.header("content-type"), Some("application/json"));
    assert_eq!(answer.body, body, "{method} {uri}");
  }
  // A polling session is not reached with the other transport's name.
  let session = connect(&site.app).await;
  let answer = get(&site.app, &session.replace("polling", "websocket")).await;
  assert_eq!(answer.body, r#"{"code":3,"message":"Bad request"}"#);
}

#[tokio::test]
async fn a_second_poll_at_once_ends_the_session() {
  let site = site();
  let session = connect(&site.app).await;
  let first = held(&site.app, &session);
  settle().await;
  let second = get(&site.app, &session).await;
  assert_eq!(second.status, StatusCode::INTERNAL_SERVER_ERROR);
  assert_eq!(second.body, "");
  assert_eq!(finish(first).await.body, "1:1");
  assert_eq!(
    get(&site.app, &session).await.status,
    StatusCode::BAD_REQUEST
  );
}

#[tokio::test]
async fn a_poll_that_goes_away_ends_the_session() {
  let site = site();
  let session = connect(&site.app).await;
  let poll = held(&site.app, &session);
  settle().await;
  poll.abort();
  let _ = poll.await;
  assert_eq!(
    get(&site.app, &session).await.body,
    r#"{"code":1,"message":"Session ID unknown"}"#
  );
}

#[tokio::test]
async fn a_payload_that_cannot_be_read_ends_the_session() {
  let site = site();
  let session = connect(&site.app).await;
  let poll = held(&site.app, &session);
  settle().await;
  // The request itself is still answered "ok".
  let answer = post(&site.app, &session, "not a payload").await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(answer.body, "ok");
  assert_eq!(finish(poll).await.body, "1:1");
  assert_eq!(
    get(&site.app, &session).await.status,
    StatusCode::BAD_REQUEST
  );
}

#[tokio::test]
async fn a_packet_socket_io_cannot_read_closes_through_the_next_poll() {
  let site = site();
  let session = connect(&site.app).await;
  assert_eq!(post(&site.app, &session, "3:42{").await.body, "ok");
  // A noop and the close, then the session is unknown.
  assert_eq!(get(&site.app, &session).await.body, "1:61:1");
  assert_eq!(
    get(&site.app, &session).await.status,
    StatusCode::BAD_REQUEST
  );

  // With a poll waiting, the close goes out at once.
  let session = connect(&site.app).await;
  let poll = held(&site.app, &session);
  settle().await;
  assert_eq!(post(&site.app, &session, "3:42{").await.body, "ok");
  assert_eq!(finish(poll).await.body, "1:1");
}

#[tokio::test]
async fn a_preflight_names_the_header_the_client_sends() {
  let site = site();
  let session = connect(&site.app).await;
  let answer = send(&site.app, "OPTIONS", &session, &[], "").await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(answer.body, "");
  assert_eq!(
    answer.header("access-control-allow-headers"),
    Some("Content-Type")
  );
  assert_eq!(answer.header("access-control-allow-origin"), Some("*"));
  // Any other method on a session is the reference server's bare 500.
  let answer = send(&site.app, "PUT", &session, &[], "").await;
  assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_body_past_the_limit_is_refused_and_ends_the_session() {
  let site = site();
  let session = connect(&site.app).await;
  let answer = post(&site.app, &session, &"x".repeat(1_000_001)).await;
  assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
  assert_eq!(
    get(&site.app, &session).await.status,
    StatusCode::BAD_REQUEST
  );
}

#[tokio::test]
async fn the_script_transport_wraps_payloads_in_a_callback() {
  let site = site();
  let answer = get(&site.app, &format!("{ENDPOINT}&j=4")).await;
  assert_eq!(answer.status, StatusCode::OK);
  assert!(answer.body.starts_with(r#"___eio[4]("97:0{\"sid\":\""#));
  assert!(answer.body.ends_with(r#"\"pingTimeout\":20000}2:40");"#));
  // This transport sets no CORS headers: a script tag needs none.
  assert_eq!(answer.header("access-control-allow-origin"), None);

  let sid = answer
    .body
    .split_once(r#"\"sid\":\""#)
    .and_then(|(_, rest)| rest.split_once('\\'))
    .map(|(sid, _)| sid.to_owned())
    .expect("sid");
  let session = format!("{ENDPOINT}&j=4&sid={sid}");
  let answer = send(
    &site.app,
    "POST",
    &session,
    &[("content-type", "application/x-www-form-urlencoded")],
    "d=1%3A2",
  )
  .await;
  assert_eq!(answer.body, "ok");
  assert_eq!(get(&site.app, &session).await.body, r#"___eio[4]("1:3");"#);
}

#[tokio::test]
async fn the_client_script_is_served_below_the_endpoint() {
  let site = site();
  let answer = get(&site.app, "/socket.io/socket.io.js").await;
  assert_eq!(answer.status, StatusCode::OK);
  assert_eq!(answer.header("etag"), Some("\"2.5.0\""));
  assert_eq!(answer.body.len(), 62_783);
  let answer = send(
    &site.app,
    "GET",
    "/socket.io/socket.io.js",
    &[("if-none-match", "\"2.5.0\"")],
    "",
  )
  .await;
  assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
  assert_eq!(answer.body, "");
}

#[tokio::test]
async fn without_the_stream_capability_the_endpoint_is_not_there() {
  let app = crate::rest::router(
    crate::tests::app_state(),
    Arc::new(ApiServerMetrics::default()),
    None,
  );
  for uri in [ENDPOINT, "/socket.io/socket.io.js"] {
    assert_eq!(get(&app, uri).await.status, StatusCode::NOT_FOUND, "{uri}");
  }
}

#[tokio::test]
async fn a_quiet_session_is_ended_by_the_sweep() {
  let site = site();
  let session = connect(&site.app).await;
  let poll = held(&site.app, &session);
  settle().await;
  let now = std::time::Instant::now();
  site.hub.sweep(now + Duration::from_secs(44));
  assert!(!poll.is_finished());
  site.hub.sweep(now + Duration::from_secs(46));
  // The waiting poll is told with a close packet.
  assert_eq!(finish(poll).await.body, "1:1");
  assert_eq!(
    get(&site.app, &session).await.status,
    StatusCode::BAD_REQUEST
  );
}
