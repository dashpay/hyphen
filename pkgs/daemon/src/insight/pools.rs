//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Mining-pool attribution, as Insight derives it from the coinbase script.
//!
//! `pools.json` is Insight's own table, copied unchanged so that the same
//! block is attributed to the same pool. Insight tests each search string
//! against the coinbase script read as UTF-8, in table order, and uses the
//! string as a regular expression, so a `.` in it stands for any character.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const POOLS_JSON: &str = include_str!("pools.json");

#[derive(Debug, Deserialize)]
struct PoolEntry {
  #[serde(rename = "poolName")]
  pool_name: String,
  url: String,
  #[serde(rename = "searchStrings")]
  search_strings: Vec<String>,
}

/// One search string and the pool it names.
#[derive(Debug)]
struct Pattern {
  search: Vec<u16>,
  pool_name: String,
  url: String,
}

/// The `poolInfo` object of a block: empty when no pool is recognised.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct PoolInfo {
  #[serde(rename = "poolName", skip_serializing_if = "Option::is_none")]
  pool_name: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  url: Option<String>,
}

fn patterns() -> &'static [Pattern] {
  static PATTERNS: OnceLock<Vec<Pattern>> = OnceLock::new();
  PATTERNS.get_or_init(|| {
    let entries: Vec<PoolEntry> = serde_json::from_str(POOLS_JSON).unwrap_or_else(|e| {
      tracing::error!(detail = %e, "pools.json does not parse; blocks will carry no pool");
      Vec::new()
    });
    let mut patterns: Vec<Pattern> = Vec::new();
    for entry in entries {
      for search in entry.search_strings {
        let search: Vec<u16> = search.encode_utf16().collect();
        // Insight keys its table by search string: a repeated string keeps
        // its first position and takes the later pool.
        match patterns.iter_mut().find(|p| p.search == search) {
          Some(existing) => {
            existing.pool_name.clone_from(&entry.pool_name);
            existing.url.clone_from(&entry.url);
          }
          None => patterns.push(Pattern {
            search,
            pool_name: entry.pool_name.clone(),
            url: entry.url.clone(),
          }),
        }
      }
    }
    patterns
  })
}

/// Attribute a block to a pool from the input script of its coinbase.
pub(crate) fn pool_info(coinbase_script: &[u8]) -> PoolInfo {
  let text: Vec<u16> = String::from_utf8_lossy(coinbase_script)
    .encode_utf16()
    .collect();
  patterns()
    .iter()
    .find(|pattern| contains(&text, &pattern.search))
    .map_or_else(PoolInfo::default, |pattern| PoolInfo {
      pool_name: Some(pattern.pool_name.clone()),
      url: Some(pattern.url.clone()),
    })
}

/// Whether `pattern` occurs in `text`, with `.` matching any one unit except
/// a line terminator.
///
/// Both are UTF-16 code units, which is what a JavaScript regular expression
/// without the Unicode flag walks: a `.` takes one unit, so it never spans a
/// character outside the basic plane.
fn contains(text: &[u16], pattern: &[u16]) -> bool {
  const DOT: u16 = b'.' as u16;
  const LINE_TERMINATORS: [u16; 4] = [0x000a, 0x000d, 0x2028, 0x2029];
  if pattern.is_empty() {
    return true;
  }
  text.windows(pattern.len()).any(|window| {
    window.iter().zip(pattern).all(|(have, want)| {
      if *want == DOT {
        !LINE_TERMINATORS.contains(have)
      } else {
        have == want
      }
    })
  })
}

#[cfg(test)]
mod tests {
  use super::{pool_info, PoolInfo};

  fn info(script_hex: &str) -> String {
    let script = hex::decode(script_hex).expect("test hex");
    serde_json::to_string(&pool_info(&script)).expect("serialize")
  }

  // Coinbase scripts and expected attributions are from mainnet blocks as the
  // live service reports them.

  #[test]
  fn recognises_a_pool_by_its_coinbase_text() {
    // Block 2585009: "Mined by AntPool".
    assert_eq!(
      info("03b17127194d696e656420627920416e74506f6f6c207e000b0364a0e45600002d5288ff0400"),
      r#"{"poolName":"AntMiner","url":"https://bitmaintech.com/"}"#
    );
  }

  #[test]
  fn unknown_coinbase_text_gives_an_empty_object() {
    // Block 100.
    assert_eq!(info("0164010f062f503253482f"), "{}");
    assert_eq!(pool_info(&[]), PoolInfo::default());
  }

  #[test]
  fn a_dot_takes_one_utf16_unit_not_one_character() {
    // An emoji is two units; Insight's `.` consumes only the first, so the
    // rest of "50BTC.com" does not line up.
    let script = "/50BTC\u{1f600}com/".as_bytes().to_vec();
    assert_eq!(pool_info(&script), PoolInfo::default());
  }

  #[test]
  fn a_dot_in_a_search_string_matches_any_character() {
    // "50BTC.com" is a table entry; Insight would match "50BTCxcom" too.
    let script = b"/50BTCxcom/".to_vec();
    assert_eq!(
      serde_json::to_string(&pool_info(&script)).expect("serialize"),
      r#"{"poolName":"50BTC","url":"https://50btc.com/"}"#
    );
  }
}
