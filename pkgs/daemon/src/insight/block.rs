//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's block routes: `/block`, `/rawblock`, `/block-index` and
//! `/block-headers`.

use axum::extract::{Path, State};
use hyphen_db::query::HyDbQrBlockDetail;
use hyphen_db::{HyDbHash, HyDbHeight};
use serde::Serialize;

use super::node::NodeVersion;
use super::num::{node_double, JsNum};
use super::pools::{self, PoolInfo};
use super::{db_err, html_text, js_parse_int, reorganised, InsightError, InsightResult, Reply};
use crate::rest::AppState;
use crate::utils::{self, HashEndian};

/// The node's error code for a bad parameter.
const RPC_INVALID_PARAMETER: i32 = -8;
/// The node's error code for an unknown block or transaction.
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;

const HASH_HEX_LEN: usize = 64;
/// Insight treats a short all-digit block argument as a height.
const HEIGHT_ARG_MAX_LEN: usize = 40;
const DEFAULT_HEADER_COUNT: i64 = 25;
const MAX_HEADER_COUNT: i64 = 250;
/// The node's median time covers this many blocks, the block itself included.
const MEDIAN_TIME_SPAN: u32 = 11;
/// Page size when reading the transaction ids of a block.
const BLOCK_TX_PAGE: u32 = 500;

#[derive(Debug, Serialize)]
struct BlockBody {
  hash: String,
  size: i32,
  height: u32,
  version: i32,
  merkleroot: String,
  tx: Vec<String>,
  time: i64,
  nonce: i64,
  bits: String,
  difficulty: JsNum,
  chainwork: String,
  confirmations: i64,
  previousblockhash: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  nextblockhash: Option<String>,
  reward: String,
  #[serde(rename = "isMainChain")]
  is_main_chain: bool,
  #[serde(rename = "poolInfo")]
  pool_info: PoolInfo,
}

#[derive(Debug, Serialize)]
struct RawBlockBody {
  rawblock: String,
}

#[derive(Debug, Serialize)]
struct BlockIndexBody {
  #[serde(rename = "blockHash")]
  block_hash: String,
}

#[derive(Debug, Serialize)]
struct HeadersBody {
  headers: Vec<HeaderBody>,
}

#[derive(Debug, Serialize)]
struct HeaderBody {
  hash: String,
  version: i32,
  confirmations: i64,
  height: u32,
  #[serde(rename = "chainWork")]
  chain_work: String,
  #[serde(rename = "prevHash", skip_serializing_if = "Option::is_none")]
  prev_hash: Option<String>,
  #[serde(rename = "nextHash", skip_serializing_if = "Option::is_none")]
  next_hash: Option<String>,
  #[serde(rename = "merkleRoot")]
  merkle_root: String,
  time: i64,
  #[serde(rename = "medianTime")]
  median_time: i64,
  nonce: i64,
  bits: String,
  difficulty: JsNum,
}

/// Difficulty of a compact target, computed as the node does (the ratio to
/// the minimum-difficulty mantissa, scaled by whole bytes) and rounded as the
/// node prints it.
pub(crate) fn difficulty(bits: u32) -> f64 {
  let mut shift = (bits >> 24) & 0xff;
  let mut diff = f64::from(0x0000_ffff_u32) / f64::from(bits & 0x00ff_ffff);
  while shift < 29 {
    diff *= 256.0;
    shift += 1;
  }
  while shift > 29 {
    diff /= 256.0;
    shift -= 1;
  }
  node_double(diff)
}

/// Insight's block reward: the subsidy schedule evaluated from the previous
/// block's difficulty and height, as a coin string with eight decimals.
/// `prev` is `None` for the genesis block.
///
/// This is the formula Insight ships, not the amount a block pays out: it
/// knows the yearly decline and the superblock share and nothing later.
fn reward(prev: Option<(u32, f64)>) -> String {
  const HALVING_INTERVAL: u32 = 210_240;
  const BUDGET_START: u32 = 100_000;
  let Some((prev_height, diff)) = prev else {
    return "50.00000000".to_owned();
  };
  let base = if prev_height < 5465 {
    (1111.0 / (diff + 1.0).powf(2.0)).clamp(1.0, 500.0)
  } else if prev_height < 17_000 || (diff <= 75.0 && prev_height < 24_000) {
    (11111.0 / ((diff + 51.0) / 6.0).powf(2.0)).clamp(25.0, 500.0)
  } else {
    (2_222_222.0 / ((diff + 2600.0) / 9.0).powf(2.0)).clamp(5.0, 25.0)
  };
  let mut subsidy = base;
  let mut step = HALVING_INTERVAL;
  while step <= prev_height {
    subsidy -= subsidy / 14.0;
    step += HALVING_INTERVAL;
  }
  let superblock_part = if prev_height > BUDGET_START {
    subsidy / 10.0
  } else {
    0.0
  };
  format!("{:.8}", subsidy - superblock_part)
}

fn display(hash: &HyDbHash) -> String {
  utils::view_hex(hash.as_bytes(), HashEndian::Ser)
}

/// The hash a display-order hex string names, when it is 64 hex characters.
pub(crate) fn parse_hash(hash_hex: &str) -> Option<HyDbHash> {
  if hash_hex.len() != HASH_HEX_LEN {
    return None;
  }
  let bytes = utils::decode_hex_to(hash_hex, HashEndian::Ser).ok()?;
  HyDbHash::from_slice(&bytes).ok()
}

pub(super) async fn tip_height(state: &AppState) -> Result<u32, InsightError> {
  state
    .hydb()?
    .status()
    .tip()
    .await
    .map_err(|e| db_err(e, "insight tip"))?
    .map(|tip| tip.height.get())
    .ok_or_else(|| InsightError::unavailable("Server not yet ready"))
}

async fn by_height(
  state: &AppState,
  height: u32,
) -> Result<Option<HyDbQrBlockDetail>, InsightError> {
  // The index stores heights as signed 32-bit integers; a larger height
  // names no block, which is for the caller to report in its own way.
  if i32::try_from(height).is_err() {
    return Ok(None);
  }
  state
    .hydb()?
    .blocks()
    .by_height(HyDbHeight::new(height))
    .await
    .map_err(|e| db_err(e, "insight block by height"))
}

async fn by_hash(
  state: &AppState,
  hash: HyDbHash,
) -> Result<Option<HyDbQrBlockDetail>, InsightError> {
  state
    .hydb()?
    .blocks()
    .by_hash(hash)
    .await
    .map_err(|e| db_err(e, "insight block by hash"))
}

/// Find the block a `/block` or `/rawblock` argument names. Insight reads a
/// short all-digit argument as a height and anything else as a hash, and
/// answers every failure, malformed or unknown, with `404`.
pub(crate) async fn resolve(
  state: &AppState,
  arg: &str,
) -> Result<HyDbQrBlockDetail, InsightError> {
  let row = if is_height_arg(arg) {
    match arg.parse::<u32>() {
      Ok(height) => by_height(state, height).await?,
      Err(_) => None,
    }
  } else {
    match parse_hash(arg) {
      Some(hash) => by_hash(state, hash).await?,
      None => None,
    }
  };
  row.ok_or(InsightError::NotFound)
}

fn is_height_arg(arg: &str) -> bool {
  !arg.is_empty() && arg.len() < HEIGHT_ARG_MAX_LEN && arg.bytes().all(|b| b.is_ascii_digit())
}

/// Every transaction id of a block, in block order and display byte order.
pub(crate) async fn block_txids(
  state: &AppState,
  height: HyDbHeight,
) -> Result<Vec<String>, InsightError> {
  let blocks = state.hydb()?.blocks();
  let mut txids = Vec::new();
  let mut cursor = None;
  loop {
    let page = blocks
      .txs(height, BLOCK_TX_PAGE, cursor)
      .await
      .map_err(|e| db_err(e, "insight block transactions"))?;
    txids.extend(
      page
        .items
        .iter()
        .map(|tx| utils::view_hex(tx.txid.as_bytes(), HashEndian::Ser)),
    );
    match page.next_cursor {
      Some(next) if !page.items.is_empty() => cursor = Some(next),
      _ => break,
    }
  }
  Ok(txids)
}

/// `GET /block/:blockHash`.
///
/// # Errors
///
/// `404` when the argument names no block on the main chain; `503` on a
/// storage failure.
pub(crate) async fn show(State(state): State<AppState>, Path(arg): Path<String>) -> InsightResult {
  let row = resolve(&state, &arg).await?;
  let height = row.height.get();
  let tip = tip_height(&state).await?;
  let txids = block_txids(&state, row.height).await?;

  let pool_info = match txids.first().and_then(|txid| parse_hash(txid)) {
    Some(coinbase) => state
      .hydb()?
      .txs()
      .get(coinbase)
      .await
      .map_err(|e| db_err(e, "insight coinbase"))?
      .and_then(|tx| {
        tx.inputs
          .first()
          .map(|input| pools::pool_info(&input.script_sig))
      })
      .unwrap_or_default(),
    None => PoolInfo::default(),
  };

  let prev = match height.checked_sub(1) {
    Some(prev_height) => by_height(&state, prev_height)
      .await?
      .map(|prev| (prev_height, difficulty(prev.bits as u32))),
    None => None,
  };
  let next_hash = state
    .hydb()?
    .blocks()
    .hash_for_height(HyDbHeight::new(height.saturating_add(1)))
    .await
    .map_err(|e| db_err(e, "insight next block"))?;

  // The reads above are separate queries. If a reorganisation replaced this
  // block between them, the parts would come from two branches.
  let still_canonical = state
    .hydb()?
    .blocks()
    .hash_for_height(row.height)
    .await
    .map_err(|e| db_err(e, "insight block branch"))?
    .is_some_and(|hash| hash == row.hash);
  if !still_canonical {
    return Err(reorganised());
  }

  Reply::ok(&BlockBody {
    hash: display(&row.hash),
    size: row.size,
    height,
    version: row.version,
    merkleroot: display(&row.merkle_root),
    tx: txids,
    time: row.time,
    nonce: row.nonce,
    bits: format!("{:x}", row.bits as u32),
    difficulty: JsNum(difficulty(row.bits as u32)),
    chainwork: row.chainwork.unwrap_or_default(),
    confirmations: i64::from(tip) - i64::from(height) + 1,
    previousblockhash: (height > 0).then(|| display(&row.prev_hash)),
    nextblockhash: next_hash.as_ref().map(display),
    reward: reward(prev),
    is_main_chain: true,
    pool_info,
  })
}

/// `GET /rawblock/:blockHash`.
///
/// # Errors
///
/// `404` when the argument names no block; `503` on a storage failure.
pub(crate) async fn show_raw(
  State(state): State<AppState>,
  Path(arg): Path<String>,
) -> InsightResult {
  let row = resolve(&state, &arg).await?;
  let raw = state
    .hydb()?
    .blocks()
    .raw_bytes(row.hash)
    .await
    .map_err(|e| db_err(e, "insight raw block"))?
    .ok_or(InsightError::NotFound)?;
  Reply::ok(&RawBlockBody {
    rawblock: hex::encode(raw),
  })
}

/// `GET /block-index/:height`.
///
/// # Errors
///
/// `400` with the node's message when the height is not a number or is out
/// of range; `503` on a storage failure.
pub(crate) async fn block_index(
  State(state): State<AppState>,
  Path(arg): Path<String>,
) -> InsightResult {
  // Text that is no number reaches the node as JSON `null`.
  let height = js_parse_int(&arg)
    .ok_or_else(|| NodeVersion::of(&state).refuses_null_numbers(&[(1, "height")]))?;
  let row = match u32::try_from(height) {
    Ok(height) => by_height(&state, height).await?,
    Err(_) => None,
  };
  let row = row.ok_or_else(out_of_range)?;
  Reply::ok(&BlockIndexBody {
    block_hash: display(&row.hash),
  })
}

fn out_of_range() -> InsightError {
  InsightError::coded(RPC_INVALID_PARAMETER, "Block height out of range")
}

/// `GET /block-headers/:blockIdentifier`: 25 headers from a hash or height.
///
/// # Errors
///
/// As [`headers_counted`].
pub(crate) async fn headers(
  State(state): State<AppState>,
  Path(identifier): Path<String>,
) -> InsightResult {
  headers_from(&state, &identifier, DEFAULT_HEADER_COUNT).await
}

/// `GET /block-headers/:blockIdentifier/:nbOfBlock`.
///
/// # Errors
///
/// `400` with the node's message when the identifier is malformed, unknown
/// or out of range; `503` on a storage failure.
pub(crate) async fn headers_counted(
  State(state): State<AppState>,
  Path((identifier, count)): Path<(String, String)>,
) -> InsightResult {
  let count = match js_parse_int(&count) {
    Some(count) if count > 0 => count.min(MAX_HEADER_COUNT),
    _ => DEFAULT_HEADER_COUNT,
  };
  headers_from(&state, &identifier, count).await
}

async fn headers_from(state: &AppState, identifier: &str, count: i64) -> InsightResult {
  let start = header_start(state, identifier).await?;
  let tip = tip_height(state).await?;
  let first = start.height.get();
  let last = first
    .saturating_add(count.clamp(1, MAX_HEADER_COUNT) as u32 - 1)
    .min(tip);

  // One pass over the window, reaching back far enough for the first
  // header's median time and one block forward for the last header's
  // `nextHash`.
  let window_start = first.saturating_sub(MEDIAN_TIME_SPAN - 1);
  let mut rows = Vec::with_capacity((last - window_start + 2) as usize);
  for height in window_start..=last.saturating_add(1) {
    if height == first {
      rows.push(start.clone());
    } else if let Some(row) = by_height(state, height).await? {
      rows.push(row);
    }
  }
  // Rows read one by one must still form one chain: a reorganisation during
  // the pass would otherwise join two branches in one answer.
  let one_branch = rows.windows(2).all(|pair| {
    pair[1].height.get() != pair[0].height.get() + 1 || pair[1].prev_hash == pair[0].hash
  });
  if !one_branch {
    return Err(reorganised());
  }

  let headers = rows
    .iter()
    .enumerate()
    .filter(|(_, row)| (first..=last).contains(&row.height.get()))
    .map(|(index, row)| {
      let height = row.height.get();
      let span_start = index.saturating_sub(MEDIAN_TIME_SPAN as usize - 1);
      let mut times: Vec<i64> = rows[span_start..=index].iter().map(|r| r.time).collect();
      times.sort_unstable();
      HeaderBody {
        hash: display(&row.hash),
        version: row.version,
        confirmations: i64::from(tip) - i64::from(height) + 1,
        height,
        chain_work: row.chainwork.clone().unwrap_or_default(),
        prev_hash: (height > 0).then(|| display(&row.prev_hash)),
        next_hash: rows.get(index + 1).map(|next| display(&next.hash)),
        merkle_root: display(&row.merkle_root),
        time: row.time,
        median_time: times[times.len() / 2],
        nonce: row.nonce,
        bits: format!("{:08x}", row.bits as u32),
        difficulty: JsNum(difficulty(row.bits as u32)),
      }
    })
    .collect();
  Reply::ok(&HeadersBody { headers })
}

/// The block `/block-headers` starts from. A 64-character identifier is a
/// hash; a short all-digit one is a height; anything else is passed to the
/// node as a hash and refused by it.
async fn header_start(
  state: &AppState,
  identifier: &str,
) -> Result<HyDbQrBlockDetail, InsightError> {
  if identifier.len() != HASH_HEX_LEN && is_height_arg(identifier) {
    let row = match identifier.parse::<u32>() {
      Ok(height) => by_height(state, height).await?,
      Err(_) => None,
    };
    return row.ok_or_else(out_of_range);
  }
  if identifier.len() != HASH_HEX_LEN {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "hash must be of length 64 (not {}, for '{}')",
        identifier.len(),
        html_text(identifier)
      ),
    ));
  }
  let hash = parse_hash(identifier).ok_or_else(|| {
    InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "hash must be hexadecimal string (not '{}')",
        html_text(identifier)
      ),
    )
  })?;
  by_hash(state, hash)
    .await?
    .ok_or_else(|| InsightError::coded(RPC_INVALID_ADDRESS_OR_KEY, "Block not found"))
}

#[cfg(test)]
pub(crate) mod tests {
  use axum::http::StatusCode;
  use hyphen_db::query::{HyDbQrBlockDetail, HyDbQrTxDetail, HyDbQrTxIn};
  use hyphen_db::{HyDbHash, HyDbHeight, HyDbTxType};

  use super::super::node::tests::set_node_version;
  use super::super::testing::get;
  use super::{difficulty, reward};
  use crate::rest::hydb_fake::MemDb;
  use crate::rest::AppState;
  use crate::utils::{self, HashEndian};

  // Mainnet blocks, with the values the live service reported for them.
  pub(crate) const GENESIS_HASH: &str =
    "00000ffd590b1485b3caadc19b22e6379c733355108f107a430458cdf3407ab6";
  pub(crate) const TIP_HASH: &str =
    "0000000000000001f9e549ab8c569295404b4f712d772db809d1a8cfdf669a55";
  pub(crate) const TIP_HEIGHT: u32 = 2_585_061;
  pub(crate) const TIP_BITS: u32 = 0x191c_af6e;
  const BLOCK_99: &str = "000009fede9186ba3e2b72065ed0466109258bfd603c9909caa973cdc3566d07";
  const BLOCK_100: &str = "00000fcef4b9e3b5aa2371dc7f310a8cc2e27171121d656e77f59464e7c0d400";
  const BLOCK_101: &str = "00000531073c2949dfdc01343a9e3534c301ecceea22714d7898b7e865b9da09";
  const BLOCK_100_COINBASE: &str =
    "732d33ce3dd39f929fb4a7028d4748bc9ea46ede249362ccea886da413d4887d";
  const BLOCK_100_RAW: &str = "02000000076d56c3cd73a9ca09993c60fd8b25096146d05e06722b3eba8691defe0900007d88d413a46d88eacc629324de6ea49ebc48478d02a7b49f929fd33dce332d73884ddb52f0ff0f1e3bdc00000101000000010000000000000000000000000000000000000000000000000000000000000000ffffffff0b0164010f062f503253482fffffffff0100743ba40b00000023210249d65cbbad4325cc9a765e27733d740f1905567366d581bd1e58f1391562a158ac00000000";

  /// The stored (serialized-order) bytes of a display-order hash.
  pub(crate) fn ser_hash(display_hex: &str) -> [u8; 32] {
    utils::decode_hex_to(display_hex, HashEndian::Ser)
      .expect("hash hex")
      .try_into()
      .expect("32 bytes")
  }

  pub(crate) fn block_row(
    height: u32,
    hash: &str,
    prev_hash: &str,
    bits: u32,
  ) -> HyDbQrBlockDetail {
    HyDbQrBlockDetail {
      height: HyDbHeight::new(height),
      hash: HyDbHash(ser_hash(hash)),
      prev_hash: HyDbHash(ser_hash(prev_hash)),
      merkle_root: HyDbHash([0; 32]),
      time: 0,
      bits: bits as i32,
      nonce: 0,
      version: 1,
      size: 0,
      tx_count: 1,
      chainwork: None,
      cb_height: None,
      cb_merkle_root: None,
      cb_merkle_flags: None,
      cb_best_cl_height: None,
      cb_best_cl_sig: None,
      cb_credit_pool: None,
    }
  }

  fn block_100() -> HyDbQrBlockDetail {
    HyDbQrBlockDetail {
      merkle_root: HyDbHash(ser_hash(BLOCK_100_COINBASE)),
      time: 1_390_103_944,
      nonce: 56_379,
      version: 2,
      size: 187,
      chainwork: Some(
        "0000000000000000000000000000000000000000000000000000000006500650".to_owned(),
      ),
      ..block_row(100, BLOCK_100, BLOCK_99, 0x1e0f_fff0)
    }
  }

  fn coinbase_100() -> HyDbQrTxDetail {
    HyDbQrTxDetail {
      txid: HyDbHash(ser_hash(BLOCK_100_COINBASE)),
      block_height: HyDbHeight::new(100),
      block_pos: 0,
      version: 1,
      tx_type: HyDbTxType::Normal,
      lock_time: 0,
      size: 106,
      value_out: 50_000_000_000,
      fee: None,
      inputs: vec![HyDbQrTxIn {
        vin_index: 0,
        prev_outpoint: None,
        coinbase: true,
        prev_address: None,
        prev_value: None,
        script_sig: hex::decode("0164010f062f503253482f").expect("script hex"),
        sequence: 4_294_967_295,
      }],
      outputs: Vec::new(),
      payload: None,
    }
  }

  /// Blocks 99 to 101 of mainnet under a tip 2,584,962 confirmations later,
  /// which is where the live sample of block 100 was taken.
  pub(crate) fn early_chain() -> AppState {
    let mut state = crate::tests::app_state();
    let mut block_99 = block_row(
      99,
      BLOCK_99,
      "000007f9a768fcb435313c64fc7171f9063a24422873021c35692e71610bdc76",
      0x1e0f_fff0,
    );
    block_99.time = 1_390_103_941;
    let mut block_101 = block_row(101, BLOCK_101, BLOCK_100, 0x1e0f_fff0);
    block_101.time = 1_390_103_948;
    state.hydb = MemDb::new()
      .with_block(block_99)
      .with_block(block_100())
      .with_block(block_101)
      .with_raw_block(
        ser_hash(BLOCK_100),
        hex::decode(BLOCK_100_RAW).expect("raw hex"),
      )
      .with_tx(coinbase_100())
      .with_tip(2_585_061, ser_hash(TIP_HASH))
      .into_hydb();
    state
  }

  #[test]
  fn difficulty_matches_the_nodes_figures() {
    assert_eq!(difficulty(0x1e0f_fff0), 0.000_244_140_625);
    assert_eq!(difficulty(0x1933_1573), 84_075_635.253_362_85);
    assert_eq!(difficulty(TIP_BITS), 149_724_978.293_393_6);
    assert_eq!(difficulty(0x192e_84b6), 92_326_940.869_623_41);
  }

  #[test]
  fn reward_follows_insights_schedule() {
    assert_eq!(reward(None), "50.00000000");
    assert_eq!(reward(Some((99, 0.000_244_140_625))), "500.00000000");
    assert_eq!(
      reward(Some((2_584_999, 92_326_940.869_623_41))),
      "1.84925292"
    );
  }

  #[tokio::test]
  async fn block_by_hash_and_by_height_match_the_live_answer() {
    let expected = r#"{"hash":"00000fcef4b9e3b5aa2371dc7f310a8cc2e27171121d656e77f59464e7c0d400","size":187,"height":100,"version":2,"merkleroot":"732d33ce3dd39f929fb4a7028d4748bc9ea46ede249362ccea886da413d4887d","tx":["732d33ce3dd39f929fb4a7028d4748bc9ea46ede249362ccea886da413d4887d"],"time":1390103944,"nonce":56379,"bits":"1e0ffff0","difficulty":0.000244140625,"chainwork":"0000000000000000000000000000000000000000000000000000000006500650","confirmations":2584962,"previousblockhash":"000009fede9186ba3e2b72065ed0466109258bfd603c9909caa973cdc3566d07","nextblockhash":"00000531073c2949dfdc01343a9e3534c301ecceea22714d7898b7e865b9da09","reward":"500.00000000","isMainChain":true,"poolInfo":{}}"#;
    for path in [format!("/block/{BLOCK_100}"), "/block/100".to_owned()] {
      let answer = get(early_chain(), &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[tokio::test]
  async fn every_block_lookup_failure_is_a_plain_404() {
    for path in [
      "/block/99999999",
      "/block/zzzz",
      "/block/0000000000000000000000000000000000000000000000000000000000000000",
      "/block/00000fcef4b9e3b5aa2371dc7f310a8cc2e27171121d656e77f59464e7c0d400ff",
      "/rawblock/zz",
      "/rawblock/99999999",
    ] {
      let answer = get(early_chain(), path).await;
      assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8", "{path}");
      assert_eq!(answer.body, "Not found", "{path}");
    }
  }

  #[tokio::test]
  async fn a_height_the_index_cannot_hold_names_no_block() {
    // 2^31 fits the argument but not the index's signed height.
    let answer = get(early_chain(), "/block/2147483648").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.body, "Not found");
    for path in ["/block-index/2147483648", "/block-headers/2147483648"] {
      let answer = get(early_chain(), path).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(answer.body, "Block height out of range. Code:-8", "{path}");
    }
    // `parseInt` without a radix reads a `0x` prefix as base sixteen.
    let answer = get(early_chain(), "/block-index/0x64").await;
    assert_eq!(answer.body, format!(r#"{{"blockHash":"{BLOCK_100}"}}"#));
  }

  #[tokio::test]
  async fn raw_block_is_the_stored_bytes_as_hex() {
    let answer = get(early_chain(), "/rawblock/100").await;
    assert_eq!(answer.body, format!(r#"{{"rawblock":"{BLOCK_100_RAW}"}}"#));
  }

  #[tokio::test]
  async fn block_index_answers_like_the_node() {
    let answer = get(early_chain(), "/block-index/100").await;
    assert_eq!(answer.body, format!(r#"{{"blockHash":"{BLOCK_100}"}}"#));
    // `parseInt` reads the leading digits.
    let answer = get(early_chain(), "/block-index/100abc").await;
    assert_eq!(answer.body, format!(r#"{{"blockHash":"{BLOCK_100}"}}"#));

    // Recorded on mainnet, from a node at 22.0.
    let state = early_chain();
    set_node_version(&state, 220_000);
    let answer = get(state, "/block-index/abc").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
      answer.body,
      "JSON value is not an integer as expected. Code:-1"
    );
    // Recorded on both: a height that is a number and names no block.
    for version in [220_000, 240_000] {
      for path in ["/block-index/99999999", "/block-index/-1"] {
        let state = early_chain();
        set_node_version(&state, version);
        let answer = get(state, path).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(answer.body, "Block height out of range. Code:-8", "{path}");
      }
    }
  }

  #[tokio::test]
  async fn block_index_refuses_text_as_a_later_node_refuses_it() {
    // Recorded on testnet, from a node at 24.0: the node checks the type of
    // the argument before it runs the call, and has another code for it.
    let state = early_chain();
    set_node_version(&state, 240_000);
    let answer = get(state, "/block-index/abc").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(
      answer.body,
      "Wrong type passed:\n{\n    \"Position 1 (height)\": \"JSON value of type null is not of expected type number\"\n}. Code:-3"
    );
  }

  #[tokio::test]
  async fn block_headers_carry_median_time_and_neighbours() {
    let answer = get(early_chain(), "/block-headers/100/1").await;
    assert_eq!(answer.status, StatusCode::OK);
    // With blocks 99 and 100 in the window the median is the later time.
    assert_eq!(
      answer.body,
      r#"{"headers":[{"hash":"00000fcef4b9e3b5aa2371dc7f310a8cc2e27171121d656e77f59464e7c0d400","version":2,"confirmations":2584962,"height":100,"chainWork":"0000000000000000000000000000000000000000000000000000000006500650","prevHash":"000009fede9186ba3e2b72065ed0466109258bfd603c9909caa973cdc3566d07","nextHash":"00000531073c2949dfdc01343a9e3534c301ecceea22714d7898b7e865b9da09","merkleRoot":"732d33ce3dd39f929fb4a7028d4748bc9ea46ede249362ccea886da413d4887d","time":1390103944,"medianTime":1390103944,"nonce":56379,"bits":"1e0ffff0","difficulty":0.000244140625}]}"#
    );
    // A count that is not a positive number means the default.
    let by_hash = get(early_chain(), &format!("/block-headers/{BLOCK_100}/abc")).await;
    let value: serde_json::Value = serde_json::from_str(&by_hash.body).expect("json");
    assert_eq!(value["headers"].as_array().map(Vec::len), Some(2));
    assert_eq!(value["headers"][1]["height"], 101);
    assert!(value["headers"][1].get("nextHash").is_none());
  }

  #[tokio::test]
  async fn block_headers_refuse_bad_identifiers_as_the_node_does() {
    let answer = get(early_chain(), "/block-headers/abc").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
      answer.body,
      "hash must be of length 64 (not 3, for 'abc'). Code:-8"
    );

    let answer = get(early_chain(), "/block-headers/99999999").await;
    assert_eq!(answer.body, "Block height out of range. Code:-8");

    let unknown = "0".repeat(64);
    let answer = get(early_chain(), &format!("/block-headers/{unknown}")).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.body, "Block not found. Code:-5");
  }
}
