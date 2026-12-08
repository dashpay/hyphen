//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Numbers as the Insight API prints them.
//!
//! Insight is a JavaScript service: every amount in coins is a double, and
//! `JSON.stringify` prints a double with the ECMAScript `Number::toString`
//! rules. Those differ from `serde_json`'s in two visible ways: an integral
//! value has no fraction (`500`, not `500.0`), and the switch to exponent
//! notation happens below `1e-6` rather than below `1e-5` (`0.00000546`, not
//! `5.46e-6`). Clients that compare or hash response text see the difference,
//! so the compatibility layer prints numbers itself.

use serde::ser::Error as _;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;

/// Base units in one coin.
const COIN: f64 = 1e8;

/// A double that serializes exactly as `JSON.stringify` would print it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct JsNum(pub f64);

impl JsNum {
  /// The coin value of an amount in base units, as `satoshis / 1e8` yields
  /// in JavaScript.
  pub(crate) fn coins(base_units: i64) -> Self {
    Self(base_units as f64 / COIN)
  }
}

impl Serialize for JsNum {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let raw = RawValue::from_string(js_number(self.0)).map_err(S::Error::custom)?;
    raw.serialize(serializer)
  }
}

/// Print `value` as ECMAScript `Number::toString` does. Values JSON cannot
/// carry (`NaN`, the infinities) print as `null`, as `JSON.stringify` does.
pub(crate) fn js_number(value: f64) -> String {
  if !value.is_finite() {
    return "null".to_owned();
  }
  if value == 0.0 {
    return "0".to_owned();
  }
  // `{:e}` yields the shortest digits that read back as the same double,
  // which is the digit string ECMAScript specifies.
  let scientific = format!("{:e}", value.abs());
  let (mantissa, exponent) = scientific
    .split_once('e')
    .unwrap_or((scientific.as_str(), "0"));
  let exponent: i32 = exponent.parse().unwrap_or(0);
  let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
  let digits = even_on_tie(value.abs(), digits, exponent);
  let count = digits.len() as i32;
  // The value is `0.<digits> * 10^point`.
  let point = exponent + 1;

  let mut out = String::with_capacity(digits.len() + 8);
  if value < 0.0 {
    out.push('-');
  }
  if count <= point && point <= 21 {
    out.push_str(&digits);
    out.extend(std::iter::repeat_n('0', (point - count) as usize));
  } else if 0 < point && point <= 21 {
    let (whole, fraction) = digits.split_at(point as usize);
    out.push_str(whole);
    out.push('.');
    out.push_str(fraction);
  } else if -6 < point && point <= 0 {
    out.push_str("0.");
    out.extend(std::iter::repeat_n('0', (-point) as usize));
    out.push_str(&digits);
  } else {
    let (first, rest) = digits.split_at(1);
    out.push_str(first);
    if !rest.is_empty() {
      out.push('.');
      out.push_str(rest);
    }
    out.push('e');
    out.push(if point > 0 { '+' } else { '-' });
    out.push_str(&(point - 1).abs().to_string());
  }
  out
}

/// Apply ECMAScript's rule for a tie between two shortest digit strings.
///
/// When a double lies exactly halfway between the two shortest decimals that
/// read back as it, ECMAScript takes the one whose last digit is even; the
/// standard library's formatter takes the upper one. `756261174299422.25`
/// is such a double: JavaScript prints `...422.2`, `{:e}` gives `...422.3`.
///
/// `digits` and `exponent` are the standard library's choice for `magnitude`.
fn even_on_tie(magnitude: f64, digits: String, exponent: i32) -> String {
  // A double with at most fifteen significant digits has one shortest form.
  const UNIQUE_UP_TO: usize = 15;
  if digits.len() <= UNIQUE_UP_TO {
    return digits;
  }
  // The exact decimal expansion; no double has more than 767 digits.
  let exact = format!("{magnitude:.800e}");
  let Some((mantissa, exact_exponent)) = exact.split_once('e') else {
    return digits;
  };
  if exact_exponent.parse::<i32>().ok() != Some(exponent) {
    return digits;
  }
  let exact_digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
  let exact_digits = exact_digits.trim_end_matches('0');
  // Halfway means exactly one more digit than the candidates, and it is 5.
  if exact_digits.len() != digits.len() + 1 || !exact_digits.ends_with('5') {
    return digits;
  }
  let lower = &exact_digits[..digits.len()];
  let Some(last) = lower.bytes().last() else {
    return digits;
  };
  let candidate = if (last - b'0').is_multiple_of(2) {
    lower.to_owned()
  } else if last == b'9' {
    // The upper neighbour would end in a zero and be shorter still.
    return digits;
  } else {
    let mut upper = lower.to_owned();
    upper.pop();
    upper.push(char::from(last + 1));
    upper
  };
  // Only a string that reads back as the same double may be printed.
  let (first, rest) = candidate.split_at(1);
  let reads_back = format!("{first}.{rest}e{exponent}").parse::<f64>() == Ok(magnitude);
  if reads_back {
    candidate
  } else {
    digits
  }
}

/// A double as it arrives in Insight after a trip through the node's JSON.
///
/// The node prints doubles with sixteen significant digits, one fewer than a
/// double can need, and Insight parses that text. A difficulty of
/// `149724978.29339364` therefore reaches Insight, and its clients, as
/// `149724978.2933936`.
pub(crate) fn node_double(value: f64) -> f64 {
  format!("{value:.15e}").parse().unwrap_or(value)
}

/// An amount in base units as a coin string with eight decimals, as
/// `(satoshis / 1e8).toFixed(8)` yields.
pub(crate) fn coins_fixed8(base_units: i64) -> String {
  let sign = if base_units < 0 { "-" } else { "" };
  let magnitude = base_units.unsigned_abs();
  format!(
    "{sign}{}.{:08}",
    magnitude / 100_000_000,
    magnitude % 100_000_000
  )
}

#[cfg(test)]
mod tests {
  use super::{coins_fixed8, js_number, JsNum};

  #[test]
  fn integral_values_print_without_a_fraction() {
    assert_eq!(js_number(500.0), "500");
    assert_eq!(js_number(0.0), "0");
    assert_eq!(js_number(-3.0), "-3");
    assert_eq!(js_number(2_585_061.0), "2585061");
    assert_eq!(js_number(1e21), "1e+21");
    assert_eq!(
      js_number(123_456_789_012_345_680_000.0),
      "123456789012345680000"
    );
  }

  #[test]
  fn fractions_print_with_the_shortest_digits() {
    assert_eq!(js_number(149_724_978.293_393_6), "149724978.2933936");
    assert_eq!(js_number(0.000_244_140_625), "0.000244140625");
    assert_eq!(js_number(1.644_170_32), "1.64417032");
    assert_eq!(js_number(0.1), "0.1");
  }

  #[test]
  fn small_values_stay_decimal_down_to_one_millionth() {
    // The live service prints its relay fee this way.
    assert_eq!(js_number(0.000_01), "0.00001");
    assert_eq!(js_number(0.000_022_6), "0.0000226");
    assert_eq!(js_number(0.000_005_46), "0.00000546");
    assert_eq!(js_number(0.000_001), "0.000001");
    assert_eq!(js_number(0.000_000_1), "1e-7");
    assert_eq!(js_number(0.000_000_012_3), "1.23e-8");
  }

  #[test]
  fn coin_values_divide_as_javascript_does() -> Result<(), serde_json::Error> {
    assert_eq!(
      serde_json::to_string(&JsNum::coins(99_824_901))?,
      "0.99824901"
    );
    assert_eq!(serde_json::to_string(&JsNum::coins(50_000_000_000))?, "500");
    assert_eq!(serde_json::to_string(&JsNum::coins(2_260))?, "0.0000226");
    assert_eq!(serde_json::to_string(&JsNum::coins(1))?, "1e-8");
    assert_eq!(serde_json::to_string(&JsNum::coins(0))?, "0");
    Ok(())
  }

  #[test]
  fn a_tie_between_shortest_forms_goes_to_the_even_digit() {
    // Both `...422.2` and `...422.3` read back as this double, and it lies
    // exactly between them. JavaScript prints the even one.
    assert_eq!(js_number(756_261_174_299_422.25), "756261174299422.2");
    assert_eq!(js_number(756_261_174_299_422.75), "756261174299422.8");
    assert_eq!(js_number(-756_261_174_299_422.25), "-756261174299422.2");
    // Not ties: the nearer candidate wins as before.
    assert_eq!(js_number(756_261_174_299_422.125), "756261174299422.1");
    assert_eq!(js_number(756_261_174_299_422.5), "756261174299422.5");
  }

  #[test]
  fn node_doubles_keep_sixteen_significant_digits() {
    assert_eq!(
      js_number(super::node_double(149_724_978.293_393_64)),
      "149724978.2933936"
    );
    // Values that need fewer digits pass through unchanged.
    assert_eq!(super::node_double(0.000_244_140_625), 0.000_244_140_625);
    assert_eq!(
      super::node_double(84_075_635.253_362_85),
      84_075_635.253_362_85
    );
  }

  #[test]
  fn fixed_strings_keep_eight_decimals() {
    assert_eq!(coins_fixed8(50_000_000_000), "500.00000000");
    assert_eq!(coins_fixed8(36_974_634), "0.36974634");
    assert_eq!(coins_fixed8(1), "0.00000001");
    assert_eq!(coins_fixed8(0), "0.00000000");
  }
}
