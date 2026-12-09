//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Script disassembly in the node's own notation.
//!
//! Insight copies the `asm` strings of the node's verbose transaction JSON, so
//! the text here follows the node's script printer: small pushes print as
//! numbers, larger ones as hex, and a push inside an input script that passes
//! the strict signature-encoding check has its trailing hash-type byte printed
//! as a name (`[ALL]`).

use std::fmt::Write as _;

const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_RETURN: u8 = 0x6a;
/// Scripts above this size can never be spent, so the node does not look for
/// signatures in them.
const MAX_SCRIPT_SIZE: usize = 10_000;

/// Disassemble an output script.
pub(crate) fn script_pubkey_asm(script: &[u8]) -> String {
  disassemble(script, false)
}

/// Disassemble an input script, naming the hash type of each signature.
pub(crate) fn script_sig_asm(script: &[u8]) -> String {
  disassemble(script, true)
}

fn disassemble(script: &[u8], decode_sighash: bool) -> String {
  let unspendable = script.first() == Some(&OP_RETURN) || script.len() > MAX_SCRIPT_SIZE;
  let mut out = String::new();
  let mut pos = 0usize;
  while pos < script.len() {
    if !out.is_empty() {
      out.push(' ');
    }
    let opcode = script[pos];
    pos += 1;
    if opcode > OP_PUSHDATA4 {
      out.push_str(opcode_name(opcode));
      continue;
    }
    let Some(data) = read_push(script, &mut pos, opcode) else {
      out.push_str("[error]");
      return out;
    };
    if data.len() <= 4 {
      let _ = write!(out, "{}", script_num(data));
    } else if decode_sighash && !unspendable {
      match sighash_name(data) {
        Some(name) => {
          push_hex(&mut out, &data[..data.len() - 1]);
          let _ = write!(out, "[{name}]");
        }
        None => push_hex(&mut out, data),
      }
    } else {
      push_hex(&mut out, data);
    }
  }
  out
}

/// Read the data of one push opcode, advancing `pos` past it. `None` when the
/// script ends before the push does.
fn read_push<'a>(script: &'a [u8], pos: &mut usize, opcode: u8) -> Option<&'a [u8]> {
  let len = match opcode {
    OP_PUSHDATA1 => read_le(script, pos, 1)?,
    OP_PUSHDATA2 => read_le(script, pos, 2)?,
    OP_PUSHDATA4 => read_le(script, pos, 4)?,
    direct => direct as usize,
  };
  let end = pos.checked_add(len)?;
  let data = script.get(*pos..end)?;
  *pos = end;
  Some(data)
}

fn read_le(script: &[u8], pos: &mut usize, width: usize) -> Option<usize> {
  let end = pos.checked_add(width)?;
  let bytes = script.get(*pos..end)?;
  *pos = end;
  Some(
    bytes
      .iter()
      .rev()
      .fold(0usize, |acc, byte| (acc << 8) | *byte as usize),
  )
}

/// A push of at most four bytes read as a script number: little-endian
/// magnitude with the sign in the top bit of the last byte.
fn script_num(data: &[u8]) -> i64 {
  let Some(last) = data.last() else {
    return 0;
  };
  let mut magnitude = data
    .iter()
    .rev()
    .fold(0i64, |acc, byte| (acc << 8) | i64::from(*byte));
  if last & 0x80 != 0 {
    magnitude &= !(0x80i64 << (8 * (data.len() - 1)));
    -magnitude
  } else {
    magnitude
  }
}

fn push_hex(out: &mut String, bytes: &[u8]) {
  for byte in bytes {
    let _ = write!(out, "{byte:02x}");
  }
}

/// The name of the hash type that ends `data`, when `data` is a strictly
/// DER-encoded signature with a defined hash type.
fn sighash_name(data: &[u8]) -> Option<&'static str> {
  if !is_strict_der_signature(data) {
    return None;
  }
  match *data.last()? {
    0x01 => Some("ALL"),
    0x02 => Some("NONE"),
    0x03 => Some("SINGLE"),
    0x81 => Some("ALL|ANYONECANPAY"),
    0x82 => Some("NONE|ANYONECANPAY"),
    0x83 => Some("SINGLE|ANYONECANPAY"),
    _ => None,
  }
}

/// The node's strict signature-encoding check: `0x30 len 0x02 lenR R 0x02
/// lenS S hashtype`, with minimal positive integers.
pub(crate) fn is_strict_der_signature(sig: &[u8]) -> bool {
  if sig.len() < 9 || sig.len() > 73 {
    return false;
  }
  if sig[0] != 0x30 || sig[1] as usize != sig.len() - 3 {
    return false;
  }
  let len_r = sig[3] as usize;
  if 5 + len_r >= sig.len() {
    return false;
  }
  let len_s = sig[5 + len_r] as usize;
  if len_r + len_s + 7 != sig.len() {
    return false;
  }
  if sig[2] != 0x02 || len_r == 0 || sig[4] & 0x80 != 0 {
    return false;
  }
  if len_r > 1 && sig[4] == 0x00 && sig[5] & 0x80 == 0 {
    return false;
  }
  if sig[len_r + 4] != 0x02 || len_s == 0 || sig[len_r + 6] & 0x80 != 0 {
    return false;
  }
  if len_s > 1 && sig[len_r + 6] == 0x00 && sig[len_r + 7] & 0x80 == 0 {
    return false;
  }
  true
}

/// The node's name for a non-push opcode.
fn opcode_name(opcode: u8) -> &'static str {
  match opcode {
    0x4f => "-1",
    0x50 => "OP_RESERVED",
    0x51 => "1",
    0x52 => "2",
    0x53 => "3",
    0x54 => "4",
    0x55 => "5",
    0x56 => "6",
    0x57 => "7",
    0x58 => "8",
    0x59 => "9",
    0x5a => "10",
    0x5b => "11",
    0x5c => "12",
    0x5d => "13",
    0x5e => "14",
    0x5f => "15",
    0x60 => "16",
    0x61 => "OP_NOP",
    0x62 => "OP_VER",
    0x63 => "OP_IF",
    0x64 => "OP_NOTIF",
    0x65 => "OP_VERIF",
    0x66 => "OP_VERNOTIF",
    0x67 => "OP_ELSE",
    0x68 => "OP_ENDIF",
    0x69 => "OP_VERIFY",
    0x6a => "OP_RETURN",
    0x6b => "OP_TOALTSTACK",
    0x6c => "OP_FROMALTSTACK",
    0x6d => "OP_2DROP",
    0x6e => "OP_2DUP",
    0x6f => "OP_3DUP",
    0x70 => "OP_2OVER",
    0x71 => "OP_2ROT",
    0x72 => "OP_2SWAP",
    0x73 => "OP_IFDUP",
    0x74 => "OP_DEPTH",
    0x75 => "OP_DROP",
    0x76 => "OP_DUP",
    0x77 => "OP_NIP",
    0x78 => "OP_OVER",
    0x79 => "OP_PICK",
    0x7a => "OP_ROLL",
    0x7b => "OP_ROT",
    0x7c => "OP_SWAP",
    0x7d => "OP_TUCK",
    0x7e => "OP_CAT",
    0x7f => "OP_SPLIT",
    0x80 => "OP_NUM2BIN",
    0x81 => "OP_BIN2NUM",
    0x82 => "OP_SIZE",
    0x83 => "OP_INVERT",
    0x84 => "OP_AND",
    0x85 => "OP_OR",
    0x86 => "OP_XOR",
    0x87 => "OP_EQUAL",
    0x88 => "OP_EQUALVERIFY",
    0x89 => "OP_RESERVED1",
    0x8a => "OP_RESERVED2",
    0x8b => "OP_1ADD",
    0x8c => "OP_1SUB",
    0x8d => "OP_2MUL",
    0x8e => "OP_2DIV",
    0x8f => "OP_NEGATE",
    0x90 => "OP_ABS",
    0x91 => "OP_NOT",
    0x92 => "OP_0NOTEQUAL",
    0x93 => "OP_ADD",
    0x94 => "OP_SUB",
    0x95 => "OP_MUL",
    0x96 => "OP_DIV",
    0x97 => "OP_MOD",
    0x98 => "OP_LSHIFT",
    0x99 => "OP_RSHIFT",
    0x9a => "OP_BOOLAND",
    0x9b => "OP_BOOLOR",
    0x9c => "OP_NUMEQUAL",
    0x9d => "OP_NUMEQUALVERIFY",
    0x9e => "OP_NUMNOTEQUAL",
    0x9f => "OP_LESSTHAN",
    0xa0 => "OP_GREATERTHAN",
    0xa1 => "OP_LESSTHANOREQUAL",
    0xa2 => "OP_GREATERTHANOREQUAL",
    0xa3 => "OP_MIN",
    0xa4 => "OP_MAX",
    0xa5 => "OP_WITHIN",
    0xa6 => "OP_RIPEMD160",
    0xa7 => "OP_SHA1",
    0xa8 => "OP_SHA256",
    0xa9 => "OP_HASH160",
    0xaa => "OP_HASH256",
    0xab => "OP_CODESEPARATOR",
    0xac => "OP_CHECKSIG",
    0xad => "OP_CHECKSIGVERIFY",
    0xae => "OP_CHECKMULTISIG",
    0xaf => "OP_CHECKMULTISIGVERIFY",
    0xb0 => "OP_NOP1",
    0xb1 => "OP_CHECKLOCKTIMEVERIFY",
    0xb2 => "OP_CHECKSEQUENCEVERIFY",
    0xb3 => "OP_NOP4",
    0xb4 => "OP_NOP5",
    0xb5 => "OP_NOP6",
    0xb6 => "OP_NOP7",
    0xb7 => "OP_NOP8",
    0xb8 => "OP_NOP9",
    0xb9 => "OP_NOP10",
    0xba => "OP_CHECKDATASIG",
    0xbb => "OP_CHECKDATASIGVERIFY",
    0xff => "OP_INVALIDOPCODE",
    _ => "OP_UNKNOWN",
  }
}

#[cfg(test)]
mod tests {
  use super::{script_pubkey_asm, script_sig_asm};

  fn bytes(hex_str: &str) -> Vec<u8> {
    hex::decode(hex_str).expect("test hex")
  }

  // Scripts and their expected text are copied from the live service's
  // answers for mainnet transactions.

  #[test]
  fn pay_to_pubkey_hash_output() {
    assert_eq!(
      script_pubkey_asm(&bytes("76a914f40fbe0a4f0aef63fca0d2bb7cc26114a6cfae0388ac")),
      "OP_DUP OP_HASH160 f40fbe0a4f0aef63fca0d2bb7cc26114a6cfae03 OP_EQUALVERIFY OP_CHECKSIG"
    );
  }

  #[test]
  fn pay_to_pubkey_output() {
    assert_eq!(
      script_pubkey_asm(&bytes(
        "210249d65cbbad4325cc9a765e27733d740f1905567366d581bd1e58f1391562a158ac"
      )),
      "0249d65cbbad4325cc9a765e27733d740f1905567366d581bd1e58f1391562a158 OP_CHECKSIG"
    );
  }

  #[test]
  fn bare_data_carrier_output() {
    assert_eq!(script_pubkey_asm(&bytes("6a")), "OP_RETURN");
  }

  #[test]
  fn input_signature_names_its_hash_type() {
    assert_eq!(
      script_sig_asm(&bytes(
        "483045022100e747d1feba1bdc0b18e0bc42194e356f0f75a85973624e8ce6feb2972a28edc2022048168352ccefec87d738dba310275660d2560e82af3ebb2e04a276100bc3f8a4012103b957d8562353a8f49d97b8af11e6b386dfc65b01a74c9d2409810d3e4e3e461f"
      )),
      "3045022100e747d1feba1bdc0b18e0bc42194e356f0f75a85973624e8ce6feb2972a28edc2022048168352ccefec87d738dba310275660d2560e82af3ebb2e04a276100bc3f8a4[ALL] 03b957d8562353a8f49d97b8af11e6b386dfc65b01a74c9d2409810d3e4e3e461f"
    );
  }

  #[test]
  fn input_signature_with_anyone_can_pay() {
    assert_eq!(
      script_sig_asm(&bytes(
        "463043021f00f1fcfae349a723cc14b3bc4c24d974045a765d2bc2e5112cbdfb5b039fd902200c071b778b8553decf81bfc20408e32a1083a12e47396a759782570b728d5f04812102828188e12f57e6d5040aa31a304167c8da45382cb712cb3aeead352a86761e75"
      )),
      "3043021f00f1fcfae349a723cc14b3bc4c24d974045a765d2bc2e5112cbdfb5b039fd902200c071b778b8553decf81bfc20408e32a1083a12e47396a759782570b728d5f04[ALL|ANYONECANPAY] 02828188e12f57e6d5040aa31a304167c8da45382cb712cb3aeead352a86761e75"
    );
  }

  #[test]
  fn output_scripts_never_decode_a_hash_type() {
    // The same signature push in an output script stays plain hex.
    let script = bytes(
      "483045022100e747d1feba1bdc0b18e0bc42194e356f0f75a85973624e8ce6feb2972a28edc2022048168352ccefec87d738dba310275660d2560e82af3ebb2e04a276100bc3f8a401",
    );
    assert!(script_pubkey_asm(&script).ends_with("f8a401"));
  }

  #[test]
  fn small_pushes_print_as_numbers() {
    // OP_0, a one-byte push of 0x81 (-1), a two-byte push of 0x0100 (1), OP_1NEGATE, OP_16.
    assert_eq!(script_pubkey_asm(&[]), "");
    assert_eq!(
      script_pubkey_asm(&bytes("0001810201004f60")),
      "0 -1 1 -1 16"
    );
    assert_eq!(script_pubkey_asm(&bytes("04ffffffff")), "-2147483647");
  }

  #[test]
  fn truncated_push_is_reported() {
    assert_eq!(
      script_pubkey_asm(&bytes("76a914f40f")),
      "OP_DUP OP_HASH160 [error]"
    );
    assert_eq!(script_pubkey_asm(&bytes("4c")), "[error]");
  }
}
