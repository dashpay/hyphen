//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's governance routes: `/gobject/...` and `/governance/budget`.
//!
//! Insight forwards each of these to the node and reshapes the answer. Here
//! they are answered from what the governance refresh already keeps: the
//! proposals as the node listed them, their current votes, and the node's own
//! summary (parameters, totals, triggers). The superblock budget is computed.
//!
//! Three things are fixed rather than read, each on purpose:
//!
//! - The valid, delete and endorsed tallies of an object are always zero.
//!   Proposals are voted on with the funding signal; the other three are
//!   unused in practice and the proposal list does not carry them.
//! - Where Insight passes the node's JSON-RPC reply on whole, the reply's
//!   `id` is the number Insight's client drew for that call. It is drawn here
//!   the same way and means as little.
//! - `/gobject/votes/:hash` is not served. The node no longer has the call
//!   behind it, so the live service answers every request with an error.
//!
//! The two routes that work on data the caller sends, `/gobject/check` and
//! `/gobject/deserialize`, are in [`super::govdata`].

use std::cmp::Ordering;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};
use serde_json::Value;

use super::node::{self, Chain, NodeVersion};
use super::num::{js_parse_float, JsNum, JsValue};
use super::{html_text, InsightError, InsightResult, Reply};
use crate::live::state::GovernanceSummary;
use crate::rest::{AppState, LiveFeature};

/// The node's error code for a bad parameter.
pub(super) const RPC_INVALID_PARAMETER: i32 = -8;
/// The node's error code for a parameter of the wrong JSON type, and for
/// anything else its JSON library refuses to do.
pub(super) const RPC_MISC_ERROR: i32 = -1;
const HASH_HEX_LEN: usize = 64;
/// The `type` a proposal's data carries, and a trigger's.
const PROPOSAL: f64 = 1.0;
const TRIGGER: f64 = 2.0;
/// Insight's RPC client numbers a request with `parseInt(Math.random() *
/// 100000)`.
const REQUEST_ID_RANGE: u64 = 100_000;

/// The node's JSON-RPC reply, which Insight passes on whole for the calls it
/// does not reshape.
#[derive(Debug, Serialize)]
pub(super) struct RpcReply<T: Serialize> {
  result: T,
  error: Option<()>,
  id: u32,
}

impl<T: Serialize> RpcReply<T> {
  pub(super) fn of(result: T) -> Self {
    Self {
      result,
      error: None,
      id: request_id(),
    }
  }
}

/// A request number as Insight's RPC client would have drawn it: any integer
/// below one hundred thousand. Nothing depends on which one.
fn request_id() -> u32 {
  static SEQUENCE: AtomicU64 = AtomicU64::new(0);
  let clock = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_nanos() as u64);
  let step = SEQUENCE.fetch_add(0x9e37_79b9_7f4a_7c15, AtomicOrdering::Relaxed);
  // Mix the two so that neighbouring requests do not get neighbouring ids.
  let mut mixed = clock ^ step;
  mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
  mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
  mixed ^= mixed >> 31;
  (mixed % REQUEST_ID_RANGE) as u32
}

/// A value taken from the node's JSON, printed the way Insight prints it
/// after parsing.
#[derive(Debug)]
struct Passed(Value);

impl Serialize for Passed {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    JsValue(&self.0).serialize(serializer)
  }
}

/// One member of a JSON object, or `None` when the object has no such
/// member. Insight copies a missing member as `undefined`, which its JSON
/// then leaves out.
fn member(object: &Value, name: &str) -> Option<Passed> {
  object.get(name).cloned().map(Passed)
}

/// The seven members Insight copies out of an object's data, in its order.
#[derive(Debug, Serialize)]
struct DataObject {
  #[serde(skip_serializing_if = "Option::is_none")]
  end_epoch: Option<Passed>,
  #[serde(skip_serializing_if = "Option::is_none")]
  name: Option<Passed>,
  #[serde(skip_serializing_if = "Option::is_none")]
  payment_address: Option<Passed>,
  #[serde(skip_serializing_if = "Option::is_none")]
  payment_amount: Option<Passed>,
  #[serde(skip_serializing_if = "Option::is_none")]
  start_epoch: Option<Passed>,
  #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
  kind: Option<Passed>,
  #[serde(skip_serializing_if = "Option::is_none")]
  url: Option<Passed>,
}

impl DataObject {
  fn of(data: &Value) -> Self {
    Self {
      end_epoch: member(data, "end_epoch"),
      name: member(data, "name"),
      payment_address: member(data, "payment_address"),
      payment_amount: member(data, "payment_amount"),
      start_epoch: member(data, "start_epoch"),
      kind: member(data, "type"),
      url: member(data, "url"),
    }
  }
}

/// The data of a governance object as Insight reads it from `DataHex`: the
/// JSON object itself, or, in the older wrapping `[["proposal", {...}]]`, the
/// object inside. `None` when the hex or the JSON does not parse; Insight
/// fails the whole request on such an object, here it is passed over.
fn object_data(node: &Value) -> Option<Value> {
  let bytes = hex::decode(node.get("DataHex")?.as_str()?).ok()?;
  match serde_json::from_slice::<Value>(&bytes).ok()? {
    Value::Array(items) => Some(
      items
        .first()
        .and_then(|inner| inner.get(1))
        .cloned()
        .unwrap_or(Value::Null),
    ),
    data @ Value::Object(_) => Some(data),
    _ => None,
  }
}

/// Yes, no and abstain counts for one vote signal.
#[derive(Debug, Serialize)]
struct Tally {
  #[serde(rename = "AbsoluteYesCount")]
  absolute_yes: JsNum,
  #[serde(rename = "YesCount")]
  yes: JsNum,
  #[serde(rename = "NoCount")]
  no: JsNum,
  #[serde(rename = "AbstainCount")]
  abstain: JsNum,
}

impl Tally {
  fn zero() -> Self {
    Self {
      absolute_yes: JsNum(0.0),
      yes: JsNum(0.0),
      no: JsNum(0.0),
      abstain: JsNum(0.0),
    }
  }

  /// The funding tally of an object. A row of the node's list carries the
  /// four counts beside its other members; the answer for a single object
  /// carries them under `FundingResult`. Live state holds either.
  fn funding(node: &Value) -> Self {
    let counts = node.get("FundingResult").unwrap_or(node);
    let count = |name: &str| JsNum(counts.get(name).and_then(Value::as_f64).unwrap_or(0.0));
    Self {
      absolute_yes: count("AbsoluteYesCount"),
      yes: count("YesCount"),
      no: count("NoCount"),
      abstain: count("AbstainCount"),
    }
  }
}

/// One entry of `/gobject/list`.
#[derive(Debug, Serialize)]
struct Listed {
  #[serde(rename = "Hash")]
  hash: String,
  #[serde(rename = "DataObject")]
  data: DataObject,
  #[serde(rename = "AbsoluteYesCount")]
  absolute_yes: JsNum,
  #[serde(rename = "YesCount")]
  yes: JsNum,
  #[serde(rename = "NoCount")]
  no: JsNum,
  #[serde(rename = "AbstainCount")]
  abstain: JsNum,
}

/// The one entry of `/gobject/get/:hash`.
#[derive(Debug, Serialize)]
struct Shown {
  #[serde(rename = "Hash", skip_serializing_if = "Option::is_none")]
  hash: Option<Passed>,
  #[serde(rename = "CollateralHash", skip_serializing_if = "Option::is_none")]
  collateral_hash: Option<Passed>,
  #[serde(rename = "DataHex", skip_serializing_if = "Option::is_none")]
  data_hex: Option<Passed>,
  #[serde(rename = "DataObject")]
  data: DataObject,
  #[serde(rename = "CreationTime", skip_serializing_if = "Option::is_none")]
  creation_time: Option<Passed>,
  #[serde(rename = "FundingResult")]
  funding: Tally,
  #[serde(rename = "ValidResult")]
  valid: Tally,
  #[serde(rename = "DeleteResult")]
  delete: Tally,
  #[serde(rename = "EndorsedResult")]
  endorsed: Tally,
}

/// `getgovernanceinfo`, member by member in the node's order.
#[derive(Debug, Serialize)]
struct Info {
  governanceminquorum: Passed,
  proposalfee: Passed,
  superblockcycle: Passed,
  superblockmaturitywindow: Passed,
  lastsuperblock: Passed,
  nextsuperblock: Passed,
  fundingthreshold: Passed,
  governancebudget: Passed,
}

/// `gobject count`, member by member in the node's order.
#[derive(Debug, Serialize)]
struct Count {
  objects_total: Passed,
  proposals: Passed,
  triggers: Passed,
  other: Passed,
  erased: Passed,
  votes: Passed,
}

/// A member the node always sends; `null` should it ever be missing.
fn required(object: &Value, name: &str) -> Passed {
  Passed(object.get(name).cloned().unwrap_or(Value::Null))
}

/// Current votes by vote hash, kept in the order they are given.
#[derive(Debug)]
struct Votes(Vec<(String, String)>);

impl Serialize for Votes {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(self.0.len()))?;
    for (vote_hash, vote) in &self.0 {
      map.serialize_entry(vote_hash, vote)?;
    }
    map.end()
  }
}

/// The node's summary of governance, which is also the sign that one whole
/// refresh has finished: before it, "no such object" would not be true.
fn summary(state: &AppState) -> Result<Arc<GovernanceSummary>, InsightError> {
  state.check_live_feature(LiveFeature::Governance)?;
  state
    .live_state
    .governance_summary()
    .ok_or_else(|| InsightError::unavailable("Governance information is not available yet"))
}

/// Compare two hashes the way the node orders them in its maps: by their
/// bytes as stored, which is the displayed hex read from its end.
fn node_order(left: &[u8], right: &[u8]) -> Ordering {
  left.iter().rev().cmp(right.iter().rev())
}

/// Check a hash parameter the way the node does, with its messages. `name`
/// is what the node calls the parameter. The hash comes back as bytes in
/// display order, which is how live state keys its objects.
fn parse_hash(text: &str, name: &str) -> Result<Vec<u8>, InsightError> {
  if text.len() != HASH_HEX_LEN {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "{name} must be of length 64 (not {}, for '{}')",
        text.len(),
        html_text(text)
      ),
    ));
  }
  hex::decode(text).map_err(|_| {
    InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "{name} must be hexadecimal string (not '{}')",
        html_text(text)
      ),
    )
  })
}

/// One held object as the node described it: a proposal from live state, or
/// a trigger from the summary.
fn held(state: &AppState, summary: &GovernanceSummary, hash: &[u8]) -> Option<Value> {
  if let Some(object) = state.live_state.governance_object(hash) {
    if let Some(node) = &object.data_json {
      return Some(node.clone());
    }
  }
  let hash_hex = hex::encode(hash);
  summary
    .triggers
    .iter()
    .find(|(trigger_hash, _)| *trigger_hash == hash_hex)
    .map(|(_, node)| node.clone())
}

/// A list entry for `node`, when Insight would list it: the node counts the
/// object as valid, and its data has the wanted `type`.
fn listed(hash_hex: &str, node: &Value, wanted: f64) -> Option<Listed> {
  if node.get("fCachedValid").and_then(Value::as_bool) != Some(true) {
    return None;
  }
  let data = object_data(node)?;
  if data.get("type").and_then(Value::as_f64) != Some(wanted) {
    return None;
  }
  let funding = Tally::funding(node);
  Some(Listed {
    hash: hash_hex.to_owned(),
    data: DataObject::of(&data),
    absolute_yes: funding.absolute_yes,
    yes: funding.yes,
    no: funding.no,
    abstain: funding.abstain,
  })
}

fn list_of(state: &AppState, wanted: f64) -> InsightResult {
  let summary = summary(state)?;
  let mut entries: Vec<(Vec<u8>, Listed)> = Vec::new();
  for object in state.live_state.governance_all_objects() {
    let Some(node) = &object.data_json else {
      continue;
    };
    if let Some(entry) = listed(&hex::encode(&object.object_hash), node, wanted) {
      entries.push((object.object_hash.clone(), entry));
    }
  }
  for (hash_hex, node) in &summary.triggers {
    let Ok(hash) = hex::decode(hash_hex) else {
      continue;
    };
    // A vote seen between two refreshes can put a trigger into live state.
    if entries.iter().any(|(listed_hash, _)| *listed_hash == hash) {
      continue;
    }
    if let Some(entry) = listed(hash_hex, node, wanted) {
      entries.push((hash, entry));
    }
  }
  entries.sort_by(|left, right| node_order(&left.0, &right.0));
  let entries: Vec<Listed> = entries.into_iter().map(|(_, entry)| entry).collect();
  Reply::ok(&entries)
}

/// `GET /gobject/list`: the proposals the node counts as valid.
///
/// # Errors
///
/// `503` while governance is switched off or has not been read yet.
pub(crate) async fn list(State(state): State<AppState>) -> InsightResult {
  list_of(&state, PROPOSAL)
}

/// `GET /gobject/list/:filter`. `trigger` lists triggers; every other word
/// lists proposals, as in Insight.
///
/// # Errors
///
/// `503` while governance is switched off or has not been read yet.
pub(crate) async fn list_filtered(
  State(state): State<AppState>,
  Path(filter): Path<String>,
) -> InsightResult {
  let wanted = if filter == "trigger" {
    TRIGGER
  } else {
    PROPOSAL
  };
  list_of(&state, wanted)
}

/// `GET /gobject/get/:hash`: one object, in an array of one.
///
/// # Errors
///
/// `400` with the node's message for a malformed or unknown hash; `503`
/// while governance is switched off or has not been read yet.
pub(crate) async fn show(State(state): State<AppState>, Path(hash): Path<String>) -> InsightResult {
  let summary = summary(&state)?;
  let hash = parse_hash(&hash, "GovObj hash")?;
  let node = held(&state, &summary, &hash)
    .ok_or_else(|| InsightError::coded(RPC_INVALID_PARAMETER, "Unknown governance object"))?;
  let data = object_data(&node).unwrap_or(Value::Null);
  Reply::ok(&[Shown {
    hash: member(&node, "Hash"),
    collateral_hash: member(&node, "CollateralHash"),
    data_hex: member(&node, "DataHex"),
    data: DataObject::of(&data),
    creation_time: member(&node, "CreationTime"),
    funding: Tally::funding(&node),
    valid: Tally::zero(),
    delete: Tally::zero(),
    endorsed: Tally::zero(),
  }])
}

/// What the node orders an object's current votes by: the collateral
/// transaction's hash as stored, the output index, and the signal.
type VotePosition = (Vec<u8>, u32, u8);

/// Where the node puts a vote among an object's current votes: by the
/// voting masternode's collateral outpoint, then by signal. `None` for text
/// that is not a vote as the node prints one.
fn vote_position(vote: &str) -> Option<VotePosition> {
  let mut parts = vote.split(':');
  let (txid, index) = parts.next()?.rsplit_once('-')?;
  let mut txid = hex::decode(txid).ok()?;
  txid.reverse();
  let signal = match parts.nth(2)? {
    "funding" => 1,
    "valid" => 2,
    "delete" => 3,
    "endorsed" => 4,
    _ => return None,
  };
  Some((txid, index.parse().ok()?, signal))
}

/// `GET /gobject/votes/current/:hash`: the node's reply to
/// `gobject getcurrentvotes`, passed on whole.
///
/// # Errors
///
/// `400` with the node's message for a malformed or unknown hash; `503`
/// while governance is switched off or has not been read yet.
pub(crate) async fn current_votes(
  State(state): State<AppState>,
  Path(hash): Path<String>,
) -> InsightResult {
  let summary = summary(&state)?;
  let hash = parse_hash(&hash, "Governance hash")?;
  if held(&state, &summary, &hash).is_none() {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      "Unknown governance-hash",
    ));
  }
  let mut votes: Vec<(Option<VotePosition>, String, String)> = state
    .live_state
    .governance_votes_all(&hash)
    .iter()
    .map(|vote| {
      let text = String::from_utf8_lossy(&vote.raw_vote).into_owned();
      (vote_position(&text), hex::encode(&vote.vote_hash), text)
    })
    .collect();
  votes.sort_by(|left, right| match (&left.0, &right.0) {
    (Some(left_position), Some(right_position)) => left_position.cmp(right_position),
    (Some(_), None) => Ordering::Less,
    (None, Some(_)) => Ordering::Greater,
    (None, None) => left.1.cmp(&right.1),
  });
  let votes = Votes(
    votes
      .into_iter()
      .map(|(_, vote_hash, text)| (vote_hash, text))
      .collect(),
  );
  Reply::ok(&RpcReply::of(votes))
}

/// `GET /gobject/info`: the node's reply to `getgovernanceinfo`.
///
/// # Errors
///
/// `503` while governance is switched off or has not been read yet.
pub(crate) async fn info(State(state): State<AppState>) -> InsightResult {
  let summary = summary(&state)?;
  let node = &summary.info;
  Reply::ok(&RpcReply::of(Info {
    governanceminquorum: required(node, "governanceminquorum"),
    proposalfee: required(node, "proposalfee"),
    superblockcycle: required(node, "superblockcycle"),
    superblockmaturitywindow: required(node, "superblockmaturitywindow"),
    lastsuperblock: required(node, "lastsuperblock"),
    nextsuperblock: required(node, "nextsuperblock"),
    fundingthreshold: required(node, "fundingthreshold"),
    governancebudget: required(node, "governancebudget"),
  }))
}

/// `GET /gobject/count`: the node's reply to `gobject count`.
///
/// # Errors
///
/// `503` while governance is switched off or has not been read yet.
pub(crate) async fn count(State(state): State<AppState>) -> InsightResult {
  let summary = summary(&state)?;
  let node = &summary.count;
  Reply::ok(&RpcReply::of(Count {
    objects_total: required(node, "objects_total"),
    proposals: required(node, "proposals"),
    triggers: required(node, "triggers"),
    other: required(node, "other"),
    erased: required(node, "erased"),
    votes: required(node, "votes"),
  }))
}

/// What a chain's superblock budget follows from: the node's consensus
/// parameters for it.
#[derive(Debug, Clone, Copy)]
struct BudgetSchedule {
  /// The first height a superblock may have.
  superblock_start: i32,
  /// Every height that is a multiple of this is a superblock's.
  superblock_cycle: i32,
  /// The superblock share is taken out of the subsidy of blocks after this
  /// height.
  share_after: i32,
  /// From this height the share is a fifth, before it a tenth, and the
  /// subsidy's base is five coins whatever the difficulty.
  fixed_base_from: i32,
  /// The subsidy's base in whole coins before that height, as `(below,
  /// coins)`: the first entry whose `below` is above the height of the
  /// block before the superblock applies.
  ///
  /// The node works the base out from a difficulty. For this purpose it
  /// takes a fixed one per chain, so the base depends on the height alone:
  /// the highest difficulty there is on mainnet, the lowest the chain allows
  /// on testnet.
  early_bases: &'static [(i32, i64)],
}

/// The subsidy falls by a fourteenth every this many blocks, on every chain.
const SUBSIDY_DECLINE_INTERVAL: i32 = 210_240;
const COIN: i64 = 100_000_000;

impl BudgetSchedule {
  const MAINNET: Self = Self {
    superblock_start: 614_820,
    superblock_cycle: 16_616,
    share_after: 328_008,
    fixed_base_from: 1_987_776,
    // Superblocks began long after the base had settled at five.
    early_bases: &[(5_465, 1), (17_000, 25), (i32::MAX, 5)],
  };

  const TESTNET: Self = Self {
    superblock_start: 4_200,
    superblock_cycle: 24,
    share_after: 4_100,
    fixed_base_from: 905_100,
    early_bases: &[(5_465, 500), (24_000, 153), (i32::MAX, 25)],
  };

  const fn of(chain: Chain) -> Self {
    match chain {
      Chain::Mainnet => Self::MAINNET,
      Chain::Testnet => Self::TESTNET,
    }
  }

  /// The most a superblock at `height` may pay, in base units: the
  /// superblock share of one block's subsidy, times the blocks of one
  /// cycle. Zero for a height that is not a superblock's.
  fn payments_limit(self, height: i32) -> i64 {
    if height < self.superblock_start || height % self.superblock_cycle != 0 {
      return 0;
    }
    let previous = height - 1;
    let fixed_base = height >= self.fixed_base_from;
    let base = if fixed_base {
      5
    } else {
      self
        .early_bases
        .iter()
        .find(|(below, _)| previous < *below)
        .map_or(5, |(_, coins)| *coins)
    };
    let mut subsidy = base * COIN;
    // One fourteenth less for every interval passed.
    for _ in 0..previous / SUBSIDY_DECLINE_INTERVAL {
      subsidy -= subsidy / 14;
    }
    if previous <= self.share_after {
      return 0;
    }
    let share = if fixed_base {
      subsidy / 5
    } else {
      subsidy / 10
    };
    share * i64::from(self.superblock_cycle)
  }
}

/// A block height as it reaches the node from Insight. Insight's RPC client
/// turns the text into a number with `parseFloat`, and the node takes only a
/// JSON number that is a 32-bit integer.
fn node_height(text: &str, node: NodeVersion) -> Result<i32, InsightError> {
  let number = js_parse_float(text);
  if !number.is_finite() {
    // `NaN` and the infinities travel as JSON `null`.
    return Err(node.refuses_null_numbers(&[(1, "index")]));
  }
  if number.fract() != 0.0 || number < f64::from(i32::MIN) || number > f64::from(i32::MAX) {
    return Err(InsightError::coded(
      RPC_MISC_ERROR,
      "JSON integer out of range",
    ));
  }
  Ok(number as i32)
}

/// `GET /governance/budget/:blockindex`: the node's reply to
/// `getsuperblockbudget`.
///
/// The budget follows from the height and the chain's parameters alone. The
/// daemon carries those of mainnet and of testnet, and tells the two by the
/// first block of the index; it is not told the parameters of a devnet.
///
/// # Errors
///
/// `400` with the node's message for a height it would refuse; `503` on a
/// chain that is neither mainnet nor testnet, and on a storage failure.
pub(crate) async fn budget(
  State(state): State<AppState>,
  Path(block_index): Path<String>,
) -> InsightResult {
  // The node refuses a bad height in the same words on every chain.
  let height = node_height(&block_index, NodeVersion::of(&state))?;
  if height < 0 {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      "Block height out of range",
    ));
  }
  let chain = node::chain(&state).await?.ok_or_else(|| {
    InsightError::unavailable("The superblock budget is only known for mainnet and testnet")
  })?;
  let limit = BudgetSchedule::of(chain).payments_limit(height);
  Reply::ok(&RpcReply::of(JsNum::coins(limit)))
}

#[cfg(test)]
mod tests {
  use axum::http::StatusCode;
  use serde_json::{json, Value};

  use super::super::block::tests::block_row;
  use super::super::node::tests::{mainnet_db, set_node_version, testnet_db, testnet_state};
  use super::super::testing::get;
  use super::{request_id, vote_position, BudgetSchedule};
  use crate::live::gov::build_object_row;
  use crate::live::state::{GovVote, GovernanceSummary};
  use crate::rest::hydb_fake::MemDb;
  use crate::rest::AppState;

  // What the mainnet node answered to `gobject list all proposals`, the call
  // the governance refresh makes, and what the live service answered at the
  // same moment (block 2585088, 28 proposals).
  const NODE_LIST: &str = include_str!("fixtures/mainnet-gov-node-list.json");
  const INSIGHT_LIST: &str = include_str!("fixtures/mainnet-gov-insight-list.json");
  // `gobject get` for one of them, and the live service's answer for it.
  const NODE_GET: &str = include_str!("fixtures/mainnet-gov-node-get.json");
  const INSIGHT_GET: &str = include_str!("fixtures/mainnet-gov-insight-get.json");
  // The live service's `/gobject/votes/current` for a proposal with 18 votes.
  const INSIGHT_VOTES: &str = include_str!("fixtures/mainnet-gov-insight-votes.json");

  const SHOWN: &str = "b98153f4af7ed8ba8422621554925a91ad2edcf1229de0fd115cb7c0d51ee4ca";
  const VOTED: &str = "afcde8ec3427a031e6742a8b05c03ead0e650e20b2e21a1de91798d12846a1c9";
  /// A proposal that carried one delete vote of weight four when recorded.
  const DELETE_VOTED: &str = "15f8fb4a976f1c941794852eee2d1e8ad5d061b43c40024628e2da039aa6e8cb";
  const UNKNOWN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

  fn node_summary() -> GovernanceSummary {
    GovernanceSummary {
      // The node's own spelling: Insight prints `1` and `6828.2637816`.
      info: serde_json::from_str(
        r#"{"governanceminquorum":10,"proposalfee":1.00000000,"superblockcycle":16616,"superblockmaturitywindow":1662,"lastsuperblock":2575480,"nextsuperblock":2592096,"fundingthreshold":312,"governancebudget":6828.26378160}"#,
      )
      .expect("info json"),
      count: json!({"objects_total": 28, "proposals": 28, "triggers": 0, "other": 0, "erased": 13, "votes": 3933}),
      triggers: Vec::new(),
      updated_at: 0,
    }
  }

  /// A state whose live governance is what one refresh against that node
  /// leaves behind: every listed proposal as a row, and the summary.
  fn state() -> AppState {
    let mut state = crate::tests::app_state();
    state.live.governance = true;
    let listed: Value = serde_json::from_str(NODE_LIST).expect("node list json");
    let objects = listed
      .as_object()
      .expect("node list object")
      .iter()
      .map(|(hash, node)| build_object_row(hash, node, 0).expect("object row"))
      .collect();
    state.live_state.replace_governance(objects, Vec::new());
    state.live_state.set_governance_summary(node_summary());
    state
  }

  /// Split a passed-on node reply into what comes before its `id` and the id.
  fn reply_and_id(body: &str) -> (&str, u32) {
    let (reply, id) = body
      .rsplit_once(r#","error":null,"id":"#)
      .expect("a node reply");
    (
      reply,
      id.strip_suffix('}')
        .expect("closing brace")
        .parse()
        .expect("id"),
    )
  }

  #[tokio::test]
  async fn the_list_is_the_live_services_byte_for_byte() {
    for path in [
      "/gobject/list",
      "/gobject/list/proposal",
      "/gobject/list/zzz",
    ] {
      let answer = get(state(), path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.content_type, "application/json; charset=utf-8");
      assert_eq!(answer.body, INSIGHT_LIST, "{path}");
    }
  }

  #[tokio::test]
  async fn the_list_leaves_out_what_the_node_does_not_count_as_valid() {
    let state = state();
    let mut node: Value = serde_json::from_str(NODE_GET).expect("node get json");
    node["fCachedValid"] = json!(false);
    state
      .live_state
      .upsert_governance_object(build_object_row(SHOWN, &node, 0).expect("object row"));
    let answer = get(state, "/gobject/list").await;
    let listed: Value = serde_json::from_str(&answer.body).expect("list json");
    let listed = listed.as_array().expect("list array");
    assert_eq!(listed.len(), 27);
    assert!(listed.iter().all(|entry| entry["Hash"] != SHOWN));
  }

  #[tokio::test]
  async fn there_are_no_triggers_outside_the_days_before_a_superblock() {
    let answer = get(state(), "/gobject/list/trigger").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, "[]");
  }

  // No trigger existed while the answers were recorded. What Insight makes of
  // one follows from its code: it reads a trigger's data as it reads a
  // proposal's and copies the same seven members, of which a trigger has one.
  #[tokio::test]
  async fn a_trigger_is_listed_and_shown_with_the_one_member_insight_copies() {
    let trigger_hash = "c4e1d5c0f3b2a1908f7e6d5c4b3a29181716151413121110090807060504030f";
    let data = r#"{"event_block_height":2592096,"payment_addresses":"XdWkmFKNosQvS1iPdof7SVme5Gd2GDsa62","payment_amounts":"1.00000000","proposal_hashes":"a5465cdb6caf234cc9b8b776b1e3b60f319367504527e80a669bf41811419901","type":2}"#;
    let state = state();
    let mut summary = node_summary();
    summary.triggers = vec![(
      trigger_hash.to_owned(),
      json!({
        "DataHex": hex::encode(data),
        "DataString": data,
        "Hash": trigger_hash,
        "CollateralHash": UNKNOWN,
        "ObjectType": 2,
        "CreationTime": 1_796_000_000,
        "AbsoluteYesCount": 2901,
        "YesCount": 2901,
        "NoCount": 0,
        "AbstainCount": 0,
        "fCachedValid": true,
      }),
    )];
    state.live_state.set_governance_summary(summary);

    let answer = get(state.clone(), "/gobject/list/trigger").await;
    assert_eq!(
      answer.body,
      format!(
        r#"[{{"Hash":"{trigger_hash}","DataObject":{{"type":2}},"AbsoluteYesCount":2901,"YesCount":2901,"NoCount":0,"AbstainCount":0}}]"#
      )
    );
    // It is not a proposal.
    assert_eq!(get(state.clone(), "/gobject/list").await.body, INSIGHT_LIST);

    let answer = get(state.clone(), &format!("/gobject/get/{trigger_hash}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(
      answer.body.contains(r#""DataObject":{"type":2},"CreationTime":1796000000,"FundingResult":{"AbsoluteYesCount":2901,"#),
      "{}",
      answer.body
    );
    let answer = get(state, &format!("/gobject/votes/current/{trigger_hash}")).await;
    assert_eq!(reply_and_id(&answer.body).0, r#"{"result":{}"#);
  }

  #[tokio::test]
  async fn one_object_is_the_live_services_byte_for_byte() {
    // Built from the row of the node's list, as after a whole refresh.
    let answer = get(state(), &format!("/gobject/get/{SHOWN}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    assert_eq!(answer.body, INSIGHT_GET);

    // The node reads a hash in either case.
    let answer = get(state(), &format!("/gobject/get/{}", SHOWN.to_uppercase())).await;
    assert_eq!(answer.body, INSIGHT_GET);

    // Built from the node's answer for the one object, as after a vote
    // arrived between two refreshes.
    let state = state();
    let node: Value = serde_json::from_str(NODE_GET).expect("node get json");
    state
      .live_state
      .upsert_governance_object(build_object_row(SHOWN, &node, 0).expect("object row"));
    let answer = get(state.clone(), &format!("/gobject/get/{SHOWN}")).await;
    assert_eq!(answer.body, INSIGHT_GET);
    // And such a row still lists as before.
    assert_eq!(get(state, "/gobject/list").await.body, INSIGHT_LIST);
  }

  #[tokio::test]
  async fn the_unused_tallies_are_zero_whatever_the_node_counted() {
    // The live service showed `"DeleteResult":{"AbsoluteYesCount":4,"YesCount":4,...}`
    // for this proposal: one delete vote, cast as a test. The funding tally
    // is the node's.
    let answer = get(state(), &format!("/gobject/get/{DELETE_VOTED}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    let zero = r#"{"AbsoluteYesCount":0,"YesCount":0,"NoCount":0,"AbstainCount":0}"#;
    assert!(
      answer.body.ends_with(&format!(
        r#""FundingResult":{{"AbsoluteYesCount":157,"YesCount":375,"NoCount":218,"AbstainCount":14}},"ValidResult":{zero},"DeleteResult":{zero},"EndorsedResult":{zero}}}]"#
      )),
      "{}",
      answer.body
    );
  }

  #[tokio::test]
  async fn a_bad_or_unknown_object_hash_is_the_nodes_error() {
    for (path, expected) in [
      (
        format!("/gobject/get/{UNKNOWN}"),
        "Unknown governance object. Code:-8".to_owned(),
      ),
      (
        "/gobject/get/nothex".to_owned(),
        "GovObj hash must be of length 64 (not 6, for 'nothex'). Code:-8".to_owned(),
      ),
      (
        format!("/gobject/get/{}", "zz".repeat(32)),
        format!(
          "GovObj hash must be hexadecimal string (not '{}'). Code:-8",
          "zz".repeat(32)
        ),
      ),
      (
        format!("/gobject/votes/current/{UNKNOWN}"),
        "Unknown governance-hash. Code:-8".to_owned(),
      ),
      (
        "/gobject/votes/current/nothex".to_owned(),
        "Governance hash must be of length 64 (not 6, for 'nothex'). Code:-8".to_owned(),
      ),
      (
        format!("/gobject/votes/current/{}", "zz".repeat(32)),
        format!(
          "Governance hash must be hexadecimal string (not '{}'). Code:-8",
          "zz".repeat(32)
        ),
      ),
    ] {
      let answer = get(state(), &path).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[tokio::test]
  async fn current_votes_come_in_the_nodes_order() {
    let recorded: Value = serde_json::from_str(INSIGHT_VOTES).expect("votes json");
    let object_hash = hex::decode(VOTED).expect("hash hex");
    // `serde_json` hands the votes over sorted by vote hash, which is how
    // the refresh receives them too; the node's order has to be rebuilt.
    let votes: Vec<GovVote> = recorded["result"]
      .as_object()
      .expect("votes object")
      .iter()
      .map(|(vote_hash, vote)| GovVote {
        vote_hash: hex::decode(vote_hash).expect("vote hash hex"),
        object_hash: object_hash.clone(),
        signal: None,
        outcome: None,
        vote_time: None,
        raw_vote: vote.as_str().expect("vote text").as_bytes().to_vec(),
        updated_at: 0,
      })
      .collect();
    assert_eq!(votes.len(), 18);
    let state = state();
    state
      .live_state
      .replace_governance_votes_for_object(&object_hash, votes);

    let answer = get(state.clone(), &format!("/gobject/votes/current/{VOTED}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    let (reply, id) = reply_and_id(&answer.body);
    assert_eq!(reply, reply_and_id(INSIGHT_VOTES).0);
    assert!(id < 100_000);

    // An object nobody voted on has an empty reply, not an error.
    let answer = get(state, &format!("/gobject/votes/current/{SHOWN}")).await;
    assert_eq!(reply_and_id(&answer.body).0, r#"{"result":{}"#);
  }

  #[test]
  fn votes_order_by_collateral_outpoint_then_signal() {
    let position = |vote: &str| vote_position(vote).expect("a vote");
    // The outpoint's hash compares from the end of its displayed hex.
    let low =
      "0a2f9ce777614f3e121de1ea8b1507cce131748c46dc4af5b59fd325c6f9b900-1:1789655718:yes:funding:4";
    let high =
      "004442e1ae9662f2a8e9d78c4bd9a32e2c3378f769223c1cb6403245e4455701-0:1792282460:no:funding:1";
    assert!(position(low) < position(high));
    let funding =
      "0a2f9ce777614f3e121de1ea8b1507cce131748c46dc4af5b59fd325c6f9b900-1:1789655718:yes:funding:4";
    let delete =
      "0a2f9ce777614f3e121de1ea8b1507cce131748c46dc4af5b59fd325c6f9b900-1:1789655719:yes:delete:4";
    assert!(position(funding) < position(delete));
    assert_eq!(vote_position("not a vote"), None);
    assert_eq!(vote_position("zz-1:1:yes:funding:1"), None);
    assert_eq!(vote_position("0a-1:1:yes:sideways:1"), None);
  }

  #[tokio::test]
  async fn info_and_count_are_the_nodes_replies_as_insight_prints_them() {
    let answer = get(state(), "/gobject/info").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    let (reply, id) = reply_and_id(&answer.body);
    assert_eq!(
      reply,
      r#"{"result":{"governanceminquorum":10,"proposalfee":1,"superblockcycle":16616,"superblockmaturitywindow":1662,"lastsuperblock":2575480,"nextsuperblock":2592096,"fundingthreshold":312,"governancebudget":6828.2637816}"#
    );
    assert!(id < 100_000);

    let answer = get(state(), "/gobject/count").await;
    assert_eq!(
      reply_and_id(&answer.body).0,
      r#"{"result":{"objects_total":28,"proposals":28,"triggers":0,"other":0,"erased":13,"votes":3933}"#
    );
  }

  #[test]
  fn request_ids_stay_in_the_range_insight_draws_from() {
    let ids: Vec<u32> = (0..1000).map(|_| request_id()).collect();
    assert!(ids.iter().all(|id| *id < 100_000));
    // They are not one number repeated.
    assert!(ids.iter().any(|id| *id != ids[0]));
  }

  #[tokio::test]
  async fn nothing_is_answered_before_governance_has_been_read() {
    // Switched off.
    for path in ["/gobject/list", "/gobject/info", "/gobject/count"] {
      let answer = get(crate::tests::app_state(), path).await;
      assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    // Switched on, first refresh not finished: an unknown hash is not yet
    // known to be unknown.
    let mut state = crate::tests::app_state();
    state.live.governance = true;
    for path in [
      "/gobject/list".to_owned(),
      "/gobject/info".to_owned(),
      "/gobject/count".to_owned(),
      format!("/gobject/get/{UNKNOWN}"),
      format!("/gobject/votes/current/{UNKNOWN}"),
    ] {
      let answer = get(state.clone(), &path).await;
      assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
      assert_eq!(answer.body, "Governance information is not available yet");
    }
  }

  #[tokio::test]
  async fn the_route_the_live_service_cannot_serve_is_not_found() {
    // The live service answers it with an error on every call.
    let path = format!("/gobject/votes/{SHOWN}");
    let answer = get(state(), &path).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(
      answer.body,
      format!(r#"{{"status":404,"url":"/insight-api{path}","error":"Not found"}}"#)
    );
  }

  // Heights and budgets as the live service answered them. Every changing
  // point of the schedule is here: the first superblock, each yearly
  // decline, and the height from which the share doubled.
  const BUDGETS: [(i32, &str); 30] = [
    (16_616, "0"),
    (315_704, "0"),
    (598_176, "0"),
    (614_792, "0"),
    (631_408, "6651.84988184"),
    (648_024, "6651.84988184"),
    (830_800, "6651.84988184"),
    (1_046_808, "6176.71768808"),
    (1_063_424, "5735.52350816"),
    (1_246_200, "5735.52350816"),
    (1_262_816, "5325.84323384"),
    (1_661_600, "4945.4258956"),
    (1_877_608, "4592.18120064"),
    (1_894_224, "4264.168234"),
    (1_977_304, "4264.168234"),
    (1_993_920, "8528.33663416"),
    (2_010_536, "8528.33663416"),
    (2_093_616, "8528.33663416"),
    (2_110_232, "7919.1698148"),
    (2_309_624, "7919.1698148"),
    (2_326_240, "7353.51481616"),
    (2_575_480, "6828.2637816"),
    (2_592_096, "6828.2637816"),
    (2_608_712, "6828.2637816"),
    (3_090_576, "5887.63567712"),
    (3_323_200, "5467.0902004"),
    (8_308_000, "923.259732"),
    (16_616_000, "47.63624424"),
    (83_080_000, "0.00033232"),
    (1_661_600_000, "0.00033232"),
  ];

  /// A daemon on mainnet beside the node the mainnet answers were recorded
  /// from, at 22.0.
  fn mainnet() -> AppState {
    let mut state = crate::tests::app_state();
    state.hydb = mainnet_db().into_hydb();
    set_node_version(&state, 220_000);
    state
  }

  /// A daemon on testnet beside the node the testnet answers were recorded
  /// from, at 24.0.
  fn testnet() -> AppState {
    let mut state = testnet_state();
    state.hydb = testnet_db().into_hydb();
    set_node_version(&state, 240_000);
    state
  }

  #[tokio::test]
  async fn the_budget_is_the_live_services_at_every_recorded_height() {
    for (height, expected) in BUDGETS {
      let answer = get(mainnet(), &format!("/governance/budget/{height}")).await;
      assert_eq!(answer.status, StatusCode::OK, "{height}");
      assert_eq!(answer.content_type, "application/json; charset=utf-8");
      assert_eq!(
        reply_and_id(&answer.body).0,
        format!(r#"{{"result":{expected}"#),
        "{height}"
      );
    }
  }

  // Heights and budgets as testnet's Insight answered them. Testnet has a
  // superblock every 24 blocks from 4200, a subsidy whose base follows the
  // chain's lowest difficulty until height 905100 (500, then 153, then 25
  // coins) and is five coins after it, and the share doubles at that same
  // height. Every changing point is here, with a height on each side.
  const TESTNET_BUDGETS: [(i32, &str); 30] = [
    (4_176, "0"),
    (4_199, "0"),
    (4_200, "1200"),
    (4_224, "1200"),
    (5_448, "1200"),
    (5_472, "367.2"),
    (16_992, "367.2"),
    (17_016, "367.2"),
    (23_976, "367.2"),
    (24_000, "367.2"),
    (24_024, "60"),
    (210_240, "60"),
    (210_264, "55.71428568"),
    (420_504, "51.73469376"),
    (630_744, "48.03935856"),
    (840_984, "44.60797584"),
    (905_088, "44.60797584"),
    (905_112, "17.84319024"),
    (1_051_200, "17.84319024"),
    (1_051_224, "16.56867672"),
    (1_261_464, "15.38519976"),
    (1_471_704, "14.28625704"),
    (1_606_881, "0"),
    (1_606_992, "14.28625704"),
    (1_607_016, "14.28625704"),
    (1_681_944, "13.26581016"),
    (2_102_424, "11.4383772"),
    (8_409_624, "1.23829464"),
    (21_024_024, "0.0145128"),
    (100_000_008, "4.8e-7"),
  ];

  #[tokio::test]
  async fn the_testnet_budget_is_the_live_services_at_every_recorded_height() {
    for (height, expected) in TESTNET_BUDGETS {
      let answer = get(testnet(), &format!("/governance/budget/{height}")).await;
      assert_eq!(answer.status, StatusCode::OK, "{height}");
      assert_eq!(answer.content_type, "application/json; charset=utf-8");
      assert_eq!(
        reply_and_id(&answer.body).0,
        format!(r#"{{"result":{expected}"#),
        "{height}"
      );
    }
  }

  #[tokio::test]
  async fn a_later_node_refuses_a_height_in_its_own_words() {
    // Recorded on testnet, from a node at 24.0. Text that is no number is
    // refused before the call runs, with another message and code; the
    // other three are as on mainnet.
    for (path, expected) in [
      (
        "abc",
        "Wrong type passed:\n{\n    \"Position 1 (index)\": \"JSON value of type null is not of expected type number\"\n}. Code:-3",
      ),
      ("-1", "Block height out of range. Code:-8"),
      ("1.5", "JSON integer out of range. Code:-1"),
      ("2147483648", "JSON integer out of range. Code:-1"),
    ] {
      let answer = get(testnet(), &format!("/governance/budget/{path}")).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[test]
  fn only_a_superblock_height_has_a_budget() {
    let mainnet = BudgetSchedule::MAINNET;
    assert_eq!(mainnet.payments_limit(2_592_096), 682_826_378_160);
    assert_eq!(mainnet.payments_limit(2_592_095), 0);
    assert_eq!(mainnet.payments_limit(2_592_097), 0);
    assert_eq!(mainnet.payments_limit(0), 0);
    assert_eq!(mainnet.payments_limit(i32::MAX), 0);

    let testnet = BudgetSchedule::TESTNET;
    assert_eq!(testnet.payments_limit(1_606_992), 1_428_625_704);
    assert_eq!(testnet.payments_limit(1_606_991), 0);
    assert_eq!(testnet.payments_limit(1_606_993), 0);
    assert_eq!(testnet.payments_limit(0), 0);
    // A height that is one on testnet and none on mainnet, and the reverse.
    assert_eq!(mainnet.payments_limit(1_606_992), 0);
    assert_eq!(testnet.payments_limit(2_592_096), 986_268_240);
  }

  #[tokio::test]
  async fn the_height_is_read_as_insight_and_the_node_read_it() {
    // Each answer is the live service's for the same path.
    let budget = r#"{"result":6828.2637816"#;
    let zero = r#"{"result":0"#;
    for (path, expected) in [
      ("2592096?x=1", budget),
      ("%202592096", budget),
      ("2592096%20", budget),
      ("+2592096", budget),
      ("2592096.0", budget),
      ("16616e2", r#"{"result":4945.4258956"#),
      ("2592095", zero),
      ("5", zero),
      ("0", zero),
      ("-0", zero),
      ("0.0", zero),
      ("5abc", zero),
      ("1e3", zero),
      ("0x10", zero),
      ("614820", zero),
      ("2147483647", zero),
    ] {
      let answer = get(mainnet(), &format!("/governance/budget/{path}")).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(reply_and_id(&answer.body).0, expected, "{path}");
    }
    for (path, expected) in [
      ("-1", "Block height out of range. Code:-8"),
      ("-2147483648", "Block height out of range. Code:-8"),
      ("abc", "JSON value is not an integer as expected. Code:-1"),
      ("NaN", "JSON value is not an integer as expected. Code:-1"),
      (
        "Infinity",
        "JSON value is not an integer as expected. Code:-1",
      ),
      (
        "-Infinity",
        "JSON value is not an integer as expected. Code:-1",
      ),
      ("1.5", "JSON integer out of range. Code:-1"),
      (".5", "JSON integer out of range. Code:-1"),
      ("2592096.5", "JSON integer out of range. Code:-1"),
      ("2147483648", "JSON integer out of range. Code:-1"),
      ("-2147483649", "JSON integer out of range. Code:-1"),
      ("4294967296", "JSON integer out of range. Code:-1"),
      ("1e21", "JSON integer out of range. Code:-1"),
    ] {
      let answer = get(mainnet(), &format!("/governance/budget/{path}")).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8");
      assert_eq!(answer.body, expected, "{path}");
    }
    // Without a height the path matches no route, as in Insight.
    let answer = get(crate::tests::app_state(), "/governance/budget/").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(
      answer.body,
      r#"{"status":404,"url":"/insight-api/governance/budget/","error":"Not found"}"#
    );
  }

  #[tokio::test]
  async fn the_budget_is_not_guessed_for_another_chain() {
    let unknown = "The superblock budget is only known for mainnet and testnet";
    // A devnet: testnet's addresses over a first block of its own.
    let mut devnet = testnet_state();
    devnet.hydb = MemDb::new()
      .with_block(block_row(0, &"11".repeat(32), UNKNOWN, 0x207f_ffff))
      .into_hydb();
    // An index that has not reached its first block.
    let empty = crate::tests::app_state();
    // Testnet's blocks under mainnet's address version: the configuration
    // says mainnet, the chain says testnet, and neither budget is given.
    let mut mismatched = crate::tests::app_state();
    mismatched.hydb = testnet_db().into_hydb();
    // And the reverse.
    let mut reversed = testnet_state();
    reversed.hydb = mainnet_db().into_hydb();
    for state in [devnet, empty, mismatched, reversed] {
      for height in [2_592_096, 1_606_992] {
        let answer = get(state.clone(), &format!("/governance/budget/{height}")).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(answer.content_type, "text/html; charset=utf-8");
        assert_eq!(answer.body, unknown);
      }
      // A height the node refuses is refused there too, in its words.
      let answer = get(state, "/governance/budget/-1").await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST);
      assert_eq!(answer.body, "Block height out of range. Code:-8");
    }
  }

  #[tokio::test]
  async fn each_chain_gets_its_own_budget() {
    // 2592096 is a superblock height on both chains, with different
    // budgets. The mainnet figure is recorded; testnet's follows from the
    // schedule the recorded testnet heights confirm.
    let answer = get(mainnet(), "/governance/budget/2592096").await;
    assert_eq!(reply_and_id(&answer.body).0, r#"{"result":6828.2637816"#);
    let answer = get(testnet(), "/governance/budget/2592096").await;
    assert_eq!(reply_and_id(&answer.body).0, r#"{"result":9.8626824"#);
  }
}
