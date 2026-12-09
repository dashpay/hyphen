//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Live ChainLock refresh backed by node JSON-RPC.

use std::sync::Arc;

use crate::error::{DaemonError, RestErrorKind};
use crate::lifecycle::Lifecycle;
use crate::live::state::{ChainLockSnapshot, LiveState};
use crate::live::stream::{LiveEvent, StreamHub};
use crate::live::warn;
use crate::policy::api::API_REFRESH_WARN_INTERVAL_SECS;
use crate::sources::RpcSource;

/// Refresh the in-RAM latest ChainLock snapshot once from node JSON-RPC.
///
/// # Errors
///
/// Returns `DaemonError::RestSource` when the RPC request fails or the
/// ChainLock hex fields cannot be decoded.
pub async fn refresh_once(
  live_state: &LiveState,
  rpc: &dyn RpcSource,
  start_block: u32,
  stream_hub: Option<&StreamHub>,
) -> Result<(), DaemonError> {
  let chainlock = rpc.get_best_chainlock().await?;
  if chainlock.height < start_block {
    return Ok(());
  }

  let decode = |what: &str, text: &str| {
    hex::decode(text).map_err(|e| DaemonError::RestSource {
      message: format!("decode chainlock {what} for {}: {e}", chainlock.blockhash),
      kind: RestErrorKind::Other,
    })
  };
  let block_hash = decode("block hash", &chainlock.blockhash)?;
  let signature = decode("signature", &chainlock.signature)?;
  // A node before 22.1 does not hand out the message. The snapshot then
  // holds none, so that a reader can tell what the node said.
  let raw_chainlock = match &chainlock.hex {
    Some(message) => decode("hex", message)?,
    None => Vec::new(),
  };
  // The stream carries the message either way: it is the three parts the
  // node did give, in the order the network sends them.
  let message_hex = match chainlock.hex {
    Some(message) => message,
    None => hex::encode(chainlock_message(chainlock.height, &block_hash, &signature)),
  };

  live_state.set_chainlock(ChainLockSnapshot {
    block_hash,
    block_height: Some(chainlock.height as i32),
    core_height: Some(chainlock.height as i32),
    signature,
    raw_chainlock,
    seen_at: now_epoch_secs(),
  });
  if let Some(stream_hub) = stream_hub {
    stream_hub.publish(LiveEvent::chainlock(
      chainlock.blockhash,
      Some(chainlock.height as i32),
      message_hex,
    ));
  }
  Ok(())
}

/// A ChainLock message as it travels the network: the height, the block
/// hash as blocks store it, and the signature. `block_hash` is given in
/// display order, as the node prints it.
fn chainlock_message(height: u32, block_hash: &[u8], signature: &[u8]) -> Vec<u8> {
  let mut message = Vec::with_capacity(4 + block_hash.len() + signature.len());
  message.extend_from_slice(&height.to_le_bytes());
  message.extend(block_hash.iter().rev());
  message.extend_from_slice(signature);
  message
}

/// Periodically refresh ChainLock state until shutdown.
pub async fn refresh_loop(
  live_state: Arc<LiveState>,
  rpc: Arc<dyn RpcSource>,
  lifecycle: Arc<Lifecycle>,
  refresh_secs: u64,
  start_block: u32,
  stream_hub: Option<Arc<StreamHub>>,
) {
  while lifecycle.running() {
    if let Err(err) = refresh_once(
      &live_state,
      rpc.as_ref(),
      start_block,
      stream_hub.as_deref(),
    )
    .await
    {
      warn::warn_every(
        "live_chainlock_refresh_failed",
        std::time::Duration::from_secs(API_REFRESH_WARN_INTERVAL_SECS),
        |suppressed| {
          tracing::warn!(suppressed, "chainlock refresh failed: {err}");
        },
      );
    }
    lifecycle
      .sleep(std::time::Duration::from_secs(refresh_secs))
      .await;
  }
}

fn now_epoch_secs() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs() as i64
}
