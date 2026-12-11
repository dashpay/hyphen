//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's status routes: `/status`, `/sync`, `/peer` and `/version`, and
//! `/sporks`, which is read from the node on the same schedule.

use axum::extract::{RawQuery, State};
use serde::Serialize;
use serde_json::Value;

use super::num::{JsNum, JsValue};
use super::{block, db_err, query_param, InsightError, InsightResult, Reply, INSIGHT_VERSION};
use crate::rest::AppState;
use crate::utils::{self, HashEndian};

/// The node reports this when it has no ChainLock to show.
const RPC_INTERNAL_ERROR: i32 = -32603;

#[derive(Debug, Serialize)]
struct InfoEnvelope {
  info: Info,
}

/// The fields of Insight's `getInfo`, in its order. Insight also names
/// `proxy` and `testnet`, but never has a value for them, so they never
/// appear in its JSON.
#[derive(Debug, Serialize)]
struct Info {
  version: NodeValue,
  insightversion: &'static str,
  protocolversion: NodeValue,
  blocks: u32,
  timeoffset: NodeValue,
  connections: NodeValue,
  difficulty: JsNum,
  relayfee: NodeValue,
  errors: Value,
  network: &'static str,
}

#[derive(Debug, Serialize)]
struct Difficulty {
  difficulty: JsNum,
}

#[derive(Debug, Serialize)]
struct LastBlockHash {
  #[serde(rename = "syncTipHash")]
  sync_tip_hash: String,
  lastblockhash: String,
}

#[derive(Debug, Serialize)]
struct BestBlockHash {
  bestblockhash: String,
}

#[derive(Debug, Serialize)]
struct BestChainLockEnvelope {
  bestchainlock: BestChainLock,
}

/// The node's answer to `getbestchainlock`. From 22.1 the node adds the
/// whole ChainLock message as `hex`; it is printed when the node gave it.
#[derive(Debug, Serialize)]
pub(super) struct BestChainLock {
  blockhash: String,
  height: i32,
  signature: String,
  known_block: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  hex: Option<String>,
}

#[derive(Debug, Serialize)]
struct Sync {
  status: &'static str,
  #[serde(rename = "blockChainHeight")]
  block_chain_height: u32,
  #[serde(rename = "syncPercentage")]
  sync_percentage: JsNum,
  height: u32,
  error: Option<String>,
  #[serde(rename = "type")]
  kind: &'static str,
}

#[derive(Debug, Serialize)]
struct Peer {
  connected: bool,
  host: &'static str,
  port: Option<u16>,
}

#[derive(Debug, Serialize)]
struct Version {
  version: &'static str,
}

/// The indexed tip: its height, its hash in display order, and its `bits`.
pub(super) struct Tip {
  pub(super) height: u32,
  pub(super) hash: String,
  pub(super) bits: u32,
}

/// Read the indexed tip.
///
/// # Errors
///
/// `503` while the index has no tip.
pub(super) async fn tip(state: &AppState) -> Result<Tip, InsightError> {
  let hydb = state.hydb()?;
  let tip = hydb
    .status()
    .tip()
    .await
    .map_err(|e| db_err(e, "insight status tip"))?
    .ok_or_else(|| InsightError::unavailable("Server not yet ready"))?;
  let row = hydb
    .blocks()
    .by_height(tip.height)
    .await
    .map_err(|e| db_err(e, "insight status tip block"))?
    .ok_or_else(|| InsightError::unavailable("Server not yet ready"))?;
  Ok(Tip {
    height: tip.height.get(),
    hash: utils::view_hex(tip.hash.as_bytes(), HashEndian::Ser),
    bits: row.bits as u32,
  })
}

/// `GET /status[?q=...]`.
///
/// # Errors
///
/// `503` while the index has no tip or the node's network information has
/// not been read yet; `400` with the node's message when there is no
/// ChainLock to report.
pub(crate) async fn show(
  State(state): State<AppState>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  let option = query_param(query.as_deref(), "q");
  match option.as_deref() {
    Some("getDifficulty") => {
      let tip = tip(&state).await?;
      Reply::ok(&Difficulty {
        difficulty: JsNum(block::difficulty(tip.bits)),
      })
    }
    Some("getLastBlockHash") => {
      let tip = tip(&state).await?;
      Reply::ok(&LastBlockHash {
        sync_tip_hash: tip.hash.clone(),
        lastblockhash: tip.hash,
      })
    }
    Some("getBestBlockHash") => {
      let tip = tip(&state).await?;
      Reply::ok(&BestBlockHash {
        bestblockhash: tip.hash,
      })
    }
    Some("getBestChainLock") => best_chainlock(&state).await,
    _ => info(&state).await,
  }
}

async fn info(state: &AppState) -> InsightResult {
  let tip = tip(state).await?;
  let snapshot = state
    .live_state
    .network()
    .ok_or_else(|| InsightError::unavailable("Network information is not available yet"))?;
  let node = &snapshot.payload["networkInfo"];
  Reply::ok(&InfoEnvelope {
    info: Info {
      version: js_value(&node["version"]),
      insightversion: INSIGHT_VERSION,
      protocolversion: js_value(&node["protocolversion"]),
      blocks: tip.height,
      timeoffset: js_value(&node["timeoffset"]),
      connections: js_value(&node["connections"]),
      difficulty: JsNum(block::difficulty(tip.bits)),
      relayfee: js_value(&node["relayfee"]),
      errors: node["warnings"].clone(),
      network: network_name(state),
    },
  })
}

/// A value copied from the node's JSON. A number is printed the way
/// JavaScript would print it after parsing; anything else is passed on.
#[derive(Debug)]
struct NodeValue(Value);

impl Serialize for NodeValue {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    match self.0.as_f64() {
      Some(number) => JsNum(number).serialize(serializer),
      None => self.0.serialize(serializer),
    }
  }
}

fn js_value(value: &Value) -> NodeValue {
  NodeValue(value.clone())
}

/// Insight names the network after its address format: `livenet` for
/// mainnet addresses, `testnet` for everything else.
pub(super) fn network_name(state: &AppState) -> &'static str {
  const MAINNET_P2PKH_VERSION: u8 = 76;
  if state.p2pkh_version == MAINNET_P2PKH_VERSION {
    "livenet"
  } else {
    "testnet"
  }
}

async fn best_chainlock(state: &AppState) -> InsightResult {
  Reply::ok(&BestChainLockEnvelope {
    bestchainlock: chainlock(state).await?,
  })
}

/// The best ChainLock the daemon knows, as the node reports it.
///
/// # Errors
///
/// `400` with the node's message when there is no ChainLock to report.
pub(super) async fn chainlock(state: &AppState) -> Result<BestChainLock, InsightError> {
  let no_chainlock = || InsightError::coded(RPC_INTERNAL_ERROR, "Unable to find any ChainLock");
  let snapshot = state.live_state.chainlock().ok_or_else(no_chainlock)?;
  let height = snapshot.block_height.ok_or_else(no_chainlock)?;
  if snapshot.signature.is_empty() {
    return Err(no_chainlock());
  }
  // The snapshot keeps the hash in display order, as the node printed it.
  let block_hash = utils::view_hex(&snapshot.block_hash, HashEndian::View);
  let ser_hash = utils::ser_endian(&snapshot.block_hash, HashEndian::View);
  let known_block = match hyphen_db::HyDbHash::from_slice(&ser_hash) {
    Ok(hash) => state
      .hydb()?
      .blocks()
      .height_for_hash(hash)
      .await
      .map_err(|e| db_err(e, "insight chainlock block"))?
      .is_some(),
    Err(_) => false,
  };
  Ok(BestChainLock {
    blockhash: block_hash,
    height,
    signature: hex::encode(&snapshot.signature),
    known_block,
    hex: (!snapshot.raw_chainlock.is_empty()).then(|| hex::encode(&snapshot.raw_chainlock)),
  })
}

/// How far the index is behind the node.
///
/// Insight has one measure: the node's own estimate of how much of the chain
/// it has verified. It rounds that to whole percent, shows the figure, and
/// calls the node synced at 100. A node at the tip is within a rounding of
/// one, so there the rule does no harm.
///
/// The daemon has two heights to compare, the index's and the node's, and
/// they answer the question exactly. The rounded figure cannot: on a chain
/// of two million blocks it reaches 100 while ten thousand blocks are still
/// to be indexed. So the figure is kept for display, and whether the index
/// is synced is read from the heights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Progress {
  /// The indexed height, if the index has a tip.
  pub(super) height: Option<u32>,
  /// The index's share of the node's blocks, in whole percent.
  pub(super) percentage: f64,
  /// Whether the index holds every block the node has reported.
  pub(super) synced: bool,
}

impl Progress {
  fn of(height: Option<u32>, node_tip: i64) -> Self {
    Self {
      height,
      percentage: sync_percentage(height, node_tip),
      // With the node's height unknown, an index that has a tip counts as
      // level with it, as it does for `/api/v1/status`.
      synced: height.is_some_and(|height| node_tip <= i64::from(height)),
    }
  }
}

/// Read how far the index is.
///
/// # Errors
///
/// `503` when the index tip cannot be read.
pub(super) async fn progress(state: &AppState) -> Result<Progress, InsightError> {
  let height = state
    .hydb()?
    .status()
    .tip()
    .await
    .map_err(|e| db_err(e, "insight sync tip"))?
    .map(|tip| tip.height.get());
  let node_tip = state.node_tip.load(std::sync::atomic::Ordering::Relaxed);
  Ok(Progress::of(height, node_tip))
}

/// `GET /sync`.
///
/// # Errors
///
/// `503` when the index tip cannot be read.
pub(crate) async fn sync(State(state): State<AppState>) -> InsightResult {
  let progress = progress(&state).await?;
  Reply::ok(&Sync {
    status: if progress.synced {
      "finished"
    } else {
      "syncing"
    },
    block_chain_height: progress.height.unwrap_or(0),
    sync_percentage: JsNum(progress.percentage),
    height: progress.height.unwrap_or(0),
    error: None,
    kind: "bitcore node",
  })
}

/// How far the index is, in whole percent of the node's height. With the
/// node's height unknown, an index that has a tip counts as complete.
fn sync_percentage(height: Option<u32>, node_tip: i64) -> f64 {
  let Some(height) = height else {
    return 0.0;
  };
  if node_tip <= i64::from(height) {
    return 100.0;
  }
  // Heights count from zero, so compare block counts.
  let done = f64::from(height) + 1.0;
  let total = node_tip as f64 + 1.0;
  (done / total * 100.0).round()
}

/// The node's sporks by name, in the node's order, each value printed the
/// way Insight prints it after parsing.
#[derive(Debug)]
struct Sporks<'a>(&'a [(String, Value)]);

impl Serialize for Sporks<'_> {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_map(self.0.iter().map(|(name, value)| (name, JsValue(value))))
  }
}

#[derive(Debug, Serialize)]
struct SporksEnvelope<'a> {
  sporks: Sporks<'a>,
}

/// `GET /sporks`: the node's `spork show`, as the network refresh last read
/// it.
///
/// # Errors
///
/// `503` with Insight's own text while no spork values have been read: the
/// network refresh is switched off, or has not run yet.
pub(crate) async fn sporks(State(state): State<AppState>) -> InsightResult {
  let snapshot = state
    .live_state
    .sporks()
    .ok_or_else(|| InsightError::unavailable("Impossible to get Sporks Data"))?;
  Reply::ok(&SporksEnvelope {
    sporks: Sporks(&snapshot.sporks),
  })
}

/// `GET /peer`. Insight answers with fixed values.
///
/// # Errors
///
/// None in practice; the signature matches the other handlers.
pub(crate) async fn peer() -> InsightResult {
  Reply::ok(&Peer {
    connected: true,
    host: "127.0.0.1",
    port: None,
  })
}

/// `GET /version`.
///
/// # Errors
///
/// None in practice; the signature matches the other handlers.
pub(crate) async fn version() -> InsightResult {
  Reply::ok(&Version {
    version: INSIGHT_VERSION,
  })
}

#[cfg(test)]
mod tests {
  use axum::http::StatusCode;
  use serde_json::json;

  use super::super::block::tests::{block_row, GENESIS_HASH, TIP_BITS, TIP_HASH, TIP_HEIGHT};
  use super::super::testing::get;
  use super::{sync_percentage, Progress};
  use crate::live::state::{ChainLockSnapshot, NetworkSnapshot, SporkSnapshot};
  use crate::rest::AppState;

  /// A state whose index tip is the mainnet block the live samples were
  /// taken at, with the node's network information as the node reported it.
  fn state() -> AppState {
    let mut state = crate::tests::app_state();
    state.hydb = crate::rest::hydb_fake::MemDb::new()
      .with_block(block_row(TIP_HEIGHT, TIP_HASH, GENESIS_HASH, TIP_BITS))
      .with_tip(TIP_HEIGHT, super::super::block::tests::ser_hash(TIP_HASH))
      .into_hydb();
    state.live_state.set_network(NetworkSnapshot {
      payload: json!({
        "networkInfo": {
          "version": 220000,
          "protocolversion": 70235,
          "timeoffset": 0,
          "connections": 11,
          "relayfee": 0.00001,
          "warnings": "Unknown new rules activated (versionbit 13)",
        },
        "peerInfo": [],
        "peerCount": 0,
      }),
      updated_at: 0,
    });
    state
  }

  // Expected bodies are the live service's answers at that tip, byte for
  // byte.

  #[tokio::test]
  async fn status_is_get_info_by_default_and_for_unknown_options() {
    let expected = r#"{"info":{"version":220000,"insightversion":"4.0.8","protocolversion":70235,"blocks":2585061,"timeoffset":0,"connections":11,"difficulty":149724978.2933936,"relayfee":0.00001,"errors":"Unknown new rules activated (versionbit 13)","network":"livenet"}}"#;
    for path in ["/status", "/status?q=getInfo", "/status?q=nope"] {
      let answer = get(state(), path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.content_type, "application/json; charset=utf-8");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[tokio::test]
  async fn status_options_answer_one_fact_each() {
    let answer = get(state(), "/status?q=getDifficulty").await;
    assert_eq!(answer.body, r#"{"difficulty":149724978.2933936}"#);

    let answer = get(state(), "/status?q=getLastBlockHash").await;
    assert_eq!(
      answer.body,
      r#"{"syncTipHash":"0000000000000001f9e549ab8c569295404b4f712d772db809d1a8cfdf669a55","lastblockhash":"0000000000000001f9e549ab8c569295404b4f712d772db809d1a8cfdf669a55"}"#
    );

    let answer = get(state(), "/status?q=getBestBlockHash").await;
    assert_eq!(
      answer.body,
      r#"{"bestblockhash":"0000000000000001f9e549ab8c569295404b4f712d772db809d1a8cfdf669a55"}"#
    );
  }

  #[tokio::test]
  async fn best_chainlock_reads_the_live_snapshot() {
    let signature = "a846d452c191865c68b5d646e7c32e7f96a6603a2713ad8d5609b1a87e18c3bf1f27951a87d0d0751d07972a167911b6054ab1ac268cf8d6d52b1db995a857e72ea71ae3fad921ffdba35a5d831796f25433c3ef29308fb5e3e11a6538e1ad30";
    let state = state();
    // The mainnet node, at 22.0, answered with four members and no `hex`,
    // which is what the snapshot of such a node holds.
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: hex::decode(TIP_HASH).expect("hash hex"),
      block_height: Some(TIP_HEIGHT as i32),
      core_height: Some(TIP_HEIGHT as i32),
      signature: hex::decode(signature).expect("signature hex"),
      raw_chainlock: Vec::new(),
      seen_at: 0,
    });
    let answer = get(state, "/status?q=getBestChainLock").await;
    assert_eq!(
      answer.body,
      format!(
        r#"{{"bestchainlock":{{"blockhash":"{TIP_HASH}","height":2585061,"signature":"{signature}","known_block":true}}}}"#
      )
    );
  }

  #[tokio::test]
  async fn best_chainlock_carries_the_message_a_later_node_adds() {
    // Recorded on testnet, from a node at 24.0: a fifth member, `hex`.
    let recorded = r#"{"bestchainlock":{"blockhash":"00000099beb1e0752a672f8fcb59b0b60eda788352a574219d0633c34c249cef","height":1607016,"signature":"b5cabc61192482c666bd719948c4a62519ebeb4dc5d7e4ad07df5c2d5530407564d624d0045219254a2524c35d5966e107fb7b351d6cb503e40dcbc6b6f34a95c433082db8d7d250ea942a96eebcf0a5925d309ab2000ffcb725bc2dff122cea","known_block":true,"hex":"68851800ef9c244cc333069d2174a5528378da0eb6b059cb8f2f672a75e0b1be99000000b5cabc61192482c666bd719948c4a62519ebeb4dc5d7e4ad07df5c2d5530407564d624d0045219254a2524c35d5966e107fb7b351d6cb503e40dcbc6b6f34a95c433082db8d7d250ea942a96eebcf0a5925d309ab2000ffcb725bc2dff122cea"}}"#;
    let node: serde_json::Value = serde_json::from_str(recorded).expect("recorded json");
    let node = &node["bestchainlock"];
    let text = |name: &str| node[name].as_str().expect("text member");
    let locked = text("blockhash");
    let mut state = crate::tests::app_state();
    state.hydb = crate::rest::hydb_fake::MemDb::new()
      .with_block(block_row(1_607_016, locked, GENESIS_HASH, TIP_BITS))
      .with_tip(1_607_016, super::super::block::tests::ser_hash(locked))
      .into_hydb();
    // The snapshot as the ChainLock refresh builds it from that answer.
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: hex::decode(locked).expect("hash hex"),
      block_height: Some(1_607_016),
      core_height: Some(1_607_016),
      signature: hex::decode(text("signature")).expect("signature hex"),
      raw_chainlock: hex::decode(text("hex")).expect("message hex"),
      seen_at: 0,
    });
    let answer = get(state, "/status?q=getBestChainLock").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, recorded);
  }

  #[tokio::test]
  async fn best_chainlock_without_one_is_the_nodes_error() {
    let answer = get(state(), "/status?q=getBestChainLock").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(answer.body, "Unable to find any ChainLock. Code:-32603");
  }

  #[tokio::test]
  async fn a_small_relay_fee_keeps_its_javascript_spelling() {
    let state = state();
    state.live_state.set_network(NetworkSnapshot {
      payload: json!({ "networkInfo": { "version": 220000, "relayfee": 0.00000546 } }),
      updated_at: 0,
    });
    let answer = get(state, "/status").await;
    assert!(
      answer.body.contains(r#""relayfee":0.00000546,"#),
      "{}",
      answer.body
    );
  }

  #[tokio::test]
  async fn status_needs_the_nodes_network_information() {
    let mut state = state();
    state.live_state = std::sync::Arc::new(crate::live::state::LiveState::new());
    let answer = get(state, "/status").await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
  }

  #[tokio::test]
  async fn sync_peer_and_version_match_the_live_service() {
    let answer = get(state(), "/sync").await;
    assert_eq!(
      answer.body,
      r#"{"status":"finished","blockChainHeight":2585061,"syncPercentage":100,"height":2585061,"error":null,"type":"bitcore node"}"#
    );
    let answer = get(state(), "/peer").await;
    assert_eq!(
      answer.body,
      r#"{"connected":true,"host":"127.0.0.1","port":null}"#
    );
    let answer = get(state(), "/version").await;
    assert_eq!(answer.body, r#"{"version":"4.0.8"}"#);
  }

  #[tokio::test]
  async fn sporks_are_the_nodes_values_in_its_order() {
    // Recorded: the live service's answer, plain and with a callback. The
    // snapshot holds the values as the refresh keeps them.
    let recorded = r#"{"sporks":{"SPORK_2_INSTANTSEND_ENABLED":0,"SPORK_3_INSTANTSEND_BLOCK_FILTERING":0,"SPORK_9_SUPERBLOCKS_ENABLED":0,"SPORK_17_QUORUM_DKG_ENABLED":0,"SPORK_19_CHAINLOCKS_ENABLED":0,"SPORK_21_QUORUM_ALL_CONNECTED":1,"SPORK_23_QUORUM_POSE":0}}"#;
    let state = state();
    state.live_state.set_sporks(SporkSnapshot {
      sporks: [
        ("SPORK_2_INSTANTSEND_ENABLED", 0),
        ("SPORK_3_INSTANTSEND_BLOCK_FILTERING", 0),
        ("SPORK_9_SUPERBLOCKS_ENABLED", 0),
        ("SPORK_17_QUORUM_DKG_ENABLED", 0),
        ("SPORK_19_CHAINLOCKS_ENABLED", 0),
        ("SPORK_21_QUORUM_ALL_CONNECTED", 1),
        ("SPORK_23_QUORUM_POSE", 0),
      ]
      .into_iter()
      .map(|(name, value)| (name.to_owned(), json!(value)))
      .collect(),
      updated_at: 0,
    });
    let answer = get(state.clone(), "/sporks").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    assert!(answer.nosniff);
    assert_eq!(answer.body, recorded);

    let answer = get(state, "/sporks?callback=cb").await;
    assert_eq!(answer.content_type, "text/javascript; charset=utf-8");
    assert!(answer.nosniff);
    assert_eq!(
      answer.body,
      format!("/**/ typeof cb === 'function' && cb({recorded});")
    );
  }

  #[tokio::test]
  async fn sporks_print_as_javascript_prints_them() {
    // Not recorded: a value is printed as JavaScript prints a number, like
    // every number Insight passes on. A spork that is off holds a date far
    // ahead.
    let state = state();
    state.live_state.set_sporks(SporkSnapshot {
      sporks: vec![
        (
          "SPORK_2_INSTANTSEND_ENABLED".to_owned(),
          json!(4_070_908_800_u64),
        ),
        ("SPORK_19_CHAINLOCKS_ENABLED".to_owned(), json!(1.0)),
      ],
      updated_at: 0,
    });
    let answer = get(state, "/sporks").await;
    assert_eq!(
      answer.body,
      r#"{"sporks":{"SPORK_2_INSTANTSEND_ENABLED":4070908800,"SPORK_19_CHAINLOCKS_ENABLED":1}}"#
    );
  }

  #[tokio::test]
  async fn sporks_not_read_yet_fail_as_insight_fails() {
    // The text is Insight's own, from its sources.
    let answer = get(state(), "/sporks").await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(answer.body, "Impossible to get Sporks Data");
  }

  #[test]
  fn sync_percentage_compares_the_index_with_the_node() {
    assert_eq!(sync_percentage(None, -1), 0.0);
    assert_eq!(sync_percentage(Some(10), -1), 100.0);
    assert_eq!(sync_percentage(Some(10), 10), 100.0);
    assert_eq!(sync_percentage(Some(499), 999), 50.0);
    assert_eq!(sync_percentage(Some(0), 2_000_000), 0.0);
  }

  #[test]
  fn synced_is_read_from_the_heights_and_not_from_the_rounded_figure() {
    // Level with the node, or ahead of what it last reported.
    assert!(Progress::of(Some(1_606_881), 1_606_881).synced);
    assert!(Progress::of(Some(1_606_882), 1_606_881).synced);
    // The node's height is not known: an index with a tip counts as level.
    assert!(Progress::of(Some(10), -1).synced);
    assert!(!Progress::of(None, -1).synced);
    // One block behind shows 100 percent and is not synced.
    let behind = Progress::of(Some(1_606_880), 1_606_881);
    assert_eq!(behind.percentage, 100.0);
    assert!(!behind.synced);
    // So does an index that is seven thousand blocks behind.
    let far_behind = Progress::of(Some(1_599_881), 1_606_881);
    assert_eq!(far_behind.percentage, 100.0);
    assert!(!far_behind.synced);
  }

  #[tokio::test]
  async fn sync_says_syncing_until_the_index_is_level_with_the_node() {
    use std::sync::atomic::Ordering;

    // The node is five thousand blocks ahead of the index. In whole percent
    // that is 100, which used to be answered as "finished".
    let state = state();
    state
      .node_tip
      .store(i64::from(TIP_HEIGHT) + 5000, Ordering::Relaxed);
    let answer = get(state.clone(), "/sync").await;
    assert_eq!(
      answer.body,
      r#"{"status":"syncing","blockChainHeight":2585061,"syncPercentage":100,"height":2585061,"error":null,"type":"bitcore node"}"#
    );

    // Level with the node: the answer the live service gives at its tip.
    state
      .node_tip
      .store(i64::from(TIP_HEIGHT), Ordering::Relaxed);
    let answer = get(state, "/sync").await;
    assert_eq!(
      answer.body,
      r#"{"status":"finished","blockChainHeight":2585061,"syncPercentage":100,"height":2585061,"error":null,"type":"bitcore node"}"#
    );
  }
}
