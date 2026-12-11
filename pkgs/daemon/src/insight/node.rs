//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! What the compatibility layer needs to know about the node beside the
//! daemon and about the chain the index holds.
//!
//! Insight passes much of the node's own JSON and many of its error texts
//! on as they are, and both changed between releases of the node. An answer
//! is right when it is what the node beside the daemon would have made
//! Insight say, so the places that differ ask here which release that is.
//!
//! Two releases were compared with a live Insight: 22.0 on mainnet and 24.0
//! on testnet. No answer of a 23 node was recorded. How it describes a
//! masternode's addresses is in its release notes. Where it stands on the
//! other differences is not known: it is counted with 24 for them, which is
//! a guess, and of no consequence while the public chains go from 22
//! straight to 24.

use hyphen_db::HyDbHeight;

use super::{db_err, InsightError};
use crate::rest::AppState;
use crate::utils::{self, HashEndian};

/// The node's error code for a parameter of the wrong JSON type, as a node
/// before 23 reports it, and for whatever else its JSON library refuses.
const RPC_MISC_ERROR: i32 = -1;
/// The node's error code for a parameter of the wrong JSON type, from 23.
const RPC_TYPE_ERROR: i32 = -3;

/// The node's version as it reports it: 22.0.0 is `220000`, 24.0.1 is
/// `240001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct NodeVersion(u64);

impl NodeVersion {
  /// The first release of the 23 line.
  const V23: u64 = 230_000;
  /// The first release of the 24 line.
  const V24: u64 = 240_000;
  /// The newest release an Insight was compared on. It stands in while the
  /// node's version has not been read, so that an answer given in that time
  /// is the one that stays right as nodes are upgraded.
  const NEWEST: Self = Self(240_000);

  /// The version of the node beside the daemon, from the network
  /// information the live refresh keeps.
  pub(super) fn of(state: &AppState) -> Self {
    state
      .live_state
      .network()
      .and_then(|snapshot| snapshot.payload["networkInfo"]["version"].as_u64())
      .map_or(Self::NEWEST, Self)
  }

  /// Whether the node checks the JSON type of every argument before it runs
  /// a call, and reports all mismatches in one message with code `-3`. A
  /// node before that runs the call, which fails at the first argument it
  /// reads, with code `-1`.
  pub(super) fn checks_argument_types(self) -> bool {
    self.0 >= Self::V23
  }

  /// The node's refusal of a call some of whose numbers arrived as JSON
  /// `null`, which is what Insight's client sends for a number it could not
  /// read. `arguments` are the position and the node's name of each such
  /// argument, in order; there is at least one.
  pub(super) fn refuses_null_numbers(self, arguments: &[(u8, &str)]) -> InsightError {
    if !self.checks_argument_types() {
      // The call fails at the first of them it reads.
      return InsightError::coded(RPC_MISC_ERROR, "JSON value is not an integer as expected");
    }
    // One line per argument, printed as the node's JSON library prints an
    // object with an indent of four.
    let lines: Vec<String> = arguments
      .iter()
      .map(|(position, name)| {
        format!(
          "    \"Position {position} ({name})\": \"JSON value of type null is not of expected type number\""
        )
      })
      .collect();
    InsightError::coded(
      RPC_TYPE_ERROR,
      format!("Wrong type passed:\n{{\n{}\n}}", lines.join(",\n")),
    )
  }

  /// Whether the node describes a masternode's network addresses as
  /// `addresses`, by purpose. The node's release notes introduce the member
  /// in 23.0.
  pub(super) fn lists_addresses_by_purpose(self) -> bool {
    self.0 >= Self::V23
  }

  /// Whether the node prints a masternode's one `service` and, for an Evo
  /// node, its two Platform ports. The release notes call them deprecated
  /// from 23.0 and still printed there, and hidden from 24.0 unless the node
  /// is started with a switch for them, which the daemon cannot see.
  pub(super) fn prints_service_and_ports(self) -> bool {
    self.0 < Self::V24
  }

  /// Whether the node's JSON library names both types when a value is not
  /// of the type it was asked for ("JSON value of type null is not of
  /// expected type number").
  pub(super) fn names_both_json_types(self) -> bool {
    self.0 >= Self::V23
  }

  /// Whether the node refuses hexadecimal text that is not hexadecimal all
  /// the way. A node before that used the part it could read.
  pub(super) fn refuses_broken_hex(self) -> bool {
    self.0 >= Self::V23
  }
}

#[cfg(test)]
impl NodeVersion {
  /// The node behind the mainnet recordings.
  pub(super) const V22_0: Self = Self(220_000);
  /// A release between the two that were recorded.
  pub(super) const V23_0: Self = Self(230_000);
  /// The node behind the testnet recordings.
  pub(super) const V24_0: Self = Self(240_000);
}

/// The public chains whose parameters the layer carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Chain {
  Mainnet,
  Testnet,
}

impl Chain {
  /// The hash of the chain's first block, as displayed.
  const fn genesis(self) -> &'static str {
    match self {
      Self::Mainnet => "00000ffd590b1485b3caadc19b22e6379c733355108f107a430458cdf3407ab6",
      Self::Testnet => "00000bafbc94add76cb75e2ec92894837288a481e5c005f6563d91623bf8bc2c",
    }
  }

  /// The version byte of the chain's pay-to-pubkey-hash addresses.
  const fn p2pkh_version(self) -> u8 {
    match self {
      Self::Mainnet => 76,
      Self::Testnet => 140,
    }
  }
}

/// The chain the index holds, told by its first block.
///
/// The address version alone does not say: testnet, every devnet and a
/// regtest chain share one, and it is a setting somebody types. So the first
/// block decides, and the configured address version has to agree with it.
/// `None` for any other chain, for an index without its first block, and for
/// a configuration that contradicts the chain.
///
/// # Errors
///
/// `503` on a storage failure.
pub(super) async fn chain(state: &AppState) -> Result<Option<Chain>, InsightError> {
  let first = state
    .hydb()?
    .blocks()
    .hash_for_height(HyDbHeight::new(0))
    .await
    .map_err(|e| db_err(e, "insight first block"))?;
  let Some(first) = first else {
    return Ok(None);
  };
  let first = utils::view_hex(first.as_bytes(), HashEndian::Ser);
  Ok(
    [Chain::Mainnet, Chain::Testnet]
      .into_iter()
      .find(|chain| chain.genesis() == first && chain.p2pkh_version() == state.p2pkh_version),
  )
}

#[cfg(test)]
pub(super) mod tests {
  use serde_json::json;

  use super::super::block::tests::{block_row, GENESIS_HASH};
  use super::{chain, Chain, NodeVersion};
  use crate::live::state::NetworkSnapshot;
  use crate::rest::hydb_fake::MemDb;
  use crate::rest::AppState;

  pub(crate) const TESTNET_GENESIS_HASH: &str =
    "00000bafbc94add76cb75e2ec92894837288a481e5c005f6563d91623bf8bc2c";
  const NO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

  /// Tell `state` that the node beside it reported `version`.
  pub(crate) fn set_node_version(state: &AppState, version: u64) {
    state.live_state.set_network(NetworkSnapshot {
      payload: json!({ "networkInfo": { "version": version } }),
      updated_at: 0,
    });
  }

  /// A database that holds the first block of mainnet.
  pub(crate) fn mainnet_db() -> MemDb {
    MemDb::new().with_block(block_row(0, GENESIS_HASH, NO_HASH, 0x1e0f_fff0))
  }

  /// A database that holds the first block of testnet.
  pub(crate) fn testnet_db() -> MemDb {
    MemDb::new().with_block(block_row(0, TESTNET_GENESIS_HASH, NO_HASH, 0x1e0f_fff0))
  }

  /// A state configured for testnet's addresses.
  pub(crate) fn testnet_state() -> AppState {
    let mut state = crate::tests::app_state();
    state.p2pkh_version = 140;
    state.p2sh_version = 19;
    state
  }

  #[test]
  fn the_node_version_comes_from_the_network_snapshot() {
    let state = crate::tests::app_state();
    // Not read yet: the newest release that was compared.
    assert_eq!(NodeVersion::of(&state), NodeVersion::V24_0);
    assert!(NodeVersion::of(&state).checks_argument_types());

    set_node_version(&state, 220_000);
    let version = NodeVersion::of(&state);
    assert_eq!(version, NodeVersion::V22_0);
    assert!(!version.checks_argument_types());
    assert!(!version.lists_addresses_by_purpose());
    assert!(version.prints_service_and_ports());
    assert!(!version.names_both_json_types());
    assert!(!version.refuses_broken_hex());

    // 22.1 is still the 22 line.
    set_node_version(&state, 220_100);
    assert!(!NodeVersion::of(&state).checks_argument_types());

    // 23 prints a masternode's addresses both ways.
    set_node_version(&state, 230_100);
    let version = NodeVersion::of(&state);
    assert!(version.lists_addresses_by_purpose());
    assert!(version.prints_service_and_ports());

    set_node_version(&state, 240_001);
    let version = NodeVersion::of(&state);
    assert!(version.checks_argument_types());
    assert!(version.lists_addresses_by_purpose());
    assert!(!version.prints_service_and_ports());
    assert!(version.names_both_json_types());
    assert!(version.refuses_broken_hex());
  }

  #[tokio::test]
  async fn the_chain_is_told_by_its_first_block() {
    let mut state = crate::tests::app_state();
    // No first block in the index.
    assert_eq!(chain(&state).await.expect("chain"), None);

    state.hydb = mainnet_db().into_hydb();
    assert_eq!(chain(&state).await.expect("chain"), Some(Chain::Mainnet));

    let mut state = testnet_state();
    state.hydb = testnet_db().into_hydb();
    assert_eq!(chain(&state).await.expect("chain"), Some(Chain::Testnet));

    // A devnet has testnet's addresses and a first block of its own.
    state.hydb = MemDb::new()
      .with_block(block_row(0, &"11".repeat(32), NO_HASH, 0x207f_ffff))
      .into_hydb();
    assert_eq!(chain(&state).await.expect("chain"), None);
  }

  #[tokio::test]
  async fn a_configuration_that_contradicts_the_chain_names_no_chain() {
    // Testnet's blocks under mainnet's address version, and the reverse.
    let mut state = crate::tests::app_state();
    state.hydb = testnet_db().into_hydb();
    assert_eq!(chain(&state).await.expect("chain"), None);

    let mut state = testnet_state();
    state.hydb = mainnet_db().into_hydb();
    assert_eq!(chain(&state).await.expect("chain"), None);
  }
}
