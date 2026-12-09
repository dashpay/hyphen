//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's address routes: `/addr`, `/addrs` and the address side of
//! `/txs`.
//!
//! Insight builds these answers from four lists the node's address index
//! gives it for a set of addresses: the balance, the transaction ids, the
//! unspent outputs and the mempool entries. Each list has its own order and
//! its own idea of several addresses, and Insight pages them by offset. This
//! module rebuilds the same lists, in the node's order, from the index's
//! per-address reads and the daemon's mempool view, and then applies
//! Insight's paging, limits and error texts to them.
//!
//! The limits and texts are those of the node service Insight runs on, with
//! its default settings, which is what the live service uses.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, MethodRouter};
use axum::Router;
use dash_script::{PubKeyHash, Recipient, ScriptHash};
use hyphen_db::query::{HyDbQrAddrTx, HyDbQrUtxo};
use hyphen_db::{HyDbAddress, HyDbHash};
use serde::Serialize;
use serde_json::Value;

use super::nodesort::{self, Keyed};
use super::num::JsNum;
use super::tx::{self, Context, Shape, TxBody};
use super::{
  block, db_err, js_parse_int, query_param, reorganised, unix_now, InsightError, InsightResult,
  Reply,
};
use crate::live::state::MempoolTx;
use crate::rest::AppState;
use crate::utils::{self, HashEndian};

/// The node's error code for an address it cannot use.
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;
/// The code Insight gives its own address errors.
const ADDRESS_ERROR: i32 = 1;

/// Most transaction ids one summary lists (`maxTxids`).
const MAX_TXIDS: i64 = 1000;
/// Most transactions one history request returns (`maxTransactionHistory`).
const MAX_HISTORY: i64 = 50;
/// Most unspent outputs one page holds (`maxUTXOHistory`).
const MAX_UTXO: i64 = 1000;
/// Transactions per history request when `to` is not given.
const DEFAULT_HISTORY_SPAN: i64 = 10;

/// The largest pages the index serves.
const HISTORY_PAGE: u32 = 200;
const UTXO_PAGE: u32 = 500;
/// Most history rows read from the index for one request. The index pages by
/// cursor, so reaching a deep offset, or merging several addresses, means
/// reading every row before it. Insight has no such limit; this one keeps a
/// single request from occupying the index for minutes.
const HISTORY_ROWS_MAX: usize = 50_000;
/// Most unspent outputs read from the index for one request.
const UTXO_ROWS_MAX: usize = 100_000;

/// The largest request body Express's parsers take by default.
const BODY_LIMIT: usize = 102_400;

const BASE58: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
/// A version byte and a twenty-byte hash.
const ADDRESS_PAYLOAD_LEN: usize = 21;
/// The address versions Insight's library accepts whatever network the node
/// is on: mainnet and testnet, pay-to-pubkey-hash and pay-to-script-hash.
const LIBRARY_VERSIONS: [u8; 4] = [76, 16, 140, 19];

/// The address routes, for the module's router to merge.
pub(super) fn routes() -> Router<AppState> {
  Router::new()
    .route("/addr/{addr}", get(show))
    .route("/addr/{addr}/utxo", get(utxo))
    .route("/addr/{addr}/balance", figure_of_one(Figure::Balance))
    .route(
      "/addr/{addr}/totalReceived",
      figure_of_one(Figure::TotalReceived),
    )
    .route("/addr/{addr}/totalSent", figure_of_one(Figure::TotalSent))
    .route(
      "/addr/{addr}/unconfirmedBalance",
      figure_of_one(Figure::UnconfirmedBalance),
    )
    .route("/addrs/{addrs}", get(show_many))
    .route("/addrs/{addrs}/utxo", get(utxo_many))
    .route("/addrs/{addrs}/utxopage", get(utxo_page))
    .route("/addrs/{addrs}/txs", get(txs))
    .route("/addrs/{addrs}/balance", figure_of_many(Figure::Balance))
    .route(
      "/addrs/{addrs}/totalReceived",
      figure_of_many(Figure::TotalReceived),
    )
    .route(
      "/addrs/{addrs}/totalSent",
      figure_of_many(Figure::TotalSent),
    )
    .route(
      "/addrs/{addrs}/unconfirmedBalance",
      figure_of_many(Figure::UnconfirmedBalance),
    )
    // A GET of one of the three POST paths is, to Insight, a summary of the
    // address list `utxo`, `utxopage` or `txs`, and fails as one.
    .route("/addrs/utxo", post(utxo_posted).merge(literal("utxo")))
    .route(
      "/addrs/utxopage",
      post(utxo_page_posted).merge(literal("utxopage")),
    )
    .route("/addrs/txs", post(txs_posted).merge(literal("txs")))
}

fn figure_of_one(figure: Figure) -> MethodRouter<AppState> {
  get(
    move |State(state): State<AppState>, Path(addr): Path<String>| async move {
      one_figure(&state, &[addr], figure).await
    },
  )
}

fn figure_of_many(figure: Figure) -> MethodRouter<AppState> {
  get(
    move |State(state): State<AppState>, Path(addrs): Path<String>| async move {
      one_figure(&state, &split(&addrs), figure).await
    },
  )
}

fn literal(addrs: &'static str) -> MethodRouter<AppState> {
  get(move |state: State<AppState>, query: RawQuery| async move {
    show_many(state, Path(addrs.to_owned()), query).await
  })
}

/// `"a,b".split(',')`.
fn split(addrs: &str) -> Vec<String> {
  addrs.split(',').map(str::to_owned).collect()
}

/// One address of a request, as the node resolves it.
#[derive(Debug, Clone)]
struct Target {
  /// The address as the index files it.
  key: HyDbAddress,
  /// The script that pays to it.
  script: Vec<u8>,
}

/// Insight's own check of a request's addresses, made before the node is
/// asked. It uses a library that knows mainnet and testnet at once, so an
/// address of the other network passes here and is refused by the node.
fn check(addresses: &[String]) -> Result<(), InsightError> {
  if addresses.first().is_none_or(String::is_empty) {
    return Err(InsightError::coded(ADDRESS_ERROR, "Must include address"));
  }
  match addresses.iter().find_map(|address| library_fault(address)) {
    Some(fault) => Err(InsightError::coded(
      ADDRESS_ERROR,
      format!("Invalid address: {fault}"),
    )),
    None => Ok(()),
  }
}

/// What Insight's address library says against one address, in the order it
/// tests: the characters, the length, the checksum, the payload, the version.
/// Two of its messages end in a full stop of their own.
pub(super) fn library_fault(address: &str) -> Option<&'static str> {
  if address.is_empty() {
    return Some(
      "Invalid Argument: First argument is required, please include address data. \
       Documentation: http://bitcore.io/guide/address.html",
    );
  }
  let text = address.trim_matches(js_space);
  if text
    .chars()
    .any(|c| u32::from(c) < 256 && !BASE58.contains(c))
  {
    return Some("Non-base58 character");
  }
  // The library's decoder looks characters up in a table of 256 entries. One
  // outside it is not refused: it decodes to garbage, which then fails a
  // later test. That is the checksum for anything of an address's length;
  // for a few characters it can be the length, which is not worked out here.
  if text.chars().any(|c| u32::from(c) >= 256) {
    return Some("Checksum mismatch");
  }
  match base58ck::decode_check(text) {
    Err(err) if err.invalid_character().is_some() => Some("Non-base58 character"),
    Err(err) if err.invalid_length().is_some() => Some("Input string too short"),
    Err(_) => Some("Checksum mismatch"),
    Ok(payload) if payload.len() != ADDRESS_PAYLOAD_LEN => {
      Some("Address buffers must be exactly 21 bytes.")
    }
    Ok(payload)
      if payload
        .first()
        .is_none_or(|v| !LIBRARY_VERSIONS.contains(v)) =>
    {
      Some("Address has mismatched network type.")
    }
    Ok(_) => None,
  }
}

/// What JavaScript's `trim` removes: Unicode white space and line ends.
pub(super) fn js_space(c: char) -> bool {
  c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// Resolve an address as the node does: Base58Check with white space allowed
/// around it, and a version byte of the node's own network.
fn node_target(state: &AppState, address: &str) -> Result<Target, InsightError> {
  let invalid = || InsightError::coded(RPC_INVALID_ADDRESS_OR_KEY, "Invalid address");
  let text = address.trim_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
  let payload = base58ck::decode_check(text).map_err(|_| invalid())?;
  let (version, hash) = payload.split_first().ok_or_else(invalid)?;
  let hash = <[u8; 20]>::try_from(hash).map_err(|_| invalid())?;
  let recipient = if *version == state.p2pkh_version {
    Recipient::PubKeyHash(PubKeyHash::from(hash))
  } else if *version == state.p2sh_version {
    Recipient::ScriptHash(ScriptHash::from(hash))
  } else {
    return Err(invalid());
  };
  let mut script = Vec::with_capacity(25);
  recipient.to_script(&mut script);
  Ok(Target {
    key: HyDbAddress(text.to_owned()),
    script,
  })
}

fn node_targets(state: &AppState, addresses: &[String]) -> Result<Vec<Target>, InsightError> {
  addresses
    .iter()
    .map(|address| node_target(state, address))
    .collect()
}

/// The address routes read the address index, which a deployment may leave
/// out.
fn ready(state: &AppState) -> Result<(), InsightError> {
  if state.indices.address {
    Ok(())
  } else {
    Err(InsightError::unavailable("Address index is not enabled"))
  }
}

fn too_long() -> InsightError {
  InsightError::unavailable("Address has more history than one request reads here")
}

/// The text of an assertion that failed inside the node service.
fn invalid_state(text: String) -> InsightError {
  InsightError::unavailable(format!("Invalid state: {text}"))
}

/// The two conditions the node service asserts before it cuts a page, in its
/// order and with its texts.
fn check_window(
  from: i64,
  to: i64,
  heights: (Option<i64>, Option<i64>),
) -> Result<(), InsightError> {
  if let (Some(low), Some(high)) = heights {
    if low >= high {
      return Err(invalid_state(format!(
        "\"fromHeight\" ({low}) is expected to be less than \"toHeight\" ({high})"
      )));
    }
  }
  if from >= to {
    return Err(invalid_state(format!(
      "\"from\" ({from}) is expected to be less than \"to\" ({to})"
    )));
  }
  Ok(())
}

/// The bounds of `list.slice(from, to)` for a list of `len` entries: a
/// negative index counts from the end.
fn js_slice(len: usize, from: i64, to: i64) -> (usize, usize) {
  let len = i64::try_from(len).unwrap_or(i64::MAX);
  let bound = |index: i64| {
    if index < 0 {
      len.saturating_add(index).max(0)
    } else {
      index.min(len)
    }
  };
  let start = bound(from);
  let end = bound(to).max(start);
  (start as usize, end as usize)
}

/// What a POST carried, as the two body parsers of Insight's host leave it:
/// a form, a JSON object, or nothing they recognise.
#[derive(Debug, Default)]
pub(super) enum Posted {
  #[default]
  Nothing,
  Form(Vec<(String, String)>),
  Json(serde_json::Map<String, Value>),
}

impl Posted {
  pub(super) fn read(headers: &HeaderMap, body: &[u8]) -> Result<Self, InsightError> {
    if body.len() > BODY_LIMIT {
      return Err(InsightError::express(
        StatusCode::PAYLOAD_TOO_LARGE,
        "PayloadTooLargeError: request entity too large",
      ));
    }
    let media = headers
      .get(CONTENT_TYPE)
      .and_then(|value| value.to_str().ok())
      .and_then(|value| value.split(';').next())
      .map(|value| value.trim().to_ascii_lowercase())
      .unwrap_or_default();
    match media.as_str() {
      "application/json" if body.is_empty() => Ok(Self::Nothing),
      // The parser is strict: a body is an object or an array, and an array
      // has no named fields.
      "application/json" => match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(fields)) => Ok(Self::Json(fields)),
        Ok(Value::Array(_)) => Ok(Self::Nothing),
        _ => Err(InsightError::express(
          StatusCode::BAD_REQUEST,
          "SyntaxError: The request body is not a JSON object",
        )),
      },
      "application/x-www-form-urlencoded" => Ok(Self::Form(
        url::form_urlencoded::parse(body).into_owned().collect(),
      )),
      _ => Ok(Self::Nothing),
    }
  }

  /// One field as the parser left it: text from a form, any JSON value from
  /// a JSON object. `None` when the body has no such field.
  pub(super) fn field(&self, name: &str) -> Option<Value> {
    match self {
      Self::Nothing => None,
      Self::Form(fields) => fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| Value::String(value.clone())),
      Self::Json(fields) => fields.get(name).cloned(),
    }
  }

  /// One field as JavaScript's `parseInt` reads it.
  fn int(&self, name: &str) -> Option<i64> {
    match self {
      Self::Nothing => None,
      Self::Form(fields) => fields
        .iter()
        .find(|(key, _)| key == name)
        .and_then(|(_, value)| js_parse_int(value)),
      Self::Json(fields) => match fields.get(name)? {
        Value::String(text) => js_parse_int(text),
        Value::Number(number) => number
          .as_i64()
          .or_else(|| number.as_f64().map(|float| float.trunc() as i64)),
        _ => None,
      },
    }
  }

  /// The address list of a POST. Insight calls `split` on the field without
  /// looking at it; when the field is missing or is not text, that throws,
  /// and Express answers `500`.
  fn addresses(&self) -> Result<Vec<String>, InsightError> {
    let missing = || {
      InsightError::express(
        StatusCode::INTERNAL_SERVER_ERROR,
        "TypeError: Cannot read properties of undefined (reading 'split')",
      )
    };
    match self {
      Self::Nothing => Err(missing()),
      Self::Form(fields) => fields
        .iter()
        .find(|(key, _)| key == "addrs")
        .filter(|(_, value)| !value.is_empty())
        .map(|(_, value)| split(value))
        .ok_or_else(missing),
      Self::Json(fields) => match fields.get("addrs") {
        Some(Value::String(text)) if !text.is_empty() => Ok(split(text)),
        // What JavaScript counts as false falls through to the path
        // parameter, which a POST path does not have.
        None | Some(Value::Null | Value::Bool(false) | Value::String(_)) => Err(missing()),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => Err(missing()),
        Some(_) => Err(InsightError::express(
          StatusCode::INTERNAL_SERVER_ERROR,
          "TypeError: req.body.addrs.split is not a function",
        )),
      },
    }
  }
}

/// The paging options of the list routes.
#[derive(Debug, Clone, Copy)]
struct Paging {
  from: i64,
  to: i64,
  from_height: Option<i64>,
  to_height: Option<i64>,
}

impl Paging {
  /// Read the options as Insight does: the query string first, then the
  /// body, with a zero or unreadable value counting as not given. Without
  /// `to`, the page is `span` entries long.
  fn read(query: Option<&str>, posted: &Posted, span: i64) -> Self {
    let int = |name: &str| {
      query_param(query, name)
        .and_then(|value| js_parse_int(&value))
        .filter(|value| *value != 0)
        .or_else(|| posted.int(name).filter(|value| *value != 0))
    };
    let from = int("from").unwrap_or(0);
    Self {
      from,
      to: int("to").unwrap_or_else(|| from.saturating_add(span)),
      from_height: int("fromHeight"),
      to_height: int("toHeight"),
    }
  }

  fn heights(&self) -> (Option<i64>, Option<i64>) {
    (self.from_height, self.to_height)
  }
}

/// One entry of the node's mempool address index: an output paying to an
/// address, or an input spending one of its outputs.
#[derive(Debug, Clone)]
struct Delta {
  /// Position of the address in the request.
  owner: usize,
  tx: Arc<MempoolTx>,
  /// Output index, or input index for a spend.
  index: u32,
  /// Positive for an output, negative for a spend.
  satoshis: i64,
  /// For a spend: the output it spends, by display-order txid and index.
  spends: Option<(String, u32)>,
}

/// The mempool entries of the addresses in the order the node lists them:
/// address by address in request order, each in the order of the node's own
/// map (transaction id bytes, then index, an output before the input of the
/// same index), and the whole then sorted by arrival time.
///
/// The daemon's mempool view is a window of recent transactions, and it can
/// still hold a transaction for a moment after the block with it was
/// indexed. Such a transaction counts as mined here, as it does for the
/// node.
async fn pending(state: &AppState, targets: &[Target]) -> Result<Vec<Delta>, InsightError> {
  if !state.live.mempool {
    return Ok(Vec::new());
  }
  let mut mined: HashMap<Vec<u8>, bool> = HashMap::new();
  let mut deltas: Vec<Delta> = Vec::new();
  for (owner, target) in targets.iter().enumerate() {
    let address = target.key.0.as_str();
    let mut txids = state.live_state.mempool_by_address(address);
    txids.sort();
    for txid in txids {
      let Some(tx) = state.live_state.mempool_tx(&txid) else {
        continue;
      };
      if is_mined(state, &txid, &mut mined).await? {
        continue;
      }
      let mut entries: Vec<Delta> = Vec::new();
      for output in &tx.outputs {
        if output.address.as_deref() == Some(address) {
          entries.push(Delta {
            owner,
            tx: Arc::clone(&tx),
            index: output.vout_index as u32,
            satoshis: output.value,
            spends: None,
          });
        }
      }
      for input in &tx.inputs {
        if input.prev_address.as_deref() != Some(address) {
          continue;
        }
        let (Some(prev_txid), Some(prev_vout), Some(value)) =
          (&input.prev_txid, input.prev_vout, input.prev_value)
        else {
          continue;
        };
        entries.push(Delta {
          owner,
          tx: Arc::clone(&tx),
          index: input.vin_index as u32,
          satoshis: -value,
          spends: Some((
            utils::view_hex(prev_txid, HashEndian::Ser),
            prev_vout as u32,
          )),
        });
      }
      entries.sort_by_key(|delta| (delta.index, delta.spends.is_some()));
      deltas.extend(entries);
    }
  }

  let mut order: Vec<Keyed> = deltas
    .iter()
    .enumerate()
    .map(|(at, delta)| (delta.tx.first_seen_at, at))
    .collect();
  nodesort::std_sort(&mut order);
  let mut slots: Vec<Option<Delta>> = deltas.into_iter().map(Some).collect();
  Ok(
    order
      .iter()
      .filter_map(|(_, at)| slots.get_mut(*at).and_then(Option::take))
      .collect(),
  )
}

async fn is_mined(
  state: &AppState,
  txid: &[u8],
  known: &mut HashMap<Vec<u8>, bool>,
) -> Result<bool, InsightError> {
  if let Some(mined) = known.get(txid) {
    return Ok(*mined);
  }
  let mined = match HyDbHash::from_slice(txid) {
    Ok(hash) => state
      .hydb()?
      .txs()
      .get(hash)
      .await
      .map_err(|e| db_err(e, "insight mempool transaction"))?
      .is_some(),
    Err(_) => false,
  };
  known.insert(txid.to_vec(), mined);
  Ok(mined)
}

/// The mempool transactions of the entries, each once, newest first.
fn pending_txs(deltas: &[Delta]) -> Vec<Arc<MempoolTx>> {
  let mut seen: HashSet<&[u8]> = HashSet::new();
  let mut txs: Vec<Arc<MempoolTx>> = deltas
    .iter()
    .filter(|delta| seen.insert(delta.tx.txid.as_slice()))
    .map(|delta| Arc::clone(&delta.tx))
    .collect();
  txs.reverse();
  txs
}

/// The precomputed totals of the addresses. An address named twice counts
/// twice, as it does for the node.
#[derive(Debug, Default)]
struct Sums {
  balance: i64,
  received: i64,
  /// Mined transactions of each address, in request order.
  tx_counts: Vec<usize>,
}

async fn sums(state: &AppState, targets: &[Target]) -> Result<Sums, InsightError> {
  let addrs = state.hydb()?.addrs();
  let mut sums = Sums::default();
  for target in targets {
    let summary = addrs
      .summary(target.key.clone())
      .await
      .map_err(|e| db_err(e, "insight address summary"))?;
    let (balance, received, tx_count) =
      summary.map_or((0, 0, 0), |s| (s.balance, s.total_received, s.tx_count));
    sums.balance += balance;
    sums.received += received;
    sums.tx_counts.push(usize::try_from(tx_count).unwrap_or(0));
  }
  Ok(sums)
}

/// Up to `want` rows of one address's history, newest first.
async fn history_rows(
  state: &AppState,
  address: &HyDbAddress,
  want: usize,
) -> Result<Vec<HyDbQrAddrTx>, InsightError> {
  let addrs = state.hydb()?.addrs();
  let mut rows: Vec<HyDbQrAddrTx> = Vec::new();
  let mut cursor = None;
  while rows.len() < want {
    let page = addrs
      .history(address.clone(), HISTORY_PAGE, cursor)
      .await
      .map_err(|e| db_err(e, "insight address history"))?;
    let empty = page.items.is_empty();
    rows.extend(page.items);
    if rows.len() > HISTORY_ROWS_MAX {
      return Err(too_long());
    }
    match page.next_cursor {
      Some(next) if !empty => cursor = Some(next),
      _ => break,
    }
  }
  rows.truncate(want);
  Ok(rows)
}

/// The mined transactions of the addresses, newest first, in the order the
/// node's transaction-id list has once Insight reversed it.
///
/// For one address the node lists them as its index holds them: by height,
/// then by position in the block. For several it collects them into a set
/// ordered by height and then by the transaction id's hex text. So two
/// transactions of one block can swap places when a second address is added
/// to the request, and this follows suit.
#[derive(Debug)]
enum Chain {
  /// One address: the index's history is already in this order, and is read
  /// only as far as a request reaches.
  One { address: HyDbAddress, len: usize },
  /// Several addresses, merged.
  Merged(Vec<HyDbHash>),
}

impl Chain {
  async fn read(state: &AppState, targets: &[Target], sums: &Sums) -> Result<Self, InsightError> {
    if let ([target], [len]) = (targets, sums.tx_counts.as_slice()) {
      return Ok(Self::One {
        address: target.key.clone(),
        len: *len,
      });
    }
    if sums.tx_counts.iter().sum::<usize>() > HISTORY_ROWS_MAX {
      return Err(too_long());
    }
    // Keyed by height and display-order id bytes, which sort as the hex does.
    let mut merged: BTreeSet<(u32, [u8; 32])> = BTreeSet::new();
    let mut read: HashSet<&str> = HashSet::new();
    for target in targets {
      if !read.insert(target.key.0.as_str()) {
        continue;
      }
      for row in history_rows(state, &target.key, usize::MAX).await? {
        let mut display = row.txid.0;
        display.reverse();
        merged.insert((row.block_height.get(), display));
      }
    }
    Ok(Self::Merged(
      merged
        .into_iter()
        .rev()
        .map(|(_, mut stored)| {
          stored.reverse();
          HyDbHash(stored)
        })
        .collect(),
    ))
  }

  fn len(&self) -> usize {
    match self {
      Self::One { len, .. } => *len,
      Self::Merged(txids) => txids.len(),
    }
  }

  /// The entries from `start` up to `end`.
  async fn range(
    &self,
    state: &AppState,
    start: usize,
    end: usize,
  ) -> Result<Vec<HyDbHash>, InsightError> {
    match self {
      Self::One { address, len } => {
        let end = end.min(*len);
        if start >= end {
          return Ok(Vec::new());
        }
        if end > HISTORY_ROWS_MAX {
          return Err(too_long());
        }
        let rows = history_rows(state, address, end).await?;
        Ok(rows.into_iter().skip(start).map(|row| row.txid).collect())
      }
      Self::Merged(txids) => Ok(
        txids
          .get(start..end.min(txids.len()))
          .unwrap_or_default()
          .to_vec(),
      ),
    }
  }
}

/// One transaction of a listing.
enum Entry {
  Pending(Arc<MempoolTx>),
  Mined(HyDbHash),
}

/// Insight's transaction list of a set of addresses: the mempool's
/// transactions newest first, then the mined ones newest first.
struct Listing {
  pending: Vec<Arc<MempoolTx>>,
  chain: Chain,
}

impl Listing {
  fn len(&self) -> usize {
    self.pending.len() + self.chain.len()
  }

  /// `list.slice(from, to)`.
  async fn slice(&self, state: &AppState, from: i64, to: i64) -> Result<Vec<Entry>, InsightError> {
    let (start, end) = js_slice(self.len(), from, to);
    let mut entries: Vec<Entry> = self
      .pending
      .iter()
      .skip(start)
      .take(end - start)
      .map(|tx| Entry::Pending(Arc::clone(tx)))
      .collect();
    let ahead = self.pending.len();
    let mined = self
      .chain
      .range(
        state,
        start.saturating_sub(ahead),
        end.saturating_sub(ahead),
      )
      .await?;
    entries.extend(mined.into_iter().map(Entry::Mined));
    Ok(entries)
  }
}

/// The transactions of a listing as Insight prints them.
async fn bodies(
  state: &AppState,
  entries: Vec<Entry>,
  shape: Shape,
) -> Result<Vec<TxBody>, InsightError> {
  if entries.is_empty() {
    return Ok(Vec::new());
  }
  let mut context = Context::new(state).await?.with_shape(shape);
  let now = unix_now();
  let mut bodies = Vec::with_capacity(entries.len());
  for entry in entries {
    bodies.push(match entry {
      Entry::Pending(tx) => context.transform_pending(&tx, now),
      Entry::Mined(txid) => {
        // The history named it a moment ago; if it is gone, the chain moved.
        let detail = tx::load(state, txid).await?.ok_or_else(reorganised)?;
        context.transform(&detail).await?
      }
    });
  }
  Ok(bodies)
}

/// The range test of the node service's history call, which comes before it
/// asks the node anything. Returns the bounds it goes on to use: a zero
/// `to` means the whole span.
fn history_range(from: i64, to: i64) -> Result<(i64, i64), InsightError> {
  let to_arg = if to == 0 { MAX_HISTORY } else { to };
  if to_arg.saturating_sub(from) > MAX_HISTORY {
    return Err(InsightError::unavailable(format!(
      "\"from\" ({from}) and \"to\" ({to}) range should be less than or equal to {MAX_HISTORY}"
    )));
  }
  Ok((from, to_arg))
}

/// One window of the addresses' transactions, with the length of the whole
/// list.
///
/// A height filter empties the answer: the node service filters a list of
/// transaction ids on a `height` they do not carry. Insight still reports
/// the total and echoes the heights, and so does this.
async fn history(
  state: &AppState,
  targets: &[Target],
  window: (i64, i64),
  heights: (Option<i64>, Option<i64>),
  shape: Shape,
) -> Result<(usize, Vec<TxBody>), InsightError> {
  let deltas = pending(state, targets).await?;
  let sums = sums(state, targets).await?;
  let listing = Listing {
    pending: pending_txs(&deltas),
    chain: Chain::read(state, targets, &sums).await?,
  };
  let (from, to) = window;
  check_window(from, to, heights)?;
  let entries = if heights.0.is_some() || heights.1.is_some() {
    Vec::new()
  } else {
    listing.slice(state, from, to).await?
  };
  Ok((listing.len(), bodies(state, entries, shape).await?))
}

/// The address branch of `/txs`: page `page` of one address's transactions,
/// ten to a page, with the length of the whole list.
///
/// Insight does not check the address on this route; the node does, so every
/// address it would not take is `Invalid address`.
pub(super) async fn history_page(
  state: &AppState,
  address: &str,
  page: i64,
) -> Result<(usize, Vec<TxBody>), InsightError> {
  let span = tx::PAGE_LENGTH as i64;
  let window = history_range(
    page.saturating_mul(span),
    page.saturating_add(1).saturating_mul(span),
  )?;
  let target = node_target(state, address)?;
  ready(state)?;
  history(
    state,
    std::slice::from_ref(&target),
    window,
    (None, None),
    Shape::default(),
  )
  .await
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum AddrStr<'a> {
  One(&'a str),
  Many(&'a [String]),
}

/// Insight keeps both spellings of the two appearance counts.
#[derive(Debug, Serialize)]
struct SummaryBody<'a> {
  #[serde(rename = "addrStr")]
  addr_str: AddrStr<'a>,
  balance: JsNum,
  #[serde(rename = "balanceSat")]
  balance_sat: i64,
  #[serde(rename = "totalReceived")]
  total_received: JsNum,
  #[serde(rename = "totalReceivedSat")]
  total_received_sat: i64,
  #[serde(rename = "totalSent")]
  total_sent: JsNum,
  #[serde(rename = "totalSentSat")]
  total_sent_sat: i64,
  #[serde(rename = "unconfirmedBalance")]
  unconfirmed_balance: JsNum,
  #[serde(rename = "unconfirmedBalanceSat")]
  unconfirmed_balance_sat: i64,
  #[serde(rename = "unconfirmedTxApperances")]
  unconfirmed_tx_apperances: usize,
  #[serde(rename = "unconfirmedAppearances")]
  unconfirmed_appearances: usize,
  #[serde(rename = "txApperances")]
  tx_apperances: usize,
  #[serde(rename = "txAppearances")]
  tx_appearances: usize,
  #[serde(skip_serializing_if = "Option::is_none")]
  transactions: Option<Vec<String>>,
}

async fn summary(
  state: &AppState,
  addresses: &[String],
  addr_str: AddrStr<'_>,
  query: Option<&str>,
) -> InsightResult {
  check(addresses)?;
  let targets = node_targets(state, addresses)?;
  ready(state)?;

  let sums = sums(state, &targets).await?;
  let deltas = pending(state, &targets).await?;
  let listing = Listing {
    pending: pending_txs(&deltas),
    chain: Chain::read(state, &targets, &sums).await?,
  };
  let unconfirmed: i64 = deltas.iter().map(|delta| delta.satoshis).sum();

  let int = |name: &str| query_param(query, name).and_then(|value| js_parse_int(&value));
  let no_tx_list = int("noTxList").is_some_and(|value| value != 0);
  let transactions = if no_tx_list {
    None
  } else {
    // `from` and `to` count only when both are given, and a zero or
    // unreadable one falls back to the whole list.
    let given = |name: &str| query_param(query, name).is_some_and(|value| !value.is_empty());
    let (from, to) = if given("from") && given("to") {
      (int("from").unwrap_or(0), int("to").unwrap_or(0))
    } else {
      (0, 0)
    };
    let to = if to == 0 { MAX_TXIDS } else { to };
    if to.saturating_sub(from) > MAX_TXIDS {
      return Err(InsightError::unavailable(format!(
        "\"from\" ({from}) and \"to\" ({to}) range should be less than or equal to {MAX_TXIDS}"
      )));
    }
    check_window(from, to, (None, None))?;
    let entries = listing.slice(state, from, to).await?;
    Some(
      entries
        .iter()
        .map(|entry| match entry {
          Entry::Pending(tx) => utils::view_hex(&tx.txid, HashEndian::Ser),
          Entry::Mined(txid) => utils::view_hex(txid.as_bytes(), HashEndian::Ser),
        })
        .collect(),
    )
  };

  let sent = sums.received - sums.balance;
  Reply::ok(&SummaryBody {
    addr_str,
    balance: JsNum::coins(sums.balance),
    balance_sat: sums.balance,
    total_received: JsNum::coins(sums.received),
    total_received_sat: sums.received,
    total_sent: JsNum::coins(sent),
    total_sent_sat: sent,
    unconfirmed_balance: JsNum::coins(unconfirmed),
    unconfirmed_balance_sat: unconfirmed,
    unconfirmed_tx_apperances: listing.pending.len(),
    unconfirmed_appearances: listing.pending.len(),
    tx_apperances: listing.chain.len(),
    tx_appearances: listing.chain.len(),
    transactions,
  })
}

/// `GET /addr/:addr`: the totals of one address and its transaction ids,
/// newest first. `noTxList=1` leaves the ids out; `from` and `to`, given
/// together, cut the list.
///
/// # Errors
///
/// `400` with the library's or the node's message for an address neither
/// takes; `503` with the node service's text for a `from` and `to` it
/// refuses, when the address index is off, or on a storage failure.
pub(crate) async fn show(
  State(state): State<AppState>,
  Path(addr): Path<String>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  let addresses = [addr];
  let [addr] = &addresses;
  summary(&state, &addresses, AddrStr::One(addr), query.as_deref()).await
}

/// `GET /addrs/:addrs`: as [`show`] for a comma-separated list, with the
/// totals added up and the transaction ids merged.
///
/// # Errors
///
/// As [`show`].
pub(crate) async fn show_many(
  State(state): State<AppState>,
  Path(addrs): Path<String>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  let addresses = split(&addrs);
  summary(
    &state,
    &addresses,
    AddrStr::Many(&addresses),
    query.as_deref(),
  )
  .await
}

/// One number of the summary, served by itself.
#[derive(Debug, Clone, Copy)]
enum Figure {
  Balance,
  TotalReceived,
  TotalSent,
  UnconfirmedBalance,
}

/// `GET /addr/:addr/balance` and its siblings, for one address or a list:
/// one amount in base units, as a bare JSON number.
async fn one_figure(state: &AppState, addresses: &[String], figure: Figure) -> InsightResult {
  check(addresses)?;
  let targets = node_targets(state, addresses)?;
  ready(state)?;
  let value: i64 = match figure {
    Figure::UnconfirmedBalance => pending(state, &targets)
      .await?
      .iter()
      .map(|delta| delta.satoshis)
      .sum(),
    Figure::Balance => sums(state, &targets).await?.balance,
    Figure::TotalReceived => sums(state, &targets).await?.received,
    Figure::TotalSent => {
      let sums = sums(state, &targets).await?;
      sums.received - sums.balance
    }
  };
  Reply::ok(&value)
}

/// One unspent output, mined or in the mempool.
#[derive(Debug, Clone)]
struct Coin {
  address: String,
  /// Display-order hex.
  txid: String,
  index: u32,
  /// Hex of the output's script for a mined output, of the script that pays
  /// to the address for a mempool one: the node has the first, and Insight
  /// builds the second.
  script: String,
  satoshis: i64,
  /// Mined outputs only.
  height: Option<u32>,
  /// Mempool outputs only.
  timestamp: Option<i64>,
}

/// The unspent outputs of a set of addresses before paging: the mempool's
/// newest first, then the mined ones newest first.
struct Coins {
  list: Vec<Coin>,
  /// How many of them are mined.
  mined: usize,
  /// Outputs a mempool transaction spends, by transaction id.
  spent: HashMap<String, Vec<u32>>,
}

impl Coins {
  /// Whether no mempool transaction spends the output. Insight drops the
  /// spent ones after it cut the page, so a page can come out short.
  fn unspent(&self, coin: &Coin) -> bool {
    self
      .spent
      .get(&coin.txid)
      .is_none_or(|indexes| !indexes.contains(&coin.index))
  }
}

/// Every unspent output of one address.
async fn utxo_rows(
  state: &AppState,
  address: &HyDbAddress,
  already: usize,
) -> Result<Vec<HyDbQrUtxo>, InsightError> {
  let addrs = state.hydb()?.addrs();
  let mut rows: Vec<HyDbQrUtxo> = Vec::new();
  let mut cursor = None;
  loop {
    let page = addrs
      .utxos(address.clone(), UTXO_PAGE, cursor)
      .await
      .map_err(|e| db_err(e, "insight address utxos"))?;
    let empty = page.items.is_empty();
    rows.extend(page.items);
    if already + rows.len() > UTXO_ROWS_MAX {
      return Err(InsightError::unavailable(
        "Address has more unspent outputs than one request reads here",
      ));
    }
    match page.next_cursor {
      Some(next) if !empty => cursor = Some(next),
      _ => break,
    }
  }
  Ok(rows)
}

/// Read the unspent outputs in the order Insight has them.
///
/// The node reads the outputs address by address, each in the order of its
/// index (transaction id bytes, then the output index as stored, low byte
/// first), and sorts everything it has so far by height after each address.
/// Insight reverses the result. The sort is not stable, so the order of
/// outputs that share a height follows from repeating it exactly.
async fn coins(state: &AppState, targets: &[Target]) -> Result<Coins, InsightError> {
  let deltas = pending(state, targets).await?;

  let mut rows: Vec<(usize, HyDbQrUtxo)> = Vec::new();
  let mut order: Vec<Keyed> = Vec::new();
  for (owner, target) in targets.iter().enumerate() {
    let mut own = utxo_rows(state, &target.key, rows.len()).await?;
    own.sort_by_key(|row| (row.outpoint.txid.0, row.outpoint.vout.to_le_bytes()));
    for row in own {
      order.push((i64::from(row.block_height.get()), rows.len()));
      rows.push((owner, row));
    }
    nodesort::std_sort(&mut order);
  }

  let mut spent: HashMap<String, Vec<u32>> = HashMap::new();
  let mut list: Vec<Coin> = Vec::with_capacity(rows.len());
  for delta in deltas.iter().rev() {
    let Some(target) = targets.get(delta.owner) else {
      continue;
    };
    match &delta.spends {
      Some((txid, index)) if delta.satoshis <= 0 => {
        spent.entry(txid.clone()).or_default().push(*index);
      }
      _ => list.push(Coin {
        address: target.key.0.clone(),
        txid: utils::view_hex(&delta.tx.txid, HashEndian::Ser),
        index: delta.index,
        script: hex::encode(&target.script),
        satoshis: delta.satoshis,
        height: None,
        timestamp: Some(delta.tx.first_seen_at),
      }),
    }
  }
  for (_, at) in order.iter().rev() {
    let Some((owner, row)) = rows.get(*at) else {
      continue;
    };
    let Some(target) = targets.get(*owner) else {
      continue;
    };
    list.push(Coin {
      address: target.key.0.clone(),
      txid: utils::view_hex(row.outpoint.txid.as_bytes(), HashEndian::Ser),
      index: row.outpoint.vout,
      script: hex::encode(&row.script_pubkey),
      satoshis: row.value,
      height: Some(row.block_height.get()),
      timestamp: None,
    });
  }
  Ok(Coins {
    list,
    mined: rows.len(),
    spent,
  })
}

#[derive(Debug, Serialize)]
struct UtxoBody<'a> {
  address: &'a str,
  txid: &'a str,
  vout: u32,
  #[serde(rename = "scriptPubKey")]
  script_pub_key: &'a str,
  amount: JsNum,
  satoshis: i64,
  #[serde(skip_serializing_if = "Option::is_none")]
  height: Option<u32>,
  confirmations: i64,
  #[serde(skip_serializing_if = "Option::is_none")]
  ts: Option<i64>,
}

async fn unspent(state: &AppState, targets: &[Target]) -> InsightResult {
  ready(state)?;
  let coins = coins(state, targets).await?;
  let tip = if coins.mined == 0 {
    0
  } else {
    i64::from(block::tip_height(state).await?)
  };
  let body: Vec<UtxoBody<'_>> = coins
    .list
    .iter()
    .filter(|coin| coins.unspent(coin))
    .map(|coin| {
      let height = coin.height.filter(|height| *height > 0);
      UtxoBody {
        address: &coin.address,
        txid: &coin.txid,
        vout: coin.index,
        script_pub_key: &coin.script,
        amount: JsNum::coins(coin.satoshis),
        satoshis: coin.satoshis,
        height,
        confirmations: height.map_or(0, |height| tip - i64::from(height) + 1),
        ts: coin.timestamp.filter(|ts| *ts != 0),
      }
    })
    .collect();
  Reply::ok(&body)
}

/// `GET /addr/:addr/utxo`: the unspent outputs of one address, the mempool's
/// first, then the mined ones newest first.
///
/// # Errors
///
/// `400` with the library's or the node's message for an address neither
/// takes; `503` when the address index is off or on a storage failure.
pub(crate) async fn utxo(State(state): State<AppState>, Path(addr): Path<String>) -> InsightResult {
  let addresses = [addr];
  check(&addresses)?;
  let targets = node_targets(&state, &addresses)?;
  unspent(&state, &targets).await
}

/// The list form of [`utxo`]. Insight answers an address the node refuses
/// with an empty list here, not with the node's error.
async fn unspent_of_many(state: &AppState, addresses: &[String]) -> InsightResult {
  check(addresses)?;
  match node_targets(state, addresses) {
    Ok(targets) => unspent(state, &targets).await,
    Err(_) => Reply::ok(&[(); 0]),
  }
}

/// `GET /addrs/:addrs/utxo`: as [`utxo`] for a comma-separated list.
///
/// # Errors
///
/// `400` with the library's message for a malformed address; an address of
/// another network gives an empty list. `503` as [`utxo`].
pub(crate) async fn utxo_many(
  State(state): State<AppState>,
  Path(addrs): Path<String>,
) -> InsightResult {
  unspent_of_many(&state, &split(&addrs)).await
}

/// `POST /addrs/utxo`: as [`utxo_many`], with the list in the body field
/// `addrs`, as a form or as JSON.
///
/// # Errors
///
/// As [`utxo_many`]; `500` when the body has no usable `addrs`, `400` or
/// `413` when it cannot be read.
pub(crate) async fn utxo_posted(
  State(state): State<AppState>,
  headers: HeaderMap,
  body: Bytes,
) -> InsightResult {
  let posted = Posted::read(&headers, &body)?;
  unspent_of_many(&state, &posted.addresses()?).await
}

/// One unspent output as the node service hands it over, which is what the
/// paged route prints: other names than `/utxo`, and neither an amount in
/// coins nor confirmations.
#[derive(Debug, Serialize)]
struct RawCoinBody<'a> {
  address: &'a str,
  txid: &'a str,
  #[serde(rename = "outputIndex")]
  output_index: u32,
  script: &'a str,
  satoshis: i64,
  #[serde(skip_serializing_if = "Option::is_none")]
  timestamp: Option<i64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  height: Option<u32>,
}

#[derive(Debug, Serialize)]
struct UtxoPageBody<'a> {
  #[serde(rename = "totalItems")]
  total_items: usize,
  from: i64,
  to: i64,
  #[serde(rename = "fromHeight", skip_serializing_if = "Option::is_none")]
  from_height: Option<i64>,
  #[serde(rename = "toHeight", skip_serializing_if = "Option::is_none")]
  to_height: Option<i64>,
  items: Vec<RawCoinBody<'a>>,
}

async fn unspent_page(state: &AppState, addresses: &[String], paging: Paging) -> InsightResult {
  check(addresses)?;
  if paging.from > paging.to {
    return Err(InsightError::coded(2, "fromArg higher than toArg"));
  }
  if paging.to.saturating_sub(paging.from) > MAX_UTXO {
    return Err(InsightError::coded(3, "range exceeds max of 1000"));
  }
  let targets = node_targets(state, addresses)?;
  ready(state)?;
  let coins = coins(state, &targets).await?;

  // The node service refuses an empty or inverted window with an assertion.
  // No answer of Insight's is recorded for that case on this route; this
  // answers with the assertion's text, as the sibling routes do.
  let to = if paging.to == 0 { MAX_UTXO } else { paging.to };
  let (low, high) = paging.heights();
  check_window(paging.from, to, (low, high))?;

  // A height filter drops mempool outputs, which have no height.
  let filtered: Vec<&Coin> = coins
    .list
    .iter()
    .filter(|coin| {
      (low.is_none() && high.is_none())
        || coin.height.map(i64::from).is_some_and(|height| {
          low.is_none_or(|low| height >= low) && high.is_none_or(|high| height <= high)
        })
    })
    .collect();
  let (start, end) = js_slice(filtered.len(), paging.from, to);
  let items = filtered
    .get(start..end)
    .unwrap_or_default()
    .iter()
    .filter(|coin| coins.unspent(coin))
    .map(|coin| RawCoinBody {
      address: &coin.address,
      txid: &coin.txid,
      output_index: coin.index,
      script: &coin.script,
      satoshis: coin.satoshis,
      timestamp: coin.timestamp,
      height: coin.height,
    })
    .collect();
  let total = i64::try_from(coins.mined).unwrap_or(i64::MAX);
  Reply::ok(&UtxoPageBody {
    // Mempool outputs are in the list and not in the count.
    total_items: coins.mined,
    from: paging.from,
    to: paging.to.min(total),
    from_height: low,
    to_height: high,
    items,
  })
}

/// `GET /addrs/:addrs/utxopage`: the unspent outputs of a list of addresses,
/// cut by `from` and `to` (a thousand at most) and filtered by `fromHeight`
/// and `toHeight`, with the number of mined ones as `totalItems`.
///
/// # Errors
///
/// `400` with the library's or the node's message for an address neither
/// takes, and with Insight's codes 2 and 3 for a reversed or too wide range;
/// `503` with the node service's text for a window it refuses, when the
/// address index is off, or on a storage failure.
pub(crate) async fn utxo_page(
  State(state): State<AppState>,
  Path(addrs): Path<String>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  let paging = Paging::read(query.as_deref(), &Posted::Nothing, MAX_UTXO);
  unspent_page(&state, &split(&addrs), paging).await
}

/// `POST /addrs/utxopage`: as [`utxo_page`], with the list in the body field
/// `addrs`. The paging options are taken from the query string or the body.
///
/// # Errors
///
/// As [`utxo_page`]; `500` when the body has no usable `addrs`, `400` or
/// `413` when it cannot be read.
pub(crate) async fn utxo_page_posted(
  State(state): State<AppState>,
  RawQuery(query): RawQuery,
  headers: HeaderMap,
  body: Bytes,
) -> InsightResult {
  let posted = Posted::read(&headers, &body)?;
  let addresses = posted.addresses()?;
  let paging = Paging::read(query.as_deref(), &posted, MAX_UTXO);
  unspent_page(&state, &addresses, paging).await
}

#[derive(Debug, Serialize)]
struct HistoryBody {
  #[serde(rename = "totalItems")]
  total_items: usize,
  from: i64,
  to: i64,
  #[serde(rename = "fromHeight", skip_serializing_if = "Option::is_none")]
  from_height: Option<i64>,
  #[serde(rename = "toHeight", skip_serializing_if = "Option::is_none")]
  to_height: Option<i64>,
  items: Vec<TxBody>,
}

async fn transactions(
  state: &AppState,
  addresses: &[String],
  paging: Paging,
  query: Option<&str>,
) -> InsightResult {
  check(addresses)?;
  let window = history_range(paging.from, paging.to)?;
  let targets = node_targets(state, addresses)?;
  ready(state)?;
  let flag = |name: &str| {
    query_param(query, name)
      .and_then(|value| js_parse_int(&value))
      .is_some_and(|value| value != 0)
  };
  let shape = Shape {
    no_asm: flag("noAsm"),
    no_script_sig: flag("noScriptSig"),
    no_spent: flag("noSpent"),
  };
  let (total, items) = history(state, &targets, window, paging.heights(), shape).await?;
  Reply::ok(&HistoryBody {
    total_items: total,
    from: paging.from,
    to: paging.to.min(i64::try_from(total).unwrap_or(i64::MAX)),
    from_height: paging.from_height,
    to_height: paging.to_height,
    items,
  })
}

/// `GET /addrs/:addrs/txs`: full transactions of a list of addresses, the
/// mempool's first, then the mined ones newest first; ten from `from` unless
/// `to` says otherwise, fifty at most. `noAsm`, `noScriptSig` and `noSpent`
/// leave parts of each transaction out.
///
/// # Errors
///
/// `400` with the library's or the node's message for an address neither
/// takes; `503` with the node service's text for a range or window it
/// refuses, when the address index is off, or on a storage failure.
pub(crate) async fn txs(
  State(state): State<AppState>,
  Path(addrs): Path<String>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  let query = query.as_deref();
  let paging = Paging::read(query, &Posted::Nothing, DEFAULT_HISTORY_SPAN);
  transactions(&state, &split(&addrs), paging, query).await
}

/// `POST /addrs/txs`: as [`txs`], with the list in the body field `addrs`.
/// The paging options are taken from the query string or the body; the three
/// `no…` switches from the query string only.
///
/// # Errors
///
/// As [`txs`]; `500` when the body has no usable `addrs`, `400` or `413`
/// when it cannot be read.
pub(crate) async fn txs_posted(
  State(state): State<AppState>,
  RawQuery(query): RawQuery,
  headers: HeaderMap,
  body: Bytes,
) -> InsightResult {
  let query = query.as_deref();
  let posted = Posted::read(&headers, &body)?;
  let addresses = posted.addresses()?;
  let paging = Paging::read(query, &posted, DEFAULT_HISTORY_SPAN);
  transactions(&state, &addresses, paging, query).await
}

#[cfg(test)]
mod tests {
  use std::collections::{HashMap, HashSet};

  use axum::http::StatusCode;
  use hyphen_db::query::{HyDbQrAddrSummary, HyDbQrAddrTx, HyDbQrUtxo, HyDbTxDir};
  use hyphen_db::{HyDbAddress, HyDbHash, HyDbHeight, HyDbOutpoint, HyDbTxType};
  use serde_json::Value;

  use super::super::block::tests::{block_row, ser_hash};
  use super::super::testing::{get, post};
  use super::super::tx::tests::{json, spender_row, text, tx_row};
  use super::{js_slice, library_fault};
  use crate::live::state::{ChainLockSnapshot, MempoolTx, MempoolTxInput, MempoolTxOutput};
  use crate::rest::hydb_fake::MemDb;
  use crate::rest::AppState;

  // Every expected body in the fixtures is an answer of the live service to
  // the same request, recorded in December 2026. The tests rebuild the index
  // rows those answers imply and expect the same bytes back.

  /// An address paid by a masternode in 2014 and quiet since: 23
  /// transactions, each in a block of its own, 21 outputs unspent.
  const A: &str = "XoeL3E32SZ6msUmQbo7DbLgWAN2TbbWkTL";
  /// Two mixing addresses used once each. Both were paid by `PARENT` and
  /// spent by `CHILD` in the same block, with the child after the parent
  /// and its id the smaller of the two.
  const P: &str = "XfQK3BwnMSbwEB7TvN7QQmYMxyFt8i2DVz";
  const Q: &str = "XsXsMVQFcwQxtfC7UUEYNg78dc1hJGmpdm";
  const PARENT: &str = "86cd0967169ed1a34e053c48733876c6851e1a3beb957c1949d803326cb4fbf0";
  const CHILD: &str = "0338184cc5e3f4396e9e3f662c36d7e405187450a1c7e4a03cd2b9b80d3890ea";
  const PAIR_HEIGHT: u32 = 2_300_004;
  /// Two addresses a mining pool paid in the same transactions in 2014: 97
  /// and 263 unspent outputs, most heights shared between the two.
  const U1: &str = "XaiAoERpvjX9ksmjLfkAXoc57iHxCvmFoJ";
  const U2: &str = "XbZJj3cPHdbpsWBnjpA5V6tWPfWATYHfUC";
  /// The address the node files the coinbase of block 1000 under. That
  /// output pays to a public key, not to the address's own script, and is
  /// unspent.
  const KEY_ADDRESS: &str = "XoLTipv6ryWECYu94vbkmDjntAXqNgouTW";
  /// The testnet address with the same hash as `A`.
  const TESTNET: &str = "yZGw4B7Tt6krDDgxAeRcdN6rSeWq8QhiXp";

  const ANSWERS: &str = include_str!("fixtures/mainnet-addr-answers.json");
  const UTXO: &str = include_str!("fixtures/mainnet-addr-utxo.json");
  const TXS_3_7: &str = include_str!("fixtures/mainnet-addr-txs-3-7.json");
  const TXS_3_5_BARE: &str = include_str!("fixtures/mainnet-addr-txs-3-5-bare.json");
  const TXS_PAGE_1: &str = include_str!("fixtures/mainnet-addr-txs-page1.json");
  const TXS_PAGE_2: &str = include_str!("fixtures/mainnet-addr-txs-page2.json");
  const PAIR_TXS: &str = include_str!("fixtures/mainnet-addr-pair-txs.json");
  const PAIR_TXS_OF_ONE: &str = include_str!("fixtures/mainnet-addr-pair-txs-of-one.json");
  const PAIR_TXS_NOASM: &str = include_str!("fixtures/mainnet-addr-pair-txs-noasm.json");
  const PAIR_TXS_NOSIG_NOSPENT: &str =
    include_str!("fixtures/mainnet-addr-pair-txs-nosig-nospent.json");
  const POOL_UTXO: &str = include_str!("fixtures/mainnet-addr-pool-utxo.json");
  const POOL_UTXO_SWAPPED: &str = include_str!("fixtures/mainnet-addr-pool-utxo-swapped.json");
  const KEY_UTXO: &str = include_str!("fixtures/mainnet-addr-p2pk-utxo.json");
  const KEY_TXS: &str = include_str!("fixtures/mainnet-addr-p2pk-txs.json");

  /// The height of the tip when a transaction's answer was recorded.
  fn tip_of(tx: &Value) -> u32 {
    let height = tx["blockheight"].as_u64().expect("blockheight");
    let confirmations = tx["confirmations"].as_u64().expect("confirmations");
    (height + confirmations - 1) as u32
  }

  fn u32_of(value: &Value) -> u32 {
    value.as_u64().expect("number") as u32
  }

  /// The recorded body of one GET in the answers file.
  fn recorded(path: &str) -> String {
    json(ANSWERS)
      .as_array()
      .expect("answers")
      .iter()
      .find(|answer| answer["method"] == "GET" && answer["path"] == path)
      .map(|answer| text(&answer["body"]).to_owned())
      .expect("a recorded answer for the path")
  }

  fn summary_row(address: &str, balance: i64, received: i64, tx_count: i32) -> HyDbQrAddrSummary {
    HyDbQrAddrSummary {
      address: HyDbAddress(address.to_owned()),
      balance,
      total_received: received,
      total_sent: received - balance,
      tx_count,
      utxo_count: 0,
      first_seen_height: None,
      last_seen_height: None,
    }
  }

  fn history_row(txid: &str, height: u32, block_pos: i32) -> HyDbQrAddrTx {
    HyDbQrAddrTx {
      txid: HyDbHash(ser_hash(txid)),
      block_height: HyDbHeight::new(height),
      block_pos,
      block_time: 0,
      version: 1,
      tx_type: HyDbTxType::Normal,
      size: 0,
      value_out: 0,
      net_value: 0,
      direction: HyDbTxDir::In,
      fee: None,
    }
  }

  fn utxo_row(txid: &str, vout: u32, value: i64, height: u32, script_hex: &str) -> HyDbQrUtxo {
    HyDbQrUtxo {
      outpoint: HyDbOutpoint {
        txid: HyDbHash(ser_hash(txid)),
        vout,
      },
      value,
      block_height: HyDbHeight::new(height),
      script_pubkey: hex::decode(script_hex).expect("script hex"),
    }
  }

  /// Seed the transactions of recorded lists: each one's full row, its
  /// block, and a row for every transaction that spends one of its outputs.
  fn with_txs(mut db: MemDb, lists: &[&Value]) -> MemDb {
    let txs: Vec<&Value> = lists
      .iter()
      .flat_map(|list| list.as_array().expect("transaction list"))
      .collect();
    // Spenders first: one of them may be a transaction of the lists, whose
    // full row must be the one that stays.
    for tx in &txs {
      for vout in tx["vout"].as_array().expect("vout") {
        if let Some(spender) = vout["spentTxId"].as_str() {
          db = db.with_tx(spender_row(spender, u32_of(&vout["spentHeight"])));
        }
      }
    }
    let mut blocks: HashSet<u32> = HashSet::new();
    for tx in txs {
      let height = u32_of(&tx["blockheight"]);
      if blocks.insert(height) {
        let mut block = block_row(height, text(&tx["blockhash"]), &"0".repeat(64), 0x1b00_ffff);
        block.time = tx["time"].as_i64().expect("time");
        db = db.with_block(block);
      }
      let block_pos = i32::from(tx.get("isCoinBase").is_none());
      db = db.with_tx(tx_row(tx, block_pos));
    }
    db
  }

  /// Address `A` as the recorded answers describe it.
  fn with_a(db: MemDb) -> MemDb {
    // The newest and the oldest transaction of the address left nothing
    // unspent; their heights are from the recorded transactions themselves.
    let mut heights: HashMap<String, u32> = HashMap::from([
      (
        "169835b2855f9c26e12cd147e875e82413819452e7cf2099994cb186baf03969".to_owned(),
        144_256,
      ),
      (
        "7f258da280c486a482744dfb7c2f9532bc93ffeee6366aa3ff5656ab9e2b2af8".to_owned(),
        101_256,
      ),
    ]);
    let mut db = db.with_addr_summary(summary_row(A, 2_101_980_000, 102_101_980_000, 23));
    for utxo in json(UTXO).as_array().expect("utxos") {
      let (txid, height) = (text(&utxo["txid"]), u32_of(&utxo["height"]));
      heights.insert(txid.to_owned(), height);
      db = db.with_utxo(
        A,
        utxo_row(
          txid,
          u32_of(&utxo["vout"]),
          utxo["satoshis"].as_i64().expect("satoshis"),
          height,
          text(&utxo["scriptPubKey"]),
        ),
      );
    }
    let summary = json(&recorded(&format!("/addr/{A}")));
    for txid in summary["transactions"].as_array().expect("transactions") {
      let height = heights[text(txid)];
      db = db.with_addr_tx(A, history_row(text(txid), height, 0));
    }
    with_txs(
      db,
      &[
        &json(TXS_3_7)["items"],
        &json(TXS_PAGE_1)["txs"],
        &json(TXS_PAGE_2)["txs"],
      ],
    )
  }

  /// Addresses `P` and `Q` as the recorded answers describe them.
  fn with_pair(mut db: MemDb) -> MemDb {
    for address in [P, Q] {
      db = db
        .with_addr_summary(summary_row(address, 0, 100_001, 2))
        .with_addr_tx(address, history_row(PARENT, PAIR_HEIGHT, 3))
        .with_addr_tx(address, history_row(CHILD, PAIR_HEIGHT, 4));
    }
    with_txs(db, &[&json(PAIR_TXS)["items"]])
  }

  /// The pay-to-pubkey address as the recorded answers describe it.
  fn with_key_address(db: MemDb) -> MemDb {
    let utxo = &json(KEY_UTXO)[0];
    let txid = text(&utxo["txid"]);
    let value = utxo["satoshis"].as_i64().expect("satoshis");
    let db = db
      .with_addr_summary(summary_row(KEY_ADDRESS, value, value, 1))
      .with_addr_tx(KEY_ADDRESS, history_row(txid, 1000, 0))
      .with_utxo(
        KEY_ADDRESS,
        utxo_row(txid, 0, value, 1000, text(&utxo["scriptPubKey"])),
      );
    with_txs(db, &[&json(KEY_TXS)["items"]])
  }

  /// A state over `db` with the address index on, at `tip`, with a ChainLock
  /// on the tip as the live service had when the answers were recorded.
  fn state_at(db: MemDb, tip: u32) -> AppState {
    let mut state = crate::tests::app_state();
    state.indices.address = true;
    state.hydb = db.with_tip(tip, [0x11; 32]).into_hydb();
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: vec![0x11; 32],
      block_height: Some(tip as i32),
      core_height: Some(tip as i32),
      signature: Vec::new(),
      raw_chainlock: Vec::new(),
      seen_at: 0,
    });
    state
  }

  fn recorded_state(tip: u32) -> AppState {
    state_at(with_key_address(with_pair(with_a(MemDb::new()))), tip)
  }

  #[tokio::test]
  async fn recorded_answers_come_back_byte_for_byte() {
    // Summaries, single figures, paged unspent outputs, empty pages and
    // every refusal: 73 requests whose answers do not depend on the tip.
    let state = recorded_state(2_585_084);
    let answers = json(ANSWERS);
    let answers = answers.as_array().expect("answers");
    assert_eq!(answers.len(), 73);
    for answer in answers {
      let path = text(&answer["path"]);
      let served = if answer["method"] == "POST" {
        let send = text(&answer["send"]);
        post(state.clone(), path, answer["type"].as_str(), send).await
      } else {
        get(state.clone(), path).await
      };
      let status = answer["status"].as_u64().expect("status");
      assert_eq!(u64::from(served.status.as_u16()), status, "{path}");
      assert_eq!(served.body, text(&answer["body"]), "{path}");
      let content_type = if status == 200 || status == 404 {
        "application/json; charset=utf-8"
      } else {
        "text/html; charset=utf-8"
      };
      assert_eq!(served.content_type, content_type, "{path}");
    }
  }

  #[tokio::test]
  async fn unspent_outputs_match_the_live_answer() {
    let first = &json(UTXO)[0];
    let tip = u32_of(&first["height"]) + u32_of(&first["confirmations"]) - 1;
    let state = recorded_state(tip);
    for path in [format!("/addr/{A}/utxo"), format!("/addrs/{A}/utxo")] {
      let answer = get(state.clone(), &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.body, UTXO, "{path}");
    }
    // The same list asked for by POST, as a form and as JSON.
    let form = Some("application/x-www-form-urlencoded; charset=UTF-8");
    let answer = post(state.clone(), "/addrs/utxo", form, &format!("addrs={A}")).await;
    assert_eq!(answer.body, UTXO);
    let body = format!(r#"{{"addrs":"{A}"}}"#);
    let answer = post(state, "/addrs/utxo", Some("application/json"), &body).await;
    assert_eq!(answer.body, UTXO);
  }

  #[tokio::test]
  async fn a_mined_output_shows_its_own_script() {
    // The output pays to a public key. The node files it under the key's
    // address and reports the script the output really has.
    let recorded = json(KEY_UTXO);
    assert_eq!(
      recorded[0]["scriptPubKey"],
      "2102784aa16b9aa11979fc23934197112b24ff34c0e2e830662a84c32cc7cb85a7a0ac"
    );
    let tip = u32_of(&recorded[0]["height"]) + u32_of(&recorded[0]["confirmations"]) - 1;
    let answer = get(recorded_state(tip), &format!("/addr/{KEY_ADDRESS}/utxo")).await;
    assert_eq!(answer.body, KEY_UTXO);

    // Its transaction names no address for the output, here as on `/tx`.
    let tip = tip_of(&json(KEY_TXS)["items"][0]);
    let answer = get(recorded_state(tip), &format!("/addrs/{KEY_ADDRESS}/txs")).await;
    assert_eq!(answer.body, KEY_TXS);
  }

  #[tokio::test]
  async fn history_of_one_address_matches_the_live_answer() {
    for (path, expected, first) in [
      (
        format!("/addrs/{A}/txs?from=3&to=7"),
        TXS_3_7,
        &json(TXS_3_7)["items"][0],
      ),
      (
        format!("/addrs/{A}/txs?from=3&to=5&noAsm=1&noScriptSig=1&noSpent=1"),
        TXS_3_5_BARE,
        &json(TXS_3_5_BARE)["items"][0],
      ),
      (
        format!("/txs?address={A}&pageNum=1"),
        TXS_PAGE_1,
        &json(TXS_PAGE_1)["txs"][0],
      ),
      (
        format!("/txs?address={A}&pageNum=2"),
        TXS_PAGE_2,
        &json(TXS_PAGE_2)["txs"][0],
      ),
    ] {
      let answer = get(recorded_state(tip_of(first)), &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[tokio::test]
  async fn two_transactions_of_one_block_follow_the_nodes_two_orders() {
    // For one address the node lists them by position in the block, for
    // several by transaction id. Insight reverses both lists.
    let one = json(PAIR_TXS_OF_ONE);
    let several = json(PAIR_TXS);
    assert_eq!(one["txs"][0]["txid"], CHILD);
    assert_eq!(several["items"][0]["txid"], PARENT);

    for (path, expected, first) in [
      (format!("/txs?address={P}"), PAIR_TXS_OF_ONE, &one["txs"][0]),
      (
        format!("/addrs/{P},{Q}/txs"),
        PAIR_TXS,
        &several["items"][0],
      ),
      (
        format!("/addrs/{Q}/txs?from=1&to=2&noAsm=1"),
        PAIR_TXS_NOASM,
        &json(PAIR_TXS_NOASM)["items"][0],
      ),
      (
        format!("/addrs/{Q}/txs?from=1&to=2&noScriptSig=1&noSpent=1"),
        PAIR_TXS_NOSIG_NOSPENT,
        &json(PAIR_TXS_NOSIG_NOSPENT)["items"][0],
      ),
    ] {
      let answer = get(recorded_state(tip_of(first)), &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[tokio::test]
  async fn posted_history_takes_its_options_from_the_body() {
    // Recorded live with a later tip; the first item is the single-address
    // answer's first, and the envelope is as recorded.
    let state = recorded_state(tip_of(&json(PAIR_TXS_OF_ONE)["txs"][0]));
    let form = Some("application/x-www-form-urlencoded");
    let body = format!("addrs={P}&from=0&to=1");
    let answer = post(state, "/addrs/txs", form, &body).await;
    assert_eq!(answer.status, StatusCode::OK);
    let served = json(&answer.body);
    assert_eq!(served["totalItems"], 2);
    assert_eq!(served["from"], 0);
    assert_eq!(served["to"], 1);
    assert_eq!(served["items"].as_array().expect("items").len(), 1);
    assert_eq!(served["items"][0], json(PAIR_TXS_OF_ONE)["txs"][0]);
  }

  /// The two pool addresses with their unspent outputs, from the recording.
  fn pool_state() -> AppState {
    let utxos = json(POOL_UTXO);
    let mut db = MemDb::new();
    for utxo in utxos.as_array().expect("utxos") {
      db = db.with_utxo(
        text(&utxo["address"]),
        utxo_row(
          text(&utxo["txid"]),
          u32_of(&utxo["vout"]),
          utxo["satoshis"].as_i64().expect("satoshis"),
          u32_of(&utxo["height"]),
          text(&utxo["scriptPubKey"]),
        ),
      );
    }
    let first = &utxos[0];
    state_at(
      db,
      u32_of(&first["height"]) + u32_of(&first["confirmations"]) - 1,
    )
  }

  #[tokio::test]
  async fn outputs_of_one_height_come_in_the_nodes_unstable_order() {
    // 360 outputs of two addresses, most heights shared by both. The node's
    // sort leaves ties in an order of its own, and a different one when the
    // addresses are swapped. Both recordings come back exactly.
    let answer = get(pool_state(), &format!("/addrs/{U1},{U2}/utxo")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, POOL_UTXO);

    // The second recording holds the same items in another sequence; the
    // fixture keeps the sequence as indexes into the first.
    let items: Vec<&str> = POOL_UTXO
      .strip_prefix("[{")
      .and_then(|rest| rest.strip_suffix("}]"))
      .expect("a list of objects")
      .split("},{")
      .collect();
    let swapped: Vec<String> = json(POOL_UTXO_SWAPPED)
      .as_array()
      .expect("order")
      .iter()
      .map(|at| format!("{{{}}}", items[at.as_u64().expect("index") as usize]))
      .collect();
    let answer = get(pool_state(), &format!("/addrs/{U2},{U1}/utxo")).await;
    assert_eq!(answer.body, format!("[{}]", swapped.join(",")));
  }

  /// A display-order transaction id made from a number.
  fn numbered(number: u32) -> String {
    format!("{number:064x}")
  }

  #[tokio::test]
  async fn a_long_history_is_read_page_by_page() {
    // 450 transactions of `A` at heights 1000 to 1449 and 300 of `P` at 1300
    // to 1599, the 150 shared heights holding the same transaction: more
    // than one index page for each, and 600 distinct transactions together.
    let mut db = MemDb::new()
      .with_addr_summary(summary_row(A, 0, 0, 450))
      .with_addr_summary(summary_row(P, 0, 0, 300));
    for height in 1000..1450 {
      db = db.with_addr_tx(A, history_row(&numbered(height), height, 1));
    }
    for height in 1300..1600 {
      db = db.with_addr_tx(P, history_row(&numbered(height), height, 1));
    }
    let state = state_at(db, 2000);

    let answer = get(state.clone(), &format!("/addr/{A}?from=395&to=405")).await;
    let served = json(&answer.body);
    assert_eq!(served["txApperances"], 450);
    let expected: Vec<String> = (0..10).map(|at| numbered(1449 - 395 - at)).collect();
    assert_eq!(served["transactions"], serde_json::json!(expected));

    let answer = get(state.clone(), &format!("/addr/{A}")).await;
    let served = json(&answer.body);
    let listed = served["transactions"].as_array().expect("transactions");
    assert_eq!(listed.len(), 450);
    assert_eq!(listed[449], numbered(1000).as_str());

    let answer = get(state.clone(), &format!("/addrs/{A},{P}?from=148&to=152")).await;
    let served = json(&answer.body);
    assert_eq!(served["txAppearances"], 600);
    let expected: Vec<String> = (0..4).map(|at| numbered(1599 - 148 - at)).collect();
    assert_eq!(served["transactions"], serde_json::json!(expected));

    let answer = get(state, &format!("/addrs/{A},{P}/txs?fromHeight=7")).await;
    assert_eq!(
      answer.body,
      r#"{"totalItems":600,"from":0,"to":10,"fromHeight":7,"items":[]}"#
    );
  }

  #[tokio::test]
  async fn many_unspent_outputs_are_read_page_by_page() {
    let script = "76a9148e1feece2edfa53ca042a1b42290b160c2a6d3fe88ac";
    let mut db = MemDb::new();
    for height in 1..=1100 {
      db = db.with_utxo(A, utxo_row(&numbered(height), 0, 1000, height, script));
    }
    let state = state_at(db, 2000);
    let answer = get(
      state.clone(),
      &format!("/addrs/{A}/utxopage?from=1098&to=1103"),
    )
    .await;
    let served = json(&answer.body);
    assert_eq!(served["totalItems"], 1100);
    assert_eq!(served["from"], 1098);
    assert_eq!(served["to"], 1100);
    let heights: Vec<u64> = served["items"]
      .as_array()
      .expect("items")
      .iter()
      .map(|item| item["height"].as_u64().expect("height"))
      .collect();
    assert_eq!(heights, vec![2, 1]);

    let answer = get(state, &format!("/addr/{A}/utxo")).await;
    let served = json(&answer.body);
    let listed = served.as_array().expect("utxos");
    assert_eq!(listed.len(), 1100);
    assert_eq!(listed[0]["height"], 1100);
    assert_eq!(listed[0]["confirmations"], 901);
  }

  /// A mempool transaction that pays 5000 to `A` and spends the newest of
  /// its mined outputs.
  fn pending_tx() -> MempoolTx {
    MempoolTx {
      txid: ser_hash(&"aa".repeat(32)).to_vec(),
      raw_tx: Vec::new(),
      version: 1,
      tx_type: "normal".to_owned(),
      lock_time: 0,
      size: 226,
      value_out: 100_630_000,
      input_count: 1,
      output_count: 2,
      fee: Some(10_000),
      payload: None,
      inputs: vec![MempoolTxInput {
        vin_index: 0,
        sequence: 4_294_967_295,
        prev_txid: Some(
          ser_hash("c7a4beb1fee1d8c21fb55464bd49ec4e4c45649c6f3c30cb9a96e494f48d0e45").to_vec(),
        ),
        prev_vout: Some(196),
        coinbase: None,
        script_sig: vec![0x51],
        prev_address: Some(A.to_owned()),
        prev_value: Some(100_640_000),
      }],
      outputs: vec![
        MempoolTxOutput {
          vout_index: 0,
          value: 5_000,
          script_pubkey: hex::decode("76a9148e1feece2edfa53ca042a1b42290b160c2a6d3fe88ac")
            .expect("script hex"),
          address: Some(A.to_owned()),
        },
        MempoolTxOutput {
          vout_index: 1,
          value: 100_625_000,
          script_pubkey: hex::decode("76a914b59d70c84b3adb6b50e1615d5bcc88e33818837c88ac")
            .expect("script hex"),
          address: Some("XsF8k8s5CoS3XATqW2FkuTsznbJJzFAC2U".to_owned()),
        },
      ],
      first_seen_at: 1_796_000_000,
      last_seen_at: 1_796_000_000,
    }
  }

  fn state_with_pending(db: MemDb) -> AppState {
    let mut state = state_at(db, 2_585_084);
    state.live.mempool = true;
    state.live_state.insert_mempool_tx(pending_tx());
    state
  }

  // No answer with a mempool transaction was recorded: the next four tests
  // check the shape the Insight sources give, not recorded bytes.

  #[tokio::test]
  async fn a_mempool_transaction_leads_the_summary() {
    let pending = "aa".repeat(32);
    let state = state_with_pending(with_a(MemDb::new()));
    let answer = get(state.clone(), &format!("/addr/{A}?from=0&to=2")).await;
    let expected = recorded(&format!("/addr/{A}?from=0&to=5"));
    let (totals, _) = expected
      .split_once(r#""unconfirmedBalance""#)
      .expect("fields");
    assert_eq!(
      answer.body,
      format!(
        r#"{totals}"unconfirmedBalance":-1.00635,"unconfirmedBalanceSat":-100635000,"unconfirmedTxApperances":1,"unconfirmedAppearances":1,"txApperances":23,"txAppearances":23,"transactions":["{pending}","169835b2855f9c26e12cd147e875e82413819452e7cf2099994cb186baf03969"]}}"#
      )
    );

    let answer = get(state.clone(), &format!("/addr/{A}/unconfirmedBalance")).await;
    assert_eq!(answer.body, "-100635000");
    // The mined figures do not move.
    let answer = get(state, &format!("/addr/{A}/balance")).await;
    assert_eq!(answer.body, "2101980000");
  }

  #[tokio::test]
  async fn a_mempool_output_leads_the_unspent_outputs_and_hides_what_it_spends() {
    let pending = "aa".repeat(32);
    let state = state_with_pending(with_a(MemDb::new()));
    let answer = get(state.clone(), &format!("/addr/{A}/utxo")).await;
    let served = json(&answer.body);
    let listed = served.as_array().expect("utxos");
    // The mempool output, and the 21 mined ones less the one it spends.
    assert_eq!(listed.len(), 21);
    assert!(answer.body.starts_with(&format!(
      r#"[{{"address":"{A}","txid":"{pending}","vout":0,"scriptPubKey":"76a9148e1feece2edfa53ca042a1b42290b160c2a6d3fe88ac","amount":0.00005,"satoshis":5000,"confirmations":0,"ts":1796000000}},"#
    )));
    assert!(listed.iter().all(|utxo| utxo["vout"] != 196));

    // The page is cut before the spent output is dropped, so it comes out
    // one short, and the count is of mined outputs only.
    let answer = get(state, &format!("/addrs/{A}/utxopage?from=0&to=2")).await;
    assert_eq!(
      answer.body,
      format!(
        r#"{{"totalItems":21,"from":0,"to":2,"items":[{{"address":"{A}","txid":"{pending}","outputIndex":0,"script":"76a9148e1feece2edfa53ca042a1b42290b160c2a6d3fe88ac","satoshis":5000,"timestamp":1796000000}}]}}"#
      )
    );
  }

  #[tokio::test]
  async fn a_mempool_transaction_leads_the_history_without_a_block() {
    let state = state_with_pending(with_a(MemDb::new()));
    let answer = get(state.clone(), &format!("/addrs/{A}/txs?from=0&to=1")).await;
    assert_eq!(answer.status, StatusCode::OK);
    let served = json(&answer.body);
    assert_eq!(served["totalItems"], 24);
    let tx = &served["items"][0];
    assert_eq!(tx["txid"], "aa".repeat(32).as_str());
    assert_eq!(tx["blockheight"], -1);
    assert_eq!(tx["confirmations"], 0);
    assert!(tx.get("blockhash").is_none());
    assert!(tx.get("blocktime").is_none());
    assert!(tx["time"].as_i64().expect("time") > 1_700_000_000);
    assert_eq!(tx["vin"][0]["addr"], A);
    assert_eq!(tx["vin"][0]["valueSat"], 100_640_000);
    assert_eq!(tx["vout"][0]["scriptPubKey"]["addresses"][0], A);
    assert_eq!(tx["vout"][0]["spentTxId"], Value::Null);
    // The fields after the outputs, in the order Insight builds them.
    assert!(answer
      .body
      .contains(r#"}],"blockheight":-1,"confirmations":0,"time":"#));
    assert!(answer.body.ends_with(
      r#","valueOut":1.0063,"size":226,"valueIn":1.0064,"fees":0.0001,"txlock":false}]}"#
    ));

    // Page zero of `/txs?address=` starts with it too, and counts it.
    let answer = get(state, &format!("/txs?address={A}&pageNum=2")).await;
    let served = json(&answer.body);
    assert_eq!(served["pagesTotal"], 3);
    assert_eq!(served["txs"].as_array().expect("txs").len(), 4);
  }

  #[tokio::test]
  async fn the_mempool_view_counts_only_when_it_is_on_and_not_yet_mined() {
    // Off: the daemon keeps no mempool, and nothing is unconfirmed.
    let mut state = state_with_pending(with_a(MemDb::new()));
    state.live.mempool = false;
    let answer = get(state, &format!("/addr/{A}?noTxList=1")).await;
    assert_eq!(answer.body, recorded(&format!("/addr/{A}?noTxList=1")));

    // On, but the index already holds the transaction: it is mined.
    let db = with_a(MemDb::new()).with_tx(spender_row(&"aa".repeat(32), 2_585_084));
    let answer = get(state_with_pending(db), &format!("/addr/{A}?noTxList=1")).await;
    assert_eq!(answer.body, recorded(&format!("/addr/{A}?noTxList=1")));
  }

  #[tokio::test]
  async fn the_nodes_network_decides_which_addresses_it_takes() {
    let mut state = recorded_state(2_585_084);
    state.p2pkh_version = 140;
    state.p2sh_version = 19;
    let answer = get(state.clone(), &format!("/addr/{A}/balance")).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.body, "Invalid address. Code:-5");
    let answer = get(state, &format!("/addr/{TESTNET}/balance")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, "0");
  }

  #[tokio::test]
  async fn without_the_address_index_the_routes_say_so() {
    let mut state = recorded_state(2_585_084);
    state.indices.address = false;
    for path in [
      format!("/addr/{A}"),
      format!("/addr/{A}/balance"),
      format!("/addr/{A}/utxo"),
      format!("/addrs/{A}/utxo"),
      format!("/addrs/{A}/utxopage"),
      format!("/addrs/{A}/txs"),
      format!("/txs?address={A}"),
    ] {
      let answer = get(state.clone(), &path).await;
      assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
      assert_eq!(answer.body, "Address index is not enabled", "{path}");
    }
    // A refusal of the address itself needs no index.
    let answer = get(state, "/addr/abc").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn a_post_without_a_usable_address_list_is_a_server_error() {
    // Insight's handler throws on these and Express answers 500 with a page
    // that carries the stack trace. Here: the status and the error's line.
    let state = recorded_state(2_585_084);
    let json_type = Some("application/json");
    let form = Some("application/x-www-form-urlencoded");
    let missing = "TypeError: Cannot read properties of undefined (reading 'split')";
    for (content_type, body, message) in [
      (None, "", missing),
      (form, "addrs=", missing),
      (form, "from=1", missing),
      (Some("text/plain"), "addrs=x", missing),
      (json_type, "", missing),
      (json_type, r#"{"addrs":null}"#, missing),
      (json_type, r#"["x"]"#, missing),
      (
        json_type,
        r#"{"addrs":["x"]}"#,
        "TypeError: req.body.addrs.split is not a function",
      ),
    ] {
      for path in ["/addrs/utxo", "/addrs/utxopage", "/addrs/txs"] {
        let answer = post(state.clone(), path, content_type, body).await;
        assert_eq!(
          answer.status,
          StatusCode::INTERNAL_SERVER_ERROR,
          "{path} {body}"
        );
        assert_eq!(answer.body, message, "{path} {body}");
        assert_eq!(answer.content_type, "text/html; charset=utf-8");
      }
    }

    let answer = post(state.clone(), "/addrs/utxo", json_type, "{").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let large = format!("addrs={}", "X".repeat(110_000));
    let answer = post(state, "/addrs/utxo", form, &large).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
  }

  #[tokio::test]
  async fn an_empty_or_inverted_page_window_is_refused_with_the_assertions_text() {
    // No recorded answer exists for these two; the text is the assertion's.
    let state = recorded_state(2_585_084);
    let answer = get(
      state.clone(),
      &format!("/addrs/{A}/utxopage?fromHeight=5&toHeight=1"),
    )
    .await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      answer.body,
      r#"Invalid state: "fromHeight" (5) is expected to be less than "toHeight" (1)"#
    );
    let answer = get(state, &format!("/addrs/{A}/utxopage?from=4&to=4")).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      answer.body,
      r#"Invalid state: "from" (4) is expected to be less than "to" (4)"#
    );
  }

  #[tokio::test]
  async fn a_summary_figure_takes_a_jsonp_callback() {
    let answer = get(
      recorded_state(2_585_084),
      &format!("/addr/{A}/balance?callback=cb"),
    )
    .await;
    assert_eq!(answer.content_type, "text/javascript; charset=utf-8");
    assert_eq!(
      answer.body,
      "/**/ typeof cb === 'function' && cb(2101980000);"
    );
  }

  #[test]
  fn slices_follow_javascript() {
    assert_eq!(js_slice(23, 0, 1000), (0, 23));
    assert_eq!(js_slice(23, 20, 30), (20, 23));
    assert_eq!(js_slice(23, 30, 40), (23, 23));
    assert_eq!(js_slice(23, -3, -1), (20, 22));
    assert_eq!(js_slice(23, -3, 2), (20, 20));
    assert_eq!(js_slice(23, -40, 2), (0, 2));
    assert_eq!(js_slice(0, 0, 10), (0, 0));
  }

  #[test]
  fn the_library_trims_as_javascript_does() {
    // A no-break space and a byte-order mark are white space to JavaScript.
    assert_eq!(library_fault(&format!("\u{a0}{A}\u{feff}")), None);
    // A next-line character is not.
    assert_eq!(
      library_fault(&format!("{A}\u{85}")),
      Some("Non-base58 character")
    );
  }
}
