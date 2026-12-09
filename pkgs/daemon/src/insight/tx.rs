//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's transaction routes: `/tx`, `/rawtx` and `/txs`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, RawQuery, State};
use dash_types::codec::BaseCodec;
use dash_types::Hashable;
use hyphen_db::query::{HyDbQrTxDetail, HyDbQrTxIn, HyDbQrTxOut, HYDB_TX_IO_CAP};
use hyphen_db::{HyDbHash, HyDbHeight};
use serde::Serialize;

use super::asm;
use super::node::NodeVersion;
use super::num::{coins_fixed8, JsNum};
use super::special::{self, AddressVersions, Objects};
use super::{
  block, db_err, html_text, js_parse_int, query_param, reorganised, unix_now, InsightError,
  InsightResult, Reply,
};
use crate::live::state::MempoolTx;
use crate::rest::AppState;
use crate::utils::{self, HashEndian};

/// The node's error code for a bad parameter.
const RPC_INVALID_PARAMETER: i32 = -8;
/// The node's error code for an unknown block or transaction.
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;
const HASH_HEX_LEN: usize = 64;
/// Insight pages `/txs` ten transactions at a time.
pub(super) const PAGE_LENGTH: usize = 10;
/// Special transactions have this version and a non-zero type.
const SPECIAL_TX_VERSION: i32 = 3;

/// One transaction as Insight prints it.
#[derive(Debug, Serialize)]
pub(super) struct TxBody {
  txid: String,
  version: i32,
  #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
  kind: Option<u16>,
  locktime: i64,
  #[serde(rename = "extraPayloadSize", skip_serializing_if = "Option::is_none")]
  extra_payload_size: Option<usize>,
  #[serde(rename = "extraPayload", skip_serializing_if = "Option::is_none")]
  extra_payload: Option<String>,
  vin: Vec<Vin>,
  vout: Vec<Vout>,
  /// Absent for a transaction that is not in a block yet.
  #[serde(skip_serializing_if = "Option::is_none")]
  blockhash: Option<String>,
  /// `-1` for a transaction that is not in a block yet.
  blockheight: i64,
  confirmations: i64,
  time: i64,
  #[serde(skip_serializing_if = "Option::is_none")]
  blocktime: Option<i64>,
  #[serde(rename = "isCoinBase", skip_serializing_if = "Option::is_none")]
  is_coinbase: Option<bool>,
  #[serde(rename = "valueOut")]
  value_out: JsNum,
  size: i32,
  #[serde(rename = "valueIn", skip_serializing_if = "Option::is_none")]
  value_in: Option<JsNum>,
  #[serde(skip_serializing_if = "Option::is_none")]
  fees: Option<JsNum>,
  txlock: bool,
  /// The one object a special transaction's payload is described by.
  #[serde(flatten)]
  objects: Objects,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Vin {
  Coinbase {
    coinbase: String,
    sequence: i64,
    n: i32,
  },
  Spend {
    txid: Option<String>,
    vout: Option<u32>,
    sequence: i64,
    n: i32,
    #[serde(rename = "scriptSig", skip_serializing_if = "Option::is_none")]
    script_sig: Option<ScriptSig>,
    addr: Option<String>,
    #[serde(rename = "valueSat")]
    value_sat: Option<i64>,
    value: JsNum,
    #[serde(rename = "doubleSpentTxID")]
    double_spent_txid: Option<String>,
  },
}

#[derive(Debug, Serialize)]
struct ScriptSig {
  hex: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  asm: Option<String>,
}

/// The three `spent…` fields are `null` for an unspent output and absent
/// altogether when the request asked for `noSpent`: the outer `Option` is
/// whether the field is printed, the inner one its value.
#[derive(Debug, Serialize)]
struct Vout {
  value: String,
  n: i32,
  #[serde(rename = "scriptPubKey")]
  script_pub_key: ScriptPubKey,
  #[serde(rename = "spentTxId", skip_serializing_if = "Option::is_none")]
  spent_txid: Option<Option<String>>,
  #[serde(rename = "spentIndex", skip_serializing_if = "Option::is_none")]
  spent_index: Option<Option<u32>>,
  #[serde(rename = "spentHeight", skip_serializing_if = "Option::is_none")]
  spent_height: Option<Option<u32>>,
}

#[derive(Debug, Serialize)]
struct ScriptPubKey {
  hex: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  asm: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  addresses: Option<[String; 1]>,
  #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
  kind: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct RawTxBody {
  rawtx: String,
}

#[derive(Debug, Serialize)]
struct TxPageBody {
  #[serde(rename = "pagesTotal")]
  pages_total: usize,
  txs: Vec<TxBody>,
}

/// What a special transaction adds to its JSON.
struct Special {
  kind: u16,
  extra_payload: Vec<u8>,
  objects: Objects,
}

impl Special {
  /// Read the type, the payload and the payload's object off a transaction
  /// of version 3, as a node of version `node` describes them.
  ///
  /// The type is read from the transaction itself and not from the index,
  /// which files the types it has no table for as plain transactions. A
  /// payload that does not decode shows as its bytes alone, as it does when
  /// the node cannot read it.
  fn of(tx: &dash_primitives::Transaction, node: NodeVersion, versions: AddressVersions) -> Self {
    let kind = ((tx.raw_version() >> 16) & 0xffff) as u16;
    let objects = match tx.decode_payload() {
      Some(Ok(payload)) if kind != 0 => special::objects(&payload, node, versions),
      _ => Objects::default(),
    };
    Self {
      kind,
      extra_payload: tx.extra_payload().clone(),
      objects,
    }
  }

  /// The three members and the object, each present only when Insight
  /// prints it: the type when it is not zero, the payload when it is not
  /// empty.
  fn into_members(self) -> (Option<u16>, Option<usize>, Option<String>, Objects) {
    if self.kind == 0 {
      return (None, None, None, Objects::default());
    }
    let filled = !self.extra_payload.is_empty();
    (
      Some(self.kind),
      filled.then_some(self.extra_payload.len()),
      filled.then(|| hex::encode(&self.extra_payload)),
      self.objects,
    )
  }
}

/// The block a transaction is in, as far as its JSON needs it.
struct BlockRef {
  hash: String,
  time: i64,
  decoded: Option<dash_primitives::Block>,
}

/// Which optional parts of a transaction a request asked to leave out:
/// Insight's `noAsm`, `noScriptSig` and `noSpent`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Shape {
  pub(super) no_asm: bool,
  pub(super) no_script_sig: bool,
  pub(super) no_spent: bool,
}

/// Per-request lookups shared by every transaction of one answer, so a page
/// of transactions from one block reads that block once.
pub(super) struct Context<'a> {
  state: &'a AppState,
  tip: u32,
  chainlock_height: Option<i64>,
  blocks: HashMap<u32, BlockRef>,
  spend_heights: HashMap<[u8; 32], Option<u32>>,
  shape: Shape,
}

impl<'a> Context<'a> {
  pub(super) async fn new(state: &'a AppState) -> Result<Self, InsightError> {
    let tip = state
      .hydb()?
      .status()
      .tip()
      .await
      .map_err(|e| db_err(e, "insight tip"))?
      .map(|tip| tip.height.get())
      .ok_or_else(|| InsightError::unavailable("Server not yet ready"))?;
    let chainlock_height = locked_height(state).await?;
    Ok(Self {
      state,
      tip,
      chainlock_height,
      blocks: HashMap::new(),
      spend_heights: HashMap::new(),
      shape: Shape::default(),
    })
  }

  /// Leave out the parts of each transaction that `shape` names.
  pub(super) fn with_shape(mut self, shape: Shape) -> Self {
    self.shape = shape;
    self
  }

  async fn block(&mut self, height: u32) -> Result<&mut BlockRef, InsightError> {
    if !self.blocks.contains_key(&height) {
      let row = self
        .state
        .hydb()?
        .blocks()
        .by_height(HyDbHeight::new(height))
        .await
        .map_err(|e| db_err(e, "insight transaction block"))?
        .ok_or_else(|| InsightError::unavailable("Block of transaction is not indexed"))?;
      self.blocks.insert(
        height,
        BlockRef {
          hash: utils::view_hex(row.hash.as_bytes(), HashEndian::Ser),
          time: row.time,
          decoded: None,
        },
      );
    }
    self
      .blocks
      .get_mut(&height)
      .ok_or_else(|| InsightError::unavailable("Block of transaction is not indexed"))
  }

  /// The serialized transaction `txid`, read from the stored raw block at
  /// the height and position its index row gives.
  ///
  /// The row and the block are separate reads. If a reorganisation put
  /// another block at that height in between, the transaction found there is
  /// a different one, and the request fails rather than answer with it.
  async fn raw_tx(
    &mut self,
    txid: &HyDbHash,
    height: u32,
    block_pos: i32,
  ) -> Result<&dash_primitives::Transaction, InsightError> {
    let state = self.state;
    let block = self.block(height).await?;
    if block.decoded.is_none() {
      let hash = block::parse_hash(&block.hash)
        .ok_or_else(|| InsightError::unavailable("Block hash is not readable"))?;
      let raw = state
        .hydb()?
        .blocks()
        .raw_bytes(hash)
        .await
        .map_err(|e| db_err(e, "insight raw block"))?
        .ok_or_else(|| InsightError::unavailable("Raw block is not stored"))?;
      let decoded: dash_primitives::Block = crate::consensus::decode(&raw).map_err(|e| {
        tracing::error!(detail = %e, height, "decode stored block");
        InsightError::unavailable("Stored block is not readable")
      })?;
      block.decoded = Some(decoded);
    }
    block
      .decoded
      .as_ref()
      .and_then(|decoded| decoded.transactions().get(block_pos.max(0) as usize))
      .filter(|tx| tx.hash().as_bytes() == txid.as_bytes())
      .ok_or_else(reorganised)
  }

  async fn special(&mut self, detail: &HyDbQrTxDetail) -> Result<Special, InsightError> {
    let node = NodeVersion::of(self.state);
    let versions = address_versions(self.state);
    let tx = self
      .raw_tx(&detail.txid, detail.block_height.get(), detail.block_pos)
      .await?;
    Ok(Special::of(tx, node, versions))
  }

  /// The height of the block that holds the transaction spending an output.
  async fn spend_height(&mut self, spender: &HyDbHash) -> Result<Option<u32>, InsightError> {
    if let Some(known) = self.spend_heights.get(spender.as_bytes()) {
      return Ok(*known);
    }
    let height = self
      .state
      .hydb()?
      .txs()
      .get(*spender)
      .await
      .map_err(|e| db_err(e, "insight spending transaction"))?
      .map(|tx| tx.block_height.get());
    self.spend_heights.insert(*spender.as_bytes(), height);
    Ok(height)
  }

  pub(super) async fn transform(
    &mut self,
    detail: &HyDbQrTxDetail,
  ) -> Result<TxBody, InsightError> {
    let shape = self.shape;
    let height = detail.block_height.get();
    let (block_hash, block_time) = {
      let block = self.block(height).await?;
      (block.hash.clone(), block.time)
    };
    // The stored version may be the whole wire field; Insight shows the low
    // sixteen bits.
    let version = i32::from(detail.version as i16);
    // Every transaction of version 3 is read back from its block: whether
    // it is a special one is in its bytes.
    let (kind, extra_payload_size, extra_payload, objects) = if version == SPECIAL_TX_VERSION {
      self.special(detail).await?.into_members()
    } else {
      (None, None, None, Objects::default())
    };

    let is_coinbase = detail.inputs.first().is_some_and(|input| input.coinbase);
    let vin = if is_coinbase {
      detail
        .inputs
        .first()
        .map(|input| Vin::Coinbase {
          coinbase: hex::encode(&input.script_sig),
          sequence: input.sequence,
          n: 0,
        })
        .into_iter()
        .collect()
    } else {
      detail
        .inputs
        .iter()
        .map(|input| spend_input(input, shape))
        .collect()
    };

    let mut vout = Vec::with_capacity(detail.outputs.len());
    for output in &detail.outputs {
      // The spend height is a lookup per spent output; a request that asked
      // for no spend fields does not pay for it.
      let spent_height = match &output.spent_by {
        Some(spender) if !shape.no_spent => self.spend_height(&spender.txid).await?,
        _ => None,
      };
      vout.push(output_body(output, spent_height, shape));
    }

    let value_out: i64 = detail.outputs.iter().map(|output| output.value).sum();
    let value_in: i64 = detail
      .inputs
      .iter()
      .filter_map(|input| input.prev_value)
      .sum();
    let confirmations = i64::from(self.tip) - i64::from(height) + 1;
    let txid_bytes = *detail.txid.as_bytes();
    let chainlocked = self
      .chainlock_height
      .is_some_and(|locked| i64::from(height) <= locked);

    Ok(TxBody {
      txid: utils::view_hex(&txid_bytes, HashEndian::Ser),
      version,
      kind,
      locktime: detail.lock_time,
      extra_payload_size,
      extra_payload,
      vin,
      vout,
      blockhash: Some(block_hash),
      blockheight: i64::from(height),
      confirmations,
      time: block_time,
      blocktime: (confirmations != 0).then_some(block_time),
      is_coinbase: is_coinbase.then_some(true),
      value_out: JsNum::coins(value_out),
      size: detail.size,
      value_in: (!is_coinbase).then(|| JsNum::coins(value_in)),
      fees: (!is_coinbase).then(|| JsNum::coins(value_in - value_out)),
      txlock: chainlocked || self.state.live_state.has_islock(&txid_bytes),
      objects,
    })
  }

  /// A transaction that is still in the mempool, as Insight prints one: no
  /// block hash, height `-1`, no confirmations and no `blocktime`. `now` is
  /// the time of the request, which Insight reports as `time` because the
  /// node gives none for a transaction outside a block.
  pub(super) fn transform_pending(&self, tx: &MempoolTx, now: i64) -> TxBody {
    let shape = self.shape;
    let version = i32::from(tx.version);
    // Type and payload are not kept on the live row; read them back from
    // the raw transaction. A row that does not decode shows as a plain one.
    let (kind, extra_payload_size, extra_payload, objects) = (version == SPECIAL_TX_VERSION)
      .then(|| crate::consensus::decode::<dash_primitives::Transaction>(&tx.raw_tx).ok())
      .flatten()
      .map_or((None, None, None, Objects::default()), |decoded| {
        Special::of(
          &decoded,
          NodeVersion::of(self.state),
          address_versions(self.state),
        )
        .into_members()
      });

    let vin = tx
      .inputs
      .iter()
      .map(|input| Vin::Spend {
        txid: input
          .prev_txid
          .as_ref()
          .map(|txid| utils::view_hex(txid, HashEndian::Ser)),
        vout: input.prev_vout.and_then(|vout| u32::try_from(vout).ok()),
        sequence: input.sequence,
        n: input.vin_index,
        script_sig: script_sig(&input.script_sig, shape),
        addr: input.prev_address.clone(),
        value_sat: input.prev_value,
        value: JsNum::coins(input.prev_value.unwrap_or(0)),
        double_spent_txid: None,
      })
      .collect();
    let vout = tx
      .outputs
      .iter()
      .map(|output| {
        let kind = address_script_kind(&output.script_pubkey);
        let address = kind.and(output.address.as_ref());
        Vout {
          value: coins_fixed8(output.value),
          n: output.vout_index,
          script_pub_key: ScriptPubKey {
            hex: hex::encode(&output.script_pubkey),
            asm: (!shape.no_asm).then(|| asm::script_pubkey_asm(&output.script_pubkey)),
            addresses: address.map(|address| [address.clone()]),
            kind: address.and(kind),
          },
          // Spends by other mempool transactions are not tracked here.
          spent_txid: (!shape.no_spent).then_some(None),
          spent_index: (!shape.no_spent).then_some(None),
          spent_height: (!shape.no_spent).then_some(None),
        }
      })
      .collect();

    let value_out: i64 = tx.outputs.iter().map(|output| output.value).sum();
    let value_in: i64 = tx.inputs.iter().filter_map(|input| input.prev_value).sum();
    TxBody {
      txid: utils::view_hex(&tx.txid, HashEndian::Ser),
      version,
      kind,
      locktime: tx.lock_time,
      extra_payload_size,
      extra_payload,
      vin,
      vout,
      blockhash: None,
      blockheight: -1,
      confirmations: 0,
      time: now,
      blocktime: None,
      is_coinbase: None,
      value_out: JsNum::coins(value_out),
      size: tx.size,
      value_in: Some(JsNum::coins(value_in)),
      fees: Some(JsNum::coins(value_in - value_out)),
      txlock: self.state.live_state.has_islock(&tx.txid),
      objects,
    }
  }
}

/// The address versions the daemon is configured with.
fn address_versions(state: &AppState) -> AddressVersions {
  AddressVersions {
    p2pkh: state.p2pkh_version,
    p2sh: state.p2sh_version,
  }
}

/// The input script of a spending input, with the parts `shape` keeps.
fn script_sig(script: &[u8], shape: Shape) -> Option<ScriptSig> {
  (!shape.no_script_sig).then(|| ScriptSig {
    hex: hex::encode(script),
    asm: (!shape.no_asm).then(|| asm::script_sig_asm(script)),
  })
}

/// The height up to which the indexed chain is covered by the best ChainLock
/// the daemon knows, if any.
///
/// The lock names a block by hash. It covers the indexed chain only when the
/// index holds that block at that height, or has not reached that height
/// yet. An index that holds a different block there is on a branch the lock
/// does not cover, and nothing on it is reported as locked.
async fn locked_height(state: &AppState) -> Result<Option<i64>, InsightError> {
  let Some(snapshot) = state.live_state.chainlock() else {
    return Ok(None);
  };
  let Some(height) = snapshot.block_height.and_then(|h| u32::try_from(h).ok()) else {
    return Ok(None);
  };
  // The snapshot keeps the hash in display order, as the node printed it.
  let locked = utils::ser_endian(&snapshot.block_hash, HashEndian::View);
  let indexed = state
    .hydb()?
    .blocks()
    .hash_for_height(HyDbHeight::new(height))
    .await
    .map_err(|e| db_err(e, "insight chainlock block"))?;
  Ok(match indexed {
    Some(hash) if hash.as_bytes().as_slice() != locked.as_slice() => None,
    _ => Some(i64::from(height)),
  })
}

fn spend_input(input: &HyDbQrTxIn, shape: Shape) -> Vin {
  Vin::Spend {
    txid: input
      .prev_outpoint
      .as_ref()
      .map(|outpoint| utils::view_hex(outpoint.txid.as_bytes(), HashEndian::Ser)),
    vout: input.prev_outpoint.as_ref().map(|outpoint| outpoint.vout),
    sequence: input.sequence,
    n: input.vin_index,
    script_sig: script_sig(&input.script_sig, shape),
    addr: input.prev_address.as_ref().map(|address| address.0.clone()),
    value_sat: input.prev_value,
    // JavaScript divides a missing amount as zero.
    value: JsNum::coins(input.prev_value.unwrap_or(0)),
    double_spent_txid: None,
  }
}

fn output_body(output: &HyDbQrTxOut, spent_height: Option<u32>, shape: Shape) -> Vout {
  // The node names an address only for the two standard address scripts; a
  // pay-to-pubkey output has none, although the index files it under one.
  let kind = address_script_kind(&output.script_pubkey);
  let address = kind.and(output.address.as_ref());
  let spent = !shape.no_spent;
  Vout {
    value: coins_fixed8(output.value),
    n: output.vout_index,
    script_pub_key: ScriptPubKey {
      hex: hex::encode(&output.script_pubkey),
      asm: (!shape.no_asm).then(|| asm::script_pubkey_asm(&output.script_pubkey)),
      addresses: address.map(|address| [address.0.clone()]),
      kind: address.and(kind),
    },
    spent_txid: spent.then(|| {
      output
        .spent_by
        .as_ref()
        .map(|spender| utils::view_hex(spender.txid.as_bytes(), HashEndian::Ser))
    }),
    spent_index: spent.then(|| output.spent_by.as_ref().map(|spender| spender.vout)),
    spent_height: spent.then_some(spent_height),
  }
}

/// Insight's name for the address type of a script, for the two scripts that
/// pay to an address.
fn address_script_kind(script: &[u8]) -> Option<&'static str> {
  match script {
    [0x76, 0xa9, 0x14, hash @ .., 0x88, 0xac] if hash.len() == 20 => Some("pubkeyhash"),
    [0xa9, 0x14, hash @ .., 0x87] if hash.len() == 20 => Some("scripthash"),
    _ => None,
  }
}

/// The node's refusal to hand out the first block's coinbase. That
/// transaction is in no index of the node: its output can never be spent,
/// and the node treats it as no ordinary transaction.
fn genesis_coinbase() -> InsightError {
  InsightError::coded(
    RPC_INVALID_ADDRESS_OR_KEY,
    "The genesis block coinbase is not considered an ordinary transaction and cannot be retrieved",
  )
}

/// Whether `detail` is the coinbase of the first block, the one transaction
/// at height zero.
fn is_genesis_coinbase(detail: &HyDbQrTxDetail) -> bool {
  detail.block_height.get() == 0
}

/// Check a transaction id the way the node does, with its messages.
fn parse_txid(txid: &str) -> Result<HyDbHash, InsightError> {
  if txid.len() != HASH_HEX_LEN {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "parameter 1 must be of length 64 (not {}, for '{}')",
        txid.len(),
        html_text(txid)
      ),
    ));
  }
  block::parse_hash(txid).ok_or_else(|| {
    InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "parameter 1 must be hexadecimal string (not '{}')",
        html_text(txid)
      ),
    )
  })
}

/// A mined transaction with every input and output, however many it has.
pub(super) async fn load(
  state: &AppState,
  txid: HyDbHash,
) -> Result<Option<HyDbQrTxDetail>, InsightError> {
  let txs = state.hydb()?.txs();
  let Some(mut detail) = txs
    .get(txid)
    .await
    .map_err(|e| db_err(e, "insight transaction"))?
  else {
    return Ok(None);
  };
  // `get` stops at the cap on each side; read on from there.
  let cap = HYDB_TX_IO_CAP as usize;
  if detail.inputs.len() == cap {
    let mut from = HYDB_TX_IO_CAP;
    loop {
      let page = txs
        .inputs(txid, from, HYDB_TX_IO_CAP)
        .await
        .map_err(|e| db_err(e, "insight transaction inputs"))?;
      let fetched = page.items.len() as u32;
      detail.inputs.extend(page.items);
      if page.next_cursor.is_none() || fetched == 0 {
        break;
      }
      from = from.saturating_add(fetched);
    }
  }
  if detail.outputs.len() == cap {
    let mut from = HYDB_TX_IO_CAP;
    loop {
      let page = txs
        .outputs(txid, from, HYDB_TX_IO_CAP)
        .await
        .map_err(|e| db_err(e, "insight transaction outputs"))?;
      let fetched = page.items.len() as u32;
      detail.outputs.extend(page.items);
      if page.next_cursor.is_none() || fetched == 0 {
        break;
      }
      from = from.saturating_add(fetched);
    }
  }
  Ok(Some(detail))
}

/// A transaction the daemon's mempool view holds. The view is a window of
/// recent transactions and is empty with the mempool capability off.
fn pending(state: &AppState, txid: &HyDbHash) -> Option<Arc<MempoolTx>> {
  if !state.live.mempool {
    return None;
  }
  state.live_state.mempool_tx(txid.as_bytes())
}

/// `GET /tx/:txid`: a transaction of the chain, or one still in the mempool.
/// The index is asked first, so a transaction that was just mined and is
/// still in the mempool view shows as mined.
///
/// # Errors
///
/// `400` with the node's message for a malformed id, `404` for an id that is
/// neither on the chain nor in the mempool view and for the coinbase of the
/// first block, `503` on a storage failure.
pub(crate) async fn show(State(state): State<AppState>, Path(txid): Path<String>) -> InsightResult {
  let hash = parse_txid(&txid)?;
  let Some(detail) = load(&state, hash).await? else {
    let tx = pending(&state, &hash).ok_or(InsightError::NotFound)?;
    let context = Context::new(&state).await?;
    return Reply::ok(&context.transform_pending(&tx, unix_now()));
  };
  // The node refuses this one with the code Insight answers `404` for.
  if is_genesis_coinbase(&detail) {
    return Err(InsightError::NotFound);
  }
  let mut context = Context::new(&state).await?;
  Reply::ok(&context.transform(&detail).await?)
}

/// `GET /rawtx/:txid`.
///
/// # Errors
///
/// As [`show`].
pub(crate) async fn show_raw(
  State(state): State<AppState>,
  Path(txid): Path<String>,
) -> InsightResult {
  let hash = parse_txid(&txid)?;
  let Some(detail) = state
    .hydb()?
    .txs()
    .get(hash)
    .await
    .map_err(|e| db_err(e, "insight raw transaction"))?
  else {
    let tx = pending(&state, &hash).ok_or(InsightError::NotFound)?;
    return Reply::ok(&RawTxBody {
      rawtx: hex::encode(&tx.raw_tx),
    });
  };
  if is_genesis_coinbase(&detail) {
    return Err(InsightError::NotFound);
  }
  let mut context = Context::new(&state).await?;
  let tx = context
    .raw_tx(&detail.txid, detail.block_height.get(), detail.block_pos)
    .await?;
  let mut rawtx = Vec::with_capacity(dash_types::codec::encoded_size(tx));
  tx.encode(&mut rawtx);
  Reply::ok(&RawTxBody {
    rawtx: hex::encode(rawtx),
  })
}

/// `GET /txs?block=<hash or height>&pageNum=<n>` and
/// `GET /txs?address=<address>&pageNum=<n>`: one page of ten transactions of
/// a block, or of an address newest first. `block` wins when both are given.
///
/// # Errors
///
/// `400` with the node's message for a malformed or out-of-range block, an
/// address the node would refuse, or a page that holds the first block's
/// coinbase; `404` for an unknown block; `503` when neither `block` nor
/// `address` is given, for a page Insight refuses, or on a storage failure.
pub(crate) async fn list(
  State(state): State<AppState>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  let query = query.as_deref();
  let page = query_param(query, "pageNum")
    .and_then(|page| js_parse_int(&page))
    .unwrap_or(0);
  let block_arg = query_param(query, "block").filter(|arg| !arg.is_empty());
  let Some(block_arg) = block_arg else {
    return match query_param(query, "address") {
      Some(address) if !address.is_empty() => {
        let (total, txs) = super::addr::history_page(&state, &address, page).await?;
        Reply::ok(&TxPageBody {
          pages_total: total.div_ceil(PAGE_LENGTH),
          txs,
        })
      }
      _ => Err(InsightError::unavailable("Block hash or address expected")),
    };
  };
  let page = usize::try_from(page).unwrap_or(0);

  let row = list_block(&state, &block_arg).await?;
  let txids = block::block_txids(&state, row.height).await?;
  let mut context = Context::new(&state).await?;
  let mut txs = Vec::with_capacity(PAGE_LENGTH);
  for txid in txids
    .iter()
    .skip(page.saturating_mul(PAGE_LENGTH))
    .take(PAGE_LENGTH)
  {
    let hash = block::parse_hash(txid)
      .ok_or_else(|| InsightError::unavailable("Transaction id is not readable"))?;
    let detail = load(&state, hash)
      .await?
      .ok_or_else(|| InsightError::unavailable("Transaction of block is not indexed"))?;
    // Insight asks the node for each transaction of the page and fails the
    // page with the node's refusal of this one. A page past it is served.
    if is_genesis_coinbase(&detail) {
      return Err(genesis_coinbase());
    }
    txs.push(context.transform(&detail).await?);
  }
  Reply::ok(&TxPageBody {
    pages_total: txids.len().div_ceil(PAGE_LENGTH),
    txs,
  })
}

/// The block `/txs?block=` names, with the node's errors for a bad argument.
async fn list_block(
  state: &AppState,
  arg: &str,
) -> Result<hyphen_db::query::HyDbQrBlockDetail, InsightError> {
  let all_digits = arg.bytes().all(|b| b.is_ascii_digit());
  if arg.len() < 40 && all_digits {
    return block::resolve(state, arg).await.map_err(|err| match err {
      InsightError::NotFound => {
        InsightError::coded(RPC_INVALID_PARAMETER, "Block height out of range")
      }
      other => other,
    });
  }
  if arg.len() != HASH_HEX_LEN {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "blockhash must be of length 64 (not {}, for '{}')",
        arg.len(),
        html_text(arg)
      ),
    ));
  }
  if block::parse_hash(arg).is_none() {
    return Err(InsightError::coded(
      RPC_INVALID_PARAMETER,
      format!(
        "blockhash must be hexadecimal string (not '{}')",
        html_text(arg)
      ),
    ));
  }
  block::resolve(state, arg).await
}

#[cfg(test)]
pub(crate) mod tests {
  use axum::http::StatusCode;
  use hyphen_db::query::{HyDbQrBlockDetail, HyDbQrTxDetail, HyDbQrTxIn, HyDbQrTxOut};
  use hyphen_db::{HyDbAddress, HyDbHash, HyDbHeight, HyDbOutpoint, HyDbTxType};
  use serde::Deserialize;
  use serde_json::Value;

  use super::super::block::tests::{block_row, ser_hash};
  use super::super::node::tests::set_node_version;
  use super::super::testing::get;
  use crate::live::state::{ChainLockSnapshot, MempoolTx, MempoolTxInput, MempoolTxOutput};
  use crate::rest::hydb_fake::MemDb;
  use crate::rest::AppState;

  // Mainnet block 2585009 as the live service served it: the raw block, the
  // block summary, and both pages of `/txs?block=`. The tests rebuild the
  // index rows from those answers and expect the same bytes back.
  const BLOCK_HASH: &str = "00000000000000108d63af4273a657aa2f4da39800f4a7d9832f621c03d7f283";
  const BLOCK_HEIGHT: u32 = 2_585_009;
  const RAW_BLOCK: &str = include_str!("fixtures/mainnet-2585009.hex");
  const BLOCK_JSON: &str = include_str!("fixtures/mainnet-2585009-block.json");
  const PAGE_0: &str = include_str!("fixtures/mainnet-2585009-txs-page0.json");
  const PAGE_1: &str = include_str!("fixtures/mainnet-2585009-txs-page1.json");
  /// The samples were taken 61 confirmations after the block.
  const TIP_HEIGHT: u32 = BLOCK_HEIGHT + 60;

  pub(crate) fn json(text: &str) -> Value {
    serde_json::from_str(text).expect("fixture json")
  }

  pub(crate) fn text(value: &Value) -> &str {
    value.as_str().expect("string field")
  }

  pub(crate) fn hash(value: &Value) -> HyDbHash {
    HyDbHash(ser_hash(text(value)))
  }

  /// The index row of one transaction, rebuilt from Insight's JSON for it.
  pub(crate) fn tx_row(tx: &Value, block_pos: i32) -> HyDbQrTxDetail {
    let inputs = tx["vin"]
      .as_array()
      .expect("vin")
      .iter()
      .map(|vin| match vin.get("coinbase") {
        Some(script) => HyDbQrTxIn {
          vin_index: 0,
          prev_outpoint: None,
          coinbase: true,
          prev_address: None,
          prev_value: None,
          script_sig: hex::decode(text(script)).expect("script hex"),
          sequence: vin["sequence"].as_i64().expect("sequence"),
        },
        None => HyDbQrTxIn {
          vin_index: vin["n"].as_i64().expect("n") as i32,
          prev_outpoint: Some(HyDbOutpoint {
            txid: hash(&vin["txid"]),
            vout: vin["vout"].as_u64().expect("vout") as u32,
          }),
          coinbase: false,
          prev_address: vin["addr"].as_str().map(|a| HyDbAddress(a.to_owned())),
          prev_value: vin["valueSat"].as_i64(),
          script_sig: hex::decode(text(&vin["scriptSig"]["hex"])).expect("script hex"),
          sequence: vin["sequence"].as_i64().expect("sequence"),
        },
      })
      .collect();
    let outputs: Vec<HyDbQrTxOut> = tx["vout"]
      .as_array()
      .expect("vout")
      .iter()
      .map(|vout| {
        let coins: f64 = text(&vout["value"]).parse().expect("value");
        HyDbQrTxOut {
          vout_index: vout["n"].as_i64().expect("n") as i32,
          value: (coins * 1e8).round() as i64,
          address: vout["scriptPubKey"]["addresses"][0]
            .as_str()
            .map(|a| HyDbAddress(a.to_owned())),
          address_type: None,
          script_pubkey: hex::decode(text(&vout["scriptPubKey"]["hex"])).expect("script hex"),
          spent_by: vout["spentTxId"].as_str().map(|spender| HyDbOutpoint {
            txid: HyDbHash(ser_hash(spender)),
            vout: vout["spentIndex"].as_u64().expect("spentIndex") as u32,
          }),
        }
      })
      .collect();
    HyDbQrTxDetail {
      txid: hash(&tx["txid"]),
      block_height: HyDbHeight::new(tx["blockheight"].as_u64().expect("blockheight") as u32),
      block_pos,
      version: tx["version"].as_i64().expect("version") as i32,
      tx_type: if tx.get("type").is_some() {
        HyDbTxType::Coinbase
      } else {
        HyDbTxType::Normal
      },
      lock_time: tx["locktime"].as_i64().expect("locktime"),
      size: tx["size"].as_i64().expect("size") as i32,
      value_out: outputs.iter().map(|output| output.value).sum(),
      fee: None,
      inputs,
      outputs,
      payload: None,
    }
  }

  /// A transaction known only as the spender of an output, at its height.
  pub(crate) fn spender_row(txid: &str, height: u32) -> HyDbQrTxDetail {
    HyDbQrTxDetail {
      txid: HyDbHash(ser_hash(txid)),
      block_height: HyDbHeight::new(height),
      block_pos: 1,
      version: 1,
      tx_type: HyDbTxType::Normal,
      lock_time: 0,
      size: 0,
      value_out: 0,
      fee: None,
      inputs: Vec::new(),
      outputs: Vec::new(),
      payload: None,
    }
  }

  fn block_detail() -> HyDbQrBlockDetail {
    let block = json(BLOCK_JSON);
    HyDbQrBlockDetail {
      merkle_root: hash(&block["merkleroot"]),
      time: block["time"].as_i64().expect("time"),
      nonce: block["nonce"].as_i64().expect("nonce"),
      version: block["version"].as_i64().expect("version") as i32,
      size: block["size"].as_i64().expect("size") as i32,
      tx_count: block["tx"].as_array().expect("tx").len() as i32,
      chainwork: block["chainwork"].as_str().map(str::to_owned),
      ..block_row(
        BLOCK_HEIGHT,
        BLOCK_HASH,
        text(&block["previousblockhash"]),
        u32::from_str_radix(text(&block["bits"]), 16).expect("bits"),
      )
    }
  }

  /// The block, its thirteen transactions and their spenders, under a tip
  /// and a ChainLock as they stood when the samples were taken.
  fn state() -> AppState {
    let mut db = MemDb::new()
      .with_block(block_detail())
      .with_raw_block(
        ser_hash(BLOCK_HASH),
        hex::decode(RAW_BLOCK.trim()).expect("raw block hex"),
      )
      .with_tip(TIP_HEIGHT, [0x11; 32]);
    let mut block_pos = 0;
    for page in [PAGE_0, PAGE_1] {
      for tx in json(page)["txs"].as_array().expect("txs") {
        for vout in tx["vout"].as_array().expect("vout") {
          if let Some(spender) = vout["spentTxId"].as_str() {
            let height = vout["spentHeight"].as_u64().expect("spentHeight") as u32;
            db = db.with_tx(spender_row(spender, height));
          }
        }
        db = db.with_tx(tx_row(tx, block_pos));
        block_pos += 1;
      }
    }
    let mut state = crate::tests::app_state();
    state.hydb = db.into_hydb();
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: vec![0x11; 32],
      block_height: Some(TIP_HEIGHT as i32),
      core_height: Some(TIP_HEIGHT as i32),
      signature: Vec::new(),
      raw_chainlock: Vec::new(),
      seen_at: 0,
    });
    state
  }

  #[tokio::test]
  async fn block_pages_match_the_live_answer_byte_for_byte() {
    for (path, expected) in [
      (format!("/txs?block={BLOCK_HASH}"), PAGE_0),
      (format!("/txs?block={BLOCK_HASH}&pageNum=0"), PAGE_0),
      (format!("/txs?block={BLOCK_HEIGHT}&pageNum=1"), PAGE_1),
    ] {
      let answer = get(state(), &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.body, expected.trim(), "{path}");
    }
  }

  #[tokio::test]
  async fn a_page_past_the_end_is_empty_with_the_real_page_count() {
    let answer = get(state(), &format!("/txs?block={BLOCK_HASH}&pageNum=5")).await;
    assert_eq!(answer.body, r#"{"pagesTotal":2,"txs":[]}"#);
  }

  #[tokio::test]
  async fn single_transactions_match_their_entry_in_the_page() {
    let page = json(PAGE_0);
    for tx in page["txs"].as_array().expect("txs") {
      let answer = get(state(), &format!("/tx/{}", text(&tx["txid"]))).await;
      assert_eq!(answer.status, StatusCode::OK);
      let served: Value = serde_json::from_str(&answer.body).expect("json");
      assert_eq!(&served, tx, "{}", tx["txid"]);
    }
  }

  #[tokio::test]
  async fn block_summary_matches_the_live_answer() {
    let answer = get(state(), &format!("/block/{BLOCK_HASH}")).await;
    let mut served: Value = serde_json::from_str(&answer.body).expect("json");
    let mut expected = json(BLOCK_JSON);
    // The fixture chain holds this one block: no neighbour to name, and no
    // previous block to read the reward's difficulty from.
    for value in [&mut served, &mut expected] {
      let object = value.as_object_mut().expect("object");
      object.remove("nextblockhash");
      object.remove("reward");
    }
    assert_eq!(served, expected);
  }

  #[tokio::test]
  async fn raw_transaction_is_cut_from_the_stored_block() {
    // The second-to-last transaction of page 0, as `/rawtx` served it.
    let answer = get(
      state(),
      "/rawtx/72013367b5637fb3b3095e8eaeb879a95747e86ad26a873db941391bd011cc25",
    )
    .await;
    assert_eq!(
      answer.body,
      r#"{"rawtx":"0100000001e7d2227cd35dfaabde4dceeefb431470b5580891b6c99ecd95ef36e205ab30a9000000006b483045022100e747d1feba1bdc0b18e0bc42194e356f0f75a85973624e8ce6feb2972a28edc2022048168352ccefec87d738dba310275660d2560e82af3ebb2e04a276100bc3f8a4012103b957d8562353a8f49d97b8af11e6b386dfc65b01a74c9d2409810d3e4e3e461fffffffff022a303402000000001976a914f40fbe0a4f0aef63fca0d2bb7cc26114a6cfae0388ac07fcbe03000000001976a914729fa4984edcd6d03bfd6e9dd2c5e6593509b62988ac00000000"}"#
    );
  }

  // A transaction as the live service showed it while it waited in the
  // mempool, and its raw form a few seconds later.
  const MEMPOOL_TX: &str = include_str!("fixtures/mainnet-mempool-tx.json");
  const MEMPOOL_RAWTX: &str = include_str!("fixtures/mainnet-mempool-rawtx.json");

  /// The row the mempool view holds for a transaction, rebuilt from
  /// Insight's JSON for it and its raw bytes.
  fn pending_row(tx: &Value, raw_tx: Vec<u8>) -> MempoolTx {
    let inputs: Vec<MempoolTxInput> = tx["vin"]
      .as_array()
      .expect("vin")
      .iter()
      .map(|vin| MempoolTxInput {
        vin_index: vin["n"].as_i64().expect("n") as i32,
        sequence: vin["sequence"].as_i64().expect("sequence"),
        prev_txid: Some(ser_hash(text(&vin["txid"])).to_vec()),
        prev_vout: Some(vin["vout"].as_i64().expect("vout") as i32),
        coinbase: None,
        script_sig: hex::decode(text(&vin["scriptSig"]["hex"])).expect("script hex"),
        prev_address: vin["addr"].as_str().map(str::to_owned),
        prev_value: vin["valueSat"].as_i64(),
      })
      .collect();
    let outputs: Vec<MempoolTxOutput> = tx["vout"]
      .as_array()
      .expect("vout")
      .iter()
      .map(|vout| {
        let coins: f64 = text(&vout["value"]).parse().expect("value");
        MempoolTxOutput {
          vout_index: vout["n"].as_i64().expect("n") as i32,
          value: (coins * 1e8).round() as i64,
          script_pubkey: hex::decode(text(&vout["scriptPubKey"]["hex"])).expect("script hex"),
          address: vout["scriptPubKey"]["addresses"][0]
            .as_str()
            .map(str::to_owned),
        }
      })
      .collect();
    MempoolTx {
      txid: ser_hash(text(&tx["txid"])).to_vec(),
      raw_tx,
      version: tx["version"].as_i64().expect("version") as i16,
      tx_type: "normal".to_owned(),
      lock_time: tx["locktime"].as_i64().expect("locktime"),
      size: tx["size"].as_i64().expect("size") as i32,
      value_out: outputs.iter().map(|output| output.value).sum(),
      input_count: inputs.len() as i32,
      output_count: outputs.len() as i32,
      fee: None,
      payload: None,
      inputs,
      outputs,
      first_seen_at: 0,
      last_seen_at: 0,
    }
  }

  #[tokio::test]
  async fn a_mempool_transaction_is_served_from_the_live_view() {
    let recorded = json(MEMPOOL_TX);
    let raw_hex = text(&json(MEMPOOL_RAWTX)["rawtx"]).to_owned();
    let txid = text(&recorded["txid"]);
    let mut state = state();
    state.live.mempool = true;
    state.live_state.insert_mempool_tx(pending_row(
      &recorded,
      hex::decode(&raw_hex).expect("raw transaction hex"),
    ));

    let before = super::unix_now();
    let answer = get(state.clone(), &format!("/tx/{txid}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    // `time` is the moment of the request, in Insight as here. With the
    // recorded moment put in its place, the bytes are the recorded ones.
    let served_time = json(&answer.body)["time"].as_i64().expect("time");
    assert!((before..=before + 60).contains(&served_time));
    let recorded_time = recorded["time"].as_i64().expect("time");
    let body = answer.body.replace(
      &format!(r#""time":{served_time}"#),
      &format!(r#""time":{recorded_time}"#),
    );
    assert_eq!(body, MEMPOOL_TX.trim());

    let answer = get(state.clone(), &format!("/rawtx/{txid}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, MEMPOOL_RAWTX.trim());

    // An InstantSend lock the daemon saw shows on the waiting transaction.
    state.live_state.record_islock(ser_hash(txid));
    let answer = get(state.clone(), &format!("/tx/{txid}")).await;
    assert_eq!(json(&answer.body)["txlock"], true);

    // With the mempool capability off there is no view to look in.
    state.live.mempool = false;
    for path in [format!("/tx/{txid}"), format!("/rawtx/{txid}")] {
      let answer = get(state.clone(), &path).await;
      assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
      assert_eq!(answer.body, "Not found", "{path}");
    }
  }

  #[tokio::test]
  async fn a_transaction_in_the_index_and_in_the_mempool_view_is_mined() {
    // The view can hold a transaction for a moment after its block was
    // indexed. The index is asked first.
    let page = json(PAGE_0);
    let tx = &page["txs"][1];
    let mut state = state();
    state.live.mempool = true;
    state
      .live_state
      .insert_mempool_tx(pending_row(tx, Vec::new()));
    let answer = get(state, &format!("/tx/{}", text(&tx["txid"]))).await;
    let served: Value = serde_json::from_str(&answer.body).expect("json");
    assert_eq!(&served, tx);
  }

  #[tokio::test]
  async fn a_lock_on_another_block_at_that_height_locks_nothing_here() {
    let state = state();
    // The best ChainLock names a different block at this block's height:
    // the index is on a branch the lock does not cover.
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: vec![0x22; 32],
      block_height: Some(BLOCK_HEIGHT as i32),
      core_height: Some(BLOCK_HEIGHT as i32),
      signature: Vec::new(),
      raw_chainlock: Vec::new(),
      seen_at: 0,
    });
    let txid = "72013367b5637fb3b3095e8eaeb879a95747e86ad26a873db941391bd011cc25";
    let answer = get(state, &format!("/tx/{txid}")).await;
    let served: Value = serde_json::from_str(&answer.body).expect("json");
    assert_eq!(served["txlock"], false);

    // The same height with the indexed block's own hash does lock it.
    let state = self::state();
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: hex::decode(BLOCK_HASH).expect("hash hex"),
      block_height: Some(BLOCK_HEIGHT as i32),
      core_height: Some(BLOCK_HEIGHT as i32),
      signature: Vec::new(),
      raw_chainlock: Vec::new(),
      seen_at: 0,
    });
    let answer = get(state, &format!("/tx/{txid}")).await;
    let served: Value = serde_json::from_str(&answer.body).expect("json");
    assert_eq!(served["txlock"], true);
  }

  #[tokio::test]
  async fn a_block_that_changed_under_the_request_is_not_served_from() {
    // The index row places the transaction one position off, as it would
    // after another block took this height between the two reads.
    let page = json(PAGE_0);
    let tx = &page["txs"][1];
    let mut state = crate::tests::app_state();
    state.hydb = MemDb::new()
      .with_block(block_detail())
      .with_raw_block(
        ser_hash(BLOCK_HASH),
        hex::decode(RAW_BLOCK.trim()).expect("raw block hex"),
      )
      .with_tx(tx_row(tx, 2))
      .with_tip(TIP_HEIGHT, [0x11; 32])
      .into_hydb();
    let answer = get(state, &format!("/rawtx/{}", text(&tx["txid"]))).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      answer.body,
      "Chain reorganised during the request, try again"
    );
  }

  #[tokio::test]
  async fn transaction_lookups_fail_as_the_node_does() {
    let answer = get(state(), "/tx/zz").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(
      answer.body,
      "parameter 1 must be of length 64 (not 2, for 'zz'). Code:-8"
    );

    let unknown = "0".repeat(64);
    for path in [format!("/tx/{unknown}"), format!("/rawtx/{unknown}")] {
      let answer = get(state(), &path).await;
      assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
      assert_eq!(answer.body, "Not found", "{path}");
    }
  }

  #[tokio::test]
  async fn transaction_lists_fail_as_insight_does() {
    let answer = get(state(), "/txs").await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "Block hash or address expected");

    let answer = get(state(), "/txs?block=zz").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
      answer.body,
      "blockhash must be of length 64 (not 2, for 'zz'). Code:-8"
    );

    let unknown = "0".repeat(64);
    let answer = get(state(), &format!("/txs?block={unknown}")).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.body, "Not found");
  }

  #[tokio::test]
  async fn a_pay_to_pubkey_output_has_no_address() {
    // Block 100's coinbase as the live service shows it: the index files a
    // pay-to-pubkey output under an address, Insight does not print one.
    let txid = "732d33ce3dd39f929fb4a7028d4748bc9ea46ede249362ccea886da413d4887d";
    let spender = "2e98aa905859bc466124416abacb587fa18634f1d93d50a4724b77ee5c75fdac";
    let mut block = block_row(
      100,
      "00000fcef4b9e3b5aa2371dc7f310a8cc2e27171121d656e77f59464e7c0d400",
      "000009fede9186ba3e2b72065ed0466109258bfd603c9909caa973cdc3566d07",
      0x1e0f_fff0,
    );
    block.time = 1_390_103_944;
    let coinbase = HyDbQrTxDetail {
      txid: HyDbHash(ser_hash(txid)),
      block_height: HyDbHeight::new(100),
      block_pos: 0,
      version: 1,
      tx_type: HyDbTxType::Coinbase,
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
      outputs: vec![HyDbQrTxOut {
        vout_index: 0,
        value: 50_000_000_000,
        address: Some(HyDbAddress("XfakeAddressOfThePubkey".to_owned())),
        address_type: None,
        script_pubkey: hex::decode(
          "210249d65cbbad4325cc9a765e27733d740f1905567366d581bd1e58f1391562a158ac",
        )
        .expect("script hex"),
        spent_by: Some(HyDbOutpoint {
          txid: HyDbHash(ser_hash(spender)),
          vout: 109,
        }),
      }],
      payload: None,
    };
    let mut state = crate::tests::app_state();
    state.hydb = MemDb::new()
      .with_block(block)
      .with_tx(coinbase)
      .with_tx(spender_row(spender, 13_745))
      .with_tip(2_585_065, [0x11; 32])
      .into_hydb();
    state.live_state.set_chainlock(ChainLockSnapshot {
      block_hash: vec![0x11; 32],
      block_height: Some(2_585_065),
      core_height: Some(2_585_065),
      signature: Vec::new(),
      raw_chainlock: Vec::new(),
      seen_at: 0,
    });
    let answer = get(state, &format!("/tx/{txid}")).await;
    assert_eq!(
      answer.body,
      r#"{"txid":"732d33ce3dd39f929fb4a7028d4748bc9ea46ede249362ccea886da413d4887d","version":1,"locktime":0,"vin":[{"coinbase":"0164010f062f503253482f","sequence":4294967295,"n":0}],"vout":[{"value":"500.00000000","n":0,"scriptPubKey":{"hex":"210249d65cbbad4325cc9a765e27733d740f1905567366d581bd1e58f1391562a158ac","asm":"0249d65cbbad4325cc9a765e27733d740f1905567366d581bd1e58f1391562a158 OP_CHECKSIG"},"spentTxId":"2e98aa905859bc466124416abacb587fa18634f1d93d50a4724b77ee5c75fdac","spentIndex":109,"spentHeight":13745}],"blockhash":"00000fcef4b9e3b5aa2371dc7f310a8cc2e27171121d656e77f59464e7c0d400","blockheight":100,"confirmations":2584966,"time":1390103944,"blocktime":1390103944,"isCoinBase":true,"valueOut":500,"size":106,"txlock":true}"#
    );
  }

  // Special transactions of testnet as its Insight served them, beside a
  // node at 24.0: every type, and every payload version of each type that
  // the chain holds. With each answer goes the raw transaction, as the
  // daemon's own test bench cut it from the stored block.
  const TESTNET_SPECIAL: &str = include_str!("fixtures/testnet-special-txs.json");
  // The one quorum commitment recorded on mainnet, beside a node at 22.0. A
  // commitment has no inputs and no outputs, so its raw form is the payload
  // the answer prints behind a fixed header.
  const MAINNET_COMMITMENT: &str = include_str!("fixtures/mainnet-qctx-2300004.json");

  #[derive(Debug, Deserialize)]
  struct Recorded {
    name: String,
    rawtx: String,
    answer: String,
  }

  /// A state that holds one recorded transaction, its block and the
  /// spenders of its outputs, under a tip and a ChainLock as they stood when
  /// the answer was given.
  ///
  /// The index row is rebuilt from the answer, as in the tests above, so an
  /// input's address and amount are whatever the answer says. The block is
  /// made up around the transaction: a blank header and the transaction
  /// alone. What is under test is everything read from the transaction's own
  /// bytes: its type, its payload and the payload's object.
  fn state_of(recorded: &Recorded, (p2pkh, p2sh): (u8, u8), node_version: u64) -> AppState {
    let tx = json(&recorded.answer);
    let height = tx["blockheight"].as_u64().expect("blockheight") as u32;
    let confirmations = tx["confirmations"].as_u64().expect("confirmations") as u32;
    let tip = height + confirmations - 1;
    let block_hash = text(&tx["blockhash"]);
    let mut block = block_row(height, block_hash, &"00".repeat(32), 0x1e0f_fff0);
    block.time = tx["time"].as_i64().expect("time");
    let mut raw_block = vec![0_u8; 80];
    raw_block.push(1);
    raw_block.extend(hex::decode(&recorded.rawtx).expect("raw transaction hex"));

    let mut db = MemDb::new()
      .with_block(block)
      .with_raw_block(ser_hash(block_hash), raw_block)
      .with_tip(tip, [0x11; 32]);
    for vout in tx["vout"].as_array().expect("vout") {
      if let Some(spender) = vout["spentTxId"].as_str() {
        let spent_at = vout["spentHeight"].as_u64().expect("spentHeight") as u32;
        db = db.with_tx(spender_row(spender, spent_at));
      }
    }
    db = db.with_tx(tx_row(&tx, 0));

    let mut state = crate::tests::app_state();
    state.p2pkh_version = p2pkh;
    state.p2sh_version = p2sh;
    state.hydb = db.into_hydb();
    set_node_version(&state, node_version);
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

  const TESTNET_VERSIONS: (u8, u8) = (140, 19);

  fn testnet_special() -> Vec<Recorded> {
    serde_json::from_str(TESTNET_SPECIAL).expect("fixture json")
  }

  #[tokio::test]
  async fn special_transactions_match_the_testnet_answers_byte_for_byte() {
    let recorded = testnet_special();
    for entry in &recorded {
      let txid = text(&json(&entry.answer)["txid"]).to_owned();
      let state = state_of(entry, TESTNET_VERSIONS, 240_000);
      let answer = get(state.clone(), &format!("/tx/{txid}")).await;
      assert_eq!(answer.status, StatusCode::OK, "{}", entry.name);
      assert_eq!(answer.body, entry.answer, "{}", entry.name);

      // In a list the transaction reads the same. The made-up block holds
      // this one transaction; where an output was spent in the same real
      // block, the spender's row would be listed with it, so that case is
      // left to the single lookup.
      let tx = json(&entry.answer);
      let spent_in_block = tx["vout"]
        .as_array()
        .expect("vout")
        .iter()
        .any(|vout| vout["spentHeight"] == tx["blockheight"]);
      if !spent_in_block {
        let block = text(&tx["blockhash"]);
        let answer = get(state, &format!("/txs?block={block}")).await;
        assert_eq!(
          answer.body,
          format!(r#"{{"pagesTotal":1,"txs":[{}]}}"#, entry.answer),
          "{}",
          entry.name
        );
      }
    }

    // What the recordings cover, so that a fixture that lost entries fails
    // here: the member Insight adds for each type, and how many answers
    // carry it. Asset locks and unlocks carry none of the seven.
    let count = |member: &str| {
      recorded
        .iter()
        .filter(|entry| json(&entry.answer).get(member).is_some())
        .count()
    };
    assert_eq!(count("proRegTx"), 7);
    assert_eq!(count("proUpServTx"), 7);
    assert_eq!(count("proUpRegTx"), 6);
    assert_eq!(count("proUpRevTx"), 6);
    assert_eq!(count("cbTx"), 9);
    assert_eq!(count("qcTx"), 3);
    assert_eq!(count("mnhfTx"), 2);
    let kind = |kind: u64| {
      recorded
        .iter()
        .filter(|entry| json(&entry.answer)["type"].as_u64() == Some(kind))
        .count()
    };
    assert_eq!(kind(8), 2);
    assert_eq!(kind(9), 3);
    assert_eq!(recorded.len(), 45);
  }

  #[tokio::test]
  async fn the_mainnet_commitment_matches_the_live_answer_byte_for_byte() {
    let entry: Recorded = serde_json::from_str(MAINNET_COMMITMENT).expect("fixture json");
    let txid = text(&json(&entry.answer)["txid"]).to_owned();
    let answer = get(state_of(&entry, (76, 16), 220_000), &format!("/tx/{txid}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, entry.answer, "{}", entry.name);
  }

  #[tokio::test]
  async fn a_node_before_23_describes_a_registration_with_one_service() {
    // No answer of a node before 23 was recorded for a provider
    // transaction on Insight. The form is the one the node's sources of
    // that time give, and the one another explorer's node showed on
    // mainnet (see the tests of the object builder). Everything outside the
    // object is as recorded.
    let recorded = testnet_special();
    let entry = recorded
      .iter()
      .find(|entry| entry.name.starts_with("proRegTx v1 at 7090"))
      .expect("the first registration");
    let later = json(&entry.answer);
    let txid = text(&later["txid"]);
    let answer = get(
      state_of(entry, TESTNET_VERSIONS, 220_000),
      &format!("/tx/{txid}"),
    )
    .await;
    let served = json(&answer.body);
    assert_eq!(served["proRegTx"]["service"], "173.61.30.231:19013");
    assert!(served["proRegTx"].get("addresses").is_none());
    // The members both forms have are the same.
    for member in [
      "version",
      "type",
      "collateralHash",
      "collateralIndex",
      "ownerAddress",
      "votingAddress",
      "payoutAddress",
      "pubKeyOperator",
      "operatorReward",
      "inputsHash",
    ] {
      assert_eq!(
        served["proRegTx"][member], later["proRegTx"][member],
        "{member}"
      );
    }
    let mut outside = served.clone();
    let mut expected = later.clone();
    for value in [&mut outside, &mut expected] {
      value
        .as_object_mut()
        .expect("transaction object")
        .remove("proRegTx");
    }
    assert_eq!(outside, expected);
  }

  #[tokio::test]
  async fn a_special_transaction_in_the_mempool_carries_its_object() {
    // Not recorded: Insight asks the node the same question for a
    // transaction that waits as for one in a block, and the node describes
    // the payload either way.
    let recorded = testnet_special();
    let entry = recorded
      .iter()
      .find(|entry| entry.name.starts_with("proUpRegTx v3"))
      .expect("a registrar update");
    let mined = json(&entry.answer);
    let txid = text(&mined["txid"]);
    let mut state = crate::tests::app_state();
    state.p2pkh_version = 140;
    state.p2sh_version = 19;
    state.hydb = MemDb::new().with_tip(1_607_000, [0x11; 32]).into_hydb();
    state.live.mempool = true;
    set_node_version(&state, 240_000);
    state.live_state.insert_mempool_tx(pending_row(
      &mined,
      hex::decode(&entry.rawtx).expect("raw transaction hex"),
    ));
    let answer = get(state, &format!("/tx/{txid}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    let served = json(&answer.body);
    for member in ["type", "extraPayloadSize", "extraPayload", "proUpRegTx"] {
      assert_eq!(served[member], mined[member], "{member}");
    }
    assert_eq!(served["blockheight"], -1);
  }

  /// A transaction of version 3 with neither inputs nor outputs, of the
  /// given type and payload, with its index row as the indexer files a type
  /// it has no table for: a plain transaction.
  fn bare_special(kind: u16, payload: &[u8]) -> (String, AppState) {
    let mut raw = vec![3, 0];
    raw.extend(kind.to_le_bytes());
    raw.extend([0, 0, 0, 0, 0, 0]);
    if kind != 0 {
      raw.push(payload.len() as u8);
      raw.extend(payload);
    }
    let decoded: dash_primitives::Transaction = crate::consensus::decode(&raw).expect("decodes");
    let txid = *dash_types::Hashable::hash(&decoded).as_bytes();
    let block_hash = "22".repeat(32);
    let mut raw_block = vec![0_u8; 80];
    raw_block.push(1);
    raw_block.extend(&raw);
    let row = HyDbQrTxDetail {
      txid: HyDbHash(txid),
      block_height: HyDbHeight::new(1_600_000),
      block_pos: 0,
      version: 3,
      tx_type: HyDbTxType::Normal,
      lock_time: 0,
      size: raw.len() as i32,
      value_out: 0,
      fee: None,
      inputs: Vec::new(),
      outputs: Vec::new(),
      payload: None,
    };
    let mut state = crate::tests::app_state();
    state.hydb = MemDb::new()
      .with_block(block_row(
        1_600_000,
        &block_hash,
        &"00".repeat(32),
        0x1e0f_fff0,
      ))
      .with_raw_block(ser_hash(&block_hash), raw_block)
      .with_tx(row)
      .with_tip(1_600_000, ser_hash(&block_hash))
      .into_hydb();
    let display: Vec<u8> = txid.iter().rev().copied().collect();
    (hex::encode(display), state)
  }

  #[tokio::test]
  async fn the_type_is_read_from_the_transaction_and_not_from_the_index() {
    // Made up: no transaction of these types was recorded. Type 10 is one
    // the index files as plain; Insight shows the type and the payload of
    // any special transaction, and an object only for seven types.
    let (txid, state) = bare_special(10, &[0xab, 0xcd]);
    let answer = get(state, &format!("/tx/{txid}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(
      answer.body.starts_with(&format!(
        r#"{{"txid":"{txid}","version":3,"type":10,"locktime":0,"extraPayloadSize":2,"extraPayload":"abcd","vin":[],"vout":[],"#
      )),
      "{}",
      answer.body
    );
    assert!(
      answer.body.ends_with(r#""txlock":false}"#),
      "{}",
      answer.body
    );

    // Version 3 with type zero is a plain transaction and shows no type.
    let (txid, state) = bare_special(0, &[]);
    let answer = get(state, &format!("/tx/{txid}")).await;
    assert!(
      answer.body.starts_with(&format!(
        r#"{{"txid":"{txid}","version":3,"locktime":0,"vin":[],"vout":[],"#
      )),
      "{}",
      answer.body
    );
  }

  // Testnet's first block and its coinbase.
  const TESTNET_GENESIS: &str = "00000bafbc94add76cb75e2ec92894837288a481e5c005f6563d91623bf8bc2c";
  const TESTNET_GENESIS_COINBASE: &str =
    "e0028eb9648db56b1ac77cf090b99048a8007e2bb64b68f092c03c7f56a662c7";

  /// Testnet's first two blocks as the index holds them: the first block's
  /// coinbase is a row like any other.
  fn genesis_state() -> AppState {
    let coinbase = |txid: &str, height: u32| HyDbQrTxDetail {
      txid: HyDbHash(ser_hash(txid)),
      block_height: HyDbHeight::new(height),
      block_pos: 0,
      version: 1,
      tx_type: HyDbTxType::Normal,
      lock_time: 0,
      size: 225,
      value_out: 5_000_000_000,
      fee: None,
      inputs: vec![HyDbQrTxIn {
        vin_index: 0,
        prev_outpoint: None,
        coinbase: true,
        prev_address: None,
        prev_value: None,
        script_sig: vec![0x04, 0xff, 0xff, 0x00, 0x1d],
        sequence: 4_294_967_295,
      }],
      outputs: Vec::new(),
      payload: None,
    };
    let second = "0000047d24635e347be3aaaeb66c26be94901a2f962feccd4f95090191f208c1";
    let second_coinbase = "b4fd581bc4bfe51a5a66d8b823bd6ee2b492f0ddc44cf7e820550714cedc117f";
    let mut state = crate::tests::app_state();
    state.p2pkh_version = 140;
    state.p2sh_version = 19;
    state.hydb = MemDb::new()
      .with_block(block_row(0, TESTNET_GENESIS, &"00".repeat(32), 0x1e0f_fff0))
      .with_block(block_row(1, second, TESTNET_GENESIS, 0x1e0f_fff0))
      .with_tx(coinbase(TESTNET_GENESIS_COINBASE, 0))
      .with_tx(coinbase(second_coinbase, 1))
      .with_tip(1, ser_hash(second))
      .into_hydb();
    state
  }

  #[tokio::test]
  async fn the_first_blocks_coinbase_is_refused_as_the_node_refuses_it() {
    // Recorded on testnet, for the single lookups and for the page by the
    // block's hash; by height and with a page number of zero it is the same
    // page. The node hands out no such transaction; Insight answers the
    // single lookups with its plain 404 and fails the block's page with the
    // node's own words.
    for path in [
      format!("/tx/{TESTNET_GENESIS_COINBASE}"),
      format!("/rawtx/{TESTNET_GENESIS_COINBASE}"),
    ] {
      let answer = get(genesis_state(), &path).await;
      assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8", "{path}");
      assert_eq!(answer.body, "Not found", "{path}");
    }
    for path in [
      format!("/txs?block={TESTNET_GENESIS}"),
      "/txs?block=0".to_owned(),
      format!("/txs?block={TESTNET_GENESIS}&pageNum=0"),
    ] {
      let answer = get(genesis_state(), &path).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(answer.content_type, "text/html; charset=utf-8", "{path}");
      assert_eq!(
        answer.body,
        "The genesis block coinbase is not considered an ordinary transaction and cannot be retrieved. Code:-5",
        "{path}"
      );
    }
    // Recorded: a page past the coinbase asks the node for nothing.
    let answer = get(
      genesis_state(),
      &format!("/txs?block={TESTNET_GENESIS}&pageNum=1"),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, r#"{"pagesTotal":1,"txs":[]}"#);
    // The second block's coinbase is an ordinary transaction.
    let answer = get(genesis_state(), "/txs?block=1").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(answer
      .body
      .starts_with(r#"{"pagesTotal":1,"txs":[{"txid":"b4fd581b"#));
  }
}
