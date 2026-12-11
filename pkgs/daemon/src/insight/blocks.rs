//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight's block listing: `/blocks`.
//!
//! Insight asks the node for the hashes of the blocks whose time lies in a
//! window (the node's timestamp index, `getblockhashes high low`), turns the
//! list round, cuts it to `limit`, reads a summary of each block and sorts
//! the summaries by height. The node's list is ordered by block time and,
//! for equal times, by the hash as stored, and both ends of the window
//! belong to it. Block times do not rise with height, so the blocks that
//! survive the cut are not always the highest ones, and this module repeats
//! the steps in Insight's order: select by time, order as the node does,
//! reverse, cut, sort by height.
//!
//! The index has no read by time. The window is found on height instead,
//! with two facts about block times:
//!
//! - A block is later than the median time of the eleven blocks before it,
//!   and that median never falls. So no block above the first one whose
//!   median has reached the window's end can be inside the window. This is
//!   a consensus rule and holds for every chain.
//! - A block's time is not far ahead of the blocks that follow it: the node
//!   refuses a block more than two hours ahead of its own clock. Going down
//!   from the top of the window, the search stops once the median of eleven
//!   blocks is more than a day before the window's start. A day leaves room
//!   for miners whose clocks run late; it is an assumption about the chain,
//!   not a rule of it.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{RawQuery, State};
use hyphen_db::{HyDbCursor, HyDbHash, HyDbHeight};
use serde::Serialize;
use time::OffsetDateTime;

use super::node::NodeVersion;
use super::pools::{self, PoolInfo};
use super::{
  block, db_err, js_parse_int, query_param, reorganised, InsightError, InsightResult, Reply,
};
use crate::rest::AppState;
use crate::utils::{self, HashEndian};

/// The node's error code for a parameter it cannot read as a number.
const RPC_MISC_ERROR: i32 = -1;
/// Blocks listed when the request names no `limit`.
const BLOCK_LIMIT: i64 = 200;
const DAY_SECS: i64 = 86_400;
/// The node's median time covers this many blocks.
const MEDIAN_TIME_SPAN: usize = 11;
/// The largest page of blocks the index serves.
const SCAN_PAGE: u32 = 500;
/// How far a block's time is taken to be ahead of the median of the eleven
/// blocks starting with it, at most. See the module text.
const AHEAD_MAX_SECS: i64 = DAY_SECS;
/// Most blocks read from the index for one request. A window of one day
/// needs about two days of blocks; this is reached only by a request that
/// spans weeks and cuts nothing off. Insight has no such limit.
const SCAN_ROWS_MAX: usize = 20_000;

#[derive(Debug, Serialize)]
struct ListBody {
  blocks: Vec<Summary>,
  length: usize,
  pagination: Pagination,
}

/// One block of the list, in the order Insight builds its summary.
#[derive(Debug, Serialize)]
struct Summary {
  height: u32,
  size: i32,
  hash: String,
  time: i64,
  txlength: i32,
  #[serde(rename = "poolInfo")]
  pool_info: PoolInfo,
}

#[derive(Debug, Serialize)]
struct Pagination {
  /// The date of the window's end; `null` when that end is the epoch itself,
  /// which JavaScript counts as no value.
  next: Option<String>,
  prev: String,
  #[serde(rename = "currentTs")]
  current_ts: i64,
  current: String,
  #[serde(rename = "isToday")]
  is_today: bool,
  more: bool,
  #[serde(rename = "moreTs", skip_serializing_if = "Option::is_none")]
  more_ts: Option<i64>,
}

/// A block that lies in the window.
#[derive(Debug, Clone)]
struct Found {
  height: u32,
  hash: HyDbHash,
  time: i64,
  size: i32,
  tx_count: i32,
}

/// `GET /blocks?blockDate=<yyyy-mm-dd>&startTimestamp=<seconds>&limit=<n>`:
/// the blocks of one day, newest first, with the dates of the days around
/// it. Without `blockDate` the day is today; `startTimestamp` moves the end
/// of the window; `limit` is 200 unless given.
///
/// # Errors
///
/// `503` with Insight's text for a `blockDate` without a date in it, `400`
/// with the node's message for a date or timestamp the node cannot take,
/// `503` when the window holds more blocks than one request reads here or on
/// a storage failure.
pub(crate) async fn list(
  State(state): State<AppState>,
  RawQuery(query): RawQuery,
) -> InsightResult {
  // Today's date comes from the clock as it is, not rounded to a second.
  let now = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| {
      i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
    });
  list_at(&state, query.as_deref(), now).await
}

/// [`list`] at a given time, in seconds since the epoch.
async fn list_at(state: &AppState, query: Option<&str>, now: i64) -> InsightResult {
  let today = date_text(now);
  let asked = query_param(query, "blockDate").filter(|text| !text.is_empty());
  let (current, is_today) = match asked {
    Some(text) => {
      if !has_date(&text) {
        return Err(InsightError::unavailable("Please use yyyy-mm-dd format"));
      }
      let is_today = text == today;
      (text, is_today)
    }
    None => (today, true),
  };
  // `None` is JavaScript's `NaN`: a date its parser cannot read.
  let start = date_seconds(&current);
  let end = query_param(query, "startTimestamp")
    .and_then(|text| js_parse_int(&text))
    .filter(|seconds| *seconds != 0)
    .or(start.map(|seconds| seconds + DAY_SECS));
  let limit = match query_param(query, "limit").filter(|text| !text.is_empty()) {
    Some(text) => js_parse_int(&text),
    None => Some(BLOCK_LIMIT),
  };
  let (end, start) = node_window(end, start, NodeVersion::of(state))?;

  // The node compares as unsigned numbers, so a negative bound is a very
  // late one.
  let mut found = window(state, start as u32, end as u32, limit).await?;
  let total = i64::try_from(found.len()).unwrap_or(i64::MAX);
  // `hashes.length > limit`, which is false for a limit that is no number.
  let more = limit.is_some_and(|limit| total > limit);
  if let Some(limit) = limit.filter(|_| more) {
    // `hashes.slice(0, limit)`: a negative limit counts from the end.
    let keep = if limit < 0 {
      (total + limit).max(0)
    } else {
      limit
    };
    found.truncate(usize::try_from(keep).unwrap_or(usize::MAX));
  }

  let mut blocks = Vec::with_capacity(found.len());
  for row in &found {
    blocks.push(Summary {
      height: row.height,
      size: row.size,
      hash: utils::view_hex(row.hash.as_bytes(), HashEndian::Ser),
      time: row.time,
      txlength: row.tx_count,
      pool_info: pool_of(state, row.height).await?,
    });
  }
  // The coinbase of each block was read by height. A reorganisation replaces
  // blocks from some height upwards, so if the highest block listed is still
  // where it was, so are the others.
  if let Some(highest) = found.iter().max_by_key(|row| row.height) {
    let still_there = state
      .hydb()?
      .blocks()
      .hash_for_height(HyDbHeight::new(highest.height))
      .await
      .map_err(|e| db_err(e, "insight block list branch"))?
      .is_some_and(|hash| hash == highest.hash);
    if !still_there {
      return Err(reorganised());
    }
  }
  blocks.sort_by_key(|block| std::cmp::Reverse(block.height));

  Reply::ok(&ListBody {
    length: blocks.len(),
    blocks,
    pagination: Pagination {
      next: (end != 0).then(|| date_text(end)),
      prev: date_text(start - DAY_SECS),
      current_ts: end - 1,
      current,
      is_today,
      more,
      // Insight means to report the time of the oldest block listed, but
      // never changes the value it starts from: the window's end.
      more_ts: more.then_some(end),
    },
  })
}

/// The two bounds of the window as the node's `getblockhashes` takes them,
/// the newer one first.
///
/// A bound that is no number reaches the node as JSON `null`. A node that
/// checks its arguments' types refuses the call for every such bound at
/// once, before it looks at the values. An older node reads the newer bound
/// first and fails at the first one it cannot use.
fn node_window(
  end: Option<i64>,
  start: Option<i64>,
  node: NodeVersion,
) -> Result<(i64, i64), InsightError> {
  if node.checks_argument_types() {
    let missing: Vec<(u8, &str)> = [(1, "high", end), (2, "low", start)]
      .into_iter()
      .filter(|(_, _, bound)| bound.is_none())
      .map(|(position, name, _)| (position, name))
      .collect();
    if !missing.is_empty() {
      return Err(node.refuses_null_numbers(&missing));
    }
  }
  Ok((node_seconds(end)?, node_seconds(start)?))
}

/// One bound of the window as the node reads it: a JSON number that fits a
/// signed 32-bit integer. The text for a bound that is no number is that of
/// a node before 23; a later node has refused the call before it gets here.
fn node_seconds(seconds: Option<i64>) -> Result<i64, InsightError> {
  match seconds {
    None => Err(InsightError::coded(
      RPC_MISC_ERROR,
      "JSON value is not an integer as expected",
    )),
    Some(seconds) if i32::try_from(seconds).is_err() => Err(InsightError::coded(
      RPC_MISC_ERROR,
      "JSON integer out of range",
    )),
    Some(seconds) => Ok(seconds),
  }
}

/// Insight's test of `blockDate`: `/\d{4}-\d{2}-\d{2}/`, anywhere in the
/// text.
fn has_date(text: &str) -> bool {
  text.as_bytes().windows(10).any(is_date)
}

fn is_date(text: &[u8]) -> bool {
  text.len() == 10
    && text.iter().enumerate().all(|(at, byte)| match at {
      4 | 7 => *byte == b'-',
      _ => byte.is_ascii_digit(),
    })
}

/// Insight's `formatTimestamp`: the UTC date of a time, as `yyyy-mm-dd`.
fn date_text(seconds: i64) -> String {
  match OffsetDateTime::from_unix_timestamp(seconds) {
    Ok(date) => format!(
      "{}-{:02}-{:02}",
      date.year(),
      u8::from(date.month()),
      date.day()
    ),
    // What JavaScript prints for a date it has no value for.
    Err(_) => "NaN-NaN-NaN".to_owned(),
  }
}

/// `Math.round(new Date(text).getTime() / 1000)` for the spellings of a date
/// that JavaScript's date format defines: `yyyy-mm-dd`, alone or followed by
/// `T`, a time of day and an offset. `None` stands for `NaN`.
///
/// A date alone is midnight UTC. A time of day without an offset is local
/// time in JavaScript, and so is a date with blanks around it, which the
/// engine's older, lenient parser reads; both are taken as UTC here. That
/// parser accepts many more spellings, which are not read here.
fn date_seconds(text: &str) -> Option<i64> {
  let bare = text.trim_matches(|c: char| c.is_ascii_whitespace());
  if bare.len() == 10 {
    return Some(day_number(bare.as_bytes())? * DAY_SECS);
  }
  let bytes = text.as_bytes();
  let days = day_number(bytes.get(..10)?)?;
  let rest = bytes.get(10..)?;
  let (mark, rest) = rest.split_first()?;
  if !mark.eq_ignore_ascii_case(&b'T') {
    return None;
  }
  let hour = two_digits(rest.get(..2)?)?;
  if rest.get(2) != Some(&b':') {
    return None;
  }
  let minute = two_digits(rest.get(3..5)?)?;
  let mut rest = rest.get(5..)?;
  let mut second = 0;
  let mut millis = 0;
  if let Some(after) = rest.strip_prefix(b":") {
    second = two_digits(after.get(..2)?)?;
    rest = after.get(2..)?;
    if let Some(after) = rest.strip_prefix(b".") {
      let digits = after.iter().take_while(|b| b.is_ascii_digit()).count();
      if digits == 0 {
        return None;
      }
      // Three digits count; further ones are dropped, missing ones are zero.
      for at in 0..3 {
        let digit = after
          .get(at)
          .filter(|_| at < digits)
          .map_or(0, |b| b - b'0');
        millis = millis * 10 + i64::from(digit);
      }
      rest = after.get(digits..)?;
    }
  }
  // Midnight may be written as the twenty-fourth hour, and nothing else may.
  let in_range = hour < 24 && minute < 60 && second < 60;
  let end_of_day = hour == 24 && minute == 0 && second == 0 && millis == 0;
  if !in_range && !end_of_day {
    return None;
  }
  let offset_minutes = match rest {
    [] => 0,
    [zulu] if zulu.eq_ignore_ascii_case(&b'Z') => 0,
    [sign @ (b'+' | b'-'), zone @ ..] => {
      let (hours, minutes) = match zone {
        [h1, h2, b':', m1, m2] | [h1, h2, m1, m2] => {
          (two_digits(&[*h1, *h2])?, two_digits(&[*m1, *m2])?)
        }
        _ => return None,
      };
      if hours > 23 || minutes > 59 {
        return None;
      }
      let offset = hours * 60 + minutes;
      if *sign == b'-' {
        -offset
      } else {
        offset
      }
    }
    _ => return None,
  };
  let seconds = days * DAY_SECS + hour * 3600 + minute * 60 + second - offset_minutes * 60;
  // `Math.round` of the seconds: half a second and more rounds up.
  Some(seconds + i64::from(millis >= 500))
}

fn two_digits(text: &[u8]) -> Option<i64> {
  match text {
    [tens, ones] if tens.is_ascii_digit() && ones.is_ascii_digit() => {
      Some(i64::from(tens - b'0') * 10 + i64::from(ones - b'0'))
    }
    _ => None,
  }
}

/// The day a `yyyy-mm-dd` text names, counted from the epoch. The month must
/// exist; a day up to 31 is accepted for every month and runs on into the
/// next one, as it does in the JavaScript engine Insight runs on.
fn day_number(text: &[u8]) -> Option<i64> {
  if !is_date(text) {
    return None;
  }
  let year = two_digits(&text[..2])? * 100 + two_digits(&text[2..4])?;
  let month = two_digits(&text[5..7])?;
  let day = two_digits(&text[8..10])?;
  if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
    return None;
  }
  // Days from the epoch to a date of the Gregorian calendar, counted in
  // years that begin in March so that the leap day comes last.
  let year = if month <= 2 { year - 1 } else { year };
  let era = year.div_euclid(400);
  let year_of_era = year.rem_euclid(400);
  let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
  let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
  Some(era * 146_097 + day_of_era - 719_468)
}

/// The middle one of a run of block times, as the node picks its median
/// time.
fn median(times: impl IntoIterator<Item = i64>) -> Option<i64> {
  let mut times: Vec<i64> = times.into_iter().collect();
  times.sort_unstable();
  times.get(times.len() / 2).copied()
}

/// The median time of the eleven blocks below `height`, or of as many as
/// there are. `None` when there is none.
async fn median_below(state: &AppState, height: u32) -> Result<Option<i64>, InsightError> {
  let page = state
    .hydb()?
    .blocks()
    .list(
      MEDIAN_TIME_SPAN as u32,
      Some(HyDbCursor(height.to_string())),
    )
    .await
    .map_err(|e| db_err(e, "insight block list median"))?;
  Ok(median(page.items.iter().map(|row| row.time)))
}

/// The highest block that can lie in a window ending at `end`: the last one
/// whose eleven predecessors have a median time before `end`. A block is
/// later than that median, and the median never falls, so every block above
/// is later than `end`. `None` when no block can.
async fn highest_possible(
  state: &AppState,
  tip: u32,
  end: u32,
) -> Result<Option<u32>, InsightError> {
  // With no block below, nothing says the window is over.
  let before_end = |median: Option<i64>| median.is_none_or(|time| time < i64::from(end));
  // The genesis block is in no window: the node's index leaves it out.
  if tip == 0 || !before_end(median_below(state, 1).await?) {
    return Ok(None);
  }
  if before_end(median_below(state, tip).await?) {
    return Ok(Some(tip));
  }
  // The answer is at `low` or above and below `high`.
  let (mut low, mut high) = (1, tip);
  while high - low > 1 {
    let middle = low + (high - low) / 2;
    if before_end(median_below(state, middle).await?) {
      low = middle;
    } else {
      high = middle;
    }
  }
  Ok(Some(low))
}

fn too_many() -> InsightError {
  InsightError::unavailable("Time range holds more blocks than one request reads here")
}

/// The blocks whose time lies in `start..=end`, in the order Insight has
/// them before it cuts the list: newest first, and for equal times the
/// greater hash first, compared as stored.
///
/// When `limit` cuts the list, the read stops as soon as the blocks that
/// survive the cut are known and one more is, which is what tells that
/// there are more. The list returned is then longer than `limit` but not
/// complete.
async fn window(
  state: &AppState,
  start: u32,
  end: u32,
  limit: Option<i64>,
) -> Result<Vec<Found>, InsightError> {
  if start > end {
    return Ok(Vec::new());
  }
  let tip = block::tip_height(state).await?;
  let Some(top) = highest_possible(state, tip, end).await? else {
    return Ok(Vec::new());
  };
  let cut = limit.and_then(|limit| usize::try_from(limit).ok());
  let blocks = state.hydb()?.blocks();

  let mut found: Vec<Found> = Vec::new();
  // The times of the last eleven blocks read, which are the lowest ones.
  let mut recent: VecDeque<i64> = VecDeque::with_capacity(MEDIAN_TIME_SPAN);
  // The block read before the current one: its height and its parent.
  let mut above: Option<(u32, HyDbHash)> = None;
  let mut scanned = 0_usize;
  let mut cursor = HyDbCursor(top.saturating_add(1).to_string());
  loop {
    let page = blocks
      .list(SCAN_PAGE, Some(cursor))
      .await
      .map_err(|e| db_err(e, "insight block list"))?;
    for row in &page.items {
      let height = row.height.get();
      // Pages are separate reads. If a reorganisation came between two of
      // them, the rows would not form one chain.
      if let Some((above_height, parent)) = &above {
        if *above_height == height.saturating_add(1) && *parent != row.hash {
          return Err(reorganised());
        }
      }
      above = Some((height, row.prev_hash));
      if recent.len() == MEDIAN_TIME_SPAN {
        recent.pop_front();
      }
      recent.push_back(row.time);
      let inside = u32::try_from(row.time).is_ok_and(|time| (start..=end).contains(&time));
      if inside && height > 0 {
        found.push(Found {
          height,
          hash: row.hash,
          time: row.time,
          size: row.size,
          tx_count: row.tx_count,
        });
      }
    }
    scanned += page.items.len();
    let lowest = page.items.last().map_or(0, |row| row.height.get());
    let Some(next) = page.next_cursor.filter(|_| lowest > 1) else {
      break;
    };
    // No block below the ones read has a later time than this.
    let latest_below = match median(recent.iter().copied()) {
      Some(median) if recent.len() == MEDIAN_TIME_SPAN => Some(median + AHEAD_MAX_SECS),
      _ => None,
    };
    if let Some(latest_below) = latest_below {
      if latest_below < i64::from(start) {
        break;
      }
      let settled = cut.is_some_and(|cut| {
        found.len() > cut && found.iter().filter(|row| row.time > latest_below).count() >= cut
      });
      if settled {
        break;
      }
    }
    if scanned >= SCAN_ROWS_MAX {
      return Err(too_many());
    }
    cursor = next;
  }

  found.sort_by(|left, right| {
    right
      .time
      .cmp(&left.time)
      .then_with(|| right.hash.as_bytes().cmp(left.hash.as_bytes()))
  });
  Ok(found)
}

/// The pool a block is attributed to, from the input script of its first
/// transaction. A block whose first transaction is not indexed has none.
async fn pool_of(state: &AppState, height: u32) -> Result<PoolInfo, InsightError> {
  let hydb = state.hydb()?;
  let page = hydb
    .blocks()
    .txs(HyDbHeight::new(height), 1, None)
    .await
    .map_err(|e| db_err(e, "insight block list coinbase id"))?;
  let Some(first) = page.items.first() else {
    return Ok(PoolInfo::default());
  };
  Ok(
    hydb
      .txs()
      .get(first.txid)
      .await
      .map_err(|e| db_err(e, "insight block list coinbase"))?
      .and_then(|tx| {
        tx.inputs
          .first()
          .map(|input| pools::pool_info(&input.script_sig))
      })
      .unwrap_or_default(),
  )
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::Arc;

  use axum::http::StatusCode;
  use dash_types::Hashable;
  use hyphen_db::query::{HyDbQrBlockDetail, HyDbQrTxDetail, HyDbQrTxIn};
  use hyphen_db::{HyDbHash, HyDbHeight, HyDbTxType};
  use serde_json::Value;

  use super::super::block::tests::block_row;
  use super::super::node::tests::set_node_version;
  use super::super::testing::get;
  use super::{date_seconds, date_text, has_date, list_at};
  use crate::rest::hydb_fake::MemDb;
  use crate::rest::AppState;

  // Answers recorded from the live service. The first two are used for the
  // blocks they list: the sixty newest blocks up to the time of block 100,
  // and the hundred newest of the chain's first day. Times in that first
  // hour are out of step with heights and often equal, which is what the
  // cuts below are about.
  const EARLY_60: &str = include_str!("fixtures/mainnet-blocks-early-60.json");
  const EARLY_32: &str = include_str!("fixtures/mainnet-blocks-early-32.json");
  const EARLY_3: &str = include_str!("fixtures/mainnet-blocks-early-3.json");
  const DAY_ONE_100: &str = include_str!("fixtures/mainnet-blocks-20140119-100.json");
  const DAY_ONE_2: &str = r#"{"blocks":[{"height":4138,"size":658,"hash":"0000000031bf8aaba97392dc01b90efd5bc5d43b17b39a45d5e47a5cb662bbe6","time":1390175858,"txlength":3,"poolInfo":{}},{"height":4137,"size":55259,"hash":"0000000016453fe74ae233a9df82913912f2a28ed6c8e45e6737daf7af9ec048","time":1390175653,"txlength":5,"poolInfo":{}}],"length":2,"pagination":{"next":"2014-01-20","prev":"2014-01-18","currentTs":1390175999,"current":"2014-01-19","isToday":false,"more":true,"moreTs":1390176000}}"#;
  const RECENT_3: &str = include_str!("fixtures/mainnet-blocks-20261207-3.json");
  const TODAY_4: &str = include_str!("fixtures/mainnet-blocks-today-4.json");
  const TODAY_2: &str = include_str!("fixtures/mainnet-blocks-today-2.json");
  /// When the two answers for "today" were taken: 2026-12-08 08:29:10 UTC.
  const TODAY_NOW: i64 = 1_796_718_550;

  fn json(text: &str) -> Value {
    serde_json::from_str(text).expect("fixture json")
  }

  /// The index rows of the blocks a recorded list names. A block's parent is
  /// the block below it when the list has that one too.
  fn rows_of(answers: &[&str]) -> Vec<HyDbQrBlockDetail> {
    let mut listed: Vec<Value> = Vec::new();
    for answer in answers {
      listed.extend(
        json(answer)["blocks"]
          .as_array()
          .expect("blocks")
          .iter()
          .cloned(),
      );
    }
    let hash_at = |height: u64| {
      listed
        .iter()
        .find(|block| block["height"].as_u64() == Some(height))
        .map(|block| block["hash"].as_str().expect("hash").to_owned())
    };
    listed
      .iter()
      .map(|block| {
        let height = block["height"].as_u64().expect("height");
        let parent = hash_at(height.wrapping_sub(1)).unwrap_or_else(|| "00".repeat(32));
        HyDbQrBlockDetail {
          time: block["time"].as_i64().expect("time"),
          size: block["size"].as_i64().expect("size") as i32,
          tx_count: block["txlength"].as_i64().expect("txlength") as i32,
          ..block_row(
            height as u32,
            block["hash"].as_str().expect("hash"),
            &parent,
            0x1e0f_fff0,
          )
        }
      })
      .collect()
  }

  fn state_of(rows: Vec<HyDbQrBlockDetail>, db: MemDb) -> AppState {
    let tip = rows
      .iter()
      .max_by_key(|row| row.height.get())
      .expect("a block");
    let mut db = db.with_tip(tip.height.get(), *tip.hash.as_bytes());
    for row in rows {
      db = db.with_block(row);
    }
    let mut state = crate::tests::app_state();
    state.hydb = db.into_hydb();
    state
  }

  /// A coinbase whose input script is `script`, as the first transaction of
  /// the block at `height`.
  fn coinbase(height: u32, txid: [u8; 32], script: Vec<u8>) -> HyDbQrTxDetail {
    HyDbQrTxDetail {
      txid: HyDbHash(txid),
      block_height: HyDbHeight::new(height),
      block_pos: 0,
      version: 3,
      tx_type: HyDbTxType::Coinbase,
      lock_time: 0,
      size: 0,
      value_out: 0,
      fee: None,
      inputs: vec![HyDbQrTxIn {
        vin_index: 0,
        prev_outpoint: None,
        coinbase: true,
        prev_address: None,
        prev_value: None,
        script_sig: script,
        sequence: 4_294_967_295,
      }],
      outputs: Vec::new(),
      payload: None,
    }
  }

  /// The coinbase row of a block, read from the block as the live service
  /// served it raw.
  fn coinbase_of(height: u32, raw_block_hex: &str) -> HyDbQrTxDetail {
    let raw = hex::decode(raw_block_hex.trim()).expect("raw block hex");
    let block: dash_primitives::Block = crate::consensus::decode(&raw).expect("block");
    let first = block.transactions().first().expect("coinbase");
    let script = first.inputs().first().expect("input").script_sig();
    coinbase(height, *first.hash().as_bytes(), script.as_bytes().to_vec())
  }

  #[tokio::test]
  async fn a_cut_keeps_the_newest_by_time_not_the_highest() {
    // Blocks 41 to 100. By time, block 98 is newer than 99, and 99, 97 and
    // 96 share a second, so three blocks are 100, 98 and 97; among the
    // thirty-two newest, 68 stands in for 70.
    for (path, expected) in [
      (
        "/blocks?blockDate=2014-01-19&startTimestamp=1390103944&limit=32",
        EARLY_32,
      ),
      (
        "/blocks?blockDate=2014-01-19&startTimestamp=1390103944&limit=3",
        EARLY_3,
      ),
    ] {
      let state = state_of(rows_of(&[EARLY_60]), MemDb::new());
      let answer = get(state, path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.content_type, "application/json; charset=utf-8");
      assert!(answer.nosniff);
      assert_eq!(answer.body, expected.trim(), "{path}");
    }
    let heights: Vec<u64> = json(EARLY_3)["blocks"]
      .as_array()
      .expect("blocks")
      .iter()
      .map(|block| block["height"].as_u64().expect("height"))
      .collect();
    assert_eq!(heights, [100, 98, 97]);
  }

  #[tokio::test]
  async fn a_window_below_the_tip_is_found_from_the_block_times() {
    // The same sixty blocks under the hundred newest of that day, with the
    // index tip at 4138. The window ends at block 100's time.
    let rows = rows_of(&[EARLY_60, DAY_ONE_100]);
    for (path, expected) in [
      (
        "/blocks?blockDate=2014-01-19&startTimestamp=1390103944&limit=32",
        EARLY_32,
      ),
      ("/blocks?blockDate=2014-01-19&limit=2", DAY_ONE_2),
    ] {
      let answer = get(state_of(rows.clone(), MemDb::new()), path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.body, expected.trim(), "{path}");
    }
  }

  #[tokio::test]
  async fn a_day_of_blocks_names_their_pools() {
    // 2026-12-07 as the live service listed its three newest blocks. The
    // coinbase of each is read from the block the service served raw; two
    // earlier blocks of that evening are there so that three is a cut.
    const BLOCK_2584999: &str = "0000000000000013f5bb95c12ab8d1dafe65af6e8bb2e6fcac4f62a62cc84286";
    const BLOCK_2585000: &str = "00000000000000220ce33eac2f3c6044fbef70a5d1ca5851cd10b69b06c1e4c1";
    const BLOCK_2585001: &str = "00000000000000149999c445f12c1841485222dcde83d456688c8180bd7cb57d";
    let mut rows = rows_of(&[RECENT_3]);
    for (height, hash, parent, time) in [
      (2_585_000, BLOCK_2585000, BLOCK_2584999, 1_796_686_670),
      (2_585_001, BLOCK_2585001, BLOCK_2585000, 1_796_687_000),
    ] {
      let mut row = block_row(height, hash, parent, 0x1933_1573);
      row.time = time;
      rows.push(row);
    }
    let db = MemDb::new()
      .with_tx(coinbase_of(
        2_585_008,
        include_str!("fixtures/mainnet-2585008.hex"),
      ))
      .with_tx(coinbase_of(
        2_585_009,
        include_str!("fixtures/mainnet-2585009.hex"),
      ))
      .with_tx(coinbase_of(
        2_585_010,
        include_str!("fixtures/mainnet-2585010.hex"),
      ));
    let answer = get(state_of(rows, db), "/blocks?blockDate=2026-12-07&limit=3").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, RECENT_3.trim());
  }

  #[tokio::test]
  async fn today_is_the_day_when_none_is_named() {
    // The four newest blocks of 2026-12-08 as listed that morning, and the
    // answer to a request without a date a moment later. The coinbase
    // scripts are stand-ins that carry each pool's tag.
    let stand_ins = || {
      let mut db = MemDb::new();
      for block in json(TODAY_4)["blocks"].as_array().expect("blocks") {
        let height = block["height"].as_u64().expect("height") as u32;
        let tag: &[u8] = match block["poolInfo"]["poolName"].as_str() {
          Some("AntMiner") => b"/AntPool/",
          Some("Discus Fish") => b"Mined by user",
          _ => b"",
        };
        let mut txid = [0_u8; 32];
        txid[..4].copy_from_slice(&height.to_le_bytes());
        db = db.with_tx(coinbase(height, txid, tag.to_vec()));
      }
      db
    };
    for query in ["limit=2", "blockDate=2026-12-08&limit=2"] {
      let state = state_of(rows_of(&[TODAY_4]), stand_ins());
      let reply = list_at(&state, Some(query), TODAY_NOW)
        .await
        .expect("answer");
      assert_eq!(reply.json, TODAY_2.trim(), "{query}");
    }
    // A day later the same date is no longer today.
    let state = state_of(rows_of(&[TODAY_4]), stand_ins());
    let reply = list_at(
      &state,
      Some("blockDate=2026-12-08&limit=2"),
      TODAY_NOW + 86_400,
    )
    .await
    .expect("answer");
    assert_eq!(json(&reply.json)["pagination"]["isToday"], false);
  }

  #[tokio::test]
  async fn the_window_can_end_anywhere_and_be_empty() {
    // Recorded: the day before the chain began, up to the genesis block's
    // own second. The genesis block is not listed.
    let mut genesis = block_row(
      0,
      super::super::block::tests::GENESIS_HASH,
      &"00".repeat(32),
      0x1e0f_fff0,
    );
    genesis.time = 1_390_095_618;
    let mut rows = rows_of(&[EARLY_60]);
    rows.push(genesis);
    let answer = get(
      state_of(rows, MemDb::new()),
      "/blocks?blockDate=2014-01-18&startTimestamp=1390095618&limit=5",
    )
    .await;
    assert_eq!(
      answer.body,
      r#"{"blocks":[],"length":0,"pagination":{"next":"2014-01-19","prev":"2014-01-17","currentTs":1390095617,"current":"2014-01-18","isToday":false,"more":false}}"#
    );
  }

  #[tokio::test]
  async fn a_date_the_service_cannot_use_is_refused_as_it_refuses_it() {
    let state = || state_of(rows_of(&[EARLY_60]), MemDb::new());
    // Recorded.
    let answer = get(state(), "/blocks?blockDate=abc").await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(answer.body, "Please use yyyy-mm-dd format");
    // Recorded on mainnet, from a node at 22.0: a month that does not exist
    // is no date, and the node is asked with no number.
    let at_22 = || {
      let state = state();
      set_node_version(&state, 220_000);
      state
    };
    let answer = get(at_22(), "/blocks?blockDate=2014-13-45").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
      answer.body,
      "JSON value is not an integer as expected. Code:-1"
    );
    // From the sources: the node reads the newer bound first, so one it
    // cannot hold in 32 bits is what it complains of.
    let answer = get(
      at_22(),
      "/blocks?blockDate=2014-13-45&startTimestamp=99999999999",
    )
    .await;
    assert_eq!(answer.body, "JSON integer out of range. Code:-1");
    // From the sources, the same for either node: a bound the node cannot
    // hold in 32 bits.
    for path in [
      "/blocks?blockDate=2038-01-19",
      "/blocks?blockDate=1901-12-13",
      "/blocks?blockDate=2014-01-19&startTimestamp=99999999999",
    ] {
      for state in [at_22(), state()] {
        let answer = get(state, path).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(answer.body, "JSON integer out of range. Code:-1", "{path}");
      }
    }
  }

  #[tokio::test]
  async fn a_date_that_is_no_date_is_refused_as_a_later_node_refuses_it() {
    let at_24 = || {
      let state = state_of(rows_of(&[EARLY_60]), MemDb::new());
      set_node_version(&state, 240_000);
      state
    };
    // Recorded on testnet, from a node at 24.0: both bounds are no number,
    // and the node names both before it runs the call.
    let answer = get(at_24(), "/blocks?blockDate=2014-13-45").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(
      answer.body,
      "Wrong type passed:\n{\n    \"Position 1 (high)\": \"JSON value of type null is not of expected type number\",\n    \"Position 2 (low)\": \"JSON value of type null is not of expected type number\"\n}. Code:-3"
    );
    // From the sources: with the newer bound given, only the older one is
    // named, whatever the newer one's value.
    let answer = get(
      at_24(),
      "/blocks?blockDate=2014-13-45&startTimestamp=99999999999",
    )
    .await;
    assert_eq!(
      answer.body,
      "Wrong type passed:\n{\n    \"Position 2 (low)\": \"JSON value of type null is not of expected type number\"\n}. Code:-3"
    );
  }

  // The remaining tests check what the Insight and node sources say, on
  // made-up input; no answer was recorded for them.

  #[tokio::test]
  async fn the_limit_is_read_the_way_javascript_reads_it() {
    /// How many blocks are listed, `more`, and `moreTs`.
    async fn listed(limit: &str) -> (usize, bool, Option<Value>) {
      let state = state_of(rows_of(&[EARLY_60]), MemDb::new());
      let path = format!("/blocks?blockDate=2014-01-19&startTimestamp=1390103944&limit={limit}");
      let answer = get(state, &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      let value = json(&answer.body);
      (
        value["blocks"].as_array().expect("blocks").len(),
        value["pagination"]["more"].as_bool().expect("more"),
        value["pagination"].get("moreTs").cloned(),
      )
    }
    // No number: nothing is cut.
    assert_eq!(listed("abc").await, (60, false, None));
    // An empty value is the default of 200.
    assert_eq!(listed("").await, (60, false, None));
    assert_eq!(
      listed("0").await,
      (0, true, Some(Value::from(1_390_103_944)))
    );
    // A negative limit drops that many from the old end.
    assert_eq!(
      listed("-5").await,
      (55, true, Some(Value::from(1_390_103_944)))
    );
    assert_eq!(
      listed("-100").await,
      (0, true, Some(Value::from(1_390_103_944)))
    );
    assert_eq!(listed("60").await, (60, false, None));
    assert_eq!(
      listed("59").await,
      (59, true, Some(Value::from(1_390_103_944)))
    );
    assert_eq!(
      listed("5abc").await,
      (5, true, Some(Value::from(1_390_103_944)))
    );
  }

  /// A made-up chain: one block every 150 seconds from `first_time`, where
  /// every seventh block is dated 200 seconds early and every thirty-first
  /// carries the time of the block before it.
  fn made_up_chain(blocks: u32, first_time: i64) -> Vec<HyDbQrBlockDetail> {
    let hash_of = |height: u32| {
      let mut hash = [0_u8; 32];
      // Spread the bytes so that hash order is not height order.
      let mixed = u64::from(height).wrapping_mul(0x9e37_79b9_7f4a_7c15);
      hash[..8].copy_from_slice(&mixed.to_le_bytes());
      hash[8..12].copy_from_slice(&height.to_le_bytes());
      hash
    };
    (0..=blocks)
      .map(|height| {
        let mut time = first_time + i64::from(height) * 150;
        if height % 7 == 0 {
          time -= 200;
        }
        if height % 31 == 0 && height > 0 {
          time = first_time + i64::from(height - 1) * 150;
        }
        HyDbQrBlockDetail {
          time,
          hash: HyDbHash(hash_of(height)),
          prev_hash: HyDbHash(hash_of(height.wrapping_sub(1))),
          ..block_row(height, &"00".repeat(32), &"00".repeat(32), 0x1e0f_fff0)
        }
      })
      .collect()
  }

  /// What Insight does with the node's list, on all the rows at once.
  fn expected_heights(
    rows: &[HyDbQrBlockDetail],
    start: i64,
    end: i64,
    limit: usize,
  ) -> (Vec<u32>, bool) {
    let mut inside: Vec<&HyDbQrBlockDetail> = rows
      .iter()
      .filter(|row| row.height.get() > 0 && (start..=end).contains(&row.time))
      .collect();
    inside.sort_by(|a, b| {
      (a.time, a.hash.as_bytes())
        .cmp(&(b.time, b.hash.as_bytes()))
        .reverse()
    });
    let more = inside.len() > limit;
    inside.truncate(limit);
    let mut heights: Vec<u32> = inside.iter().map(|row| row.height.get()).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    (heights, more)
  }

  #[tokio::test]
  async fn windows_over_a_long_chain_match_a_plain_sort_of_all_blocks() {
    // 2014-01-19 00:00:00 UTC, 576 blocks to the day.
    let first_time = 1_390_089_600;
    let rows = made_up_chain(6_000, first_time);
    for (date, start_ts, limit) in [
      ("2014-01-19", None, 200),
      ("2014-01-22", None, 200),
      ("2014-01-22", None, 577),
      ("2014-01-22", None, 1),
      ("2014-01-24", Some(first_time + 5 * 86_400 + 4_000), 50),
      ("2014-01-21", Some(first_time + 9 * 86_400), 300),
      ("2014-01-29", None, 200),
      ("2014-02-20", None, 200),
    ] {
      let start = date_seconds(date).expect("date");
      let end = start_ts.unwrap_or(start + 86_400);
      let mut path = format!("/blocks?blockDate={date}&limit={limit}");
      if let Some(start_ts) = start_ts {
        path.push_str(&format!("&startTimestamp={start_ts}"));
      }
      let answer = get(state_of(rows.clone(), MemDb::new()), &path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      let value = json(&answer.body);
      let heights: Vec<u32> = value["blocks"]
        .as_array()
        .expect("blocks")
        .iter()
        .map(|block| block["height"].as_u64().expect("height") as u32)
        .collect();
      let (expected, more) = expected_heights(&rows, start, end, limit);
      assert_eq!(heights, expected, "{path}");
      assert_eq!(value["pagination"]["more"], more, "{path}");
      assert_eq!(value["length"], expected.len(), "{path}");
    }
  }

  #[tokio::test]
  async fn a_day_far_below_the_tip_does_not_read_the_chain_down_to_it() {
    let first_time = 1_390_089_600;
    let rows = made_up_chain(60_000, first_time);
    let read = Arc::new(AtomicUsize::new(0));
    let db = MemDb::new().counting_listed_blocks(Arc::clone(&read));
    let answer = get(state_of(rows, db), "/blocks?blockDate=2014-01-21").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(json(&answer.body)["length"], 200);
    // Two days of blocks and the search for where they are, not 60,000.
    let read = read.load(Ordering::Relaxed);
    assert!(read < 2_500, "{read} block rows read");
  }

  #[tokio::test]
  async fn a_window_too_long_to_read_is_refused() {
    let rows = made_up_chain(30_000, 1_390_089_600);
    let state = || state_of(rows.clone(), MemDb::new());
    // Six weeks with nothing cut off.
    let path = "/blocks?blockDate=2014-01-19&startTimestamp=1393718400&limit=abc";
    let answer = get(state(), path).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      answer.body,
      "Time range holds more blocks than one request reads here"
    );
    // The same weeks with the usual cut are answered from their newest end.
    let answer = get(
      state(),
      "/blocks?blockDate=2014-01-19&startTimestamp=1393718400",
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(json(&answer.body)["length"], 200);
  }

  #[tokio::test]
  async fn rows_from_two_branches_are_not_listed_together() {
    let mut rows = made_up_chain(40, 1_390_089_600);
    // Block 20 no longer names block 19 as its parent.
    rows[20].prev_hash = HyDbHash([0xee; 32]);
    let answer = get(state_of(rows, MemDb::new()), "/blocks?blockDate=2014-01-19").await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      answer.body,
      "Chain reorganised during the request, try again"
    );
  }

  #[test]
  fn dates_are_read_as_the_javascript_engine_reads_them() {
    // Each value is what `Math.round(new Date(text).getTime() / 1000)` gives
    // in Node.js with the clock set to UTC; `None` where it gives `NaN`.
    for (text, expected) in [
      ("2014-01-19", Some(1_390_089_600)),
      ("2014-02-30", Some(1_393_718_400)),
      ("2014-02-31", Some(1_393_804_800)),
      ("2014-04-31", Some(1_398_902_400)),
      ("2014-02-29", Some(1_393_632_000)),
      ("2016-02-29", Some(1_456_704_000)),
      ("2014-12-31", Some(1_419_984_000)),
      ("2014-13-45", None),
      ("2014-00-10", None),
      ("2014-01-00", None),
      ("2014-01-32", None),
      ("0000-01-01", Some(-62_167_219_200)),
      ("9999-12-31", Some(253_402_214_400)),
      ("1969-12-31", Some(-86_400)),
      ("1970-01-01", Some(0)),
      ("2038-01-19", Some(2_147_472_000)),
      ("1901-12-13", Some(-2_147_558_400)),
      ("2014-01-19T12:00:00Z", Some(1_390_132_800)),
      ("2014-01-19T12:00Z", Some(1_390_132_800)),
      ("2014-01-19T12:00:00", Some(1_390_132_800)),
      ("2014-01-19T12:00", Some(1_390_132_800)),
      ("2014-01-19t12:00:00z", Some(1_390_132_800)),
      ("2014-01-19T00:00", Some(1_390_089_600)),
      ("2014-01-19T12", None),
      ("2014-01-19T", None),
      ("2014-01-19T24:00:00Z", Some(1_390_176_000)),
      ("2014-01-19T24:00Z", Some(1_390_176_000)),
      ("2014-01-19T24:00:00.000Z", Some(1_390_176_000)),
      ("2014-01-19T24:00:00.001Z", None),
      ("2014-01-19T24:00:01Z", None),
      ("2014-01-19T24:01Z", None),
      ("2014-01-19T25:00Z", None),
      ("2014-01-19T12:60Z", None),
      ("2014-01-19T12:00:60Z", None),
      ("2014-01-19T12:00:00.5Z", Some(1_390_132_801)),
      ("2014-01-19T12:00:00.4999Z", Some(1_390_132_800)),
      ("2014-01-19T12:00:00.9999Z", Some(1_390_132_801)),
      ("2014-01-19T12:00:00.1Z", Some(1_390_132_800)),
      ("2014-01-19T12:00:00.1234567890123Z", Some(1_390_132_800)),
      ("2014-01-19T23:59:59.999", Some(1_390_176_000)),
      ("2014-01-19T00:00:00.500Z", Some(1_390_089_601)),
      ("2014-01-19T12:00:00.Z", None),
      ("2014-01-19T12:00:00,5Z", None),
      ("2014-01-19T12:00:00+03:00", Some(1_390_122_000)),
      ("2014-01-19T12:00:00+0300", Some(1_390_122_000)),
      ("2014-01-19T12:00:00-03:00", Some(1_390_143_600)),
      ("2014-01-19T12:00:00+23:59", Some(1_390_046_460)),
      ("2014-01-19T12:00:00-23:59", Some(1_390_219_140)),
      ("2014-01-19T12:00:00+24:00", None),
      ("2014-01-19T12:00:00+00:60", None),
      ("2014-01-19T12:00:00+2400", None),
      ("2014-01-19T12:00:00+03", None),
      ("2014-01-19T12:00:00+3:00", None),
      ("2014-01-19T12:00:00+030", None),
      ("2014-01-19T12:00:00Z+01:00", None),
      ("2014-01-19T12:00:00Z ", None),
      ("2014-01-19T12:00:00 Z", None),
      ("2014-01-19T1:00Z", None),
      ("2014-01-19T12:0Z", None),
      ("2014-01-19T12:00:0Z", None),
      ("2014-01-19+01:00", None),
      ("2014-01-19 ", Some(1_390_089_600)),
      (" 2014-01-19", Some(1_390_089_600)),
      ("\t2014-01-19\n", Some(1_390_089_600)),
      ("x2014-01-19", None),
      ("2014-01-19x", None),
      ("2014-01-191", None),
      ("2014-01-19 2014-01-20", None),
    ] {
      assert_eq!(date_seconds(text), expected, "{text:?}");
    }
  }

  #[test]
  fn a_date_is_looked_for_anywhere_in_the_text() {
    assert!(has_date("2014-01-19"));
    assert!(has_date("x2014-01-19T12:00"));
    assert!(has_date("12014-01-191"));
    assert!(!has_date("2014-1-19"));
    assert!(!has_date("2014/01/19"));
    assert!(!has_date("abc"));
    assert!(!has_date(""));
  }

  #[test]
  fn dates_are_printed_in_utc_with_two_digit_months_and_days() {
    assert_eq!(date_text(1_390_095_618), "2014-01-19");
    assert_eq!(date_text(1_390_089_599), "2014-01-18");
    assert_eq!(date_text(0), "1970-01-01");
    assert_eq!(date_text(-1), "1969-12-31");
    assert_eq!(date_text(1_796_774_400), "2026-12-09");
  }
}
