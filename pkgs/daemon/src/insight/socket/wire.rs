//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The two wire formats under socket.io 2: engine.io protocol 3 below, the
//! socket.io protocol 4 inside its `message` packets.
//!
//! Both are text. An engine.io packet is one type digit and its data. The
//! websocket transport sends one packet per frame; the polling transport
//! sends several in one body, each behind its length and a colon. The length
//! counts UTF-16 code units, because that is what a JavaScript string's
//! `length` is.
//!
//! The decoders follow the reference parsers (`engine.io-parser` 2.2 and
//! `socket.io-parser` 3.4) in what they accept and in what they treat as a
//! reason to end the connection.

use std::fmt::Write as _;

use serde_json::Value;

/// The type digit of an engine.io packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EngineType {
  Open,
  Close,
  Ping,
  Pong,
  Message,
  Upgrade,
  Noop,
}

impl EngineType {
  fn from_digit(digit: u8) -> Option<Self> {
    Some(match digit {
      0 => Self::Open,
      1 => Self::Close,
      2 => Self::Ping,
      3 => Self::Pong,
      4 => Self::Message,
      5 => Self::Upgrade,
      6 => Self::Noop,
      _ => return None,
    })
  }
}

/// One engine.io packet as a client sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EnginePacket {
  /// A text packet: its type and what follows the type digit.
  Text { kind: EngineType, data: String },
  /// A packet that carries bytes: a binary websocket frame, or a `b` packet
  /// of the polling transport. Nothing here reads the bytes; socket.io only
  /// counts them as attachments of a binary event. `None` is a type the
  /// protocol does not have.
  Binary { kind: Option<EngineType> },
}

/// Decode one engine.io packet from text. `None` is the parser's error
/// packet, which ends the connection.
pub(super) fn decode_packet(text: &str) -> Option<EnginePacket> {
  let mut chars = text.chars();
  let first = chars.next()?;
  if first == 'b' {
    let kind = chars
      .next()
      .and_then(|digit| digit.to_digit(10))
      .and_then(|digit| EngineType::from_digit(digit as u8));
    return Some(EnginePacket::Binary { kind });
  }
  let kind = first
    .to_digit(10)
    .and_then(|digit| EngineType::from_digit(digit as u8))?;
  Some(EnginePacket::Text {
    kind,
    data: chars.as_str().to_owned(),
  })
}

/// Decode a binary websocket frame: the type is its first byte.
pub(super) fn decode_binary_packet(bytes: &[u8]) -> EnginePacket {
  EnginePacket::Binary {
    kind: bytes.first().copied().and_then(EngineType::from_digit),
  }
}

/// The packets of one polling request body, in order. `malformed` says the
/// body stopped making sense after them; the packets before that point still
/// count, as in the reference parser, which hands them on one by one.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Payload {
  pub(super) packets: Vec<EnginePacket>,
  pub(super) malformed: bool,
}

impl Payload {
  fn broken(mut self) -> Self {
    self.malformed = true;
    self
  }
}

/// Decode the text body of a polling POST: `<length>:<packet>` repeated.
pub(super) fn decode_payload(body: &str) -> Payload {
  let mut payload = Payload::default();
  if body.is_empty() {
    return payload.broken();
  }
  let mut rest = body;
  while !rest.is_empty() {
    let Some((length, after)) = rest.split_once(':') else {
      return payload.broken();
    };
    if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_digit()) {
      return payload.broken();
    }
    let Ok(units) = length.parse::<usize>() else {
      return payload.broken();
    };
    let Some(end) = utf16_prefix(after, units) else {
      return payload.broken();
    };
    let (message, tail) = after.split_at(end);
    if !message.is_empty() {
      match decode_packet(message) {
        Some(packet) => payload.packets.push(packet),
        None => return payload.broken(),
      }
    }
    rest = tail;
  }
  payload
}

/// Decode the body of a polling POST sent as `application/octet-stream`: for
/// each packet a marker byte (0 for text), its length as decimal digits one
/// per byte, 255, then the packet.
pub(super) fn decode_binary_payload(body: &[u8]) -> Payload {
  /// The reference parser gives up on a length longer than this.
  const MAX_LENGTH_DIGITS: usize = 310;

  let mut payload = Payload::default();
  let mut rest = body;
  while let Some((&marker, after)) = rest.split_first() {
    let Some(stop) = after.iter().position(|&byte| byte == 255) else {
      return payload.broken();
    };
    let digits = &after[..stop];
    if digits.len() > MAX_LENGTH_DIGITS || digits.iter().any(|&digit| digit > 9) {
      return payload.broken();
    }
    let length = digits.iter().try_fold(0usize, |total, &digit| {
      total.checked_mul(10)?.checked_add(usize::from(digit))
    });
    let message = &after[stop + 1..];
    let Some(length) = length.filter(|&length| length <= message.len()) else {
      return payload.broken();
    };
    let (message, tail) = message.split_at(length);
    let packet = if marker == 0 {
      std::str::from_utf8(message).ok().and_then(decode_packet)
    } else {
      Some(decode_binary_packet(message))
    };
    match packet {
      Some(packet) => payload.packets.push(packet),
      None => return payload.broken(),
    }
    rest = tail;
  }
  payload
}

/// The byte length of the prefix of `text` that is `units` UTF-16 code units
/// long. `None` when the text is shorter, or the cut would split a character.
fn utf16_prefix(text: &str, units: usize) -> Option<usize> {
  if text.is_ascii() {
    return (units <= text.len()).then_some(units);
  }
  let mut seen = 0usize;
  for (offset, character) in text.char_indices() {
    if seen == units {
      return Some(offset);
    }
    seen += character.len_utf16();
    if seen > units {
      return None;
    }
  }
  (seen == units).then_some(text.len())
}

/// The length of `text` as JavaScript counts it.
fn utf16_len(text: &str) -> usize {
  if text.is_ascii() {
    text.len()
  } else {
    text.encode_utf16().count()
  }
}

/// Encode packets as the body of a polling response.
pub(super) fn encode_payload<'a>(packets: impl IntoIterator<Item = &'a str>) -> String {
  let mut body = String::new();
  for packet in packets {
    let _ = write!(body, "{}:{packet}", utf16_len(packet));
  }
  body
}

/// One socket.io packet as a client sent it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum SocketPacket {
  /// `0`: join a namespace.
  Connect { nsp: String },
  /// `1`: leave a namespace.
  Disconnect { nsp: String },
  /// `2`: an event. `args` starts with the event's name and is empty for a
  /// packet without data. `id` asks for an acknowledgement.
  Event {
    nsp: String,
    id: Option<f64>,
    args: Vec<Value>,
  },
  /// `5` or `6`: an event or acknowledgement whose arguments hold bytes that
  /// follow in `attachments` binary packets.
  Binary {
    nsp: String,
    id: Option<f64>,
    attachments: usize,
    /// The arguments, when this is an event and not an acknowledgement.
    event: Option<Vec<Value>>,
  },
  /// `3` and `4`: an acknowledgement or an error. The server sends no event
  /// that could be acknowledged, and does nothing with a client's error.
  Other,
  /// A type digit the protocol does not have. The reference decoder reports
  /// it and carries on.
  Unknown,
}

/// A packet the reference decoder throws on. The server closes the
/// connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rejected(pub(super) &'static str);

/// Binary events with more attachments than this are refused.
const MAX_ATTACHMENTS: usize = 10;

/// Decode the data of one engine.io `message` packet.
pub(super) fn decode_socket(text: &str) -> Result<SocketPacket, Rejected> {
  let bytes = text.as_bytes();
  let kind = match bytes.first() {
    Some(digit @ b'0'..=b'6') => digit - b'0',
    _ => return Ok(SocketPacket::Unknown),
  };
  // `at` is the offset of the last byte read, as in the reference decoder.
  let mut at = 0usize;

  let mut attachments = 0usize;
  if kind == 5 || kind == 6 {
    let dash = bytes
      .iter()
      .position(|&byte| byte == b'-')
      .ok_or(Rejected("Illegal attachments"))?;
    let count = &text[1..dash];
    attachments = count
      .parse::<usize>()
      .ok()
      .filter(|&count| count >= 1 && bytes[1..dash].iter().all(u8::is_ascii_digit))
      .ok_or(Rejected("Illegal attachments"))?;
    if attachments > MAX_ATTACHMENTS {
      return Err(Rejected("too many attachments"));
    }
    at = dash;
  }

  let nsp = if bytes.get(at + 1) == Some(&b'/') {
    let start = at + 1;
    let end = bytes[start..]
      .iter()
      .position(|&byte| byte == b',')
      .map_or(bytes.len(), |comma| start + comma);
    at = end;
    text[start..end].to_owned()
  } else {
    "/".to_owned()
  };

  let mut id = None;
  if bytes.get(at + 1).is_some_and(u8::is_ascii_digit) {
    let start = at + 1;
    let end = bytes[start..]
      .iter()
      .position(|byte| !byte.is_ascii_digit())
      .map_or(bytes.len(), |stop| start + stop);
    id = text[start..end].parse::<f64>().ok();
    at = end - 1;
  }

  let data = match text.get(at + 1..) {
    Some(data) if !data.is_empty() => {
      Some(serde_json::from_str::<Value>(data).map_err(|_| Rejected("invalid payload"))?)
    }
    _ => None,
  };

  match kind {
    0 => match data {
      None | Some(Value::Object(_) | Value::Array(_) | Value::Null) => {
        Ok(SocketPacket::Connect { nsp })
      }
      Some(_) => Err(Rejected("invalid payload")),
    },
    1 => match data {
      None => Ok(SocketPacket::Disconnect { nsp }),
      Some(_) => Err(Rejected("invalid payload")),
    },
    2 | 5 => {
      let args = match data {
        None => Vec::new(),
        Some(Value::Array(args))
          if matches!(args.first(), Some(Value::String(_) | Value::Number(_))) =>
        {
          args
        }
        Some(_) => return Err(Rejected("invalid payload")),
      };
      Ok(if kind == 2 {
        SocketPacket::Event { nsp, id, args }
      } else {
        SocketPacket::Binary {
          nsp,
          id,
          attachments,
          event: Some(args),
        }
      })
    }
    3 | 6 => match data {
      None | Some(Value::Array(_)) => Ok(if kind == 3 {
        SocketPacket::Other
      } else {
        SocketPacket::Binary {
          nsp,
          id,
          attachments,
          event: None,
        }
      }),
      Some(_) => Err(Rejected("invalid payload")),
    },
    _ => match data {
      None | Some(Value::String(_) | Value::Object(_) | Value::Array(_) | Value::Null) => {
        Ok(SocketPacket::Other)
      }
      Some(_) => Err(Rejected("invalid payload")),
    },
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::{
    decode_binary_payload, decode_packet, decode_payload, decode_socket, encode_payload,
    EnginePacket, EngineType, Rejected, SocketPacket,
  };

  fn text(kind: EngineType, data: &str) -> EnginePacket {
    EnginePacket::Text {
      kind,
      data: data.to_owned(),
    }
  }

  #[test]
  fn a_payload_is_packets_behind_their_lengths() {
    // What socket.io-client 2.5.0 posted for two emits in one request.
    let payload =
      decode_payload(r#"23:421["subscribe","sync"]39:422["subscribe","dashd/rawtransaction"]"#);
    assert!(!payload.malformed);
    assert_eq!(
      payload.packets,
      vec![
        text(EngineType::Message, r#"21["subscribe","sync"]"#),
        text(
          EngineType::Message,
          r#"22["subscribe","dashd/rawtransaction"]"#
        ),
      ]
    );
    assert_eq!(
      decode_payload("1:2").packets,
      vec![text(EngineType::Ping, "")]
    );
    assert_eq!(
      decode_payload("1:1").packets,
      vec![text(EngineType::Close, "")]
    );
  }

  #[test]
  fn lengths_count_utf16_units() {
    // U+1F600 is two units, "é" is one.
    let payload = decode_payload("4:4\u{1F600}é2:42");
    assert!(!payload.malformed);
    assert_eq!(
      payload.packets,
      vec![
        text(EngineType::Message, "\u{1F600}é"),
        text(EngineType::Message, "2"),
      ]
    );
    assert_eq!(encode_payload(["4\u{1F600}é", "3"]), "4:4\u{1F600}é1:3");
    // A length that ends inside a character.
    assert!(decode_payload("2:4\u{1F600}").malformed);
  }

  #[test]
  fn a_broken_payload_keeps_the_packets_before_the_break() {
    for body in ["", "1:21", "1:2x:3", "5:2", ":2", "1:9", "-1:2", "1:2 "] {
      assert!(decode_payload(body).malformed, "{body:?}");
    }
    let payload = decode_payload("1:23:4");
    assert_eq!(payload.packets, vec![text(EngineType::Ping, "")]);
    assert!(payload.malformed);
    // An empty packet is skipped, not an error.
    let payload = decode_payload("0:1:2");
    assert_eq!(payload.packets, vec![text(EngineType::Ping, "")]);
    assert!(!payload.malformed);
  }

  #[test]
  fn the_handshake_payload_encodes_as_the_live_service_sends_it() {
    let open = r#"0{"sid":"wU_PIhQkK9DOuETEAZnw","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}"#;
    assert_eq!(
      encode_payload([open, "40"]),
      r#"97:0{"sid":"wU_PIhQkK9DOuETEAZnw","upgrades":["websocket"],"pingInterval":25000,"pingTimeout":20000}2:40"#
    );
  }

  #[test]
  fn packets_carry_a_type_digit() {
    assert_eq!(
      decode_packet("2probe"),
      Some(text(EngineType::Ping, "probe"))
    );
    assert_eq!(decode_packet("5"), Some(text(EngineType::Upgrade, "")));
    assert_eq!(decode_packet(""), None);
    assert_eq!(decode_packet("7"), None);
    assert_eq!(decode_packet("x"), None);
    assert_eq!(
      decode_packet("b4aGk="),
      Some(EnginePacket::Binary {
        kind: Some(EngineType::Message)
      })
    );
  }

  #[test]
  fn a_binary_payload_frames_text_and_bytes() {
    let mut body = vec![0, 2, 255];
    body.extend_from_slice(b"40");
    body.extend_from_slice(&[1, 3, 255, 4, 0xde, 0xad]);
    let payload = decode_binary_payload(&body);
    assert!(!payload.malformed);
    assert_eq!(
      payload.packets,
      vec![
        text(EngineType::Message, "0"),
        EnginePacket::Binary {
          kind: Some(EngineType::Message)
        },
      ]
    );
    assert!(decode_binary_payload(&[0, 9, 255, b'4']).malformed);
    assert!(decode_binary_payload(&[0, 1]).malformed);
  }

  fn event(id: Option<f64>, args: serde_json::Value) -> SocketPacket {
    SocketPacket::Event {
      nsp: "/".to_owned(),
      id,
      args: args.as_array().expect("array").clone(),
    }
  }

  #[test]
  fn events_decode_with_and_without_an_acknowledgement_id() {
    assert_eq!(
      decode_socket(r#"2["subscribe","inv"]"#),
      Ok(event(None, json!(["subscribe", "inv"])))
    );
    // The Insight UI's emits always ask for an acknowledgement.
    assert_eq!(
      decode_socket(r#"20["subscribe","inv"]"#),
      Ok(event(Some(0.0), json!(["subscribe", "inv"])))
    );
    assert_eq!(
      decode_socket(
        r#"212["unsubscribe","dashd/addresstxid",["XdAUmwtig27HBG6WfYyHAzP8n6XC9jESEw"]]"#
      ),
      Ok(event(
        Some(12.0),
        json!([
          "unsubscribe",
          "dashd/addresstxid",
          ["XdAUmwtig27HBG6WfYyHAzP8n6XC9jESEw"]
        ])
      ))
    );
    assert_eq!(decode_socket("2"), Ok(event(None, json!([]))));
    assert_eq!(decode_socket("27"), Ok(event(Some(7.0), json!([]))));
  }

  #[test]
  fn namespaces_are_read_up_to_the_comma() {
    assert_eq!(
      decode_socket("0/chat"),
      Ok(SocketPacket::Connect {
        nsp: "/chat".to_owned()
      })
    );
    assert_eq!(
      decode_socket("0/chat?token=1,"),
      Ok(SocketPacket::Connect {
        nsp: "/chat?token=1".to_owned()
      })
    );
    assert_eq!(
      decode_socket(r#"2/chat,5["hello"]"#),
      Ok(SocketPacket::Event {
        nsp: "/chat".to_owned(),
        id: Some(5.0),
        args: vec![json!("hello")],
      })
    );
    assert_eq!(
      decode_socket("1"),
      Ok(SocketPacket::Disconnect {
        nsp: "/".to_owned()
      })
    );
  }

  #[test]
  fn packets_the_reference_decoder_throws_on_are_rejected() {
    for packet in [
      r#"2{"a":1}"#,
      "2[]",
      "2[null]",
      r#"2["subscribe""#,
      "2x",
      "1[]",
      "0true",
      "3{}",
      "4true",
      "5-[\"a\"]",
      "50-[\"a\"]",
      "5x-[\"a\"]",
      "511-[\"a\"]",
      "5[\"a\"]",
    ] {
      assert!(
        matches!(decode_socket(packet), Err(Rejected(_))),
        "{packet:?}"
      );
    }
  }

  #[test]
  fn unknown_types_and_other_packets_are_left_alone() {
    assert_eq!(decode_socket("7"), Ok(SocketPacket::Unknown));
    assert_eq!(decode_socket("x"), Ok(SocketPacket::Unknown));
    assert_eq!(decode_socket("9[1]"), Ok(SocketPacket::Unknown));
    assert_eq!(decode_socket("31[]"), Ok(SocketPacket::Other));
    assert_eq!(decode_socket(r#"4"oops""#), Ok(SocketPacket::Other));
  }

  #[test]
  fn binary_events_name_their_attachments() {
    assert_eq!(
      decode_socket(r#"51-["subscribe",{"_placeholder":true,"num":0}]"#),
      Ok(SocketPacket::Binary {
        nsp: "/".to_owned(),
        id: None,
        attachments: 1,
        event: Some(vec![
          json!("subscribe"),
          json!({"_placeholder": true, "num": 0})
        ]),
      })
    );
  }
}
