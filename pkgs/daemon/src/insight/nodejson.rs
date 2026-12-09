//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! The node's JSON reader and printer, as far as Insight's answers show them.
//!
//! `/gobject/deserialize` and `/gobject/check` hand the caller's data to the
//! node, which reads it with its own JSON library and, for the first route,
//! prints it again. Neither answer can be rebuilt with `serde_json`, because
//! the library differs from it in ways a caller sees:
//!
//! - An object keeps its members in the order they were written, and keeps
//!   both members of a repeated name.
//! - A number is kept as the text it was written with: `1.00000000` and `1E5`
//!   come back unchanged.
//! - A read that fails does not leave nothing behind. The node ignores the
//!   failure and goes on with whatever had been read up to that point, so an
//!   unfinished `[1,2` prints as `[1,2]`.
//! - An object that was cut off between a name and its value cannot be
//!   printed or looked into at that name. The library's error for it is the
//!   text of its standard library's range check.
//! - Text is checked loosely: an overlong encoding is accepted and shortened,
//!   two halves of a surrogate pair combine wherever they come from, and a
//!   code point beyond Unicode's last one passes through.
//!
//! So this is a port of the library's reader, statement for statement where
//! the order of its tests decides the outcome, checked against answers the
//! live service gave.

use std::borrow::Cow;

/// The text of an exception the library throws when a value is not what the
/// caller asked for. The node passes it on in its error messages.
pub(super) type Thrown = Cow<'static, str>;

/// How deep arrays and objects may nest.
const MAX_DEPTH: usize = 512;

/// What a missing member reads as.
static NULL: NodeJson = NodeJson::Null;

/// One JSON value as the node's library holds it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum NodeJson {
  #[default]
  Null,
  Bool(bool),
  /// A number, as the text it was written with.
  Number(String),
  /// Text as bytes: almost always UTF-8, but see the module's notes.
  Text(Vec<u8>),
  Array(Vec<Self>),
  /// Names and values side by side. A read that stopped after a name leaves
  /// one name more than there are values.
  Object {
    names: Vec<Vec<u8>>,
    values: Vec<Self>,
  },
}

/// The standard library's complaint about an index past the end, which is
/// what the node reports for a name that has no value.
fn out_of_range(index: usize, size: usize) -> Thrown {
  format!("vector::_M_range_check: __n (which is {index}) >= this->size() (which is {size})").into()
}

impl NodeJson {
  /// Read `raw`. The second value says whether it was one whole JSON text;
  /// the first is what the library holds afterwards either way.
  pub(super) fn read(raw: &[u8]) -> (Self, bool) {
    let mut reader = Reader::default();
    let whole = reader.run(raw).is_some();
    (reader.finish(), whole)
  }

  /// Print the value without any white space.
  ///
  /// # Errors
  ///
  /// The range check's text when an object has a name without a value.
  pub(super) fn write(&self) -> Result<Vec<u8>, Thrown> {
    let mut out = Vec::new();
    self.write_into(&mut out)?;
    Ok(out)
  }

  fn write_into(&self, out: &mut Vec<u8>) -> Result<(), Thrown> {
    match self {
      Self::Null => out.extend_from_slice(b"null"),
      Self::Bool(true) => out.extend_from_slice(b"true"),
      Self::Bool(false) => out.extend_from_slice(b"false"),
      Self::Number(text) => out.extend_from_slice(text.as_bytes()),
      Self::Text(text) => write_text(text, out),
      Self::Array(values) => {
        out.push(b'[');
        for (index, value) in values.iter().enumerate() {
          if index > 0 {
            out.push(b',');
          }
          value.write_into(out)?;
        }
        out.push(b']');
      }
      Self::Object { names, values } => {
        out.push(b'{');
        for (index, name) in names.iter().enumerate() {
          write_text(name, out);
          out.push(b':');
          values
            .get(index)
            .ok_or_else(|| out_of_range(index, values.len()))?
            .write_into(out)?;
          if index + 1 != values.len() {
            out.push(b',');
          }
        }
        out.push(b'}');
      }
    }
    Ok(())
  }

  pub(super) fn is_object(&self) -> bool {
    matches!(self, Self::Object { .. })
  }

  pub(super) fn is_number(&self) -> bool {
    matches!(self, Self::Number(_))
  }

  /// The library's name for the kind of value this is, as it appears in the
  /// complaints of a node from 23.
  pub(super) fn type_name(&self) -> &'static str {
    match self {
      Self::Null => "null",
      Self::Bool(_) => "bool",
      Self::Number(_) => "number",
      Self::Text(_) => "string",
      Self::Array(_) => "array",
      Self::Object { .. } => "object",
    }
  }

  /// The first member called `name`; `null` when there is none, or when this
  /// is not an object.
  ///
  /// # Errors
  ///
  /// The range check's text when the name is there without a value.
  pub(super) fn member(&self, name: &str) -> Result<&Self, Thrown> {
    let Self::Object { names, values } = self else {
      return Ok(&NULL);
    };
    match names.iter().position(|held| held == name.as_bytes()) {
      Some(index) => values
        .get(index)
        .ok_or_else(|| out_of_range(index, values.len())),
      None => Ok(&NULL),
    }
  }

  /// The values of an array, or of an object's members.
  ///
  /// # Errors
  ///
  /// The library's text for a value that is neither.
  pub(super) fn values(&self) -> Result<&[Self], Thrown> {
    match self {
      Self::Array(values) | Self::Object { values, .. } => Ok(values),
      _ => Err("JSON value is not an object or array as expected".into()),
    }
  }

  /// # Errors
  ///
  /// The library's text for a value that is not text.
  pub(super) fn text(&self) -> Result<&[u8], Thrown> {
    match self {
      Self::Text(text) => Ok(text),
      _ => Err("JSON value is not a string as expected".into()),
    }
  }

  /// # Errors
  ///
  /// The library's text for a value that is not a number, or for a number
  /// that is not written as an integer of 32 bits.
  pub(super) fn int32(&self) -> Result<i32, Thrown> {
    match self {
      Self::Number(text) => text.parse().map_err(|_| "JSON integer out of range".into()),
      _ => Err("JSON value is not an integer as expected".into()),
    }
  }

  /// # Errors
  ///
  /// As [`Self::int32`], for 64 bits. `1.0` and `1e3` are not integers here:
  /// the digits have to be all there is.
  pub(super) fn int64(&self) -> Result<i64, Thrown> {
    match self {
      Self::Number(text) => text.parse().map_err(|_| "JSON integer out of range".into()),
      _ => Err("JSON value is not an integer as expected".into()),
    }
  }

  /// # Errors
  ///
  /// The library's text for a value that is not a number, or for one too
  /// large for a double. One too small to tell from zero reads as zero.
  pub(super) fn real(&self) -> Result<f64, Thrown> {
    match self {
      Self::Number(text) => match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(value),
        _ => Err("JSON double out of range".into()),
      },
      _ => Err("JSON value is not a number as expected".into()),
    }
  }
}

/// Print text between quotes with the library's escapes: the quote, the
/// backslash, every control character and the delete character. A slash and
/// everything above ASCII go out as they are.
fn write_text(text: &[u8], out: &mut Vec<u8>) {
  out.push(b'"');
  for &byte in text {
    match byte {
      b'"' => out.extend_from_slice(b"\\\""),
      b'\\' => out.extend_from_slice(b"\\\\"),
      0x08 => out.extend_from_slice(b"\\b"),
      0x09 => out.extend_from_slice(b"\\t"),
      0x0a => out.extend_from_slice(b"\\n"),
      0x0c => out.extend_from_slice(b"\\f"),
      0x0d => out.extend_from_slice(b"\\r"),
      0x00..=0x1f | 0x7f => out.extend_from_slice(format!("\\u{byte:04x}").as_bytes()),
      _ => out.push(byte),
    }
  }
  out.push(b'"');
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
  /// Nothing but white space is left.
  End,
  /// Something that is no token.
  Bad,
  ObjectOpen,
  ObjectClose,
  ArrayOpen,
  ArrayClose,
  Colon,
  Comma,
  Null,
  True,
  False,
  Number(String),
  Text(Vec<u8>),
}

impl Token {
  fn starts_a_value(&self) -> bool {
    matches!(
      self,
      Self::Null
        | Self::True
        | Self::False
        | Self::Number(_)
        | Self::Text(_)
        | Self::ObjectOpen
        | Self::ArrayOpen
    )
  }
}

/// The next token of `raw` and how many bytes it took, white space before
/// it included.
fn next_token(raw: &[u8]) -> (Token, usize) {
  let skipped = raw
    .iter()
    .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
    .count();
  let rest = raw.get(skipped..).unwrap_or_default();
  let Some(&first) = rest.first() else {
    return (Token::End, 0);
  };
  let (token, length) = match first {
    b'{' => (Token::ObjectOpen, 1),
    b'}' => (Token::ObjectClose, 1),
    b'[' => (Token::ArrayOpen, 1),
    b']' => (Token::ArrayClose, 1),
    b':' => (Token::Colon, 1),
    b',' => (Token::Comma, 1),
    b'n' if rest.starts_with(b"null") => (Token::Null, 4),
    b't' if rest.starts_with(b"true") => (Token::True, 4),
    b'f' if rest.starts_with(b"false") => (Token::False, 5),
    b'-' | b'0'..=b'9' => match number_length(rest) {
      Some(length) => (
        Token::Number(String::from_utf8_lossy(rest.get(..length).unwrap_or_default()).into_owned()),
        length,
      ),
      None => (Token::Bad, 0),
    },
    b'"' => match text_token(rest) {
      Some((text, length)) => (Token::Text(text), length),
      None => (Token::Bad, 0),
    },
    _ => (Token::Bad, 0),
  };
  (token, skipped + length)
}

/// The length of the number `raw` begins with, or `None` when what is there
/// is not written as JSON writes a number.
///
/// One thing passes that JSON does not allow: a minus sign as the very last
/// byte of the input is a number of its own.
fn number_length(raw: &[u8]) -> Option<usize> {
  // The library reads from a buffer with a zero byte behind its end.
  let at = |index: usize| raw.get(index).copied().unwrap_or(0);
  let digit = |index: usize| at(index).is_ascii_digit();

  let first_digit = usize::from(!digit(0));
  if at(first_digit) == b'0' && digit(first_digit + 1) {
    return None;
  }
  let mut end = 1;
  if at(0) == b'-' && end < raw.len() && !digit(end) {
    return None;
  }
  while digit(end) {
    end += 1;
  }
  if at(end) == b'.' {
    end += 1;
    if !digit(end) {
      return None;
    }
    while digit(end) {
      end += 1;
    }
  }
  if matches!(at(end), b'e' | b'E') {
    end += 1;
    if matches!(at(end), b'+' | b'-') {
      end += 1;
    }
    if !digit(end) {
      return None;
    }
    while digit(end) {
      end += 1;
    }
  }
  Some(end)
}

/// The text `raw` begins with, its escapes resolved, and its length with
/// both quotes. `None` when it does not end, or holds what the library
/// refuses.
fn text_token(raw: &[u8]) -> Option<(Vec<u8>, usize)> {
  let mut filter = TextFilter::default();
  let mut at = 1;
  loop {
    let byte = *raw.get(at)?;
    if byte < 0x20 {
      return None;
    }
    match byte {
      b'\\' => {
        at += 1;
        match *raw.get(at)? {
          b'"' => filter.byte(b'"')?,
          b'\\' => filter.byte(b'\\')?,
          b'/' => filter.byte(b'/')?,
          b'b' => filter.byte(0x08)?,
          b'f' => filter.byte(0x0c)?,
          b'n' => filter.byte(b'\n')?,
          b'r' => filter.byte(b'\r')?,
          b't' => filter.byte(b'\t')?,
          b'u' => {
            // Four digits, and the library insists on one more byte after
            // them, which a text that ends properly always has.
            let digits = raw.get(at + 1..at + 5)?;
            if at + 5 >= raw.len() {
              return None;
            }
            let mut code_point = 0;
            for digit in digits {
              code_point = code_point * 16 + char::from(*digit).to_digit(16)?;
            }
            filter.code_point(code_point)?;
            at += 4;
          }
          _ => return None,
        }
        at += 1;
      }
      b'"' => {
        at += 1;
        break;
      }
      other => {
        filter.byte(other)?;
        at += 1;
      }
    }
  }
  filter.finish().map(|text| (text, at))
}

/// The library's check of a text's encoding. Every step answers `None` for
/// what the library marks as invalid; it then refuses the whole text.
#[derive(Debug, Default)]
struct TextFilter {
  out: Vec<u8>,
  /// The code point a multi-byte sequence has built so far.
  building: u32,
  /// How many bits of it are still to come; zero outside a sequence.
  pending_bits: u32,
  /// The first half of a surrogate pair that waits for its second.
  high_surrogate: u32,
}

impl TextFilter {
  /// One byte of the text, or the character an escape stands for.
  fn byte(&mut self, byte: u8) -> Option<()> {
    let bits = u32::from(byte);
    if self.pending_bits == 0 {
      match byte {
        // Plain ASCII goes straight out, also between the two halves of a
        // surrogate pair, which the library does not notice.
        0x00..=0x7f => self.out.push(byte),
        0xc0..=0xdf => {
          self.building = (bits & 0x1f) << 6;
          self.pending_bits = 6;
        }
        0xe0..=0xef => {
          self.building = (bits & 0x0f) << 12;
          self.pending_bits = 12;
        }
        0xf0..=0xf7 => {
          self.building = (bits & 0x07) << 18;
          self.pending_bits = 18;
        }
        // A continuation byte with nothing to continue, or a byte no
        // encoding uses.
        _ => return None,
      }
      return Some(());
    }
    if bits & 0xc0 != 0x80 {
      return None;
    }
    self.pending_bits -= 6;
    self.building |= (bits & 0x3f) << self.pending_bits;
    if self.pending_bits == 0 {
      // No test for an overlong sequence: it is taken for the code point it
      // spells and comes out in the short form.
      self.code_point(self.building)?;
    }
    Some(())
  }

  /// A whole code point: from a `\u` escape, or from a finished sequence.
  fn code_point(&mut self, code_point: u32) -> Option<()> {
    if self.pending_bits != 0 {
      return None;
    }
    match code_point {
      0xd800..=0xdbff => {
        if self.high_surrogate != 0 {
          return None;
        }
        self.high_surrogate = code_point;
      }
      0xdc00..=0xdfff => {
        if self.high_surrogate == 0 {
          return None;
        }
        // The library joins the halves with "or" where the rule adds, so
        // the planes above the second come out as lower ones.
        self.append(0x10000 | ((self.high_surrogate - 0xd800) << 10) | (code_point - 0xdc00));
        self.high_surrogate = 0;
      }
      _ => {
        if self.high_surrogate != 0 {
          return None;
        }
        self.append(code_point);
      }
    }
    Some(())
  }

  /// Encode one code point. Nothing limits it to Unicode's range: four
  /// bytes can spell up to `0x1fffff`, and such bytes are not UTF-8.
  fn append(&mut self, code_point: u32) {
    let six_bits = |shift: u32| 0x80 | ((code_point >> shift) & 0x3f) as u8;
    match code_point {
      0..=0x7f => self.out.push(code_point as u8),
      0x80..=0x7ff => self
        .out
        .extend([0xc0 | (code_point >> 6) as u8, six_bits(0)]),
      0x800..=0xffff => {
        self
          .out
          .extend([0xe0 | (code_point >> 12) as u8, six_bits(6), six_bits(0)]);
      }
      _ => self.out.extend([
        0xf0 | ((code_point >> 18) & 0x07) as u8,
        six_bits(12),
        six_bits(6),
        six_bits(0),
      ]),
    }
  }

  fn finish(self) -> Option<Vec<u8>> {
    (self.pending_bits == 0 && self.high_surrogate == 0).then_some(self.out)
  }
}

/// What the reader waits for. Several can be set at once; the order in which
/// [`Reader::expected`] tests them is the library's.
const NAME: u8 = 1;
const COLON: u8 = 1 << 1;
const ARRAY_VALUE: u8 = 1 << 2;
const VALUE: u8 = 1 << 3;
const NOT_VALUE: u8 = 1 << 4;

#[derive(Debug, Default)]
struct Reader {
  /// The arrays and objects not closed yet, outermost first. The library
  /// hangs each into its parent when it opens; here that happens when it
  /// closes or when reading stops, which puts it in the same place, because
  /// nothing else is added to the parent in between.
  open: Vec<NodeJson>,
  /// The top-level value once it is finished.
  root: NodeJson,
  expect: u8,
}

impl Reader {
  /// Read one JSON text. `None` as soon as something is wrong; what was read
  /// until then stays.
  fn run(&mut self, raw: &[u8]) -> Option<()> {
    let mut rest = raw;
    let mut after_comma = false;
    let mut after_array_open = false;
    loop {
      let (token, used) = next_token(rest);
      if matches!(token, Token::End | Token::Bad) {
        return None;
      }
      rest = rest.get(used..)?;
      self.expected(&token)?;
      let is_comma = token == Token::Comma;
      let is_array_open = token == Token::ArrayOpen;
      self.take(token, after_comma, after_array_open)?;
      after_comma = is_comma;
      after_array_open = is_array_open;
      if self.open.is_empty() {
        break;
      }
    }
    // Nothing may follow the value.
    (next_token(rest).0 == Token::End).then_some(())
  }

  /// Hold `token` against what is expected at this point.
  fn expected(&mut self, token: &Token) -> Option<()> {
    let starts_a_value = token.starts_a_value();
    if self.expect & VALUE != 0 {
      if !starts_a_value {
        return None;
      }
      self.expect &= !VALUE;
    } else if self.expect & ARRAY_VALUE != 0 {
      if !starts_a_value && *token != Token::ArrayClose {
        return None;
      }
      self.expect &= !ARRAY_VALUE;
    } else if self.expect & NAME != 0 {
      if !matches!(token, Token::ObjectClose | Token::Text(_)) {
        return None;
      }
    } else if self.expect & COLON != 0 {
      if *token != Token::Colon {
        return None;
      }
      self.expect &= !COLON;
    } else if *token == Token::Colon {
      return None;
    }
    if self.expect & NOT_VALUE != 0 {
      if starts_a_value {
        return None;
      }
      self.expect &= !NOT_VALUE;
    }
    Some(())
  }

  fn take(&mut self, token: Token, after_comma: bool, after_array_open: bool) -> Option<()> {
    match token {
      Token::ObjectOpen => {
        self.open.push(NodeJson::Object {
          names: Vec::new(),
          values: Vec::new(),
        });
        if self.open.len() > MAX_DEPTH {
          return None;
        }
        self.expect |= NAME;
      }
      Token::ArrayOpen => {
        self.open.push(NodeJson::Array(Vec::new()));
        if self.open.len() > MAX_DEPTH {
          return None;
        }
        self.expect |= ARRAY_VALUE;
      }
      Token::ObjectClose | Token::ArrayClose => {
        if after_comma {
          return None;
        }
        let fits = match self.open.last()? {
          NodeJson::Object { .. } => token == Token::ObjectClose,
          _ => token == Token::ArrayClose,
        };
        if !fits {
          return None;
        }
        let closed = self.open.pop()?;
        self.put(closed);
        self.expect &= !NAME;
        self.expect |= NOT_VALUE;
      }
      Token::Colon => {
        if !self.open.last()?.is_object() {
          return None;
        }
        self.expect |= VALUE;
      }
      Token::Comma => {
        if after_comma || after_array_open {
          return None;
        }
        self.expect |= if self.open.last()?.is_object() {
          NAME
        } else {
          ARRAY_VALUE
        };
      }
      Token::Null => self.value(NodeJson::Null),
      Token::True => self.value(NodeJson::Bool(true)),
      Token::False => self.value(NodeJson::Bool(false)),
      Token::Number(text) => self.value(NodeJson::Number(text)),
      Token::Text(text) => {
        if self.expect & NAME == 0 {
          self.value(NodeJson::Text(text));
        } else {
          let Some(NodeJson::Object { names, .. }) = self.open.last_mut() else {
            return None;
          };
          names.push(text);
          self.expect &= !NAME;
          self.expect |= COLON | NOT_VALUE;
        }
      }
      Token::End | Token::Bad => return None,
    }
    Some(())
  }

  fn value(&mut self, value: NodeJson) {
    self.put(value);
    self.expect |= NOT_VALUE;
  }

  /// Add a value to the innermost open array or object; without one, it is
  /// the top-level value.
  fn put(&mut self, value: NodeJson) {
    match self.open.last_mut() {
      Some(NodeJson::Array(values) | NodeJson::Object { values, .. }) => values.push(value),
      _ => self.root = value,
    }
  }

  /// What the library holds when reading has ended, well or not.
  fn finish(mut self) -> NodeJson {
    while let Some(inner) = self.open.pop() {
      self.put(inner);
    }
    self.root
  }
}

#[cfg(test)]
mod tests {
  use super::NodeJson;

  /// Read `text` and print what the library is left with.
  fn reprinted(text: &[u8]) -> (String, bool) {
    let (value, whole) = NodeJson::read(text);
    let printed = match value.write() {
      Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
      Err(thrown) => format!("thrown: {thrown}"),
    };
    (printed, whole)
  }

  fn whole(text: &str) -> String {
    let (printed, whole) = reprinted(text.as_bytes());
    assert!(whole, "{text}");
    printed
  }

  fn broken(text: &str) -> String {
    let (printed, whole) = reprinted(text.as_bytes());
    assert!(!whole, "{text}");
    printed
  }

  // The live service's answers for these and other inputs are replayed in
  // `govdata`. What is here follows from the library's source alone.

  #[test]
  fn order_spelling_and_repeated_names_are_kept() {
    assert_eq!(
      whole(r#" { "b" : 1.00000000 , "a" : [ 1E5 , -0.0 , 12e+3 ] , "b" : 2 } "#),
      r#"{"b":1.00000000,"a":[1E5,-0.0,12e+3],"b":2}"#
    );
    assert_eq!(whole("\t[\r\n]"), "[]");
    assert_eq!(whole("{}"), "{}");
    assert_eq!(
      whole(r#"[true,false,null,"",{"":[]}]"#),
      r#"[true,false,null,"",{"":[]}]"#
    );
  }

  #[test]
  fn a_single_value_is_a_whole_text() {
    assert_eq!(whole("5"), "5");
    assert_eq!(whole("-0"), "-0");
    assert_eq!(whole(r#""a""#), r#""a""#);
    assert_eq!(whole(" null "), "null");
    assert_eq!(whole("true"), "true");
  }

  #[test]
  fn what_was_read_before_a_fault_stays() {
    for (text, left) in [
      ("", "null"),
      ("   ", "null"),
      ("x", "null"),
      ("}", "null"),
      ("]", "null"),
      (",", "null"),
      (":", "null"),
      ("nul", "null"),
      ("tru", "null"),
      ("[", "[]"),
      ("{", "{}"),
      ("[1,2", "[1,2]"),
      ("[1,2,", "[1,2]"),
      ("[1,]", "[1]"),
      ("[1 2]", "[1]"),
      ("[,1]", "[]"),
      ("[1,,2]", "[1]"),
      ("[1:2]", "[1]"),
      ("[1}", "[1]"),
      ("[[1],[2", "[[1],[2]]"),
      (r#"{"a":1,"#, r#"{"a":1}"#),
      (r#"{"a":1,}"#, r#"{"a":1}"#),
      (r#"{"a":1]"#, r#"{"a":1}"#),
      (r#"{"a":1 "b":2}"#, r#"{"a":1}"#),
      (r#"{"a":1:2}"#, r#"{"a":1}"#),
      (r#"{"a":{} "b":1}"#, r#"{"a":{}}"#),
      (r#"{"a":[1,{"b":2"#, r#"{"a":[1,{"b":2}]}"#),
      ("{1:2}", "{}"),
      ("{,}", "{}"),
      ("{]", "{}"),
      ("[}", "[]"),
      // A single value with something after it.
      ("1 2", "1"),
      (r#""a" x"#, r#""a""#),
      ("nullx", "null"),
      ("truex", "true"),
      ("[1]]", "[1]"),
      ("{}{}", "{}"),
    ] {
      assert_eq!(broken(text), left, "{text}");
    }
  }

  #[test]
  fn a_name_without_a_value_cannot_be_printed() {
    for (text, index) in [
      (r#"{"a""#, 0),
      (r#"{"a":"#, 0),
      (r#"{"a"}"#, 0),
      (r#"{"a":}"#, 0),
      (r#"{"a" 1}"#, 0),
      (r#"{"a":1,"b""#, 1),
      (r#"{"a":1,"b":x"#, 1),
      (r#"[{"a":1,"b":2,"c""#, 2),
      (r#"{"a":{"b":"#, 0),
    ] {
      assert_eq!(
        broken(text),
        format!(
          "thrown: vector::_M_range_check: __n (which is {index}) >= this->size() (which is {index})"
        ),
        "{text}"
      );
    }
    // And the name cannot be looked up, while those before it can.
    let (value, _) = NodeJson::read(br#"{"a":1,"b""#);
    assert_eq!(value.member("a"), Ok(&NodeJson::Number("1".to_owned())));
    assert_eq!(
      value.member("b").map_err(|thrown| thrown.into_owned()),
      Err("vector::_M_range_check: __n (which is 1) >= this->size() (which is 1)".to_owned())
    );
    assert_eq!(value.member("c"), Ok(&NodeJson::Null));
  }

  #[test]
  fn numbers_are_held_to_jsons_spelling_with_one_exception() {
    for text in [
      "01", "-01", "00", "1.", "1.e5", ".5", "1e", "1e+", "-x", "- 1", "+1", "1x", "0x10", "--1",
      "Infinity", "NaN",
    ] {
      assert!(!NodeJson::read(text.as_bytes()).1, "{text}");
      assert!(!NodeJson::read(format!("[{text}]").as_bytes()).1, "{text}");
    }
    for text in [
      "0",
      "-0",
      "10",
      "0.5",
      "-0.0",
      "1e5",
      "1E-5",
      "1.5e+10",
      "123456789012345678901234567890",
    ] {
      assert_eq!(whole(text), text);
    }
    // A minus sign as the last byte of the input passes for a number.
    assert_eq!(whole("-"), "-");
    assert_eq!(broken("[-"), "[-]");
    assert_eq!(broken("[-]"), "[]");
  }

  #[test]
  fn numbers_convert_as_the_library_converts_them() {
    let number = |text: &str| NodeJson::Number(text.to_owned());
    assert_eq!(number("1").int32(), Ok(1));
    assert_eq!(number("-0").int32(), Ok(0));
    assert_eq!(number("2147483647").int32(), Ok(i32::MAX));
    for text in ["2147483648", "1.0", "1e0", "-"] {
      assert_eq!(
        number(text).int32(),
        Err("JSON integer out of range".into()),
        "{text}"
      );
    }
    assert_eq!(number("9223372036854775807").int64(), Ok(i64::MAX));
    assert_eq!(number("-9223372036854775808").int64(), Ok(i64::MIN));
    for text in ["9223372036854775808", "1796496355.5", "1e3", "-"] {
      assert_eq!(
        number(text).int64(),
        Err("JSON integer out of range".into()),
        "{text}"
      );
    }
    assert_eq!(number("5").real(), Ok(5.0));
    assert_eq!(number("1E2").real(), Ok(100.0));
    assert_eq!(number("-0.0").real(), Ok(-0.0));
    // Too small for a double is zero, too large is an error.
    assert_eq!(number("1e-999").real(), Ok(0.0));
    for text in ["1e999", "-1e999", "-"] {
      assert_eq!(
        number(text).real(),
        Err("JSON double out of range".into()),
        "{text}"
      );
    }
    let text = NodeJson::Text(b"1".to_vec());
    assert_eq!(
      text.int32(),
      Err("JSON value is not an integer as expected".into())
    );
    assert_eq!(
      text.int64(),
      Err("JSON value is not an integer as expected".into())
    );
    assert_eq!(
      text.real(),
      Err("JSON value is not a number as expected".into())
    );
    assert_eq!(
      NodeJson::Null.text(),
      Err("JSON value is not a string as expected".into())
    );
    assert_eq!(
      NodeJson::Null.values().map(<[NodeJson]>::len),
      Err("JSON value is not an object or array as expected".into())
    );
  }

  #[test]
  fn escapes_are_resolved_and_written_the_librarys_way() {
    // Built from pieces so that no escape stands in this file as itself.
    let escaped = |digits: &str| format!("{}u{digits}", '\\');
    let input = format!(
      r#"["{}{}\/\b\f\n\r\t\"\\{}{}"]"#,
      escaped("00e9"),
      escaped("007F"),
      escaped("0000"),
      escaped("001f"),
    );
    let output = format!(
      r#"["{}{}/\b\f\n\r\t\"\\{}{}"]"#,
      '\u{e9}',
      escaped("007f"),
      escaped("0000"),
      escaped("001f"),
    );
    assert_eq!(whole(&input), output);
    // A raw delete character is escaped on the way out; raw control
    // characters do not get in.
    assert_eq!(
      reprinted(b"[\"\x7f\"]").0,
      format!(r#"["{}"]"#, escaped("007f"))
    );
    assert!(!NodeJson::read(b"[\"\x1f\"]").1);
    assert!(!NodeJson::read(b"[\"\n\"]").1);
    assert!(!NodeJson::read(b"[\"\0\"]").1);
    for text in [
      r#"["\x"]"#.to_owned(),
      format!(r#"["{}"]"#, escaped("12")),
      format!(r#"["{}"]"#, escaped("12g4")),
      r#"["abc"#.to_owned(),
      r#"["abc\"#.to_owned(),
      // Four digits with nothing after them.
      format!(r#"["{}"#, escaped("1234")),
    ] {
      assert!(!NodeJson::read(text.as_bytes()).1, "{text}");
    }
    assert_eq!(
      whole(&format!(r#"["{}"]"#, escaped("1234"))),
      "[\"\u{1234}\"]"
    );
  }

  #[test]
  fn surrogate_escapes_pair_up_as_the_library_pairs_them() {
    let escaped = |digits: &str| format!("{}u{digits}", '\\');
    let pair = |high: &str, low: &str| format!(r#"["{}{}"]"#, escaped(high), escaped(low));
    assert_eq!(whole(&pair("d83d", "de00")), "[\"\u{1f600}\"]");
    // Joined with "or", so a high half with its seventh bit set lands in a
    // lower plane: this pair spells U+20000.
    assert_eq!(whole(&pair("D840", "DC00")), "[\"\u{10000}\"]");
    // ASCII between the halves is not noticed and comes out first.
    assert_eq!(
      whole(&format!(r#"["{}abc{}"]"#, escaped("D800"), escaped("DC00"))),
      "[\"abc\u{10000}\"]"
    );
    for text in [
      format!(r#"["{}"]"#, escaped("d800")),
      format!(r#"["{}"]"#, escaped("dc00")),
      pair("d800", "d800"),
      pair("d800", "0041"),
      format!(r#"["{}{}"]"#, escaped("d800"), '\u{e9}'),
    ] {
      assert!(!NodeJson::read(text.as_bytes()).1, "{text}");
    }
  }

  #[test]
  fn bytes_are_checked_as_loosely_as_the_library_checks_them() {
    let read_text = |bytes: &[u8]| {
      let mut text = b"\"".to_vec();
      text.extend_from_slice(bytes);
      text.push(b'"');
      match NodeJson::read(&text) {
        (NodeJson::Text(text), true) => Some(text),
        _ => None,
      }
    };
    assert_eq!(read_text("\u{e9}".as_bytes()), Some(vec![0xc3, 0xa9]));
    assert_eq!(
      read_text("\u{1f600}".as_bytes()),
      Some(vec![0xf0, 0x9f, 0x98, 0x80])
    );
    // Overlong forms are shortened.
    assert_eq!(read_text(&[0xc0, 0x80]), Some(vec![0]));
    assert_eq!(read_text(&[0xe0, 0x80, 0xaf]), Some(vec![b'/']));
    assert_eq!(read_text(&[0xf0, 0x80, 0x80, 0xaf]), Some(vec![b'/']));
    // Surrogates written as bytes pair up like escaped ones.
    assert_eq!(
      read_text(&[0xed, 0xa0, 0x80, 0xed, 0xb0, 0x80]),
      Some(vec![0xf0, 0x90, 0x80, 0x80])
    );
    assert_eq!(read_text(&[0xed, 0xa0, 0x80]), None);
    // Beyond Unicode's last code point, and passed on as it came.
    assert_eq!(
      read_text(&[0xf7, 0xbf, 0xbf, 0xbf]),
      Some(vec![0xf7, 0xbf, 0xbf, 0xbf])
    );
    assert_eq!(
      read_text(&[0xf4, 0x90, 0x80, 0x80]),
      Some(vec![0xf4, 0x90, 0x80, 0x80])
    );
    for bytes in [
      &[0x80][..],
      &[0xbf],
      &[0xf8, 0x80, 0x80, 0x80, 0x80],
      &[0xff],
      &[0xc3],
      &[0xc3, b'a'],
      &[0xe2, 0x82],
      &[0xe2, 0x82, b'a'],
    ] {
      assert_eq!(read_text(bytes), None, "{bytes:?}");
    }
  }

  #[test]
  fn nesting_stops_at_the_librarys_depth() {
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    assert_eq!(whole(&nested(512)), nested(512));
    // One level more: reading stops when it opens, and it stays open.
    assert_eq!(broken(&nested(513)), nested(513));
    assert_eq!(broken(&"[".repeat(600)), nested(513));
    assert_eq!(
      broken(&r#"{"a":"#.repeat(513)),
      format!("{}{{}}{}", r#"{"a":"#.repeat(512), "}".repeat(512))
    );
  }

  #[test]
  fn members_are_found_by_their_first_name() {
    let (value, whole) = NodeJson::read(br#"{"type":2,"type":1,"name":"x"}"#);
    assert!(whole);
    assert_eq!(value.member("type").and_then(NodeJson::int32), Ok(2));
    assert_eq!(value.member("name").and_then(NodeJson::text), Ok(&b"x"[..]));
    assert_eq!(value.member("none"), Ok(&NodeJson::Null));
    // Only an object has members.
    assert_eq!(
      NodeJson::Array(vec![NodeJson::Null]).member("0"),
      Ok(&NodeJson::Null)
    );
    assert!(value.is_object());
    assert!(!value.is_number());
  }
}
