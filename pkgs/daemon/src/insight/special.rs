//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The objects a special transaction carries in Insight's JSON.
//!
//! The node describes the payload of a special transaction in its verbose
//! transaction JSON, one object per type. Insight copies seven of them into
//! its own answer: `proRegTx`, `proUpServTx`, `proUpRegTx`, `proUpRevTx`,
//! `cbTx`, `qcTx` and `mnhfTx`. The node also describes asset locks and
//! unlocks and the three transaction types of shared masternodes; Insight
//! copies none of those, so such a transaction shows its type and raw
//! payload and nothing more.
//!
//! The objects are built here from the decoded payload, member by member in
//! the node's order. Hashes are printed as the node prints them, last byte
//! first; BLS keys and signatures as the bytes of the payload, which is what
//! the node's printing of a valid one comes to in either scheme.

use dash_primitives::{
  CoinbaseCommitment, CollateralShare, FinalCommitment, MnHardFork, MnType, NIEntry, NIPurpose,
  NITrait, NetInfo, PayoutShare, ProRegTx, ProTxVersion, ProUpRegTx, ProUpRevTx, ProUpServTx,
  ServiceV2, SpecialPayload,
};
use dash_types::Numeric;
use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};

use super::node::NodeVersion;
use super::num::{node_double, JsNum};
use crate::utils::{self, HashEndian};

/// A JSON value whose object members keep the order they were added in.
///
/// Numbers are doubles printed the JavaScript way, because every number here
/// went through Insight's JSON parser on the way out.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Json {
  Number(f64),
  Text(String),
  List(Vec<Json>),
  Object(Members),
}

impl Serialize for Json {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    match self {
      Self::Number(number) => JsNum(*number).serialize(serializer),
      Self::Text(text) => serializer.serialize_str(text),
      Self::List(items) => serializer.collect_seq(items),
      Self::Object(members) => {
        let mut map = serializer.serialize_map(Some(members.0.len()))?;
        for (name, value) in &members.0 {
          map.serialize_entry(name, value)?;
        }
        map.end()
      }
    }
  }
}

/// The members of a JSON object, in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Members(Vec<(&'static str, Json)>);

impl Members {
  fn number(&mut self, name: &'static str, value: impl Into<f64>) {
    self.0.push((name, Json::Number(value.into())));
  }

  fn text(&mut self, name: &'static str, value: impl Into<String>) {
    self.0.push((name, Json::Text(value.into())));
  }

  fn put(&mut self, name: &'static str, value: Json) {
    self.0.push((name, value));
  }

  /// A hash as the node prints one: hexadecimal, last byte first.
  fn hash(&mut self, name: &'static str, bytes: &[u8]) {
    self.text(name, utils::view_hex(bytes, HashEndian::Ser));
  }

  /// Bytes the node prints in the order they are stored.
  fn bytes(&mut self, name: &'static str, bytes: &[u8]) {
    self.text(name, hex::encode(bytes));
  }
}

/// The objects of one transaction, under the names Insight gives them and in
/// the order it adds them. A transaction has at most one.
#[derive(Debug, Default, PartialEq, Serialize)]
pub(super) struct Objects {
  #[serde(rename = "proRegTx", skip_serializing_if = "Option::is_none")]
  pro_reg_tx: Option<Json>,
  #[serde(rename = "proUpServTx", skip_serializing_if = "Option::is_none")]
  pro_up_serv_tx: Option<Json>,
  #[serde(rename = "proUpRegTx", skip_serializing_if = "Option::is_none")]
  pro_up_reg_tx: Option<Json>,
  #[serde(rename = "proUpRevTx", skip_serializing_if = "Option::is_none")]
  pro_up_rev_tx: Option<Json>,
  #[serde(rename = "cbTx", skip_serializing_if = "Option::is_none")]
  cb_tx: Option<Json>,
  #[serde(rename = "qcTx", skip_serializing_if = "Option::is_none")]
  qc_tx: Option<Json>,
  #[serde(rename = "mnhfTx", skip_serializing_if = "Option::is_none")]
  mnhf_tx: Option<Json>,
}

/// The address versions of the chain, for the addresses inside a payload.
#[derive(Debug, Clone, Copy)]
pub(super) struct AddressVersions {
  pub(super) p2pkh: u8,
  pub(super) p2sh: u8,
}

impl AddressVersions {
  /// The address a script pays to, where the node finds one.
  fn of_script(self, script: &[u8]) -> Option<String> {
    crate::tx::script_address(script, self.p2pkh, self.p2sh)
  }
}

/// What Insight copies for `payload` from the JSON of a node of version
/// `node`: one object for seven of the payload types, nothing for the rest.
pub(super) fn objects(
  payload: &SpecialPayload,
  node: NodeVersion,
  versions: AddressVersions,
) -> Objects {
  let mut objects = Objects::default();
  match payload {
    SpecialPayload::ProviderRegister(p) => {
      objects.pro_reg_tx = Some(pro_reg_tx(p, node, versions));
    }
    SpecialPayload::ProviderUpdateService(p) => {
      objects.pro_up_serv_tx = Some(pro_up_serv_tx(p, node, versions));
    }
    SpecialPayload::ProviderUpdateRegistrar(p) => {
      objects.pro_up_reg_tx = Some(pro_up_reg_tx(p, versions));
    }
    SpecialPayload::ProviderUpdateRevoke(p) => objects.pro_up_rev_tx = Some(pro_up_rev_tx(p)),
    SpecialPayload::CoinbaseCommitment(p) => objects.cb_tx = Some(cb_tx(p)),
    SpecialPayload::QuorumCommitment(p) => objects.qc_tx = Some(qc_tx(p)),
    SpecialPayload::MnhfSignal(p) => objects.mnhf_tx = Some(mnhf_tx(p)),
    SpecialPayload::AssetLock(_)
    | SpecialPayload::AssetUnlock(_)
    | SpecialPayload::ProviderDissolve(_)
    | SpecialPayload::ProviderUpdateShare(_)
    | SpecialPayload::ProviderUpdateSharedRegistrar(_)
    | SpecialPayload::Unknown { .. } => {}
  }
  objects
}

/// An address and port as the node prints them: `1.2.3.4:9999`, and an IPv6
/// address in square brackets.
fn service_text(service: &ServiceV2) -> String {
  service.to_string()
}

/// The one `service` a node up to 23 prints: the payload's service, or the
/// first address for the node's own port of a version 3 payload. A payload
/// without an address prints the unset service, `[::]:0`.
fn legacy_service(net_info: &NetInfo) -> String {
  match net_info {
    NetInfo::Legacy(legacy) => service_text(&ServiceV2::from(legacy.service())),
    NetInfo::Extended(extended) => extended
      .primary()
      .map_or_else(|| "[::]:0".to_owned(), |service| service_text(&service)),
  }
}

/// A one-element list holding a service.
fn service_list(service: &ServiceV2) -> Json {
  Json::List(vec![Json::Text(service_text(service))])
}

/// `addresses`: the network addresses of a masternode by purpose.
///
/// A payload from version 3 stores them that way and they are printed as
/// stored. An older payload has one service, printed as the node's own
/// address; for an Evo node the two Platform ports it carries are printed
/// as addresses on the same host, HTTPS first.
fn addresses(
  net_info: &NetInfo,
  mn_type: MnType,
  platform_http_port: Option<u16>,
  platform_p2p_port: Option<u16>,
) -> Json {
  let mut members = Members::default();
  match net_info {
    NetInfo::Extended(extended) => {
      for (purpose, entries) in extended.groups() {
        let name = match purpose {
          NIPurpose::CoreP2p => "core_p2p",
          NIPurpose::PlatformP2p => "platform_p2p",
          NIPurpose::PlatformHttps => "platform_https",
          // The decoder reads no other purpose.
          NIPurpose::Unknown(_) => continue,
        };
        members.put(
          name,
          Json::List(
            entries
              .iter()
              .map(|entry| Json::Text(entry.to_string()))
              .collect(),
          ),
        );
      }
    }
    NetInfo::Legacy(_) => {
      if let Some(primary) = net_info.primary() {
        members.put("core_p2p", service_list(&primary));
        if mn_type == MnType::Evo {
          let on_port = |port: Option<u16>| {
            service_list(&ServiceV2::new(
              primary.addr().clone(),
              port.unwrap_or_default(),
            ))
          };
          members.put("platform_https", on_port(platform_http_port));
          members.put("platform_p2p", on_port(platform_p2p_port));
        }
      }
    }
  }
  Json::Object(members)
}

/// `payouts`: the owner's payout scripts of a version 3 payload, each with
/// its share of the reward in hundredths of a percent.
fn payouts(shares: &[PayoutShare], versions: AddressVersions) -> Json {
  Json::List(
    shares
      .iter()
      .map(|share| {
        let script = share.script_payout().as_bytes();
        let mut members = Members::default();
        // The node prints an empty address for a script it finds none in;
        // the chain's rules allow no such script here.
        members.text("address", versions.of_script(script).unwrap_or_default());
        members.bytes("script", script);
        members.number("reward", share.reward());
        Json::Object(members)
      })
      .collect(),
  )
}

/// `shares`: the participants of a shared collateral.
fn shares(shares: &[CollateralShare], versions: AddressVersions) -> Json {
  Json::List(
    shares
      .iter()
      .map(|share| {
        let refund = share.script_refund().as_bytes();
        // Rewards go to the refund script when no reward script is given.
        let reward = match share.script_reward().as_bytes() {
          [] => refund,
          script => script,
        };
        let mut members = Members::default();
        members.number("amount", share.amount() as f64);
        members.text(
          "refundAddress",
          versions.of_script(refund).unwrap_or_default(),
        );
        members.bytes("refundScript", refund);
        members.text(
          "rewardAddress",
          versions.of_script(reward).unwrap_or_default(),
        );
        members.bytes("rewardScript", reward);
        members.text(
          "ownerAddress",
          share.key_id_owner().to_base58c(versions.p2pkh),
        );
        Json::Object(members)
      })
      .collect(),
  )
}

/// How a masternode is reached, as the node's release describes it: one
/// `service` up to 23, `addresses` from 23, both on 23.
fn network_members(
  members: &mut Members,
  node: NodeVersion,
  net_info: &NetInfo,
  mn_type: MnType,
  platform_http_port: Option<u16>,
  platform_p2p_port: Option<u16>,
) {
  if node.prints_service_and_ports() {
    members.text("service", legacy_service(net_info));
  }
  if node.lists_addresses_by_purpose() {
    members.put(
      "addresses",
      addresses(net_info, mn_type, platform_http_port, platform_p2p_port),
    );
  }
}

/// One of an Evo node's two Platform ports as a node up to 23 prints it. A
/// payload before version 3 carries the port. A later one has addresses in
/// its place: the port is that of the first address of the purpose, and `-1`
/// when the payload names no address at all.
fn platform_port(net_info: &NetInfo, purpose: NIPurpose, carried: Option<u16>) -> f64 {
  match net_info {
    NetInfo::Legacy(_) => f64::from(carried.unwrap_or_default()),
    NetInfo::Extended(extended) => extended
      .entries(Some(purpose))
      .next()
      .map_or(-1.0, |entry| match entry {
        NIEntry::Service(service) => f64::from(service.port()),
        NIEntry::Domain { port, .. } => f64::from(port),
        NIEntry::Invalid => 0.0,
      }),
  }
}

/// `platformNodeID` and, on a node up to 23, the two Platform ports.
fn platform_members(
  members: &mut Members,
  node: NodeVersion,
  net_info: &NetInfo,
  node_id: Option<&[u8]>,
  p2p_port: Option<u16>,
  http_port: Option<u16>,
) {
  members.hash("platformNodeID", node_id.unwrap_or(&[0; 20]));
  if node.prints_service_and_ports() {
    members.number(
      "platformP2PPort",
      platform_port(net_info, NIPurpose::PlatformP2p, p2p_port),
    );
    members.number(
      "platformHTTPPort",
      platform_port(net_info, NIPurpose::PlatformHttps, http_port),
    );
  }
}

fn pro_reg_tx(p: &ProRegTx, node: NodeVersion, versions: AddressVersions) -> Json {
  let shared = !p.shares().is_empty();
  let mut members = Members::default();
  members.number("version", p.version().to_base());
  members.number("type", p.mn_type().to_base());
  members.hash("collateralHash", p.collateral_hash().as_bytes());
  members.number("collateralIndex", p.collateral_index());
  network_members(
    &mut members,
    node,
    p.net_info(),
    p.mn_type(),
    p.platform_http_port(),
    p.platform_p2p_port(),
  );
  // A shared collateral has an owner per share and none of its own.
  if !shared {
    members.text("ownerAddress", p.key_id_owner().to_base58c(versions.p2pkh));
  }
  members.text(
    "votingAddress",
    p.key_id_voting().to_base58c(versions.p2pkh),
  );
  if shared {
    members.put("shares", self::shares(p.shares(), versions));
    members.number("earlyPeriodBlocks", p.early_period_blocks());
    members.number("earlyPenalty", p.early_penalty() as f64);
  } else if p.version() >= ProTxVersion::CoreV24 {
    members.put("payouts", payouts(p.payouts(), versions));
  } else if let Some(address) = versions.of_script(p.script_payout().as_bytes()) {
    members.text("payoutAddress", address);
  }
  members.bytes("pubKeyOperator", p.pub_key_operator().as_bytes().as_bytes());
  // A percentage, which the node prints as a double with sixteen digits.
  members.number(
    "operatorReward",
    node_double(f64::from(p.operator_reward()) / 100.0),
  );
  if p.mn_type() == MnType::Evo {
    let node_id = p.platform_node_id();
    platform_members(
      &mut members,
      node,
      p.net_info(),
      node_id.as_ref().map(|id| id.as_bytes().as_slice()),
      p.platform_p2p_port(),
      p.platform_http_port(),
    );
  }
  members.hash("inputsHash", p.inputs_hash().as_bytes());
  Json::Object(members)
}

fn pro_up_serv_tx(p: &ProUpServTx, node: NodeVersion, versions: AddressVersions) -> Json {
  let mut members = Members::default();
  members.number("version", p.version().to_base());
  members.number("type", p.mn_type().to_base());
  members.hash("proTxHash", p.pro_tx_hash().as_bytes());
  network_members(
    &mut members,
    node,
    p.net_info(),
    p.mn_type(),
    p.platform_http_port(),
    p.platform_p2p_port(),
  );
  if let Some(address) = versions.of_script(p.script_operator_payout().as_bytes()) {
    members.text("operatorPayoutAddress", address);
  }
  if p.mn_type() == MnType::Evo {
    let node_id = p.platform_node_id();
    platform_members(
      &mut members,
      node,
      p.net_info(),
      node_id.as_ref().map(|id| id.as_bytes().as_slice()),
      p.platform_p2p_port(),
      p.platform_http_port(),
    );
  }
  members.hash("inputsHash", p.inputs_hash().as_bytes());
  Json::Object(members)
}

fn pro_up_reg_tx(p: &ProUpRegTx, versions: AddressVersions) -> Json {
  let mut members = Members::default();
  members.number("version", p.version().to_base());
  members.hash("proTxHash", p.pro_tx_hash().as_bytes());
  members.text(
    "votingAddress",
    p.key_id_voting().to_base58c(versions.p2pkh),
  );
  if p.version() >= ProTxVersion::CoreV24 {
    members.put("payouts", payouts(p.payouts(), versions));
  } else if let Some(address) = versions.of_script(p.script_payout().as_bytes()) {
    members.text("payoutAddress", address);
  }
  members.bytes("pubKeyOperator", p.pub_key_operator().as_bytes().as_bytes());
  members.hash("inputsHash", p.inputs_hash().as_bytes());
  Json::Object(members)
}

fn pro_up_rev_tx(p: &ProUpRevTx) -> Json {
  let mut members = Members::default();
  members.number("version", p.version().to_base());
  members.hash("proTxHash", p.pro_tx_hash().as_bytes());
  members.number("reason", p.reason().to_base());
  members.hash("inputsHash", p.inputs_hash().as_bytes());
  Json::Object(members)
}

/// `cbTx`. Each payload version adds members to those of the version before
/// it, and the payload holds exactly the members of its version.
fn cb_tx(p: &CoinbaseCommitment) -> Json {
  let mut members = Members::default();
  members.number("version", p.version().to_base());
  members.number("height", p.height().to_u32());
  members.hash("merkleRootMNList", p.merkle_root_mn_list().as_bytes());
  if let Some(root) = p.merkle_root_quorums() {
    members.hash("merkleRootQuorums", root.as_bytes());
  }
  if let Some(diff) = p.best_cl_height_diff() {
    members.number("bestCLHeightDiff", diff as f64);
  }
  if let Some(signature) = p.best_cl_signature() {
    members.bytes("bestCLSignature", signature.as_bytes());
  }
  if let Some(balance) = p.credit_pool_balance() {
    // The node prints coins with eight decimals; Insight reads them as a
    // double.
    members.put("creditPoolBalance", Json::Number(JsNum::coins(balance).0));
  }
  if let Some(root) = p.merkle_root_asset_unlocks() {
    members.hash("merkleRootAssetUnlocks", root.as_bytes());
  }
  Json::Object(members)
}

fn qc_tx(p: &FinalCommitment) -> Json {
  let commitment = p.commitment();
  let mut inner = Members::default();
  inner.number("version", commitment.version());
  inner.number("llmqType", commitment.llmq_type().to_base());
  inner.hash("quorumHash", commitment.quorum_hash().as_bytes());
  // The node keeps an index for every commitment; one that carries none has
  // index zero.
  inner.number("quorumIndex", commitment.quorum_index().unwrap_or(0));
  inner.number("signersCount", commitment.signers().count_ones() as f64);
  inner.bytes("signers", commitment.signers().data());
  inner.number(
    "validMembersCount",
    commitment.valid_members().count_ones() as f64,
  );
  inner.bytes("validMembers", commitment.valid_members().data());
  inner.bytes("quorumPublicKey", commitment.quorum_public_key().as_bytes());
  inner.hash("quorumVvecHash", commitment.quorum_vvec_hash().as_bytes());
  inner.bytes("quorumSig", commitment.quorum_sig().as_bytes());
  inner.bytes("membersSig", commitment.members_sig().as_bytes());

  let mut members = Members::default();
  members.number("version", p.version());
  members.number("height", p.height().to_u32());
  members.put("commitment", Json::Object(inner));
  Json::Object(members)
}

fn mnhf_tx(p: &MnHardFork) -> Json {
  let mut signal = Members::default();
  signal.number("versionBit", p.version_bit());
  signal.hash("quorumHash", p.quorum_hash().as_bytes());
  signal.bytes("sig", p.sig().as_bytes());

  let mut members = Members::default();
  members.number("version", p.version());
  members.put("signal", Json::Object(signal));
  Json::Object(members)
}

#[cfg(test)]
mod tests {
  use dash_primitives::{SpecialPayload, TxType};
  use dash_types::Numeric as _;

  use super::super::node::NodeVersion;
  use super::{objects, AddressVersions};

  const MAINNET: AddressVersions = AddressVersions {
    p2pkh: 76,
    p2sh: 16,
  };
  const TESTNET: AddressVersions = AddressVersions {
    p2pkh: 140,
    p2sh: 19,
  };

  fn printed(kind: u16, payload_hex: &str, node: NodeVersion, versions: AddressVersions) -> String {
    let bytes = hex::decode(payload_hex).expect("payload hex");
    let mut cursor = bytes.as_slice();
    let payload = SpecialPayload::decode(TxType::from_base(kind), &mut cursor).expect("payload");
    assert!(cursor.is_empty());
    serde_json::to_string(&objects(&payload, node, versions)).expect("json")
  }

  // A service update of a mainnet masternode, and what the node of another
  // block explorer said about it on 2026-12-08, when mainnet ran 22: one
  // `service`, no `addresses`. Not an answer of Insight; it is the one
  // recording there is of how a node before 23 describes this payload.
  const MAINNET_SERVICE_UPDATE: &str = "020000007893f24eaad4cfee024e06d7bbdddb163153c98f9ff19eeb34f620bdd2f2a81500000000000000000000ffff994451da270f0090a2abef5fb71ad197357d9403971da7fc8c7a9f76b6111f5b2c244a3c21161b802fc2b2d1f28bb6e7ebdb12c3ee14198fa53cbb850b09f4732f02df1afa45627b5950a567564a87b93f76f18d19949310a085fa2940e519b1d568a1882bccea95cc91ec5e7f4de3e229b89b0701122838e337ddce74b57d0cf21c60cf19884f";

  #[test]
  fn a_node_before_23_prints_one_service() {
    assert_eq!(
      printed(2, MAINNET_SERVICE_UPDATE, NodeVersion::V22_0, MAINNET),
      r#"{"proUpServTx":{"version":2,"type":0,"proTxHash":"15a8f2d2bd20f634eb9ef19f8fc9533116dbddbbd7064e02eecfd4aa4ef29378","service":"153.68.81.218:9999","inputsHash":"1b16213c4a242c5b1f11b6769f7a8cfca71d9703947d3597d11ab75fefaba290"}}"#
    );
  }

  #[test]
  fn the_same_payload_on_a_later_node_lists_addresses() {
    // From the node's sources; the form is the one recorded on testnet.
    assert_eq!(
      printed(2, MAINNET_SERVICE_UPDATE, NodeVersion::V24_0, MAINNET),
      r#"{"proUpServTx":{"version":2,"type":0,"proTxHash":"15a8f2d2bd20f634eb9ef19f8fc9533116dbddbbd7064e02eecfd4aa4ef29378","addresses":{"core_p2p":["153.68.81.218:9999"]},"inputsHash":"1b16213c4a242c5b1f11b6769f7a8cfca71d9703947d3597d11ab75fefaba290"}}"#
    );
  }

  // The payload of testnet's Evo registration 1ba9b400…, whose answer from
  // a 24 node is among the recorded transactions.
  const TESTNET_EVO_REGISTRATION: &str = "02000100000000000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000ffff58162c0b08aef74034f58c080be74bec51165c5ffe60ed1a615fb006ed30975f322c830001d1b3c2e2f14a4ef35445431356f1c5b93c2eedd9c7ea24c4429d27d45f2fd701733ffd655496375e263814e1d54fc3297fe893dfb5a9c1a9eb00001976a9146443411c39e405d2520567d4f6b041c5c550086288ac77ef1622bb3264e054f6489d21784e6c4755f4cdac8a5d87dbc72f95104f9e22a5ec5f2f26d07486a5344dc4a741f5a1b0d9dbf22559265900";

  #[test]
  fn an_evo_registration_before_23_prints_its_platform_ports() {
    // From the node's sources at 22: no answer of such a node was recorded
    // for a registration.
    assert_eq!(
      printed(1, TESTNET_EVO_REGISTRATION, NodeVersion::V22_0, TESTNET),
      r#"{"proRegTx":{"version":2,"type":1,"collateralHash":"0000000000000000000000000000000000000000000000000000000000000000","collateralIndex":1,"service":"88.22.44.11:2222","ownerAddress":"yirnfkrE3ezKZu9MVa4EcMZj3njZJJZ6oj","votingAddress":"ya1iXzpkKThYimq3hEFiKFbNV3KDDANZeg","payoutAddress":"yVTazJKGeimYNzQA1Hr4qnSGFJy2DbAyka","pubKeyOperator":"b006ed30975f322c830001d1b3c2e2f14a4ef35445431356f1c5b93c2eedd9c7ea24c4429d27d45f2fd701733ffd6554","operatorReward":0,"platformNodeID":"f2dbd9b0a1f541a7c44d34a58674d0262f5feca5","platformP2PPort":22821,"platformHTTPPort":22822,"inputsHash":"229e4f10952fc7db875d8aaccdf455476c4e78219d48f654e06432bb2216ef77"}}"#
    );
  }

  #[test]
  fn a_23_node_prints_the_addresses_both_ways() {
    // From the node's release notes for 23.0 and its sources at 24, where
    // the same members sit behind a switch: `addresses` is new, `service`
    // and the two ports are still printed. Not recorded.
    let node = NodeVersion::V23_0;
    assert_eq!(
      printed(2, MAINNET_SERVICE_UPDATE, node, MAINNET),
      r#"{"proUpServTx":{"version":2,"type":0,"proTxHash":"15a8f2d2bd20f634eb9ef19f8fc9533116dbddbbd7064e02eecfd4aa4ef29378","service":"153.68.81.218:9999","addresses":{"core_p2p":["153.68.81.218:9999"]},"inputsHash":"1b16213c4a242c5b1f11b6769f7a8cfca71d9703947d3597d11ab75fefaba290"}}"#
    );
    let registration = printed(1, TESTNET_EVO_REGISTRATION, node, TESTNET);
    assert!(
      registration.contains(r#""collateralIndex":1,"service":"88.22.44.11:2222","addresses":{"core_p2p":["88.22.44.11:2222"],"platform_https":["88.22.44.11:22822"],"platform_p2p":["88.22.44.11:22821"]},"ownerAddress":"#),
      "{registration}"
    );
    assert!(
      registration.contains(r#""platformNodeID":"f2dbd9b0a1f541a7c44d34a58674d0262f5feca5","platformP2PPort":22821,"platformHTTPPort":22822,"inputsHash":"#),
      "{registration}"
    );
  }

  #[test]
  fn payloads_insight_copies_nothing_of_have_no_object() {
    // An asset lock of testnet (fc7173cf…).
    let lock = "010140420f00000000001976a914cb0d1715e513315727dce8a06012bfa6bf409ec388ac";
    assert_eq!(printed(8, lock, NodeVersion::V24_0, TESTNET), "{}");
  }
}
