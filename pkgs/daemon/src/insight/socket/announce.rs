//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! What the socket says about one transaction.
//!
//! Insight reads a transaction with its JavaScript library and builds two
//! things from it: the `tx` payload of the `inv` room, and the list of
//! addresses whose subscribers hear `dashd/addresstxid`. Neither asks the
//! node, so neither knows what an input spends. An input's address is read
//! off the input script, by the library's guess at what kind of spend it is,
//! and this module makes the same guess.

use dash_pkc::ecdsa::EcdsaPublicKey;
use dash_script::{PubKeyHash, ScriptHash};
use dash_types::Hashable;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use crate::insight::asm::is_strict_der_signature;
use crate::insight::num::JsNum;
use crate::utils::{self, HashEndian};

const OP_0: u8 = 0x00;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;
const OP_RETURN: u8 = 0x6a;
const OP_DUP: u8 = 0x76;
const OP_EQUAL: u8 = 0x87;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_HASH160: u8 = 0xa9;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKMULTISIG: u8 = 0xae;

/// The largest data output the library calls standard.
const DATA_OUT_MAX: usize = 80;
/// A sequence number below this marks a replaceable input.
const FINAL_SEQUENCE: u32 = u32::MAX - 1;
/// How many scripts deep a script-hash spend is followed. Each level is a
/// script inside the last push of the one before.
const MAX_NESTING: usize = 8;

/// The version bytes of the network's two address kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AddressVersions {
  pub(crate) p2pkh: u8,
  pub(crate) p2sh: u8,
}

/// What every subscriber may be told about one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Announcement {
  /// The transaction id as it is displayed.
  pub(super) txid: String,
  /// The JSON text of the `tx` payload.
  pub(super) tx: String,
  /// The JSON text of the `txlock` payload: the same with the flag set.
  pub(super) txlock: String,
  /// The addresses of the inputs, then of the outputs, each once.
  pub(super) addresses: Vec<String>,
}

/// One output of the `tx` payload: an object with the address as its only
/// member name and the amount in base units as its value.
#[derive(Debug)]
struct Paid {
  address: String,
  amount: i64,
}

impl Serialize for Paid {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(1))?;
    map.serialize_entry(&self.address, &self.amount)?;
    map.end()
  }
}

#[derive(Debug, Serialize)]
struct Body<'a> {
  txid: &'a str,
  #[serde(rename = "valueOut")]
  value_out: JsNum,
  vout: &'a [Paid],
  #[serde(rename = "isRBF")]
  is_rbf: bool,
  txlock: bool,
}

/// Read a raw transaction as Insight's `transformInvTransaction` and
/// `_getAddressesFromTransaction` do. `None` when the bytes are not a
/// transaction.
pub(super) fn announce(raw: &[u8], versions: AddressVersions) -> Option<Announcement> {
  let tx: dash_primitives::Transaction = crate::consensus::decode(raw).ok()?;
  let txid = utils::view_hex(tx.hash().as_bytes(), HashEndian::Ser);

  let mut addresses: Vec<String> = Vec::new();
  let mut note = |address: String| {
    if !addresses.contains(&address) {
      addresses.push(address);
    }
  };
  let mut is_rbf = false;
  for input in tx.inputs() {
    is_rbf |= input.sequence() < FINAL_SEQUENCE;
    // The library gives a coinbase input no script.
    let coinbase = input.prevout().txid().is_null() && input.prevout().index() == u32::MAX;
    if coinbase {
      continue;
    }
    if let Some(address) = input_address(input.script_sig().as_bytes(), versions) {
      note(address);
    }
  }

  let mut total = 0i64;
  let mut paid = Vec::new();
  for output in tx.outputs() {
    let amount = output.value().to_sat();
    total = total.saturating_add(amount);
    if let Some(address) = output_address(output.script_pubkey().as_bytes(), versions) {
      note(address.clone());
      paid.push(Paid { address, amount });
    }
  }

  let body = |txlock: bool| {
    serde_json::to_string(&Body {
      txid: &txid,
      // The sum of the amounts as one double, divided as JavaScript does.
      value_out: JsNum(total as f64 / 1e8),
      vout: &paid,
      is_rbf,
      txlock,
    })
    .ok()
  };
  Some(Announcement {
    tx: body(false)?,
    txlock: body(true)?,
    txid,
    addresses,
  })
}

/// One element of a script: an opcode, and the bytes it pushes if it is a
/// push. A push that runs past the end of the script holds what was there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chunk<'a> {
  opcode: u8,
  data: Option<&'a [u8]>,
}

/// Split a script as the library's `Script.fromBuffer` does. `None` for what
/// is no script to the library: the length of a `PUSHDATA` is cut off.
fn chunks(script: &[u8]) -> Option<Vec<Chunk<'_>>> {
  let mut out = Vec::new();
  let mut pos = 0usize;
  while pos < script.len() {
    let opcode = script[pos];
    pos += 1;
    let length = match opcode {
      1..OP_PUSHDATA1 => usize::from(opcode),
      OP_PUSHDATA1 => read_length(script, &mut pos, 1)?,
      OP_PUSHDATA2 => read_length(script, &mut pos, 2)?,
      OP_PUSHDATA4 => read_length(script, &mut pos, 4)?,
      _ => {
        out.push(Chunk { opcode, data: None });
        continue;
      }
    };
    let start = pos.min(script.len());
    let end = pos.saturating_add(length).min(script.len());
    out.push(Chunk {
      opcode,
      data: Some(&script[start..end]),
    });
    pos = pos.saturating_add(length);
  }
  Some(out)
}

fn read_length(script: &[u8], pos: &mut usize, width: usize) -> Option<usize> {
  let bytes = script.get(*pos..pos.checked_add(width)?)?;
  *pos += width;
  Some(
    bytes
      .iter()
      .rev()
      .fold(0usize, |total, byte| (total << 8) | usize::from(*byte)),
  )
}

fn hash160(bytes: &[u8]) -> [u8; 20] {
  use bitcoin_hashes::{ripemd160, sha256};
  ripemd160::Hash::hash(&sha256::Hash::hash(bytes).to_byte_array()).to_byte_array()
}

fn key_address(hash: [u8; 20], versions: AddressVersions) -> String {
  PubKeyHash::from(hash).to_base58c(versions.p2pkh)
}

fn script_address(hash: [u8; 20], versions: AddressVersions) -> String {
  ScriptHash::from(hash).to_base58c(versions.p2sh)
}

/// The address an output script pays, for the two scripts that name one.
fn output_address(script: &[u8], versions: AddressVersions) -> Option<String> {
  let chunks = chunks(script)?;
  if is_script_hash_out(script) {
    let hash = <[u8; 20]>::try_from(script.get(2..22)?).ok()?;
    return Some(script_address(hash, versions));
  }
  if is_key_hash_out(&chunks) {
    let hash = <[u8; 20]>::try_from(chunks.get(2)?.data?).ok()?;
    return Some(key_address(hash, versions));
  }
  None
}

/// The address an input script spends from, as far as the script shows it:
/// the hash of the key in a signature-and-key script, else the hash of the
/// last push when that push is itself a script of a known kind.
fn input_address(script: &[u8], versions: AddressVersions) -> Option<String> {
  let chunks = chunks(script)?;
  if is_key_hash_in(&chunks) {
    return Some(key_address(hash160(chunks.get(1)?.data?), versions));
  }
  if is_script_hash_in(&chunks, 0) {
    return Some(script_address(hash160(chunks.last()?.data?), versions));
  }
  None
}

fn is_script_hash_out(script: &[u8]) -> bool {
  matches!(script, [OP_HASH160, 0x14, .., OP_EQUAL] if script.len() == 23)
}

fn is_key_hash_out(chunks: &[Chunk<'_>]) -> bool {
  matches!(
    chunks,
    [dup, hash, Chunk { data: Some(key), .. }, verify, check]
      if dup.opcode == OP_DUP
        && hash.opcode == OP_HASH160
        && key.len() == 20
        && verify.opcode == OP_EQUALVERIFY
        && check.opcode == OP_CHECKSIG
  )
}

/// The lengths and first bytes a public key can have.
fn key_shaped(key: &[u8]) -> bool {
  matches!(
    (key.first(), key.len()),
    (Some(0x04 | 0x06 | 0x07), 65) | (Some(0x02 | 0x03), 33)
  )
}

fn is_key_out(chunks: &[Chunk<'_>]) -> bool {
  matches!(
    chunks,
    [Chunk { data: Some(key), .. }, check]
      if check.opcode == OP_CHECKSIG && key_shaped(key) && EcdsaPublicKey::from_bytes(key).is_ok()
  )
}

fn is_small_int(opcode: u8) -> bool {
  opcode == OP_0 || (OP_1..=OP_16).contains(&opcode)
}

fn is_multisig_out(chunks: &[Chunk<'_>]) -> bool {
  let [first, keys @ .., count, check] = chunks else {
    return false;
  };
  chunks.len() > 3
    && is_small_int(first.opcode)
    && keys.iter().all(|chunk| chunk.data.is_some())
    && is_small_int(count.opcode)
    && check.opcode == OP_CHECKMULTISIG
}

fn is_data_out(chunks: &[Chunk<'_>]) -> bool {
  match chunks {
    [first] => first.opcode == OP_RETURN,
    [first, Chunk {
      data: Some(data), ..
    }] => first.opcode == OP_RETURN && data.len() <= DATA_OUT_MAX,
    _ => false,
  }
}

fn starts_like_a_signature(data: Option<&[u8]>) -> bool {
  data.and_then(<[u8]>::first) == Some(&0x30)
}

fn is_key_in(chunks: &[Chunk<'_>]) -> bool {
  matches!(chunks, [only] if starts_like_a_signature(only.data))
}

fn is_key_hash_in(chunks: &[Chunk<'_>]) -> bool {
  matches!(
    chunks,
    [signature, Chunk { data: Some(key), .. }]
      if starts_like_a_signature(signature.data) && key_shaped(key)
  )
}

fn is_multisig_in(chunks: &[Chunk<'_>]) -> bool {
  let [first, signatures @ ..] = chunks else {
    return false;
  };
  !signatures.is_empty()
    && first.opcode == OP_0
    && signatures
      .iter()
      .all(|chunk| chunk.data.is_some_and(is_strict_der_signature))
}

/// Whether the last push of an input script is a script the library knows,
/// which is how it tells a script-hash spend.
fn is_script_hash_in(chunks: &[Chunk<'_>], depth: usize) -> bool {
  if chunks.len() <= 1 || depth >= MAX_NESTING {
    return false;
  }
  let Some(redeem) = chunks.last().and_then(|chunk| chunk.data) else {
    return false;
  };
  let Some(inner) = self::chunks(redeem) else {
    return false;
  };
  is_key_out(&inner)
    || is_key_hash_out(&inner)
    || is_multisig_out(&inner)
    || is_script_hash_out(redeem)
    || is_data_out(&inner)
    || is_key_in(&inner)
    || is_key_hash_in(&inner)
    || is_multisig_in(&inner)
    || is_script_hash_in(&inner, depth + 1)
}

#[cfg(test)]
pub(super) mod tests {
  use serde_json::Value;

  use super::{announce, chunks, input_address, output_address, AddressVersions, Chunk};

  pub(crate) const MAINNET: AddressVersions = AddressVersions {
    p2pkh: 76,
    p2sh: 16,
  };

  /// Transactions the live service announced on 2026-12-09, each with its
  /// raw bytes and the exact text of the `tx` payload (and `txlock`, when a
  /// lock followed) for the same one.
  ///
  /// The raw bytes are those the service sent on `dashd/rawtransaction`,
  /// except for the three block rewards. Those it sent with the two merkle
  /// roots of the payload byte-reversed, so that they did not hash to the id
  /// it announced in `tx`; the fixture keeps what it sent as `rawAsSent` and
  /// has the transaction as the node published it in `raw`.
  ///
  /// One recording subscribed to six addresses that block rewards had paid
  /// before (`subscribedAddresses`); the reward that paid one of them again
  /// has the text of its `dashd/addresstxid` payload in `addresstxid`.
  pub(crate) const RECORDED: &str = include_str!("../fixtures/mainnet-socket-inv.json");

  /// The recorded transaction that touched a subscribed address: its raw
  /// bytes, the addresses that were subscribed, and the notices sent.
  pub(crate) fn recorded_notice() -> (Vec<u8>, Vec<String>, Vec<String>) {
    let recorded: Value = serde_json::from_str(RECORDED).expect("fixture");
    let texts = |list: &Value| -> Vec<String> {
      list
        .as_array()
        .expect("list")
        .iter()
        .map(|text| text.as_str().expect("text").to_owned())
        .collect()
    };
    let entry = recorded["transactions"]
      .as_array()
      .expect("transactions")
      .iter()
      .find(|entry| entry["addresstxid"].is_array())
      .expect("a transaction with notices");
    (
      hex::decode(entry["raw"].as_str().expect("raw")).expect("hex"),
      texts(&recorded["subscribedAddresses"]),
      texts(&entry["addresstxid"]),
    )
  }

  pub(crate) fn recorded() -> Vec<(Vec<u8>, String, Option<String>)> {
    let recorded: Value = serde_json::from_str(RECORDED).expect("fixture");
    recorded["transactions"]
      .as_array()
      .expect("transactions")
      .iter()
      .map(|entry| {
        (
          hex::decode(entry["raw"].as_str().expect("raw")).expect("hex"),
          entry["tx"].as_str().expect("tx").to_owned(),
          entry["txlock"].as_str().map(str::to_owned),
        )
      })
      .collect()
  }

  #[test]
  fn recorded_transactions_announce_byte_for_byte() {
    let recorded = recorded();
    assert_eq!(recorded.len(), 24);
    let mut locks = 0;
    for (raw, tx, txlock) in recorded {
      let announcement = announce(&raw, MAINNET).expect("transaction");
      assert_eq!(announcement.tx, tx);
      if let Some(txlock) = txlock {
        assert_eq!(announcement.txlock, txlock);
        locks += 1;
      }
    }
    assert_eq!(locks, 20);
  }

  #[test]
  fn the_reward_bytes_the_live_service_sent_are_not_the_transaction() {
    let recorded: Value = serde_json::from_str(RECORDED).expect("fixture");
    let mut rewards = 0;
    for entry in recorded["transactions"].as_array().expect("transactions") {
      let Some(sent) = entry["rawAsSent"].as_str() else {
        continue;
      };
      rewards += 1;
      let announced: Value = serde_json::from_str(entry["tx"].as_str().expect("tx")).expect("json");
      let published = hex::decode(entry["raw"].as_str().expect("raw")).expect("hex");
      let sent = hex::decode(sent).expect("hex");
      // Same length, same transaction but for the reversed roots; only the
      // published bytes carry the announced id.
      assert_eq!(sent.len(), published.len());
      assert_eq!(
        announce(&published, MAINNET).expect("transaction").txid,
        announced["txid"]
      );
      assert_ne!(
        announce(&sent, MAINNET).expect("transaction").txid,
        announced["txid"]
      );
    }
    assert_eq!(rewards, 3);
  }

  #[test]
  fn a_coinbase_names_its_address_outputs_only() {
    // The first block reward in the recording: a data output, then two
    // payments. The amount of the data output still counts in `valueOut`.
    let (raw, tx, _) = recorded()
      .into_iter()
      .find(|(raw, _, _)| raw.starts_with(&[3, 0, 5, 0]))
      .expect("coinbase");
    let announcement = announce(&raw, MAINNET).expect("transaction");
    let body: Value = serde_json::from_str(&tx).expect("payload");
    let paid: Vec<&String> = body["vout"]
      .as_array()
      .expect("vout")
      .iter()
      .flat_map(|entry| entry.as_object().expect("object").keys())
      .collect();
    assert_eq!(announcement.addresses.iter().collect::<Vec<_>>(), paid);
  }

  #[test]
  fn bytes_that_are_no_transaction_announce_nothing() {
    assert_eq!(announce(&[0xff; 10], MAINNET), None);
    assert_eq!(announce(&[], MAINNET), None);
  }

  #[test]
  fn input_addresses_come_before_output_addresses_and_only_once() {
    // A spend of one key-hash output paying two: the signer, then the two
    // recipients.
    let (raw, tx, _) = recorded()
      .into_iter()
      .find(|(_, tx, _)| {
        tx.contains("4307a10f58365dd262ef68037c557fcf39d7d6debc3b3f77a9d024fa054271fd")
      })
      .expect("recorded transaction");
    let announcement = announce(&raw, MAINNET).expect("transaction");
    assert!(tx.contains(r#""vout":[{"XnkkX1S7gdUUULfGgMRr3NzYoyzYVLav61":100000000},{"Xc2TKj4ZfAnLEu1m9w1idZryboVVqDxqZS":319687784}]"#));
    assert_eq!(
      announcement.addresses,
      [
        // The hash of the key in the input script.
        "XyL7sVa4t5cJhmddeWmkVmttT4fr636e6x",
        "XnkkX1S7gdUUULfGgMRr3NzYoyzYVLav61",
        "Xc2TKj4ZfAnLEu1m9w1idZryboVVqDxqZS",
      ]
    );
  }

  fn script(hex_text: &str) -> Vec<u8> {
    hex::decode(hex_text).expect("hex")
  }

  #[test]
  fn output_scripts_name_an_address_for_the_two_address_kinds() {
    let key_hash = script("76a914baa1fbb7462cacb7c512baa05bd45946d843f36b88ac");
    assert!(output_address(&key_hash, MAINNET).is_some_and(|address| address.starts_with('X')));
    let script_hash = script("a914baa1fbb7462cacb7c512baa05bd45946d843f36b87");
    assert!(output_address(&script_hash, MAINNET).is_some_and(|address| address.starts_with('7')));
    // Pay-to-pubkey, data, and nothing at all.
    let key = script("2103a69850243c993c0645a6e8b38c774174174cc766cd3ec2140afd24d831b84c41ac");
    assert_eq!(output_address(&key, MAINNET), None);
    assert_eq!(output_address(&script("6a0401020304"), MAINNET), None);
    assert_eq!(output_address(&[], MAINNET), None);
    // A push whose length is cut off is no script to the library.
    assert_eq!(output_address(&script("4c"), MAINNET), None);
  }

  #[test]
  fn a_key_hash_output_with_a_long_form_push_still_names_its_address() {
    let short = script("76a914baa1fbb7462cacb7c512baa05bd45946d843f36b88ac");
    let long = script("76a94c14baa1fbb7462cacb7c512baa05bd45946d843f36b88ac");
    assert_eq!(
      output_address(&long, MAINNET),
      output_address(&short, MAINNET)
    );
  }

  #[test]
  fn a_multisig_spend_names_the_hash_of_its_redeem_script() {
    // OP_0 <sig> <1 <key> <key> 2 OP_CHECKMULTISIG>
    let key = "03a69850243c993c0645a6e8b38c774174174cc766cd3ec2140afd24d831b84c41";
    let redeem = format!("5121{key}21{key}52ae");
    let sig = "3006020101020101";
    let input = script(&format!(
      "00{:02x}{sig}01{:02x}{redeem}",
      sig.len() / 2 + 1,
      redeem.len() / 2
    ));
    assert_eq!(
      input_address(&input, MAINNET).as_deref(),
      Some("7WD3kgabJQ8VjXgg1htoEQJ1CWEfdQZF4e")
    );
    // A signature and a key: the address of the key.
    let input = script(&format!("{:02x}{sig}0121{key}", sig.len() / 2 + 1));
    assert_eq!(
      input_address(&input, MAINNET).as_deref(),
      Some("XtuVUju4Baaj7YXShQu4QbLLR7X2aw9Gc8")
    );
    // The same with a last push that is no known script.
    let input = script(&format!("00{:02x}{sig}0102abcd", sig.len() / 2 + 1));
    assert_eq!(input_address(&input, MAINNET), None);
    // An input script of one push has no address.
    assert_eq!(input_address(&script("0430010203"), MAINNET), None);
  }

  #[test]
  fn a_push_past_the_end_keeps_what_is_there() {
    assert_eq!(
      chunks(&[0x05, 0xaa, 0xbb]),
      Some(vec![Chunk {
        opcode: 0x05,
        data: Some(&[0xaa, 0xbb][..]),
      }])
    );
    assert_eq!(chunks(&[0x4d, 0x01]), None);
    assert_eq!(
      chunks(&[0x00, 0x51]),
      Some(vec![
        Chunk {
          opcode: 0x00,
          data: None
        },
        Chunk {
          opcode: 0x51,
          data: None
        },
      ])
    );
  }
}
