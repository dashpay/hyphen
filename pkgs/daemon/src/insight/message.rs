//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's `/messages/verify`: is this the signature of this message by
//! the key of this address.
//!
//! Insight hands the three values to its key library, and the answer is that
//! library's, step for step: the address is read, the signature is taken
//! apart, a public key is worked out from the signature and the message, and
//! the address of that key is compared with the one given. Every step can
//! refuse, each with a text of its own, and what the library does with
//! numbers no signer produces is part of the contract too: it reduces where
//! a stricter library refuses. So the key is not recovered with a ready-made
//! call here. It is computed the way the library computes it, from point and
//! scalar operations, which keeps every outcome the same.

use axum::body::Bytes;
use axum::extract::RawQuery;
use axum::http::HeaderMap;
use dash_pkc::ecdsa::{EcdsaPkBytes, EcdsaPublicKey, EcdsaSignature};
use dash_script::PubKeyHash;
use dash_types::codec::BaseCodec;
use dash_types::Hashable;
use num_bigint::BigUint;
use serde::Serialize;
use serde_json::Value;

use super::addr::{js_space, library_fault, Posted};
use super::num::js_number;
use super::{query_param, InsightError, InsightResult, Reply};

/// The code Insight gives every refusal of this route.
const MESSAGE_ERROR: i32 = 1;
/// The versions of a pay-to-pubkey-hash address on the two networks the
/// library knows, and of a pay-to-script-hash address on the first.
const MAINNET_KEY_VERSION: u8 = 76;
const MAINNET_SCRIPT_VERSION: u8 = 16;
const TESTNET_KEY_VERSION: u8 = 140;
/// A compact signature: one byte that says which key, then `r` and `s`.
const SCALAR_LEN: usize = 32;
/// The header byte of a compact signature starts here.
const HEADER_BASE: i32 = 27;
/// Headers from here on stand for a compressed key.
const HEADER_COMPRESSED: i32 = 4;

/// The order of the curve's group, big-endian.
const ORDER: [u8; 32] = [
  0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
  0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];
/// The size of the curve's field, big-endian.
const FIELD: [u8; 32] = [
  0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
  0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xfc, 0x2f,
];
/// The curve's base point, compressed.
const GENERATOR: [u8; 33] = [
  0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b,
  0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17,
  0x98,
];

#[derive(Debug, Serialize)]
struct Verdict {
  result: bool,
}

/// One of the three values of a request, as JavaScript sees it after
/// `req.body.name || req.query.name`.
#[derive(Debug, Clone, PartialEq)]
enum Given {
  /// Neither the body nor the query string has it.
  Missing,
  Text(String),
  /// A value of a JSON body that is not text and counts as true.
  Other(Value),
}

/// What a signature check ends in, short of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Refusal {
  /// The request lacks one of the three values.
  Missing,
  /// The library threw; this is its message.
  Thrown(&'static str),
}

impl From<Refusal> for InsightError {
  fn from(refusal: Refusal) -> Self {
    match refusal {
      Refusal::Missing => Self::coded(
        MESSAGE_ERROR,
        "Missing parameters (expected \"address\", \"signature\" and \"message\")",
      ),
      Refusal::Thrown(message) => {
        Self::coded(MESSAGE_ERROR, format!("Unexpected error: {message}"))
      }
    }
  }
}

/// `GET /messages/verify?address=&signature=&message=`.
///
/// The answer is plain JSON, `{"result":true}` or `{"result":false}`, also
/// when the request names a callback.
///
/// # Errors
///
/// `400` with Insight's text when one of the three values is missing, and
/// with the key library's message when it cannot read the address or the
/// signature.
pub(crate) async fn verify(RawQuery(query): RawQuery) -> InsightResult {
  answer(&Posted::default(), query.as_deref())
}

/// `POST /messages/verify`: as [`verify`], with the three values in a form
/// or a JSON object. A value of the body goes before the same value of the
/// query string.
///
/// # Errors
///
/// As [`verify`]; `400` or `413` when the body cannot be read.
pub(crate) async fn verify_posted(
  RawQuery(query): RawQuery,
  headers: HeaderMap,
  body: Bytes,
) -> InsightResult {
  answer(&Posted::read(&headers, &body)?, query.as_deref())
}

fn answer(posted: &Posted, query: Option<&str>) -> InsightResult {
  let given = |name: &str| pick(posted.field(name), query_param(query, name));
  let result = check(&given("address"), &given("signature"), &given("message"))?;
  Reply::plain(&Verdict { result })
}

/// `body || query`: the body's value when JavaScript counts it as true,
/// otherwise whatever the query string has.
fn pick(body: Option<Value>, query: Option<String>) -> Given {
  let truthy = match &body {
    None | Some(Value::Null) => false,
    Some(Value::Bool(flag)) => *flag,
    Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
    Some(Value::String(text)) => !text.is_empty(),
    Some(Value::Array(_) | Value::Object(_)) => true,
  };
  match (body, query) {
    (Some(Value::String(text)), _) if truthy => Given::Text(text),
    (Some(value), _) if truthy => Given::Other(value),
    (_, Some(text)) => Given::Text(text),
    (_, None) => Given::Missing,
  }
}

/// `String(value)` for a JSON value.
pub(super) fn js_string(value: &Value) -> String {
  match value {
    Value::Null => "null".to_owned(),
    Value::Bool(flag) => flag.to_string(),
    Value::Number(number) => number
      .as_f64()
      .map_or_else(|| number.to_string(), js_number),
    Value::String(text) => text.clone(),
    // An array is its members joined by commas, with nothing for `null`.
    Value::Array(items) => items
      .iter()
      .map(|item| match item {
        Value::Null => String::new(),
        other => js_string(other),
      })
      .collect::<Vec<_>>()
      .join(","),
    Value::Object(_) => "[object Object]".to_owned(),
  }
}

/// The library's `Message(message).verify(address, signature)`, in its order
/// of tests.
fn check(address: &Given, signature: &Given, message: &Given) -> Result<bool, Refusal> {
  if [address, signature, message].contains(&&Given::Missing) {
    return Err(Refusal::Missing);
  }
  let Given::Text(message) = message else {
    return Err(Refusal::Thrown(
      "Invalid Argument: First argument should be a string",
    ));
  };
  // An empty address or signature, and a signature that is not text.
  let nothing = Refusal::Thrown("Invalid Argument");
  if matches!(address, Given::Text(text) if text.is_empty()) {
    return Err(nothing);
  }
  let signature = match signature {
    Given::Text(text) if !text.is_empty() => text,
    _ => return Err(nothing),
  };

  // The address as the library prints it back, and the version a key's
  // address has on its network. An address that is not text is compared by
  // what JavaScript prints for it, against a mainnet address.
  let (claimed, key_version) = match address {
    Given::Text(text) => {
      if let Some(fault) = library_fault(text) {
        return Err(Refusal::Thrown(fault));
      }
      let payload = base58ck::decode_check(text.trim_matches(js_space))
        .map_err(|_| Refusal::Thrown("Checksum mismatch"))?;
      let (version, hash) = payload
        .split_first()
        .ok_or(Refusal::Thrown("Address buffers must be exactly 21 bytes."))?;
      let hash = <[u8; 20]>::try_from(hash)
        .map_err(|_| Refusal::Thrown("Address buffers must be exactly 21 bytes."))?;
      let key_version = match *version {
        MAINNET_KEY_VERSION | MAINNET_SCRIPT_VERSION => MAINNET_KEY_VERSION,
        _ => TESTNET_KEY_VERSION,
      };
      (PubKeyHash::from(hash).to_base58c(*version), key_version)
    }
    other => (
      match other {
        Given::Other(value) => js_string(value),
        _ => String::new(),
      },
      MAINNET_KEY_VERSION,
    ),
  };

  let compact = Compact::read(&base64_bytes(signature))?;
  let digest = message_digest(message);
  let key = compact.public_key(&digest)?;
  let key_bytes = if compact.compressed {
    key.to_compressed().to_vec()
  } else {
    key.to_uncompressed().to_vec()
  };
  let Some(key_hash) = EcdsaPkBytes::from_bytes(&key_bytes).map(|bytes| bytes.hash()) else {
    return Ok(false);
  };
  if key_hash.to_base58c(key_version) != claimed {
    return Ok(false);
  }
  // The library's own check of the signature against the key it found. It
  // fails only for numbers outside the range a signature has.
  let mut scalars = [0_u8; 2 * SCALAR_LEN];
  scalars[..SCALAR_LEN].copy_from_slice(&compact.r);
  scalars[SCALAR_LEN..].copy_from_slice(&compact.s);
  Ok(
    EcdsaSignature::from_bytes(&scalars)
      .is_ok_and(|signature| key.verify_digest(&digest, signature).is_ok()),
  )
}

/// The hash a message is signed by: the double SHA-256 of the signing prefix
/// and the message, each with its length before it.
fn message_digest(message: &str) -> [u8; 32] {
  let mut image = Vec::with_capacity(message.len() + 40);
  String::from(dash_primitives::MESSAGE_MAGIC).encode(&mut image);
  message.as_bytes().to_vec().encode(&mut image);
  bitcoin_hashes::sha256d::Hash::hash(&image).to_byte_array()
}

/// `Buffer.from(text, 'base64')`: either base64 alphabet is read, a
/// character of neither is passed over, and the first `=` ends the input.
/// What is left over at the end and does not fill a byte is dropped.
fn base64_bytes(text: &str) -> Vec<u8> {
  let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
  let mut bits = 0_u32;
  let mut count = 0_u32;
  for c in text.chars() {
    let six = match c {
      'A'..='Z' => c as u32 - 'A' as u32,
      'a'..='z' => c as u32 - 'a' as u32 + 26,
      '0'..='9' => c as u32 - '0' as u32 + 52,
      '+' | '-' => 62,
      '/' | '_' => 63,
      '=' => break,
      _ => continue,
    };
    bits = (bits << 6) | six;
    count += 6;
    if count >= 8 {
      count -= 8;
      out.push((bits >> count) as u8);
    }
  }
  out
}

/// A compact signature taken apart as the library's `Signature.fromCompact`
/// does it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Compact {
  compressed: bool,
  /// Which of up to four keys the signature stands for: `0` to `3`.
  which: u8,
  r: [u8; SCALAR_LEN],
  s: [u8; SCALAR_LEN],
}

impl Compact {
  /// Bytes after the sixty-fifth are ignored, as the library ignores them.
  fn read(bytes: &[u8]) -> Result<Self, Refusal> {
    let bad_header = Refusal::Thrown("Invalid Argument: Error: i must be 0, 1, 2, or 3");
    let Some(first) = bytes.first() else {
      return Err(bad_header);
    };
    let header = i32::from(*first) - HEADER_BASE;
    let (compressed, which) = if header >= HEADER_COMPRESSED {
      (true, header - HEADER_COMPRESSED)
    } else {
      (false, header)
    };
    let which = u8::try_from(which)
      .ok()
      .filter(|which| *which <= 3)
      .ok_or(bad_header)?;
    let scalar = |from: usize, name: &'static str| {
      bytes
        .get(from..from + SCALAR_LEN)
        .and_then(|part| <[u8; SCALAR_LEN]>::try_from(part).ok())
        .ok_or(Refusal::Thrown(name))
    };
    Ok(Self {
      compressed,
      which,
      r: scalar(1, "Invalid Argument: Error: r must be 32 bytes")?,
      s: scalar(
        1 + SCALAR_LEN,
        "Invalid Argument: Error: s must be 32 bytes",
      )?,
    })
  }

  /// The key the signature stands for, as the library's `toPublicKey` finds
  /// it: `Q = r^-1 (sR - eG)`, with `R` the point whose x is `r` (or `r` plus
  /// the group order) and `e` the message hash.
  ///
  /// The library does not test `r` and `s` first. It reduces each where it
  /// is used: the x coordinate by the field size, the scalars by the group
  /// order, and the inverse of a multiple of the order is zero. The same is
  /// done here, so that a signature of out-of-range numbers ends where it
  /// ends in the library.
  fn public_key(&self, digest: &[u8; 32]) -> Result<EcdsaPublicKey, Refusal> {
    let order = BigUint::from_bytes_be(&ORDER);
    let field = BigUint::from_bytes_be(&FIELD);
    let zero = BigUint::from(0_u8);
    let r = BigUint::from_bytes_be(&self.r);
    let s = BigUint::from_bytes_be(&self.s) % &order;
    let e_negated = (&order - BigUint::from_bytes_be(digest) % &order) % &order;

    let second_key = self.which >> 1 == 1;
    let x = if second_key { &r + &order } else { r.clone() };
    let x = x % &field;
    let mut point = [0_u8; 1 + SCALAR_LEN];
    point[0] = 2 + (self.which & 1);
    point[1..].copy_from_slice(&be32(&x));
    let big_r = EcdsaPublicKey::from_bytes(&point).map_err(|_| Refusal::Thrown("Invalid X"))?;

    // `None` stands for the point at infinity, which is no key.
    let scaled = if s == zero {
      None
    } else {
      big_r.mul_tweak(&be32(&s)).ok()
    };
    let sum = match scaled {
      Some(point) if e_negated == zero => Some(point),
      // Adding fails only when the sum is the point at infinity.
      Some(point) => point.add_tweak(&be32(&e_negated)).ok(),
      None if e_negated == zero => None,
      None => EcdsaPublicKey::from_bytes(&GENERATOR)
        .ok()
        .and_then(|generator| generator.mul_tweak(&be32(&e_negated)).ok()),
    };
    let r_reduced = &r % &order;
    let r_inverse = if r_reduced == zero {
      zero
    } else {
      // The order is prime, so the inverse is a power.
      r_reduced.modpow(&(&order - BigUint::from(2_u8)), &order)
    };
    sum
      .filter(|_| r_inverse != BigUint::from(0_u8))
      .and_then(|point| point.mul_tweak(&be32(&r_inverse)).ok())
      .ok_or(Refusal::Thrown("Point cannot be equal to Infinity"))
  }
}

/// A number below 2^256 as thirty-two big-endian bytes.
fn be32(value: &BigUint) -> [u8; SCALAR_LEN] {
  let bytes = value.to_bytes_be();
  let mut out = [0_u8; SCALAR_LEN];
  let tail = bytes.len().min(SCALAR_LEN);
  out[SCALAR_LEN - tail..].copy_from_slice(&bytes[bytes.len() - tail..]);
  out
}

#[cfg(test)]
mod tests {
  use axum::http::StatusCode;
  use serde_json::Value;

  use super::super::testing::{get, post};
  use super::base64_bytes;

  // The library's own test vector, on testnet.
  const LIB_ADDRESS: &str = "yZKdLYCvDXa2kyQr8Tg3N6c3xeZoK7XDcj";
  const LIB_SIGNATURE: &str =
    "IB+LpNmaTAkB8e6fGgocGKuZ2tAXJ4ZmhhVs7FbOOcHjHPgMHycpAFIl1ojb+PA6jyhufeOKQZKjPnI8VQnevRI=";
  const LIB_MESSAGE: &str = "hello, world";
  // Signatures made for these tests with one mainnet key, whose address is
  // `KEY_UNCOMPRESSED` or `KEY_COMPRESSED` by the form the key is written in.
  const KEY_UNCOMPRESSED: &str = "XdoU3RXNYJqqutawCL7uXNDncezpnHPwy8";
  const KEY_COMPRESSED: &str = "Xoh2Kb8UmyuxREVJZcMeL5BhgN5RqKcYZP";
  const EXAMPLE: &str = "This is an example of a signed message.";
  const SIG_UNCOMPRESSED: &str =
    "HK7txG6VTFahUuKdyQt3QnC/bQxbcaBDrdJ/APfif2MVPCPhs67ZcmH8AqJVNt0F87QloF0YlI0LJ80r6gZ2Y1k=";
  const SIG_COMPRESSED: &str =
    "IK7txG6VTFahUuKdyQt3QnC/bQxbcaBDrdJ/APfif2MVPCPhs67ZcmH8AqJVNt0F87QloF0YlI0LJ80r6gZ2Y1k=";
  const MISSING: &str =
    "Missing parameters (expected \"address\", \"signature\" and \"message\"). Code:1";
  /// Thirty-two cases with the answer a step-by-step model of the library
  /// gives for each. Seven of them were put to the live service, which
  /// answered as the model does; those are marked `recorded`.
  const MODEL: &str = include_str!("fixtures/message-verify-model.json");

  /// A query string of the three values, percent-encoded.
  fn query(address: &str, signature: &str, message: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
      .append_pair("address", address)
      .append_pair("signature", signature)
      .append_pair("message", message)
      .finish()
  }

  async fn verify(address: &str, signature: &str, message: &str) -> (StatusCode, String) {
    let path = format!("/messages/verify?{}", query(address, signature, message));
    let answer = get(crate::tests::app_state(), &path).await;
    (answer.status, answer.body)
  }

  // Recorded from the live service: the next five tests.

  #[tokio::test]
  async fn the_librarys_own_vector_verifies_as_plain_json() {
    let path = format!(
      "/messages/verify?{}",
      query(LIB_ADDRESS, LIB_SIGNATURE, LIB_MESSAGE)
    );
    let answer = get(crate::tests::app_state(), &path).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    assert_eq!(answer.body, r#"{"result":true}"#);
    // This route answers through `res.json`: no `nosniff` header.
    assert!(!answer.nosniff);
  }

  #[tokio::test]
  async fn another_address_is_false_and_a_callback_changes_nothing() {
    let path = format!(
      "/messages/verify?{}&callback=cb",
      query(
        "yj3v6A6gQkiRbChbGwvahiFZ6EfpYxk9na",
        LIB_SIGNATURE,
        LIB_MESSAGE
      )
    );
    let answer = get(crate::tests::app_state(), &path).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.content_type, "application/json; charset=utf-8");
    assert_eq!(answer.body, r#"{"result":false}"#);
    assert!(!answer.nosniff);
  }

  #[tokio::test]
  async fn a_request_without_the_values_is_refused() {
    let answer = get(crate::tests::app_state(), "/messages/verify").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(answer.body, MISSING);
  }

  #[tokio::test]
  async fn a_post_carries_the_values_as_a_form_or_as_json() {
    // An uncompressed key, as a form.
    let body = query(KEY_UNCOMPRESSED, SIG_UNCOMPRESSED, EXAMPLE);
    let answer = post(
      crate::tests::app_state(),
      "/messages/verify",
      Some("application/x-www-form-urlencoded"),
      &body,
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, r#"{"result":true}"#);
    assert!(!answer.nosniff);

    // A compressed key and a message outside ASCII, as JSON.
    let body = r#"{"address": "Xoh2Kb8UmyuxREVJZcMeL5BhgN5RqKcYZP", "signature": "IK7txG6VTFahUuKdyQt3QnC/bQxbcaBDrdJ/APfif2MVc0I3fqGJ8A4HxXOtQ1ReGhDmSRBnp+cHSx5CX8T/KvI=", "message": "Dash é€ 😀"}"#;
    let answer = post(
      crate::tests::app_state(),
      "/messages/verify",
      Some("application/json"),
      body,
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, r#"{"result":true}"#);
  }

  #[tokio::test]
  async fn what_the_library_cannot_read_is_refused_with_its_message() {
    // A header byte of 35 names no key.
    let header_35 =
      "I67txG6VTFahUuKdyQt3QnC/bQxbcaBDrdJ/APfif2MVPCPhs67ZcmH8AqJVNt0F87QloF0YlI0LJ80r6gZ2Y1k=";
    let (status, body) = verify(KEY_COMPRESSED, header_35, EXAMPLE).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
      body,
      "Unexpected error: Invalid Argument: Error: i must be 0, 1, 2, or 3. Code:1"
    );
    // The address is read before the signature.
    let (status, body) = verify("Xoh2Kb8UmyuxREVJZcMeL5BhgN5RqKcYZQ", "AAAA", "x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "Unexpected error: Checksum mismatch. Code:1");
    // An `r` of 5 is the x of no point of the curve.
    let off_curve =
      "HwAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=";
    let (status, body) = verify(KEY_COMPRESSED, off_curve, EXAMPLE).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "Unexpected error: Invalid X. Code:1");
    // The second key of an `r` that, with the group order added, is past the
    // field: the library wraps it round and finds a point, and with it a key
    // of some other address.
    let wrapped =
      "IQAAAAAAAAAAAAAAAAAAAAFFUSMZULdfxEAtoXIvybrvAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAU=";
    let (status, body) = verify(KEY_COMPRESSED, wrapped, EXAMPLE).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"result":false}"#);
  }

  // From here on the expected answers come from the sources of Insight and
  // its key library; none of them was recorded.

  #[tokio::test]
  async fn every_case_ends_as_the_model_of_the_library_says() {
    let cases: Vec<Value> = serde_json::from_str(MODEL).expect("fixture json");
    assert_eq!(cases.len(), 32);
    for case in &cases {
      let name = case["name"].as_str().expect("name");
      let text = |field: &str| case[field].as_str().expect("text field");
      let served = verify(text("address"), text("signature"), text("message")).await;
      let expected = match (case["result"].as_bool(), case["error"].as_str()) {
        (Some(result), _) => (StatusCode::OK, format!(r#"{{"result":{result}}}"#)),
        (None, Some(error)) => (
          StatusCode::BAD_REQUEST,
          format!("Unexpected error: {error}. Code:1"),
        ),
        (None, None) => panic!("{name}: neither a result nor an error"),
      };
      assert_eq!(served, expected, "{name}");
    }
  }

  #[tokio::test]
  async fn empty_and_missing_values_are_told_apart() {
    let state = crate::tests::app_state;
    // Named but empty is not missing: the library refuses it.
    for path in [
      "/messages/verify?address=&signature=AAAA&message=x",
      "/messages/verify?address=X&signature=&message=x",
    ] {
      let answer = get(state(), path).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
      assert_eq!(
        answer.body, "Unexpected error: Invalid Argument. Code:1",
        "{path}"
      );
    }
    // An empty message is a message: the address is looked at next.
    let answer = get(
      state(),
      "/messages/verify?address=X&signature=AAAA&message=",
    )
    .await;
    assert_eq!(
      answer.body,
      "Unexpected error: Input string too short. Code:1"
    );
    let answer = get(state(), "/messages/verify?address=X&signature=AAAA").await;
    assert_eq!(answer.body, MISSING);
  }

  #[tokio::test]
  async fn the_body_goes_before_the_query_string() {
    let state = crate::tests::app_state;
    let path = format!(
      "/messages/verify?{}",
      query(KEY_COMPRESSED, SIG_COMPRESSED, EXAMPLE)
    );
    // An empty or false value in the body falls back to the query string.
    for body in [
      r#"{}"#,
      r#"{"address":"","signature":null,"message":0}"#,
      r#"[1,2]"#,
    ] {
      let answer = post(state(), &path, Some("application/json"), body).await;
      assert_eq!(answer.body, r#"{"result":true}"#, "{body}");
    }
    // A value in the body wins.
    let answer = post(
      state(),
      &path,
      Some("application/json"),
      r#"{"message":"another message"}"#,
    )
    .await;
    assert_eq!(answer.body, r#"{"result":false}"#);
    // What is not text is refused by the library, each in its place.
    for (body, message) in [
      (
        r#"{"message":5}"#,
        "Invalid Argument: First argument should be a string",
      ),
      (r#"{"signature":5}"#, "Invalid Argument"),
      (r#"{"signature":["AAAA"]}"#, "Invalid Argument"),
    ] {
      let answer = post(state(), &path, Some("application/json"), body).await;
      assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{body}");
      assert_eq!(
        answer.body,
        format!("Unexpected error: {message}. Code:1"),
        "{body}"
      );
    }
    // An address that is not text is compared by what JavaScript prints for
    // it: an array of one address prints as that address.
    let answer = post(
      state(),
      &path,
      Some("application/json"),
      &format!(r#"{{"address":["{KEY_COMPRESSED}"]}}"#),
    )
    .await;
    assert_eq!(answer.body, r#"{"result":true}"#);
    let answer = post(
      state(),
      &path,
      Some("application/json"),
      r#"{"address":{"a":1}}"#,
    )
    .await;
    assert_eq!(answer.body, r#"{"result":false}"#);
    // A body that cannot be read is Express's to refuse.
    let answer = post(state(), &path, Some("application/json"), "{").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
  }

  #[test]
  fn base64_is_read_as_node_reads_it() {
    // Each value is what `Buffer.from(text, 'base64')` gives in Node.js.
    for (text, expected) in [
      ("", ""),
      ("A", ""),
      ("AA", "00"),
      ("AAA", "0000"),
      ("AAAA", "000000"),
      ("AAAAA", "000000"),
      ("AA==", "00"),
      ("AA=", "00"),
      ("AAA=", "0000"),
      ("AAAA=", "000000"),
      ("AA==AAAA", "00"),
      ("AA=A", "00"),
      ("=AAA", ""),
      ("A=AA", ""),
      ("A A A A", "000000"),
      ("AA\nAA", "000000"),
      ("AA-_", "000fbf"),
      ("AA+/", "000fbf"),
      ("AA*A", "0000"),
      ("*AAA", "0000"),
      ("\u{ff}AAA", "0000"),
      ("AQ.ID", "010203"),
      ("AQ\u{e9}ID", "010203"),
      ("AQ\u{20ac}ID", "010203"),
      ("IB+L", "201f8b"),
      ("IB L", "2012"),
      ("H///", "1fffff"),
      ("AQI=x", "0102"),
      ("AQ==ID", "01"),
      ("AQID AQID", "010203010203"),
      ("AB", "00"),
      ("AR", "01"),
      ("AQL", "0102"),
    ] {
      assert_eq!(hex::encode(base64_bytes(text)), expected, "{text:?}");
    }
  }
}
