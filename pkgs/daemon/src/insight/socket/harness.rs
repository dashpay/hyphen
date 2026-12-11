//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! A server for the test with the real client.
//!
//! The protocol tests in this module's siblings check frames. Whether an
//! unmodified `socket.io-client` 2.x connects, stays connected and hears the
//! events is checked by running one: `contrib/js/insight-socket-test.js`
//! against the test below, which serves the daemon's whole router on a port
//! and stands in for the node by replaying the transactions recorded from
//! the live service.
//!
//! The test is ignored in a normal run. Start it with
//! `cargo test -p hyphend serve_for_a_real_client -- --ignored --nocapture`.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;

use super::announce::tests::{recorded, MAINNET};
use super::{fanout_loop, Feed, SocketHub};
use crate::api_metrics::ApiServerMetrics;
use crate::insight::block::tests::{
  block_row, ser_hash, GENESIS_HASH, TIP_BITS, TIP_HASH, TIP_HEIGHT,
};
use crate::lifecycle::Lifecycle;
use crate::rest::hydb_fake::MemDb;
use crate::sources::{SequenceEvent, ZmqEvent};

/// The blocks the stand-in announces, by the byte their hash repeats. The
/// index holds them all, so none is held back.
const BLOCKS: [u8; 3] = [0x11, 0x22, 0x33];

fn number(name: &str, default: u64) -> u64 {
  std::env::var(name)
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(default)
}

#[tokio::test]
#[ignore = "serves a port for contrib/js/insight-socket-test.js"]
async fn serve_for_a_real_client() {
  let port = u16::try_from(number("SIO_HARNESS_PORT", 3999)).expect("port");
  let seconds = number("SIO_HARNESS_SECONDS", 90);
  let pause = Duration::from_millis(number("SIO_HARNESS_PAUSE_MS", 3000));

  let mut db = MemDb::new()
    .with_block(block_row(TIP_HEIGHT, TIP_HASH, GENESIS_HASH, TIP_BITS))
    .with_tip(TIP_HEIGHT, ser_hash(TIP_HASH));
  for (offset, byte) in BLOCKS.iter().enumerate() {
    let hash = hex::encode([*byte; 32]);
    db = db.with_block(block_row(1 + offset as u32, &hash, GENESIS_HASH, TIP_BITS));
  }

  let hub = Arc::new(SocketHub::new(MAINNET));
  let mut state = crate::tests::app_state();
  state.hydb = db.into_hydb();
  state.insight_socket = Some(Arc::clone(&hub));

  let lifecycle = Lifecycle::start();
  let (events, _) = broadcast::channel(1024);
  let feed = tokio::spawn(fanout_loop(
    events.subscribe(),
    Feed {
      hub: Arc::clone(&hub),
      db: state.hydb.clone(),
      live_state: Arc::clone(&state.live_state),
      mempool_enabled: false,
      islock_enabled: true,
    },
    Arc::clone(&lifecycle),
  ));

  // The router as the daemon mounts it, so the test also covers the path.
  let app = crate::rest::router(state, Arc::new(ApiServerMetrics::default()), None);
  let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
    .await
    .expect("bind");
  let mut shutdown = lifecycle.subscribe();
  let server = tokio::spawn(async move {
    axum::serve(listener, app)
      .with_graceful_shutdown(async move {
        let _ = shutdown.changed().await;
      })
      .await
      .expect("serve");
  });
  println!("harness listening on 127.0.0.1:{port} for {seconds}s");

  // The node: one recorded transaction per pause, admitted to the mempool,
  // locked half a pause later when the recording has its lock, and a block
  // after every fourth. It starts when the first client has subscribed, so
  // that a client sees the recording from its beginning.
  let node = async {
    while !hub.has_subscribers() {
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut sequence = 0u32;
    let mut next = || {
      sequence += 1;
      sequence
    };
    for (index, (raw, _, txlock)) in recorded().into_iter().enumerate() {
      tokio::time::sleep(pause / 2).await;
      let txid = crate::consensus::txid(&raw).expect("txid");
      let _ = events.send(ZmqEvent::RawTx {
        tx: raw.clone(),
        sequence: next(),
      });
      let _ = events.send(ZmqEvent::Sequence {
        event: SequenceEvent::TxAdded {
          txid,
          mempool_sequence: index as u64,
        },
        sequence: next(),
      });
      tokio::time::sleep(pause / 2).await;
      if txlock.is_some() {
        let _ = events.send(ZmqEvent::RawTxLock {
          tx: raw,
          sequence: next(),
        });
      }
      if let Some(byte) = BLOCKS.get(index / 4).filter(|_| index % 4 == 3) {
        let _ = events.send(ZmqEvent::Sequence {
          event: SequenceEvent::BlockConnected { hash: [*byte; 32] },
          sequence: next(),
        });
      }
    }
    std::future::pending::<()>().await;
  };
  let _ = tokio::time::timeout(Duration::from_secs(seconds), node).await;

  lifecycle.stop();
  feed.await.expect("feed");
  let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
}
