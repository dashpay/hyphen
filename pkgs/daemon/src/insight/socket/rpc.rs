//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The remote calls of the socket: the `message` event.
//!
//! Insight's host answers `socket.emit('message', {method, params}, callback)`
//! by calling one of the node service's API methods and handing the callback
//! `{result}` or `{error: {message}}`. The live service has this switched on
//! (recorded 2026-12-09: `getBestBlockHash` answered with the tip's hash).
//!
//! The methods are a second API beside the HTTP routes, and their results
//! are the node service's own objects, not the shapes the routes print. The
//! ones served here are those the daemon's existing reads answer; the table
//! below names every method of the host, so that a call with the wrong
//! number of parameters is told so exactly as the host tells it, and a call
//! of a method that is not served gets the host's answer for a method it
//! does not have. A method that writes is never served.
//!
//! The host does not check what a caller sends. A call it cannot answer gets
//! no answer here either.

use serde::Serialize;
use serde_json::Value;

use crate::insight::message::js_string;
use crate::insight::num::{JsNum, JsValue};
use crate::insight::{block, status, InsightError};
use crate::rest::AppState;

/// The host's methods and how many parameters each is registered with.
const METHODS: &[(&str, usize)] = &[
  ("getBlock", 1),
  ("getRawBlock", 1),
  ("getBlockHeader", 1),
  ("getBlockHeaders", 1),
  ("getBlockOverview", 1),
  ("getBlockHashesByTimestamp", 2),
  ("getBestBlockHash", 0),
  ("getBestChainLock", 0),
  ("getSpentInfo", 1),
  ("getMNList", 1),
  ("getInfo", 0),
  ("syncPercentage", 0),
  ("isSynced", 0),
  ("getRawTransaction", 1),
  ("getTransaction", 1),
  ("getDetailedTransaction", 1),
  ("sendTransaction", 1),
  ("estimateFee", 1),
  ("getAddressTxids", 2),
  ("getAddressBalance", 2),
  ("getAddressUnspentOutputs", 2),
  ("getAddressUnspentOutputsPaginated", 2),
  ("getAddressHistory", 2),
  ("getAddressSummary", 1),
  ("generateBlock", 1),
];

/// Names that every JavaScript object answers to. The host looks a method up
/// in a plain object, finds one of these, and reports a parameter count it
/// does not have.
const OBJECT_MEMBERS: &[&str] = &[
  "constructor",
  "hasOwnProperty",
  "isPrototypeOf",
  "propertyIsEnumerable",
  "toLocaleString",
  "toString",
  "valueOf",
  "__defineGetter__",
  "__defineSetter__",
  "__lookupGetter__",
  "__lookupSetter__",
  "__proto__",
];

/// The node's error for a method it does not have.
const NODE_METHOD_NOT_FOUND: &str = "Method not found";

#[derive(Debug, Serialize)]
struct Failure<'a> {
  message: &'a str,
}

/// What the callback is handed: `error`, then `result` unless it is a value
/// JavaScript counts as false, which the host leaves out.
#[derive(Debug, Serialize)]
struct Response<'a, T: Serialize> {
  #[serde(skip_serializing_if = "Option::is_none")]
  error: Option<Failure<'a>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  result: Option<T>,
}

fn failure(message: &str) -> Option<String> {
  serde_json::to_string(&Response::<()> {
    error: Some(Failure { message }),
    result: None,
  })
  .ok()
}

fn result<T: Serialize>(value: T) -> Option<String> {
  serde_json::to_string(&Response {
    error: None,
    result: Some(value),
  })
  .ok()
}

/// The answer of a call that produced nothing JavaScript counts as true.
fn nothing() -> Option<String> {
  Some("{}".to_owned())
}

/// An error of the node service, printed as its `toString()` prints it.
fn node_error(error: &InsightError) -> Option<String> {
  let message = match error {
    InsightError::Coded { message, .. } => message.clone(),
    other => other.parts().1,
  };
  failure(&format!("RPCError: {message}"))
}

/// The length JavaScript reports for `params`, and the parameters when they
/// are a list. A missing or empty `params` is an empty list.
fn parameters(params: Option<&Value>) -> (usize, Option<&[Value]>) {
  const NONE: &[Value] = &[];
  match params {
    Some(Value::Array(items)) => (items.len(), Some(items)),
    Some(Value::String(text)) if !text.is_empty() => (text.encode_utf16().count(), None),
    Some(Value::Object(members)) => match members.get("length").and_then(Value::as_u64) {
      Some(length) if length > 0 => (usize::try_from(length).unwrap_or(usize::MAX), None),
      _ => (0, Some(NONE)),
    },
    _ => (0, Some(NONE)),
  }
}

/// Answer one `message` event. `None` is no answer at all: the host has
/// none for a message that is not an object, or for parameters it cannot
/// pass on.
pub(super) async fn answer(state: &AppState, message: &Value) -> Option<String> {
  let method = match message {
    Value::Null => return None,
    Value::Object(members) => members.get("method"),
    _ => None,
  };
  let name = method.map_or_else(|| "undefined".to_owned(), js_string);
  if OBJECT_MEMBERS.contains(&name.as_str()) {
    return failure("Expected undefined parameter(s)");
  }
  let Some(&(_, expected)) = METHODS.iter().find(|(known, _)| *known == name) else {
    return failure("Method Not Found");
  };
  let (length, list) = parameters(message.get("params"));
  if length != expected {
    return failure(&format!("Expected {expected} parameter(s)"));
  }
  list?;

  match name.as_str() {
    "getBestBlockHash" => match status::tip(state).await {
      Ok(tip) => result(tip.hash),
      Err(error) => node_error(&error),
    },
    "getBestChainLock" => match status::chainlock(state).await {
      Ok(lock) => result(lock),
      Err(error) => node_error(&error),
    },
    "getInfo" => info(state).await,
    "syncPercentage" => match status::progress(state).await {
      Ok(progress) if progress.percentage > 0.0 => result(JsNum(progress.percentage)),
      Ok(_) => nothing(),
      Err(error) => node_error(&error),
    },
    "isSynced" => match status::progress(state).await {
      Ok(progress) if progress.synced => result(true),
      Ok(_) => nothing(),
      Err(error) => node_error(&error),
    },
    // The node dropped the call this method makes; the host passes its
    // error on, as the HTTP route for it does.
    "estimateFee" => failure(&format!("RPCError: {NODE_METHOD_NOT_FOUND}")),
    // The host never answers these two.
    "getMNList" | "getAddressSummary" => None,
    _ => failure("Method Not Found"),
  }
}

/// The node service's `getInfo`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Info<'a> {
  best_block_hash: String,
  blocks: u32,
  chain: &'static str,
  difficulty: JsNum,
  errors: &'a Value,
  version: JsValue<'a>,
  sub_version: &'a Value,
  protocol_version: JsValue<'a>,
  time_offset: JsValue<'a>,
  connections: JsValue<'a>,
  relay_fee: JsValue<'a>,
  network: &'static str,
}

async fn info(state: &AppState) -> Option<String> {
  let tip = match status::tip(state).await {
    Ok(tip) => tip,
    Err(error) => return node_error(&error),
  };
  let Some(snapshot) = state.live_state.network() else {
    return failure("RPCError: Network information is not available yet");
  };
  let node = &snapshot.payload["networkInfo"];
  let network = status::network_name(state);
  result(Info {
    best_block_hash: tip.hash,
    blocks: tip.height,
    // The node's name for the chain. Only the two public networks can be
    // told apart from here.
    chain: if network == "livenet" { "main" } else { "test" },
    difficulty: JsNum(block::difficulty(tip.bits)),
    errors: &node["warnings"],
    version: JsValue(&node["version"]),
    sub_version: &node["subversion"],
    protocol_version: JsValue(&node["protocolversion"]),
    time_offset: JsValue(&node["timeoffset"]),
    connections: JsValue(&node["connections"]),
    relay_fee: JsValue(&node["relayfee"]),
    network,
  })
}

#[cfg(test)]
mod tests {
  use serde_json::{json, Value};

  use super::{answer, METHODS};

  async fn call(message: Value) -> Option<String> {
    answer(&crate::tests::app_state(), &message).await
  }

  /// A state whose index tip is the mainnet block the HTTP samples were
  /// taken at.
  fn tip_state() -> crate::rest::AppState {
    use crate::insight::block::tests::{
      block_row, ser_hash, GENESIS_HASH, TIP_BITS, TIP_HASH, TIP_HEIGHT,
    };
    let mut state = crate::tests::app_state();
    state.hydb = crate::rest::hydb_fake::MemDb::new()
      .with_block(block_row(TIP_HEIGHT, TIP_HASH, GENESIS_HASH, TIP_BITS))
      .with_tip(TIP_HEIGHT, ser_hash(TIP_HASH))
      .into_hydb();
    state
  }

  #[tokio::test]
  async fn an_unknown_method_is_not_found() {
    // Recorded from the reference server for the host's own handler.
    let expected = Some(r#"{"error":{"message":"Method Not Found"}}"#.to_owned());
    assert_eq!(
      call(json!({"method": "nope", "params": []})).await,
      expected
    );
    assert_eq!(call(json!({"method": 5})).await, expected);
    assert_eq!(call(json!({})).await, expected);
    assert_eq!(call(json!("getInfo")).await, expected);
    assert_eq!(call(json!(["getInfo"])).await, expected);
    assert_eq!(call(json!(7)).await, expected);
  }

  #[tokio::test]
  async fn a_message_that_is_nothing_gets_no_answer() {
    assert_eq!(call(Value::Null).await, None);
  }

  #[tokio::test]
  async fn the_wrong_number_of_parameters_is_named() {
    let one = Some(r#"{"error":{"message":"Expected 1 parameter(s)"}}"#.to_owned());
    assert_eq!(
      call(json!({"method": "getBlockHeader", "params": []})).await,
      one
    );
    assert_eq!(call(json!({"method": "getBlockHeader"})).await, one);
    assert_eq!(
      call(json!({"method": "getBlock", "params": ["a", "b"]})).await,
      one
    );
    assert_eq!(
      call(json!({"method": "sendTransaction", "params": null})).await,
      one
    );
    assert_eq!(
      call(json!({"method": "getBestBlockHash", "params": [1]})).await,
      Some(r#"{"error":{"message":"Expected 0 parameter(s)"}}"#.to_owned())
    );
    assert_eq!(
      call(json!({"method": "getAddressBalance", "params": ["X"]})).await,
      Some(r#"{"error":{"message":"Expected 2 parameter(s)"}}"#.to_owned())
    );
    // A method name given as a one-element list reads as its element.
    assert_eq!(
      call(json!({"method": ["getBlock"], "params": []})).await,
      one
    );
  }

  #[tokio::test]
  async fn every_method_of_the_host_checks_its_parameter_count() {
    assert_eq!(METHODS.len(), 25);
    for &(name, expected) in METHODS {
      let params = vec![json!("x"); expected + 1];
      assert_eq!(
        call(json!({"method": name, "params": params})).await,
        Some(format!(
          r#"{{"error":{{"message":"Expected {expected} parameter(s)"}}}}"#
        )),
        "{name}"
      );
    }
  }

  #[tokio::test]
  async fn methods_that_write_are_never_served() {
    let expected = Some(r#"{"error":{"message":"Method Not Found"}}"#.to_owned());
    for name in ["sendTransaction", "generateBlock"] {
      assert_eq!(
        call(json!({"method": name, "params": ["00"]})).await,
        expected
      );
    }
  }

  #[tokio::test]
  async fn names_of_every_object_report_an_undefined_count() {
    let expected = Some(r#"{"error":{"message":"Expected undefined parameter(s)"}}"#.to_owned());
    for name in ["constructor", "toString", "__proto__", "hasOwnProperty"] {
      assert_eq!(
        call(json!({"method": name, "params": []})).await,
        expected,
        "{name}"
      );
    }
  }

  #[tokio::test]
  async fn parameters_that_are_no_list_get_an_error_or_nothing() {
    // A text is as long as its characters; an object as long as it says.
    assert_eq!(
      call(json!({"method": "getBlock", "params": "ab"})).await,
      Some(r#"{"error":{"message":"Expected 1 parameter(s)"}}"#.to_owned())
    );
    assert_eq!(
      call(json!({"method": "getBlock", "params": "a"})).await,
      None
    );
    assert_eq!(
      call(json!({"method": "getBlock", "params": {"length": 1}})).await,
      None
    );
    // Anything without a length is no parameters.
    assert_eq!(
      call(json!({"method": "getBlock", "params": 5})).await,
      Some(r#"{"error":{"message":"Expected 1 parameter(s)"}}"#.to_owned())
    );
  }

  #[tokio::test]
  async fn the_best_block_hash_is_the_indexed_tip() {
    let state = tip_state();
    let tip = crate::insight::status::tip(&state).await.expect("tip");
    assert_eq!(
      answer(&state, &json!({"method": "getBestBlockHash", "params": []})).await,
      // The shape of the live service's answer on 2026-12-09.
      Some(format!(r#"{{"result":"{}"}}"#, tip.hash))
    );
    assert_eq!(
      answer(&state, &json!({"method": "getBestBlockHash"})).await,
      Some(format!(r#"{{"result":"{}"}}"#, tip.hash))
    );
  }

  #[tokio::test]
  async fn sync_methods_leave_out_a_result_that_is_false() {
    let state = tip_state();
    assert_eq!(
      answer(&state, &json!({"method": "syncPercentage"})).await,
      Some(r#"{"result":100}"#.to_owned())
    );
    assert_eq!(
      answer(&state, &json!({"method": "isSynced"})).await,
      Some(r#"{"result":true}"#.to_owned())
    );
    // An index without a tip is at zero percent and not synced.
    assert_eq!(
      call(json!({"method": "syncPercentage"})).await,
      Some("{}".to_owned())
    );
    assert_eq!(
      call(json!({"method": "isSynced"})).await,
      Some("{}".to_owned())
    );
  }

  #[tokio::test]
  async fn node_errors_are_printed_as_the_host_prints_them() {
    assert_eq!(
      call(json!({"method": "getBestChainLock"})).await,
      Some(r#"{"error":{"message":"RPCError: Unable to find any ChainLock"}}"#.to_owned())
    );
    assert_eq!(
      call(json!({"method": "estimateFee", "params": [2]})).await,
      Some(r#"{"error":{"message":"RPCError: Method not found"}}"#.to_owned())
    );
  }

  #[tokio::test]
  async fn methods_the_daemon_does_not_serve_answer_as_missing() {
    let expected = Some(r#"{"error":{"message":"Method Not Found"}}"#.to_owned());
    for (name, params) in [
      ("getBlock", json!(["00"])),
      ("getRawTransaction", json!(["00"])),
      ("getAddressBalance", json!(["X", {}])),
      ("getBlockHashesByTimestamp", json!([2, 1])),
    ] {
      assert_eq!(
        call(json!({"method": name, "params": params})).await,
        expected,
        "{name}"
      );
    }
    // Two methods the host itself never answers.
    assert_eq!(
      call(json!({"method": "getMNList", "params": [1]})).await,
      None
    );
    assert_eq!(
      call(json!({"method": "getAddressSummary", "params": ["X"]})).await,
      None
    );
  }
}
