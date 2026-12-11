//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The client script, served by the server it talks to.
//!
//! A socket.io server hands out its own client at `/socket.io/socket.io.js`,
//! and the Insight UI loads it from there. The two files in `client/` are the
//! distribution files of `socket.io-client` 2.5.0, which is what the live
//! service serves: the script was compared byte for byte with the one it
//! sent on 2026-12-09. `client/README.md` says where they come from and
//! under which licence.

use axum::body::Body;
use axum::http::header::{
  HeaderMap, HeaderValue, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
};
use axum::http::StatusCode;
use axum::response::Response;

const SCRIPT_PATH: &str = "/socket.io/socket.io.js";
const MAP_PATH: &str = "/socket.io/socket.io.js.map";

static SCRIPT: &[u8] = include_bytes!("client/socket.io.js");
static MAP: &[u8] = include_bytes!("client/socket.io.js.map");

/// The entity tag of both files: the client's version, quoted.
const VERSION_TAG: &str = "\"2.5.0\"";

/// Answer a request for the client script or its source map. `None` for any
/// other path. Like the reference server, this goes by how the path begins
/// and answers every method.
pub(super) fn serve(path: &str, headers: &HeaderMap) -> Option<Response> {
  let (body, content_type, cached) = if path.starts_with(MAP_PATH) {
    (MAP, "application/json", false)
  } else if path.starts_with(SCRIPT_PATH) {
    (SCRIPT, "application/javascript", true)
  } else {
    return None;
  };

  // The reference server compares the header as a whole with its tag.
  if headers
    .get(IF_NONE_MATCH)
    .is_some_and(|tag| tag == VERSION_TAG)
  {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    return Some(response);
  }

  let mut response = Response::new(Body::from(body));
  let headers = response.headers_mut();
  if cached {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=0"));
  }
  headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
  headers.insert(ETAG, HeaderValue::from_static(VERSION_TAG));
  Some(response)
}

#[cfg(test)]
mod tests {
  use axum::http::header::{HeaderMap, HeaderValue, IF_NONE_MATCH};
  use axum::http::StatusCode;

  use super::{serve, MAP, SCRIPT};

  fn header<'a>(response: &'a axum::response::Response, name: &str) -> Option<&'a str> {
    response
      .headers()
      .get(name)
      .map(|value| value.to_str().expect("header text"))
  }

  #[test]
  fn the_script_is_the_release_the_live_service_serves() {
    // The length and the banner of the file recorded from the live service.
    assert_eq!(SCRIPT.len(), 62_783);
    assert!(SCRIPT.starts_with(b"/*!\n * Socket.IO v2.5.0\n"));
    assert!(SCRIPT.ends_with(b"//# sourceMappingURL=socket.io.js.map\n"));
    assert!(MAP.starts_with(b"{\"version\":3,"));
  }

  #[test]
  fn the_script_goes_out_with_the_reference_servers_headers() {
    let response = serve("/socket.io/socket.io.js", &HeaderMap::new()).expect("script");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
      header(&response, "content-type"),
      Some("application/javascript")
    );
    assert_eq!(header(&response, "etag"), Some("\"2.5.0\""));
    assert_eq!(
      header(&response, "cache-control"),
      Some("public, max-age=0")
    );

    let response = serve("/socket.io/socket.io.js.map", &HeaderMap::new()).expect("map");
    assert_eq!(header(&response, "content-type"), Some("application/json"));
    assert_eq!(header(&response, "etag"), Some("\"2.5.0\""));
    assert_eq!(header(&response, "cache-control"), None);
  }

  #[test]
  fn a_matching_tag_is_answered_not_modified() {
    let mut headers = HeaderMap::new();
    headers.insert(IF_NONE_MATCH, HeaderValue::from_static("\"2.5.0\""));
    let response = serve("/socket.io/socket.io.js", &headers).expect("script");
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    headers.insert(IF_NONE_MATCH, HeaderValue::from_static("\"2.4.0\""));
    let response = serve("/socket.io/socket.io.js", &headers).expect("script");
    assert_eq!(response.status(), StatusCode::OK);
  }

  #[test]
  fn other_paths_are_not_the_clients() {
    assert!(serve("/socket.io/", &HeaderMap::new()).is_none());
    assert!(serve("/socket.io/socket.io.slim.js", &HeaderMap::new()).is_none());
    // The reference server goes by the start of the path.
    assert!(serve("/socket.io/socket.io.js?v=1", &HeaderMap::new()).is_some());
  }
}
