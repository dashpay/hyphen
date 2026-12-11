//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's two governance routes that work on the caller's own data:
//! `/gobject/check/:hexdata` and `/gobject/deserialize/:hexdata`.
//!
//! Insight hands the data to the node, which checks it as a proposal or
//! prints it back as JSON. Neither answer depends on anything the node
//! knows, apart from its network and its clock, so both are worked out here:
//! the data is read as the node reads it ([`super::nodejson`]) and put
//! through the node's proposal check, message for message.
//!
//! The node is lenient in ways that show in the answers, and they are kept:
//! data that stops being hexadecimal is cut off there without complaint, and
//! JSON that breaks off is used as far as it was read.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use serde::Serialize;

use super::gov::{RpcReply, RPC_INVALID_PARAMETER, RPC_MISC_ERROR};
use super::node::NodeVersion;
use super::nodejson::{NodeJson, Thrown};
use super::{InsightError, InsightResult, Reply};
use crate::rest::AppState;

/// The node's error code for a request it cannot read.
const RPC_PARSE_ERROR: i32 = -32700;
/// The `type` of a proposal, the only kind of object the node checks.
const PROPOSAL: i32 = 1;
/// The most bytes a proposal's data may have.
const MAX_DATA_SIZE: usize = 512;
/// The most bytes a proposal's name may have.
const MAX_NAME_SIZE: usize = 40;
/// A version byte and a hash of twenty bytes.
const ADDRESS_PAYLOAD_LEN: usize = 21;

/// What the node calls white space, in hexadecimal data and in the members
/// of a proposal.
const fn is_space(byte: u8) -> bool {
  matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// The bytes the node makes of hexadecimal text: pairs of digits, with
/// white space allowed before a pair, up to the first thing that is neither.
/// What follows is dropped, as is a last digit without a partner.
fn parse_hex(text: &[u8]) -> Vec<u8> {
  let digit = |byte: u8| char::from(byte).to_digit(16);
  let mut bytes = Vec::with_capacity(text.len() / 2);
  let mut rest = text;
  while let [first, second, ..] = rest {
    if is_space(*first) {
      rest = rest.get(1..).unwrap_or_default();
      continue;
    }
    let (Some(high), Some(low)) = (digit(*first), digit(*second)) else {
      break;
    };
    bytes.push((high << 4 | low) as u8);
    rest = rest.get(2..).unwrap_or_default();
  }
  bytes
}

/// Whether hexadecimal text is hexadecimal all the way: pairs of digits,
/// with white space allowed before a pair and after the last one.
fn is_whole_hex(text: &[u8]) -> bool {
  let mut rest = text;
  loop {
    match rest {
      [] => return true,
      [space, tail @ ..] if is_space(*space) => rest = tail,
      [first, second, tail @ ..] if first.is_ascii_hexdigit() && second.is_ascii_hexdigit() => {
        rest = tail;
      }
      _ => return false,
    }
  }
}

/// The data of a request as the node receives it from Insight.
fn sent_data(hexdata: &str, node: NodeVersion) -> Result<Vec<u8>, InsightError> {
  // Insight's RPC client announces the length of its request in characters
  // and sends it in bytes. With a character outside ASCII the node is left
  // with a request that is cut short, and says it cannot read it.
  if !hexdata.is_ascii() {
    return Err(InsightError::coded(RPC_PARSE_ERROR, "Parse error"));
  }
  // A node from 23 takes text that breaks off as no data at all.
  if node.refuses_broken_hex() && !is_whole_hex(hexdata.as_bytes()) {
    return Ok(Vec::new());
  }
  Ok(parse_hex(hexdata.as_bytes()))
}

/// The time the node holds a proposal's end against, in seconds.
fn node_time() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| {
      i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
    })
}

/// The `type` the node finds in an object's data, or `None` when it finds
/// none. The data is the object itself or, in an older wrapping, the second
/// value of the first value of an array: `[["proposal", {...}]]`.
fn object_type(data: &[u8]) -> Option<i32> {
  if data.is_empty() {
    return None;
  }
  let (read, _) = NodeJson::read(data);
  let object = if read.is_object() {
    &read
  } else {
    read.values().ok()?.first()?.values().ok()?.get(1)?
  };
  object.member("type").ok()?.int32().ok()
}

/// The address versions of the network the daemon serves.
#[derive(Debug, Clone, Copy)]
struct Network {
  key_hash: u8,
  script_hash: u8,
}

impl Network {
  fn of(state: &AppState) -> Self {
    Self {
      key_hash: state.p2pkh_version,
      script_hash: state.p2sh_version,
    }
  }

  /// Whether `text` is an address of this network: Base58Check of a version
  /// byte the network uses and a hash. The check accepts script addresses.
  fn has_address(self, text: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(text) else {
      return false;
    };
    base58ck::decode_check(text).is_ok_and(|payload| {
      payload.len() == ADDRESS_PAYLOAD_LEN
        && payload
          .first()
          .is_some_and(|version| *version == self.key_hash || *version == self.script_hash)
    })
  }
}

/// The node's check of a URL. It was written to fail where Python's
/// `urlparse` fails: on a host with one square bracket and not the other.
fn url_parses(url: &[u8]) -> bool {
  let after_scheme = url
    .iter()
    .position(|byte| *byte == b':')
    .and_then(|colon| url.get(colon + 1..))
    .unwrap_or(url);
  if after_scheme.len() > 2 {
    if let Some(rest) = after_scheme.strip_prefix(b"//") {
      let host = rest
        .split(|byte| matches!(byte, b'/' | b'?' | b'#'))
        .next()
        .unwrap_or_default();
      if host.contains(&b'[') != host.contains(&b']') {
        return false;
      }
    }
  }
  true
}

/// One run of the node's proposal check. Each test adds what it finds wrong
/// to `messages` and says whether it passed.
struct ProposalCheck<'a> {
  json: &'a NodeJson,
  network: Network,
  now: i64,
  node: NodeVersion,
  messages: String,
}

impl<'a> ProposalCheck<'a> {
  fn fail(&mut self, message: &str) -> bool {
    self.messages.push_str(message);
    false
  }

  /// The node catches what its JSON library throws and adds the text to its
  /// messages; the member then counts as not found.
  fn caught<T>(&mut self, result: Result<T, Thrown>) -> Option<T> {
    result
      .map_err(|thrown| {
        self.messages.push_str(&thrown);
        self.messages.push(';');
      })
      .ok()
  }

  /// A member that has to be text. Anything else, a missing member too, is
  /// a complaint of the library's.
  fn text(&mut self, name: &str) -> Option<&'a [u8]> {
    let json = self.json;
    let names_both = self.node.names_both_json_types();
    self.caught(json.member(name).and_then(|member| {
      member.text().map_err(|thrown| {
        if names_both {
          // The library of a node from 23 says what it found instead.
          format!(
            "JSON value of type {} is not of expected type string",
            member.type_name()
          )
          .into()
        } else {
          thrown
        }
      })
    }))
  }

  /// A member that has to be a number. One of another kind is passed over
  /// in silence; a number that does not convert is a complaint.
  fn number<T>(
    &mut self,
    name: &str,
    convert: impl FnOnce(&NodeJson) -> Result<T, Thrown>,
  ) -> Option<T> {
    let json = self.json;
    let member = self.caught(json.member(name))?;
    if !member.is_number() {
      return None;
    }
    self.caught(convert(member))
  }

  fn kind(&mut self) -> bool {
    let Some(kind) = self.number("type", NodeJson::int64) else {
      return self.fail("type field not found;");
    };
    if kind != i64::from(PROPOSAL) {
      return self.fail(&format!("type is not {PROPOSAL};"));
    }
    true
  }

  fn name(&mut self) -> bool {
    let Some(name) = self.text("name") else {
      return self.fail("name field not found;");
    };
    if name.len() > MAX_NAME_SIZE {
      return self.fail(&format!("name exceeds {MAX_NAME_SIZE} characters;"));
    }
    if name.is_empty() {
      return self.fail("name cannot be empty;");
    }
    let allowed = |byte: &u8| {
      matches!(
        byte.to_ascii_lowercase(),
        b'-' | b'_' | b'a'..=b'z' | b'0'..=b'9'
      )
    };
    if !name.iter().all(allowed) {
      return self.fail("name contains invalid characters;");
    }
    true
  }

  fn epochs(&mut self) -> bool {
    let Some(start) = self.number("start_epoch", NodeJson::int64) else {
      return self.fail("start_epoch field not found;");
    };
    let Some(end) = self.number("end_epoch", NodeJson::int64) else {
      return self.fail("end_epoch field not found;");
    };
    if end <= start {
      return self.fail("end_epoch <= start_epoch;");
    }
    if end <= self.now {
      return self.fail("expired;");
    }
    true
  }

  fn amount(&mut self) -> bool {
    let Some(amount) = self.number("payment_amount", NodeJson::real) else {
      return self.fail("payment_amount field not found;");
    };
    // The node's wording; zero is refused with it too.
    if amount <= 0.0 {
      return self.fail("payment_amount is negative;");
    }
    true
  }

  fn address(&mut self) -> bool {
    let Some(address) = self.text("payment_address") else {
      return self.fail("payment_address field not found;");
    };
    if address.iter().any(|byte| is_space(*byte)) {
      return self.fail("payment_address can't have whitespaces;");
    }
    if !self.network.has_address(address) {
      return self.fail("payment_address is invalid;");
    }
    true
  }

  fn url(&mut self) -> bool {
    let Some(url) = self.text("url") else {
      return self.fail("url field not found;");
    };
    if url.iter().any(|byte| is_space(*byte)) {
      return self.fail("url can't have whitespaces;");
    }
    if url.len() < 4 {
      return self.fail("url too short;");
    }
    if !url_parses(url) {
      return self.fail("url invalid;");
    }
    true
  }
}

/// Everything the node's proposal check has against `data`, in its words
/// and its order; `None` when the proposal passes. The check stops at the
/// first test that fails, which adds its own verdict to what it found.
fn proposal_faults(data: &[u8], network: Network, now: i64, node: NodeVersion) -> Option<String> {
  let mut messages = String::new();
  let json = if data.len() > MAX_DATA_SIZE {
    messages.push_str(&format!("data exceeds {MAX_DATA_SIZE} characters;"));
    None
  } else if data.is_empty() {
    None
  } else {
    // Whether the read went well is not asked: an object that broke off is
    // checked as far as it got.
    let (json, _) = NodeJson::read(data);
    if json.is_object() {
      Some(json)
    } else {
      messages.push_str("Proposal must be a JSON object;");
      None
    }
  };
  let Some(json) = json else {
    messages.push_str("JSON parsing error;");
    return Some(messages);
  };
  let mut check = ProposalCheck {
    json: &json,
    network,
    now,
    node,
    messages,
  };
  let verdict = if !check.kind() {
    "Invalid type;"
  } else if !check.name() {
    "Invalid name;"
  } else if !check.epochs() {
    "Invalid start:end range;"
  } else if !check.amount() {
    "Invalid payment amount;"
  } else if !check.address() {
    "Invalid payment address;"
  } else if !check.url() {
    "Invalid URL;"
  } else {
    return None;
  };
  check.messages.push_str(verdict);
  Some(check.messages)
}

/// The node's answer for a proposal that passes.
#[derive(Debug, Serialize)]
struct Checked {
  #[serde(rename = "Object status")]
  status: &'static str,
}

/// The answer to `/gobject/check` for a node whose clock shows `now`.
fn check_at(state: &AppState, hexdata: &str, now: i64) -> InsightResult {
  let node = NodeVersion::of(state);
  let data = sent_data(hexdata, node)?;
  if object_type(&data) != Some(PROPOSAL) {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      "Invalid object type, only proposals can be validated",
    ));
  }
  match proposal_faults(&data, Network::of(state), now, node) {
    Some(messages) => {
      // A node from 23 puts a space before its list of messages.
      let gap = if node.names_both_json_types() {
        " "
      } else {
        ""
      };
      Err(InsightError::coded(
        RPC_INVALID_PARAMETER,
        format!("Invalid proposal data, error messages:{gap}{messages}"),
      ))
    }
    None => Reply::ok(&Checked { status: "OK" }),
  }
}

/// `GET /gobject/check/:hexdata`: the node's `gobject check`, which says
/// whether the data is a proposal the network would take.
///
/// # Errors
///
/// `400` with the node's message: for data that is not a proposal, and for
/// a proposal with everything the check found wrong with it. An address
/// counts as valid when it is one of the daemon's network.
pub(crate) async fn check(
  State(state): State<AppState>,
  Path(hexdata): Path<String>,
) -> InsightResult {
  check_at(&state, &hexdata, node_time())
}

/// The answer to `/gobject/deserialize` beside a node of version `node`.
fn deserialized(hexdata: &str, node: NodeVersion) -> InsightResult {
  let data = sent_data(hexdata, node)?;
  // The node prints whatever the read left behind, whole or not.
  let (read, _) = NodeJson::read(&data);
  let printed = read
    .write()
    .map_err(|thrown| InsightError::coded(RPC_MISC_ERROR, thrown))?;
  // Insight reads the node's reply as UTF-8, which puts a replacement
  // character in place of each byte that is not.
  Reply::ok(&RpcReply::of(String::from_utf8_lossy(&printed)))
}

/// `GET /gobject/deserialize/:hexdata`: the node's reply to `gobject
/// deserialize`, passed on whole. Its result is the data printed again as
/// JSON, in a string.
///
/// # Errors
///
/// `400` with the node's message when the data breaks off between the name
/// of an object's member and its value.
pub(crate) async fn deserialize(
  State(state): State<AppState>,
  Path(hexdata): Path<String>,
) -> InsightResult {
  deserialized(&hexdata, NodeVersion::of(&state))
}

#[cfg(test)]
mod tests {
  use axum::http::StatusCode;
  use serde::Deserialize;

  use super::super::node::tests::set_node_version;
  use super::super::node::NodeVersion;
  use super::super::testing::get;
  use super::{
    check_at, deserialized, is_whole_hex, object_type, parse_hex, proposal_faults, url_parses,
    Network,
  };
  use crate::rest::AppState;

  // What the live service answered on mainnet, between blocks 2585687 and
  // 2585690. Every answer of the two routes that was recorded is in this
  // file.
  const ANSWERS: &str = include_str!("fixtures/mainnet-gobject-answers.json");

  /// A moment shortly after the answers were recorded.
  const NOW: i64 = 1_796_795_300;
  const MAINNET: Network = Network {
    key_hash: 76,
    script_hash: 16,
  };
  const TESTNET: Network = Network {
    key_hash: 140,
    script_hash: 19,
  };
  /// A testnet address and a mainnet script address, both of one hash.
  const TESTNET_ADDRESS: &str = "yLQmwB9hninHD8Ceh2UAqLFWCzirppNLik";
  const SCRIPT_ADDRESS: &str = "7SVyqiBykMKdoNuuf1AehnVxASmtdfqsFF";

  #[derive(Debug, Deserialize)]
  struct Recorded {
    name: String,
    path: String,
    status: u16,
    #[serde(rename = "type")]
    content_type: String,
    /// The second the answer was given in.
    at: i64,
    /// Whether the answer depends on the time of asking.
    clock: bool,
    body: String,
  }

  impl Recorded {
    /// The route and the data of the request.
    fn request(&self) -> (&str, &str) {
      self
        .path
        .strip_prefix("/gobject/")
        .and_then(|rest| rest.split_once('/'))
        .expect("a gobject path")
    }

    /// Whether `body` is the recorded one. A reply the node numbered is
    /// compared up to its number, which is drawn anew for every call.
    fn assert_body(&self, body: &str) {
      if self.request().0 == "deserialize" && self.status == 200 {
        assert_eq!(without_id(body), without_id(&self.body), "{}", self.name);
        assert_ne!(without_id(body), body, "{}", self.name);
      } else {
        assert_eq!(body, self.body, "{}", self.name);
      }
    }
  }

  fn recorded() -> Vec<Recorded> {
    let answers: Vec<Recorded> = serde_json::from_str(ANSWERS).expect("answers json");
    assert_eq!(answers.len(), 26);
    answers
  }

  /// A passed-on node reply up to its `id`.
  fn without_id(body: &str) -> &str {
    let (reply, id) = body
      .rsplit_once(r#","error":null,"id":"#)
      .expect("a node reply");
    let id: u32 = id
      .strip_suffix('}')
      .expect("closing brace")
      .parse()
      .expect("id");
    assert!(id < 100_000);
    reply
  }

  /// A daemon beside the node the answers were recorded from, at 22.0.
  fn state() -> AppState {
    let state = crate::tests::app_state();
    set_node_version(&state, 220_000);
    state
  }

  /// The same daemon beside a node at 24.0.
  fn later_state() -> AppState {
    let state = crate::tests::app_state();
    set_node_version(&state, 240_000);
    state
  }

  const V22: NodeVersion = NodeVersion::V22_0;
  const V24: NodeVersion = NodeVersion::V24_0;

  #[test]
  fn every_recorded_answer_is_given_again_at_its_time() {
    for answer in recorded() {
      let (route, data) = answer.request();
      let result = match route {
        "check" => check_at(&state(), data, answer.at),
        "deserialize" => deserialized(data, V22),
        other => panic!("unexpected route {other}"),
      };
      let (status, body) = match result {
        Ok(reply) => (reply.status, reply.json),
        Err(error) => error.parts(),
      };
      assert_eq!(status.as_u16(), answer.status, "{}", answer.name);
      answer.assert_body(&body);
    }
  }

  #[tokio::test]
  async fn the_routes_answer_as_the_live_service_did() {
    let mut asked = 0;
    for answer in recorded() {
      // The others are right only while their proposal has not run out.
      if answer.clock {
        continue;
      }
      let got = get(state(), &answer.path).await;
      assert_eq!(got.status.as_u16(), answer.status, "{}", answer.name);
      assert_eq!(got.content_type, answer.content_type, "{}", answer.name);
      answer.assert_body(&got.body);
      asked += 1;
    }
    assert_eq!(asked, 18);
  }

  /// The members of the proposal `dashmarket` as mainnet held it when the
  /// answers were recorded, in the order of its data.
  const MEMBERS: [(&str, &str); 7] = [
    ("end_epoch", "1812168566"),
    ("name", r#""dashmarket""#),
    ("payment_address", r#""XpCxNCFmZAXJhYg2FVkC9XFfE8AXkHarFQ""#),
    ("payment_amount", "5"),
    ("start_epoch", "1796496355"),
    ("type", "1"),
    (
      "url",
      r#""https://gov.dashhq.org/p/Fib8UZkxRZPnxGEWjm8p5d7VtyNwazXRtfHpy1GvkbT2/dashmarket""#,
    ),
  ];

  /// That proposal with some members written differently, or left out.
  fn proposal(changed: &[(&str, Option<&str>)]) -> String {
    let members: Vec<String> = MEMBERS
      .iter()
      .filter_map(|(name, value)| {
        let value = changed
          .iter()
          .find(|(changed_name, _)| changed_name == name)
          .map_or(Some(*value), |(_, changed_value)| *changed_value)?;
        Some(format!(r#""{name}":{value}"#))
      })
      .collect();
    format!("{{{}}}", members.join(","))
  }

  fn with(name: &str, value: &str) -> String {
    proposal(&[(name, Some(value))])
  }

  fn without(name: &str) -> String {
    proposal(&[(name, None)])
  }

  fn faults(text: &str) -> Option<String> {
    proposal_faults(text.as_bytes(), MAINNET, NOW, V22)
  }

  /// The body of `/gobject/check` for `text` at [`NOW`].
  fn checked(text: &str) -> String {
    match check_at(&state(), &hex::encode(text), NOW) {
      Ok(reply) => reply.json,
      Err(error) => error.parts().1,
    }
  }

  #[test]
  fn the_proposal_of_these_tests_is_the_one_that_was_sent() {
    let sent = recorded()
      .into_iter()
      .find(|answer| answer.name == "check-real")
      .expect("the real proposal");
    assert_eq!(hex::encode(proposal(&[])), sent.request().1);
    assert_eq!(faults(&proposal(&[])), None);
  }

  #[tokio::test]
  async fn a_proposal_that_never_runs_out_passes_whenever_it_is_asked() {
    // Recorded with the proposal's real end; this one differs in that only.
    let path = format!(
      "/gobject/check/{}",
      hex::encode(with("end_epoch", "99999999999"))
    );
    let answer = get(state(), &path).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    assert!(answer.nosniff);
    assert_eq!(answer.body, r#"{"Object status":"OK"}"#);

    let answer = get(state(), &format!("{path}?callback=cb")).await;
    assert_eq!(answer.content_type, "text/javascript; charset=utf-8");
    assert_eq!(
      answer.body,
      r#"/**/ typeof cb === 'function' && cb({"Object status":"OK"});"#
    );
  }

  // From here on the expected answers follow from the node's source; the
  // recorded ones above cover one case of most messages.

  #[test]
  fn a_proposal_runs_out_in_the_second_of_its_end() {
    let ending = |end: i64| faults(&with("end_epoch", &end.to_string()));
    let expired = Some("expired;Invalid start:end range;".to_owned());
    assert_eq!(ending(NOW + 1), None);
    assert_eq!(ending(NOW), expired);
    assert_eq!(ending(NOW - 1), expired);
    // The start may lie in the future, and both may be negative.
    assert_eq!(faults(&with("start_epoch", &(NOW + 10).to_string())), None);
    assert_eq!(
      faults(&proposal(&[
        ("start_epoch", Some("-5")),
        ("end_epoch", Some("-1"))
      ])),
      expired
    );
  }

  #[test]
  fn each_member_is_refused_in_the_nodes_words() {
    let not_text = "JSON value is not a string as expected;";
    let no_integer = "JSON integer out of range;";
    let long_name = format!(r#""{}""#, "a".repeat(41));
    let escaped_tab = format!(r#""Xp{}tCx""#, '\\');
    let cases: Vec<(String, String)> = vec![
      // name
      (
        without("name"),
        format!("{not_text}name field not found;Invalid name;"),
      ),
      (
        with("name", "5"),
        format!("{not_text}name field not found;Invalid name;"),
      ),
      (
        with("name", "null"),
        format!("{not_text}name field not found;Invalid name;"),
      ),
      (
        with("name", &long_name),
        "name exceeds 40 characters;Invalid name;".to_owned(),
      ),
      (
        with("name", r#""""#),
        "name cannot be empty;Invalid name;".to_owned(),
      ),
      (
        with("name", "\"caf\u{e9}\""),
        "name contains invalid characters;Invalid name;".to_owned(),
      ),
      (
        with("name", r#""a.b""#),
        "name contains invalid characters;Invalid name;".to_owned(),
      ),
      // start_epoch and end_epoch
      (
        without("start_epoch"),
        "start_epoch field not found;Invalid start:end range;".to_owned(),
      ),
      (
        with("start_epoch", r#""1796496355""#),
        "start_epoch field not found;Invalid start:end range;".to_owned(),
      ),
      (
        without("end_epoch"),
        "end_epoch field not found;Invalid start:end range;".to_owned(),
      ),
      (
        with("end_epoch", "true"),
        "end_epoch field not found;Invalid start:end range;".to_owned(),
      ),
      (
        with("end_epoch", "1e10"),
        format!("{no_integer}end_epoch field not found;Invalid start:end range;"),
      ),
      (
        with("end_epoch", "9223372036854775808"),
        format!("{no_integer}end_epoch field not found;Invalid start:end range;"),
      ),
      (
        with("start_epoch", "1812168567"),
        "end_epoch <= start_epoch;Invalid start:end range;".to_owned(),
      ),
      // payment_amount
      (
        without("payment_amount"),
        "payment_amount field not found;Invalid payment amount;".to_owned(),
      ),
      (
        with("payment_amount", r#""5""#),
        "payment_amount field not found;Invalid payment amount;".to_owned(),
      ),
      (
        with("payment_amount", "-1"),
        "payment_amount is negative;Invalid payment amount;".to_owned(),
      ),
      (
        with("payment_amount", "-0.0"),
        "payment_amount is negative;Invalid payment amount;".to_owned(),
      ),
      (
        with("payment_amount", "1e-999"),
        "payment_amount is negative;Invalid payment amount;".to_owned(),
      ),
      // payment_address
      (
        without("payment_address"),
        format!("{not_text}payment_address field not found;Invalid payment address;"),
      ),
      (
        with(
          "payment_address",
          r#""XpCxNCFmZAXJhYg2FVkC9XFfE8AXkHarFQ ""#,
        ),
        "payment_address can't have whitespaces;Invalid payment address;".to_owned(),
      ),
      (
        with("payment_address", &escaped_tab),
        "payment_address can't have whitespaces;Invalid payment address;".to_owned(),
      ),
      (
        with("payment_address", r#""""#),
        "payment_address is invalid;Invalid payment address;".to_owned(),
      ),
      (
        // The last character changed: the checksum no longer fits.
        with("payment_address", r#""XpCxNCFmZAXJhYg2FVkC9XFfE8AXkHarFR""#),
        "payment_address is invalid;Invalid payment address;".to_owned(),
      ),
      (
        with("payment_address", r#""not an address""#),
        "payment_address can't have whitespaces;Invalid payment address;".to_owned(),
      ),
      (
        with("payment_address", r#""notanaddress""#),
        "payment_address is invalid;Invalid payment address;".to_owned(),
      ),
      // url
      (
        without("url"),
        format!("{not_text}url field not found;Invalid URL;"),
      ),
      (
        with("url", r#""https://dash.org/a b""#),
        "url can't have whitespaces;Invalid URL;".to_owned(),
      ),
      (
        with("url", r#""""#),
        "url too short;Invalid URL;".to_owned(),
      ),
      (
        with("url", r#""http://a]/""#),
        "url invalid;Invalid URL;".to_owned(),
      ),
    ];
    for (text, messages) in cases {
      assert_eq!(faults(&text), Some(messages), "{text}");
    }
  }

  #[test]
  fn what_the_node_lets_pass_passes() {
    let long_name = format!(r#""{}""#, "a".repeat(40));
    for text in [
      with("name", &long_name),
      with("name", r#""Dash-Market_2""#),
      with("payment_amount", "0.00000001"),
      with("payment_amount", "1E3"),
      with("payment_amount", "1e-320"),
      with("payment_address", &format!(r#""{SCRIPT_ADDRESS}""#)),
      with("url", r#""abcd""#),
      with("url", r#""http://[::1]/x""#),
      // Members the check does not know, and a second `type`.
      format!(
        r#"{{"more":[1,2],{},"type":2}}"#,
        &proposal(&[])[1..proposal(&[]).len() - 1]
      ),
      // The data may break off once the last member is read.
      proposal(&[])[..proposal(&[]).len() - 1].to_owned(),
      format!("{},", proposal(&[]).trim_end_matches('}')),
      format!("{} trailing", proposal(&[])),
    ] {
      assert_eq!(faults(&text), None, "{text}");
      assert_eq!(checked(&text), r#"{"Object status":"OK"}"#, "{text}");
    }
  }

  #[test]
  fn the_url_test_is_the_nodes() {
    for url in [
      "abcd",
      "http://dash.org",
      "http://[::1]:80/x",
      // Brackets after the host do not count.
      "http://dash.org/[",
      "http://dash.org?]",
      "http://dash.org#[",
      // Nor without the two slashes, nor when nothing follows them.
      "mailto:[",
      "[]]",
      "a://",
      // Only the first colon ends the scheme.
      "x:y://[z",
    ] {
      assert!(url_parses(url.as_bytes()), "{url}");
    }
    for url in ["http://[::1/x", "http://::1]/x", "//[", "x://]?["] {
      assert!(!url_parses(url.as_bytes()), "{url}");
    }
  }

  #[test]
  fn an_address_belongs_to_the_daemons_network() {
    let mainnet = proposal(&[]);
    let testnet = with("payment_address", &format!(r#""{TESTNET_ADDRESS}""#));
    let invalid = Some("payment_address is invalid;Invalid payment address;".to_owned());
    let on = |text: &str, network| proposal_faults(text.as_bytes(), network, NOW, V22);
    assert_eq!(on(&mainnet, MAINNET), None);
    assert_eq!(on(&testnet, MAINNET), invalid);
    assert_eq!(on(&testnet, TESTNET), None);
    assert_eq!(on(&mainnet, TESTNET), invalid);
    // A mainnet script address is none on testnet.
    let script = with("payment_address", &format!(r#""{SCRIPT_ADDRESS}""#));
    assert_eq!(on(&script, TESTNET), invalid);
  }

  // What follows for a node at 24.0 is from its sources. No answer of these
  // two routes was recorded on testnet.
  #[test]
  fn a_later_node_words_its_complaints_differently() {
    // At [`NOW`], so that the proposal has not run out.
    let check = |text: String| match check_at(&later_state(), &hex::encode(text), NOW) {
      Ok(reply) => reply.json,
      Err(error) => error.parts().1,
    };
    // A space before the list of messages.
    assert_eq!(
      check(with("payment_amount", "0")),
      "Invalid proposal data, error messages: payment_amount is negative;Invalid payment amount;. Code:-8"
    );
    // The JSON library names the type it found and the one it wanted.
    assert_eq!(
      check(with("name", "5")),
      "Invalid proposal data, error messages: JSON value of type number is not of expected type string;name field not found;Invalid name;. Code:-8"
    );
    assert_eq!(
      check(without("url")),
      "Invalid proposal data, error messages: JSON value of type null is not of expected type string;url field not found;Invalid URL;. Code:-8"
    );
    // The same three beside a node at 22.0, as recorded there or as its
    // sources say.
    assert_eq!(
      checked(&with("payment_amount", "0")),
      "Invalid proposal data, error messages:payment_amount is negative;Invalid payment amount;. Code:-8"
    );
    assert_eq!(
      checked(&with("name", "5")),
      "Invalid proposal data, error messages:JSON value is not a string as expected;name field not found;Invalid name;. Code:-8"
    );
    // A proposal that passes is answered alike.
    assert_eq!(check(proposal(&[])), r#"{"Object status":"OK"}"#);
    assert_eq!(checked(&proposal(&[])), r#"{"Object status":"OK"}"#);
  }

  #[test]
  fn a_later_node_takes_broken_hexadecimal_as_no_data() {
    assert!(is_whole_hex(b""));
    assert!(is_whole_hex(b"7b7d"));
    assert!(is_whole_hex(b" 7B 7d\t\n"));
    assert!(!is_whole_hex(b"7b7"));
    assert!(!is_whole_hex(b"7b7dz"));
    assert!(!is_whole_hex(b"7 b7d"));
    assert!(!is_whole_hex(b"0x7b"));

    let printed = |data: &str, node| {
      let reply = deserialized(data, node).expect("a reply");
      without_id(&reply.json).to_owned()
    };
    // Whole text reads alike on both.
    assert_eq!(printed("5b315d", V22), r#"{"result":"[1]""#);
    assert_eq!(printed("5b315d", V24), r#"{"result":"[1]""#);
    // Text that breaks off: the older node uses what it could read, the
    // later one nothing, and nothing prints as `null`.
    assert_eq!(printed("5b315dz", V22), r#"{"result":"[1]""#);
    assert_eq!(printed("5b315dz", V24), r#"{"result":"null""#);
    assert_eq!(printed("5b315d7", V24), r#"{"result":"null""#);
    assert_eq!(printed("", V24), printed("", V22));

    // A proposal behind broken text is no proposal to the later node.
    let broken = format!("{}zz", hex::encode(proposal(&[])));
    let refused = |state| {
      check_at(&state, &broken, NOW)
        .expect_err("a refusal")
        .parts()
        .1
    };
    assert_eq!(
      refused(later_state()),
      "Invalid object type, only proposals can be validated. Code:-8"
    );
  }

  #[tokio::test]
  async fn the_route_takes_the_network_from_the_daemon() {
    let mut state = state();
    state.p2pkh_version = TESTNET.key_hash;
    state.p2sh_version = TESTNET.script_hash;
    let testnet = proposal(&[
      ("payment_address", Some(&format!(r#""{TESTNET_ADDRESS}""#))),
      ("end_epoch", Some("99999999999")),
    ]);
    let answer = get(
      state.clone(),
      &format!("/gobject/check/{}", hex::encode(testnet)),
    )
    .await;
    assert_eq!(answer.body, r#"{"Object status":"OK"}"#);
    let mainnet = with("end_epoch", "99999999999");
    let answer = get(state, &format!("/gobject/check/{}", hex::encode(mainnet))).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
      answer.body,
      "Invalid proposal data, error messages:payment_address is invalid;Invalid payment address;. Code:-8"
    );
  }

  #[test]
  fn only_data_with_the_type_of_a_proposal_is_checked() {
    let not_a_proposal = "Invalid object type, only proposals can be validated. Code:-8";
    for text in [
      "",
      "null",
      "5",
      r#""type""#,
      "[]",
      "[[]]",
      r#"[["proposal"]]"#,
      r#"[["proposal",5]]"#,
      "{}",
      r#"{"type":0}"#,
      r#"{"type":2}"#,
      r#"{"type":"1"}"#,
      r#"{"type":1.0}"#,
      r#"{"type":1e0}"#,
      r#"{"type":true}"#,
      r#"{"type":4294967297}"#,
      // The first `type` is the one that counts.
      r#"{"type":2,"type":1}"#,
      r#"{"Type":1}"#,
      r#"{"type""#,
      "not json",
    ] {
      assert_eq!(checked(text), not_a_proposal, "{text}");
    }
    assert_eq!(object_type(br#"{"type":1}"#), Some(1));
    assert_eq!(object_type(br#"{"type":2}"#), Some(2));
    assert_eq!(object_type(br#"{"type":-0}"#), Some(0));
    assert_eq!(object_type(br#"{"type":1,"type":2}"#), Some(1));
    assert_eq!(object_type(br#"{"type":1"#), Some(1));
    // The older wrapping: the second value of the array's first value,
    // which may be an object's as well.
    assert_eq!(object_type(br#"[["proposal",{"type":1}]]"#), Some(1));
    assert_eq!(object_type(br#"[[0,{"type":1},2],3]"#), Some(1));
    assert_eq!(object_type(br#"[{"a":0,"b":{"type":1}}]"#), Some(1));
    assert_eq!(object_type(br#"[[0,{"type":1"#), Some(1));
    assert_eq!(object_type(br#"[[{"type":1},0]]"#), None);
    assert_eq!(object_type(br#"[5,[0,{"type":1}]]"#), None);
  }

  #[test]
  fn a_wrapped_or_oversized_proposal_is_typed_but_not_read() {
    let wrapped = "Invalid proposal data, error messages:Proposal must be a JSON object;JSON parsing error;. Code:-8";
    assert_eq!(checked(r#"[[0,{"type":1}]]"#), wrapped);
    assert_eq!(checked(r#"[{"a":0,"b":{"type":1}}]"#), wrapped);

    // The limit is on the bytes of the data: 512 pass, 513 do not.
    let base = with("url", r#""https://dash.org/""#).len();
    let sized = |size: usize| {
      with(
        "url",
        &format!(r#""https://dash.org/{}""#, "a".repeat(size - base)),
      )
    };
    assert_eq!(sized(512).len(), 512);
    assert_eq!(checked(&sized(512)), r#"{"Object status":"OK"}"#);
    assert_eq!(
      checked(&sized(513)),
      "Invalid proposal data, error messages:data exceeds 512 characters;JSON parsing error;. Code:-8"
    );
  }

  #[test]
  fn hexadecimal_text_is_read_as_far_as_it_goes() {
    assert_eq!(parse_hex(b"7b7d"), b"{}");
    assert_eq!(parse_hex(b"7B7D"), b"{}");
    assert_eq!(parse_hex(b"7b7"), b"{");
    assert_eq!(parse_hex(b"7"), b"");
    assert_eq!(parse_hex(b""), b"");
    assert_eq!(parse_hex(b"zz"), b"");
    assert_eq!(parse_hex(b"7bzz7d"), b"{");
    assert_eq!(parse_hex(b"7b7dz"), b"{}");
    assert_eq!(parse_hex(b"0x7b"), b"");
    // White space may stand before a pair, not inside one.
    assert_eq!(parse_hex(b" 7b 7d"), b"{}");
    assert_eq!(parse_hex(b"\t7b\n7d\x0b\x0c\r"), b"{}");
    assert_eq!(parse_hex(b"7b  7d "), b"{}");
    assert_eq!(parse_hex(b"7 b7d"), b"");
    assert_eq!(parse_hex(b"7b\x007d"), b"{");
    assert_eq!(parse_hex(b"7b 7"), b"{");
  }

  #[tokio::test]
  async fn the_data_is_taken_from_the_path_as_express_decodes_it() {
    // Spaces between the pairs, written as the path has to write them.
    let answer = get(state(), "/gobject/deserialize/5b%2031%205d").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(without_id(&answer.body), r#"{"result":"[1]""#);
    // A plus sign is not a space in a path.
    let answer = get(state(), "/gobject/deserialize/5b+31+5d").await;
    assert_eq!(without_id(&answer.body), r#"{"result":"[]""#);
    // A query string is no part of the data.
    let answer = get(state(), "/gobject/deserialize/5b315d?x=1").await;
    assert_eq!(without_id(&answer.body), r#"{"result":"[1]""#);
    let answer = get(state(), "/gobject/deserialize/5b315d?callback=cb").await;
    assert_eq!(answer.content_type, "text/javascript; charset=utf-8");
    assert!(
      answer
        .body
        .starts_with(r#"/**/ typeof cb === 'function' && cb({"result":"[1]","error":null,"id":"#),
      "{}",
      answer.body
    );
  }

  #[tokio::test]
  async fn data_outside_ascii_never_reaches_the_nodes_reader() {
    for path in [
      "/gobject/check/7b7d%C3%A9",
      "/gobject/deserialize/7b7d%C3%A9",
      "/gobject/deserialize/%E2%82%AC",
    ] {
      let answer = get(state(), path).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8");
      assert_eq!(answer.body, "Parse error. Code:-32700", "{path}");
    }
  }

  #[tokio::test]
  async fn a_path_express_cannot_decode_is_answered_differently() {
    // Express refuses both of these with a page of its own and status 400.
    // Here bytes that are not UTF-8 are refused by the web framework, and a
    // percent sign without two digits behind it is read as itself.
    let answer = get(state(), "/gobject/deserialize/5b5d%E9").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_ne!(answer.body, "Parse error. Code:-32700");
    let answer = get(state(), "/gobject/deserialize/5b5d%zz").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(without_id(&answer.body), r#"{"result":"[]""#);
  }

  #[tokio::test]
  async fn without_data_no_route_matches() {
    for path in ["/gobject/check/", "/gobject/deserialize/", "/gobject/check"] {
      let answer = get(state(), path).await;
      assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
      assert_eq!(
        answer.body,
        format!(r#"{{"status":404,"url":"/insight-api{path}","error":"Not found"}}"#)
      );
    }
  }

  #[tokio::test]
  async fn neither_route_waits_for_governance_to_be_read() {
    // The other governance routes answer 503 in this state.
    let state = state();
    assert!(!state.live.governance);
    let answer = get(state.clone(), "/gobject/deserialize/7b7d").await;
    assert_eq!(without_id(&answer.body), r#"{"result":"{}""#);
    let answer = get(state, "/gobject/check/7b7d").await;
    assert_eq!(
      answer.body,
      "Invalid object type, only proposals can be validated. Code:-8"
    );
  }
}
