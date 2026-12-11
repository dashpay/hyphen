//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight API compatibility layer, served under `/insight-api`.
//!
//! This is a second public API beside `/api/v1`. Its contract is not Hyphen's:
//! it is the contract of the Insight API service, reproduced so that a client
//! written against Insight keeps working when the host behind it changes.
//! Where the two disagree on style (coin amounts as doubles, Unix timestamps,
//! offset paging, plain-text errors), this module follows Insight on purpose,
//! and the REST guide's rules for `/api/v1` do not apply here.
//!
//! The answers come from the same index and live state as `/api/v1`; nothing
//! here asks the node at request time. `contrib/doc/insight-api.md` lists
//! every Insight route, where its data comes from, and what is not ported.

mod addr;
mod asm;
mod block;
mod blocks;
mod fixed;
mod gov;
mod govdata;
mod message;
mod node;
mod nodejson;
mod nodesort;
mod num;
mod pools;
pub(crate) mod socket;
mod special;
mod status;
mod tx;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{OriginalUri, Request};
use axum::http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Router;
use serde::Serialize;

use crate::rest::error::ApiError;
use crate::rest::AppState;

/// The path the compatibility layer is mounted under.
pub(crate) const ROUTE_PREFIX: &str = "/insight-api";

/// The Insight API release whose behaviour this module reproduces. Reported
/// by `/version` and as `insightversion` in `/status`.
pub(crate) const INSIGHT_VERSION: &str = "4.0.8";

const JSON_TYPE: &str = "application/json; charset=utf-8";
const SCRIPT_TYPE: &str = "text/javascript; charset=utf-8";
const TEXT_TYPE: &str = "text/html; charset=utf-8";
const NOSNIFF: &str = "x-content-type-options";

/// Registers a route the way Insight's web framework matches one: with or
/// without a slash at the end. Clients rely on it; a wallet library asks for
/// `/addr/<address>/?noTxList=1`.
pub(crate) trait Paths: Sized {
  /// Add `path`, and `path` followed by a slash, for the same handlers.
  fn path(self, path: &str, methods: MethodRouter<AppState>) -> Self;
}

impl Paths for Router<AppState> {
  fn path(self, path: &str, methods: MethodRouter<AppState>) -> Self {
    self
      .route(path, methods.clone())
      .route(&format!("{path}/"), methods)
  }
}

/// Build the Insight-compatible router. The caller nests it under
/// [`ROUTE_PREFIX`].
pub(crate) fn router(state: AppState) -> Router {
  Router::new()
    .path("/status", get(status::show))
    .path("/sync", get(status::sync))
    .path("/peer", get(status::peer))
    .path("/version", get(status::version))
    .path("/blocks", get(blocks::list))
    .path("/block/{blockHash}", get(block::show))
    .path("/rawblock/{blockHash}", get(block::show_raw))
    .path("/block-index/{height}", get(block::block_index))
    .path("/block-headers/{blockIdentifier}", get(block::headers))
    .path(
      "/block-headers/{blockIdentifier}/{nbOfBlock}",
      get(block::headers_counted),
    )
    .path("/tx/{txid}", get(tx::show))
    .path("/rawtx/{txid}", get(tx::show_raw))
    .path("/txs", get(tx::list))
    .merge(addr::routes())
    .path("/masternodes/list", get(fixed::masternodes))
    .path("/masternodes/validate/{payee}", get(fixed::masternodes))
    .path("/utils/estimatefee", get(fixed::estimate_fee))
    .path("/sporks", get(status::sporks))
    .path(
      "/messages/verify",
      get(message::verify).post(message::verify_posted),
    )
    .path("/gobject/list", get(gov::list))
    .path("/gobject/list/{filter}", get(gov::list_filtered))
    .path("/gobject/get/{hash}", get(gov::show))
    .path("/gobject/check/{hexdata}", get(govdata::check))
    .path("/gobject/deserialize/{hexdata}", get(govdata::deserialize))
    .path("/gobject/info", get(gov::info))
    .path("/gobject/count", get(gov::count))
    .path("/gobject/votes/current/{hash}", get(gov::current_votes))
    .path("/governance/budget/{blockindex}", get(gov::budget))
    .fallback(not_found)
    .method_not_allowed_fallback(not_found)
    .layer(middleware::from_fn(envelope))
    .with_state(state)
}

/// A JSON answer, kept as text until the response envelope is applied.
///
/// Insight answers through Express's `res.jsonp`, which wraps the JSON in a
/// function call when the request names a `callback`. A handler cannot see the
/// query string of every request, so it returns the JSON text and the
/// [`envelope`] middleware finishes the response.
///
/// One route answers through `res.json` instead: its body is JSON whatever
/// the request says, and it goes out without the `nosniff` header that
/// `res.jsonp` adds. `jsonp` tells the two apart.
#[derive(Debug, Clone)]
pub(crate) struct Reply {
  pub(crate) status: StatusCode,
  pub(crate) json: String,
  jsonp: bool,
}

impl Reply {
  /// Serialize `value` as the body of a `200` answer.
  pub(crate) fn ok<T: Serialize>(value: &T) -> Result<Self, InsightError> {
    Self::with_status(StatusCode::OK, value)
  }

  /// Serialize `value` as the body of a `200` answer that is never wrapped
  /// in a callback: Express's `res.json`.
  pub(crate) fn plain<T: Serialize>(value: &T) -> Result<Self, InsightError> {
    let mut reply = Self::with_status(StatusCode::OK, value)?;
    reply.jsonp = false;
    Ok(reply)
  }

  fn with_status<T: Serialize>(status: StatusCode, value: &T) -> Result<Self, InsightError> {
    let json = serde_json::to_string(value).map_err(|e| {
      tracing::error!(detail = %e, "serialize Insight answer");
      InsightError::unavailable("Internal error")
    })?;
    Ok(Self {
      status,
      json,
      jsonp: true,
    })
  }
}

impl IntoResponse for Reply {
  fn into_response(self) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = self.status;
    response.extensions_mut().insert(self);
    response
  }
}

/// A failed request, answered the way Insight's `handleErrors` does: a short
/// plain-text body, never JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InsightError {
  /// `404 Not found`.
  NotFound,
  /// `400 <message>. Code:<code>` — an error the node would have reported
  /// with a JSON-RPC error code.
  Coded { code: i32, message: String },
  /// `503 <message>` — an error without a code.
  Unavailable(String),
  /// An error Express answers by itself, outside Insight's error handling: a
  /// request body it cannot read (`400`, `413`) or a handler that threw
  /// (`500`). Insight's host prints a page with a stack trace; here the body
  /// is the first line of it.
  Express { status: StatusCode, message: String },
}

impl InsightError {
  pub(crate) fn coded(code: i32, message: impl Into<String>) -> Self {
    Self::Coded {
      code,
      message: message.into(),
    }
  }

  pub(crate) fn unavailable(message: impl Into<String>) -> Self {
    Self::Unavailable(message.into())
  }

  pub(crate) fn express(status: StatusCode, message: impl Into<String>) -> Self {
    Self::Express {
      status,
      message: message.into(),
    }
  }

  /// The status and body text of this error.
  pub(crate) fn parts(&self) -> (StatusCode, String) {
    match self {
      Self::NotFound => (StatusCode::NOT_FOUND, "Not found".to_owned()),
      Self::Coded { code, message } => (StatusCode::BAD_REQUEST, format!("{message}. Code:{code}")),
      Self::Unavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message.clone()),
      Self::Express { status, message } => (*status, message.clone()),
    }
  }
}

impl IntoResponse for InsightError {
  fn into_response(self) -> Response {
    let (status, text) = self.parts();
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = status;
    response
      .headers_mut()
      .insert(CONTENT_TYPE, HeaderValue::from_static(TEXT_TYPE));
    response
  }
}

/// Storage and readiness failures have no Insight counterpart with a code, so
/// they surface as Insight's uncoded error: `503` with the message.
impl From<ApiError> for InsightError {
  fn from(err: ApiError) -> Self {
    if err.status == StatusCode::NOT_FOUND {
      Self::NotFound
    } else {
      Self::Unavailable(err.message)
    }
  }
}

pub(crate) type InsightResult = Result<Reply, InsightError>;

/// Map a storage error onto Insight's uncoded error.
pub(crate) fn db_err(err: hyphen_db::HyDbError, context: &'static str) -> InsightError {
  crate::rest::hydb::hydb_err(err, context).into()
}

/// Apply what every Insight response carries: the CORS headers, the empty
/// `204` for `OPTIONS`, and the JSON or JSONP body of a [`Reply`].
async fn envelope(request: Request, next: Next) -> Response {
  let callback = jsonp_callback(request.uri().query());
  let mut response = if request.method() == Method::OPTIONS {
    StatusCode::NO_CONTENT.into_response()
  } else {
    next.run(request).await
  };

  if let Some(reply) = response.extensions_mut().remove::<Reply>() {
    let jsonp = reply.jsonp;
    let (body, content_type) = match callback.filter(|_| jsonp) {
      Some(callback) => (jsonp_body(&callback, &reply.json), SCRIPT_TYPE),
      None => (reply.json, JSON_TYPE),
    };
    *response.body_mut() = Body::from(body);
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    if jsonp {
      headers.insert(
        HeaderName::from_static(NOSNIFF),
        HeaderValue::from_static("nosniff"),
      );
    }
  }

  let headers = response.headers_mut();
  headers.insert(
    HeaderName::from_static("access-control-allow-origin"),
    HeaderValue::from_static("*"),
  );
  headers.insert(
    HeaderName::from_static("access-control-allow-methods"),
    HeaderValue::from_static("GET, HEAD, PUT, POST, OPTIONS"),
  );
  headers.insert(
    HeaderName::from_static("access-control-allow-headers"),
    HeaderValue::from_static(
      "Origin, X-Requested-With, Content-Type, Accept, Content-Length, Cache-Control, cf-connecting-ip",
    ),
  );
  response
}

/// The `callback` query parameter, restricted to the characters Express
/// allows in a JSONP callback name. `None` when absent or empty.
fn jsonp_callback(query: Option<&str>) -> Option<String> {
  let raw = query_param(query, "callback")?;
  if raw.is_empty() {
    return None;
  }
  Some(
    raw
      .chars()
      .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '[' | ']'))
      .collect(),
  )
}

/// Wrap JSON text as Express's `res.jsonp` does.
fn jsonp_body(callback: &str, json: &str) -> String {
  // U+2028 and U+2029 are legal in JSON but end a line in JavaScript.
  let json = json
    .replace('\u{2028}', "\\u2028")
    .replace('\u{2029}', "\\u2029");
  format!("/**/ typeof {callback} === 'function' && {callback}({json});")
}

/// The first value of one query parameter, percent-decoded.
pub(crate) fn query_param(query: Option<&str>, name: &str) -> Option<String> {
  url::form_urlencoded::parse(query?.as_bytes())
    .find(|(key, _)| key == name)
    .map(|(_, value)| value.into_owned())
}

#[derive(Debug, Serialize)]
struct NotFoundBody {
  status: u16,
  url: String,
  error: &'static str,
}

/// Insight's catch-all: a JSON body naming the URL that matched no route.
async fn not_found(OriginalUri(uri): OriginalUri) -> InsightResult {
  let url = uri
    .path_and_query()
    .map_or_else(|| uri.path().to_owned(), |pq| pq.as_str().to_owned());
  Reply::with_status(
    StatusCode::NOT_FOUND,
    &NotFoundBody {
      status: 404,
      url,
      error: "Not found",
    },
  )
}

/// JavaScript's `parseInt(text)` without a radix: leading whitespace, an
/// optional sign, an optional `0x` for base sixteen, then as many digits as
/// there are. `None` is `NaN`.
pub(crate) fn js_parse_int(text: &str) -> Option<i64> {
  let trimmed = text.trim_start();
  let (negative, rest) = match trimmed.as_bytes().first() {
    Some(b'-') => (true, &trimmed[1..]),
    Some(b'+') => (false, &trimmed[1..]),
    _ => (false, trimmed),
  };
  let (radix, rest) = match rest.get(..2) {
    Some("0x" | "0X") => (16, &rest[2..]),
    _ => (10, rest),
  };
  let digits: &str = rest
    .find(|c: char| !c.is_digit(radix))
    .map_or(rest, |end| &rest[..end]);
  if digits.is_empty() {
    return None;
  }
  // Anything too long for an i64 is far outside every range checked later.
  let magnitude = i64::from_str_radix(digits, radix).unwrap_or(i64::MAX);
  Some(if negative { -magnitude } else { magnitude })
}

/// Escape a request value for an error body.
///
/// Insight's errors are `text/html` and quote what the caller sent. Insight
/// quotes it raw, which lets a crafted link put markup on the service's
/// origin; here the three characters that can start markup are escaped. No
/// well-formed identifier contains them, so only such requests differ.
pub(crate) fn html_text(value: &str) -> String {
  value
    .replace('&', "&amp;")
    .replace('<', "&lt;")
    .replace('>', "&gt;")
}

/// The current time in whole seconds, rounded as `Math.round(Date.now() /
/// 1000)` rounds it.
pub(crate) fn unix_now() -> i64 {
  let millis = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_millis());
  i64::try_from((millis + 500) / 1000).unwrap_or(i64::MAX)
}

/// The error for a request whose reads straddled a chain reorganisation.
/// Insight has no such case; the caller is told to try again.
pub(crate) fn reorganised() -> InsightError {
  InsightError::unavailable("Chain reorganised during the request, try again")
}

#[cfg(test)]
pub(crate) mod testing {
  //! Shared helpers for the handler tests: drive the real router and read
  //! back status, headers and body.

  use axum::body::Body;
  use axum::http::{Request, StatusCode};
  use tower::ServiceExt as _;

  use crate::rest::AppState;

  pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) content_type: String,
    /// Whether the answer carries `X-Content-Type-Options: nosniff`.
    pub(crate) nosniff: bool,
    pub(crate) body: String,
  }

  /// Send one request through the router as it is mounted in the daemon.
  pub(crate) async fn call(state: AppState, method: &str, path: &str) -> Answer {
    let request = Request::builder()
      .method(method)
      .uri(format!("{}{path}", super::ROUTE_PREFIX))
      .body(Body::empty())
      .expect("request");
    send(state, request).await
  }

  /// Send one POST with a body, and a content type when one is given.
  pub(crate) async fn post(
    state: AppState,
    path: &str,
    content_type: Option<&str>,
    body: &str,
  ) -> Answer {
    let mut request = Request::builder()
      .method("POST")
      .uri(format!("{}{path}", super::ROUTE_PREFIX));
    if let Some(content_type) = content_type {
      request = request.header("content-type", content_type);
    }
    let request = request.body(Body::from(body.to_owned())).expect("request");
    send(state, request).await
  }

  async fn send(state: AppState, request: Request<Body>) -> Answer {
    let app = axum::Router::new().nest(super::ROUTE_PREFIX, super::router(state));
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let content_type = response
      .headers()
      .get("content-type")
      .map(|v| v.to_str().expect("header text").to_owned())
      .unwrap_or_default();
    let nosniff = response
      .headers()
      .get("x-content-type-options")
      .is_some_and(|value| value == "nosniff");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
      .await
      .expect("body");
    Answer {
      status,
      content_type,
      nosniff,
      body: String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
    }
  }

  pub(crate) async fn get(state: AppState, path: &str) -> Answer {
    call(state, "GET", path).await
  }
}

#[cfg(test)]
mod tests {
  use axum::http::StatusCode;

  use super::testing::{call, get};
  use super::{js_parse_int, jsonp_callback};

  // Expected bodies below are the live service's answers to the same
  // requests, byte for byte.

  #[tokio::test]
  async fn unknown_route_answers_with_the_json_not_found_body() {
    let answer = get(crate::tests::app_state(), "/nope").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    assert_eq!(
      answer.body,
      r#"{"status":404,"url":"/insight-api/nope","error":"Not found"}"#
    );
  }

  #[tokio::test]
  async fn a_slash_at_the_end_of_a_path_changes_nothing() {
    // Insight's web framework matches a route with or without it.
    for (with, without) in [
      ("/version/", "/version"),
      ("/version/?callback=cb", "/version?callback=cb"),
      ("/peer/", "/peer"),
      ("/masternodes/list/", "/masternodes/list"),
      ("/tx/zz/", "/tx/zz"),
      ("/addr/abc/?noTxList=1", "/addr/abc?noTxList=1"),
      ("/addr/abc/balance/", "/addr/abc/balance"),
      ("/block-index/abc/", "/block-index/abc"),
    ] {
      let slashed = get(crate::tests::app_state(), with).await;
      let plain = get(crate::tests::app_state(), without).await;
      assert_eq!(slashed.status, plain.status, "{with}");
      assert_eq!(slashed.content_type, plain.content_type, "{with}");
      assert_eq!(slashed.body, plain.body, "{with}");
      assert_ne!(slashed.status, StatusCode::NOT_FOUND, "{with}");
    }
    // Two slashes, or a slash where a value belongs, are still no route.
    let answer = get(crate::tests::app_state(), "/version//").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let answer = get(crate::tests::app_state(), "/addr/").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
  }

  #[tokio::test]
  async fn unknown_route_keeps_the_query_string_in_the_url() {
    let answer = get(crate::tests::app_state(), "/addr/?x=1").await;
    assert_eq!(
      answer.body,
      r#"{"status":404,"url":"/insight-api/addr/?x=1","error":"Not found"}"#
    );
  }

  #[tokio::test]
  async fn a_method_no_route_takes_is_not_found_too() {
    let answer = call(crate::tests::app_state(), "DELETE", "/version").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(
      answer.body,
      r#"{"status":404,"url":"/insight-api/version","error":"Not found"}"#
    );
  }

  #[tokio::test]
  async fn options_is_an_empty_204_with_the_cors_headers() {
    let app = axum::Router::new().nest(
      super::ROUTE_PREFIX,
      super::router(crate::tests::app_state()),
    );
    let request = axum::http::Request::builder()
      .method("OPTIONS")
      .uri("/insight-api/version")
      .body(axum::body::Body::empty())
      .expect("request");
    let response = tower::ServiceExt::oneshot(app, request)
      .await
      .expect("response");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let header = |name: &str| {
      response
        .headers()
        .get(name)
        .map(|v| v.to_str().expect("header text").to_owned())
    };
    assert_eq!(header("access-control-allow-origin").as_deref(), Some("*"));
    assert_eq!(
      header("access-control-allow-methods").as_deref(),
      Some("GET, HEAD, PUT, POST, OPTIONS")
    );
    assert_eq!(
      header("access-control-allow-headers").as_deref(),
      Some("Origin, X-Requested-With, Content-Type, Accept, Content-Length, Cache-Control, cf-connecting-ip")
    );
  }

  #[tokio::test]
  async fn a_callback_turns_the_answer_into_jsonp() {
    let answer = get(crate::tests::app_state(), "/version?callback=foo").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "text/javascript; charset=utf-8");
    assert_eq!(
      answer.body,
      r#"/**/ typeof foo === 'function' && foo({"version":"4.0.8"});"#
    );
  }

  #[test]
  fn callback_names_lose_characters_express_removes() {
    assert_eq!(
      jsonp_callback(Some("callback=a.b%5B0%5D")).as_deref(),
      Some("a.b[0]")
    );
    assert_eq!(
      jsonp_callback(Some("x=1&callback=alert(1)//")).as_deref(),
      Some("alert1")
    );
    assert_eq!(jsonp_callback(Some("callback=")), None);
    assert_eq!(jsonp_callback(Some("q=getInfo")), None);
    assert_eq!(jsonp_callback(None), None);
  }

  #[test]
  fn parse_int_reads_a_leading_integer() {
    assert_eq!(js_parse_int("100"), Some(100));
    assert_eq!(js_parse_int("12abc"), Some(12));
    assert_eq!(js_parse_int("-1"), Some(-1));
    assert_eq!(js_parse_int(" 7"), Some(7));
    assert_eq!(js_parse_int("abc"), None);
    assert_eq!(js_parse_int(""), None);
    // Without a radix, a `0x` prefix means base sixteen.
    assert_eq!(js_parse_int("0x64"), Some(100));
    assert_eq!(js_parse_int("-0X10"), Some(-16));
    assert_eq!(js_parse_int("0x"), None);
    assert_eq!(js_parse_int("0xg"), None);
    assert_eq!(js_parse_int("012"), Some(12));
  }

  #[tokio::test]
  async fn markup_in_a_request_value_is_escaped_in_the_error() {
    let answer = get(
      crate::tests::app_state(),
      "/tx/%3Cimg%20src=x%20onerror=alert(1)%3E",
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
      answer.body,
      "parameter 1 must be of length 64 (not 28, for '&lt;img src=x onerror=alert(1)&gt;'). Code:-8"
    );
  }
}
