//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! In-memory `HyphenDb` fake for handler tests.
//!
//! Assembled through [`hyphen_db::HyphenDb::from_parts`], it lets REST handler
//! tests inject seeded chain-read data without a live Postgres. Unseeded
//! domains return empty pages / `None`; the accumulation-heavy reads that no
//! current test exercises return [`HyDbError::MockGap`] so gaps surface loudly
//! rather than as silently-wrong data.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use hyphen_db::query::{
  HyDbAddrIdx, HyDbBlockIdx, HyDbMetricIdx, HyDbQrAddrSummary, HyDbQrAddrTx, HyDbQrBlockDetail,
  HyDbQrBlockRef, HyDbQrBlockSummary, HyDbQrBlockTxRef, HyDbQrChainTip, HyDbQrHealth,
  HyDbQrMetricPoint, HyDbQrRichEntry, HyDbQrSearchHit, HyDbQrSizeDiag, HyDbQrSupply,
  HyDbQrTxDetail, HyDbQrTxSummary, HyDbQrUtxo, HyDbQrValidator, HyDbQrVlCounts, HyDbQrVlHistory,
  HyDbSearch, HyDbStatus, HyDbTxIdx, HyDbVlIdx,
};
use hyphen_db::{
  HyDbAddress, HyDbCursor, HyDbError, HyDbHash, HyDbHeight, HyDbPage, HyDbResult, HyDbVlType,
  HyphenDb,
};

/// Seedable in-memory chain-read store implementing every domain trait.
#[derive(Debug, Default)]
pub(crate) struct MemDb {
  blocks: Vec<HyDbQrBlockDetail>,
  raw_blocks: HashMap<[u8; 32], Vec<u8>>,
  txs: HashMap<[u8; 32], HyDbQrTxDetail>,
  tip: Option<HyDbQrChainTip>,
  addr_summaries: HashMap<String, HyDbQrAddrSummary>,
  addr_txs: HashMap<String, Vec<HyDbQrAddrTx>>,
  addr_utxos: HashMap<String, Vec<HyDbQrUtxo>>,
  /// Counts the block rows `list` hands out, for tests that watch how much
  /// of the chain a handler reads.
  listed_blocks: Option<Arc<AtomicUsize>>,
}

impl MemDb {
  pub(crate) fn new() -> Self {
    Self::default()
  }

  /// Seed one canonical block's detail (also serves height/hash lookups).
  pub(crate) fn with_block(mut self, block: HyDbQrBlockDetail) -> Self {
    self.blocks.push(block);
    self
  }

  /// Count every block row `list` returns into `counter`.
  pub(crate) fn counting_listed_blocks(mut self, counter: Arc<AtomicUsize>) -> Self {
    self.listed_blocks = Some(counter);
    self
  }

  /// Seed raw bytes for a block hash (serves `raw_bytes`).
  pub(crate) fn with_raw_block(mut self, hash: [u8; 32], raw: Vec<u8>) -> Self {
    self.raw_blocks.insert(hash, raw);
    self
  }

  /// Seed one transaction's full detail.
  pub(crate) fn with_tx(mut self, tx: HyDbQrTxDetail) -> Self {
    self.txs.insert(*tx.txid.as_bytes(), tx);
    self
  }

  /// Seed an explicit canonical tip, marking every stage as ready.
  pub(crate) fn with_tip(mut self, height: u32, hash: [u8; 32]) -> Self {
    self.tip = Some(HyDbQrChainTip {
      height: HyDbHeight::new(height),
      hash: HyDbHash(hash),
    });
    self
  }

  /// Seed the precomputed summary of one address.
  pub(crate) fn with_addr_summary(mut self, summary: HyDbQrAddrSummary) -> Self {
    self
      .addr_summaries
      .insert(summary.address.0.clone(), summary);
    self
  }

  /// Seed one row of an address's transaction history. Rows may be seeded in
  /// any order; `history` serves them newest first.
  pub(crate) fn with_addr_tx(mut self, address: &str, row: HyDbQrAddrTx) -> Self {
    self
      .addr_txs
      .entry(address.to_owned())
      .or_default()
      .push(row);
    self
  }

  /// Seed one unspent output of an address. Any order; `utxos` serves them
  /// newest first.
  pub(crate) fn with_utxo(mut self, address: &str, utxo: HyDbQrUtxo) -> Self {
    self
      .addr_utxos
      .entry(address.to_owned())
      .or_default()
      .push(utxo);
    self
  }

  /// Assemble a `HyphenDb` facade backed entirely by this fake.
  pub(crate) fn into_hydb(self) -> HyphenDb {
    let db = Arc::new(self);
    HyphenDb::from_parts(
      db.clone(),
      db.clone(),
      db.clone(),
      db.clone(),
      db.clone(),
      db.clone(),
      db,
    )
  }

  fn block_by_height(&self, height: u32) -> Option<&HyDbQrBlockDetail> {
    self
      .blocks
      .iter()
      .find(|block| block.height.get() == height)
  }

  fn block_by_hash(&self, hash: &HyDbHash) -> Option<&HyDbQrBlockDetail> {
    self.blocks.iter().find(|block| &block.hash == hash)
  }
}

#[async_trait]
impl HyDbBlockIdx for MemDb {
  async fn list(
    &self,
    limit: u32,
    before: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrBlockSummary>> {
    // As the real read: newest first, below the cursor's height, at most
    // 500 to a page, with a cursor only when there is more.
    let before = match before {
      Some(HyDbCursor(text)) => Some(
        text
          .parse::<u32>()
          .map_err(|_| HyDbError::Decode(format!("invalid block cursor: {text}")))?,
      ),
      None => None,
    };
    let mut rows: Vec<&HyDbQrBlockDetail> = self
      .blocks
      .iter()
      .filter(|block| before.is_none_or(|height| block.height.get() < height))
      .collect();
    rows.sort_by_key(|block| std::cmp::Reverse(block.height.get()));
    let limit = limit.clamp(1, 500) as usize;
    let has_more = rows.len() > limit;
    let items: Vec<HyDbQrBlockSummary> = rows
      .into_iter()
      .take(limit)
      .map(|block| HyDbQrBlockSummary {
        height: block.height,
        hash: block.hash,
        prev_hash: block.prev_hash,
        time: block.time,
        bits: block.bits,
        nonce: block.nonce,
        version: block.version,
        size: block.size,
        tx_count: block.tx_count,
      })
      .collect();
    if let Some(listed) = &self.listed_blocks {
      listed.fetch_add(items.len(), Ordering::Relaxed);
    }
    let next = items
      .last()
      .filter(|_| has_more)
      .map(|block| HyDbCursor(block.height.get().to_string()));
    Ok(HyDbPage::new(items, next))
  }

  async fn by_height(&self, height: HyDbHeight) -> HyDbResult<Option<HyDbQrBlockDetail>> {
    Ok(self.block_by_height(height.get()).cloned())
  }

  async fn by_hash(&self, hash: HyDbHash) -> HyDbResult<Option<HyDbQrBlockDetail>> {
    Ok(self.block_by_hash(&hash).cloned())
  }

  async fn txs(
    &self,
    height: HyDbHeight,
    _limit: u32,
    _after: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrBlockTxRef>> {
    // Every seeded transaction of the block in one page, in block order.
    let mut refs: Vec<HyDbQrBlockTxRef> = self
      .txs
      .values()
      .filter(|tx| tx.block_height == height)
      .map(|tx| HyDbQrBlockTxRef {
        txid: tx.txid,
        block_pos: tx.block_pos,
        version: tx.version,
        tx_type: tx.tx_type,
        lock_time: tx.lock_time,
        size: tx.size,
        value_out: tx.value_out,
        input_count: tx.inputs.len() as i32,
        output_count: tx.outputs.len() as i32,
      })
      .collect();
    refs.sort_by_key(|tx| tx.block_pos);
    Ok(HyDbPage::last(refs))
  }

  async fn raw_bytes(&self, hash: HyDbHash) -> HyDbResult<Option<Vec<u8>>> {
    Ok(self.raw_blocks.get(hash.as_bytes()).cloned())
  }

  async fn topology(&self, hash: HyDbHash) -> HyDbResult<Option<HyDbQrBlockRef>> {
    Ok(self.block_by_hash(&hash).map(|block| HyDbQrBlockRef {
      hash: block.hash,
      prev_hash: block.prev_hash,
      height: block.height,
      canonical: true,
    }))
  }

  async fn search_prefix(&self, _prefix: String, _limit: u32) -> HyDbResult<Vec<HyDbQrBlockRef>> {
    Ok(Vec::new())
  }

  async fn exists(&self, height: HyDbHeight) -> HyDbResult<bool> {
    Ok(self.block_by_height(height.get()).is_some())
  }

  async fn height_for_hash(&self, hash: HyDbHash) -> HyDbResult<Option<HyDbHeight>> {
    Ok(self.block_by_hash(&hash).map(|block| block.height))
  }

  async fn hash_for_height(&self, height: HyDbHeight) -> HyDbResult<Option<HyDbHash>> {
    Ok(self.block_by_height(height.get()).map(|block| block.hash))
  }
}

#[async_trait]
impl HyDbTxIdx for MemDb {
  async fn get(&self, txid: HyDbHash) -> HyDbResult<Option<HyDbQrTxDetail>> {
    Ok(self.txs.get(txid.as_bytes()).cloned())
  }

  async fn list(
    &self,
    _limit: u32,
    _before: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrTxSummary>> {
    Ok(HyDbPage::last(Vec::new()))
  }

  async fn total(&self) -> HyDbResult<u64> {
    Ok(self.txs.len() as u64)
  }

  async fn search_prefix(
    &self,
    prefix: String,
    limit: u32,
  ) -> HyDbResult<Vec<hyphen_db::query::HyDbQrTxRef>> {
    // Mirrors the Postgres arm's contract: match on DISPLAY-order hex (the
    // byte-reverse of the stored bytes), lowercase, prefix only.
    let prefix = prefix.to_ascii_lowercase();
    let mut hits: Vec<hyphen_db::query::HyDbQrTxRef> = self
      .txs
      .values()
      .filter(|tx| {
        let mut bytes = *tx.txid.as_bytes();
        bytes.reverse();
        hex::encode(bytes).starts_with(&prefix)
      })
      .map(|tx| hyphen_db::query::HyDbQrTxRef {
        txid: tx.txid,
        block_pos: tx.block_pos,
      })
      .collect();
    hits.truncate(limit.max(1) as usize);
    Ok(hits)
  }
}

#[async_trait]
impl HyDbAddrIdx for MemDb {
  async fn summary(&self, address: HyDbAddress) -> HyDbResult<Option<HyDbQrAddrSummary>> {
    Ok(self.addr_summaries.get(&address.0).cloned())
  }

  async fn exists(&self, address: HyDbAddress) -> HyDbResult<bool> {
    Ok(self.addr_summaries.contains_key(&address.0))
  }

  // The two paged reads below follow the Postgres arm's contract, so that a
  // handler walking cursors is tested against the real paging: the same
  // order, the same clamp on `limit`, the same cursor text, and a cursor
  // only when a further row exists.

  async fn history(
    &self,
    address: HyDbAddress,
    limit: u32,
    before: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrAddrTx>> {
    type Key = (u32, i32, [u8; 32]);
    let key = |row: &HyDbQrAddrTx| -> Key { (row.block_height.get(), row.block_pos, row.txid.0) };
    let before: Option<Key> = match before {
      None => None,
      Some(HyDbCursor(text)) => {
        let bad = || HyDbError::Decode(format!("invalid address-tx cursor: {text}"));
        let mut parts = text.splitn(3, ':');
        let height = parts.next().and_then(|part| part.parse().ok());
        let pos = parts.next().and_then(|part| part.parse().ok());
        let txid = parts
          .next()
          .and_then(|part| hex::decode(part).ok())
          .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
        match (height, pos, txid) {
          (Some(height), Some(pos), Some(txid)) => Some((height, pos, txid)),
          _ => return Err(bad()),
        }
      }
    };
    let mut rows: Vec<HyDbQrAddrTx> = self
      .addr_txs
      .get(&address.0)
      .map(|rows| {
        rows
          .iter()
          .filter(|row| before.is_none_or(|before| key(row) < before))
          .cloned()
          .collect()
      })
      .unwrap_or_default();
    rows.sort_by_key(|row| std::cmp::Reverse(key(row)));
    let limit = limit.clamp(1, 200) as usize;
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    // The cursor is the sort key of the last row, its id bytes as stored.
    let next = rows.last().filter(|_| has_more).map(|row| {
      let (height, block_pos, stored) = key(row);
      HyDbCursor(format!("{height}:{block_pos}:{}", hex::encode(stored)))
    });
    Ok(HyDbPage::new(rows, next))
  }

  async fn utxos(
    &self,
    address: HyDbAddress,
    limit: u32,
    before: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrUtxo>> {
    type Key = (u32, [u8; 36]);
    let key = |utxo: &HyDbQrUtxo| -> Key { (utxo.block_height.get(), utxo.outpoint.packed()) };
    let before: Option<Key> = match before {
      None => None,
      Some(HyDbCursor(text)) => {
        let parsed = text.split_once(':').and_then(|(height, outpoint)| {
          let height = height.parse().ok()?;
          let outpoint = <[u8; 36]>::try_from(hex::decode(outpoint).ok()?).ok()?;
          Some((height, outpoint))
        });
        match parsed {
          Some(key) => Some(key),
          None => return Err(HyDbError::Decode(format!("invalid utxo cursor: {text}"))),
        }
      }
    };
    let mut rows: Vec<HyDbQrUtxo> = self
      .addr_utxos
      .get(&address.0)
      .map(|rows| {
        rows
          .iter()
          .filter(|utxo| before.is_none_or(|before| key(utxo) < before))
          .cloned()
          .collect()
      })
      .unwrap_or_default();
    rows.sort_by_key(|utxo| std::cmp::Reverse(key(utxo)));
    let limit = limit.clamp(1, 500) as usize;
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows.last().filter(|_| has_more).map(|utxo| {
      HyDbCursor(format!(
        "{}:{}",
        utxo.block_height.get(),
        hex::encode(utxo.outpoint.packed())
      ))
    });
    Ok(HyDbPage::new(rows, next))
  }

  async fn rich_list(
    &self,
    _limit: u32,
    _before: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrRichEntry>> {
    Ok(HyDbPage::last(Vec::new()))
  }

  async fn bal_count(&self) -> HyDbResult<u64> {
    Ok(0)
  }

  async fn rich_count(&self) -> HyDbResult<u64> {
    Ok(0)
  }

  async fn supply(&self) -> HyDbResult<HyDbQrSupply> {
    Err(HyDbError::MockGap("addr.supply"))
  }

  async fn search_prefix(&self, _prefix: String, _limit: u32) -> HyDbResult<Vec<HyDbAddress>> {
    Ok(Vec::new())
  }
}

#[async_trait]
impl HyDbVlIdx for MemDb {
  async fn list(
    &self,
    _status: Option<String>,
    _validator_type: Option<HyDbVlType>,
    _limit: u32,
    _before: Option<HyDbCursor>,
  ) -> HyDbResult<HyDbPage<HyDbQrValidator>> {
    Ok(HyDbPage::last(Vec::new()))
  }

  async fn get(&self, _protx_hash: HyDbHash) -> HyDbResult<Option<HyDbQrValidator>> {
    Ok(None)
  }

  async fn history(&self, _protx_hash: HyDbHash) -> HyDbResult<Vec<HyDbQrVlHistory>> {
    Ok(Vec::new())
  }

  async fn counts(&self) -> HyDbResult<Vec<HyDbQrVlCounts>> {
    Ok(Vec::new())
  }

  async fn search_prefix(&self, _prefix: String, _limit: u32) -> HyDbResult<Vec<HyDbHash>> {
    Ok(Vec::new())
  }
}

#[async_trait]
impl HyDbMetricIdx for MemDb {
  async fn latest(&self) -> HyDbResult<Option<HyDbQrMetricPoint>> {
    Ok(None)
  }

  async fn range(
    &self,
    _from: HyDbHeight,
    _to: HyDbHeight,
    _step: u32,
  ) -> HyDbResult<Vec<HyDbQrMetricPoint>> {
    Ok(Vec::new())
  }
}

#[async_trait]
impl HyDbSearch for MemDb {
  async fn prefix(&self, _query: String, _limit: u32) -> HyDbResult<Vec<HyDbQrSearchHit>> {
    Ok(Vec::new())
  }
}

#[async_trait]
impl HyDbStatus for MemDb {
  async fn health(&self) -> HyDbResult<HyDbQrHealth> {
    Err(HyDbError::MockGap("status.health"))
  }

  async fn tip(&self) -> HyDbResult<Option<HyDbQrChainTip>> {
    if let Some(tip) = &self.tip {
      return Ok(Some(tip.clone()));
    }
    Ok(
      self
        .blocks
        .iter()
        .max_by_key(|block| block.height.get())
        .map(|block| HyDbQrChainTip {
          height: block.height,
          hash: block.hash,
        }),
    )
  }

  async fn sizes(&self) -> HyDbResult<Vec<HyDbQrSizeDiag>> {
    Ok(Vec::new())
  }
}
