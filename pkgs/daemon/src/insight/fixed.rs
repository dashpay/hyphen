//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Insight routes whose answer no longer depends on any data.
//!
//! The masternode routes were retired in Insight itself and answer with a
//! fixed notice. `/utils/estimatefee` asks the node for a method the node
//! removed, so the live service answers every call with the node's error.

use super::{InsightError, InsightResult, Reply};

/// The node's error code for an unknown method.
const RPC_METHOD_NOT_FOUND: i32 = -32601;

const MASTERNODES_DEPRECATED: &str = "This endpoint has been deprecated and will be replaced with a new endpoint compatible with the deterministic masternode list introduced in v0.13";

/// `GET /masternodes/list` and `GET /masternodes/validate/:payee`.
///
/// # Errors
///
/// None in practice; the signature matches the other handlers.
pub(crate) async fn masternodes() -> InsightResult {
  Reply::ok(&MASTERNODES_DEPRECATED)
}

/// `GET /utils/estimatefee`.
///
/// # Errors
///
/// Always `400` with the node's "Method not found".
pub(crate) async fn estimate_fee() -> InsightResult {
  Err(InsightError::coded(
    RPC_METHOD_NOT_FOUND,
    "Method not found",
  ))
}

#[cfg(test)]
mod tests {
  use axum::http::StatusCode;

  use super::super::testing::get;

  // Expected bodies are the live service's answers, byte for byte.

  #[tokio::test]
  async fn masternode_routes_answer_with_the_deprecation_notice() {
    let expected = r#""This endpoint has been deprecated and will be replaced with a new endpoint compatible with the deterministic masternode list introduced in v0.13""#;
    for path in [
      "/masternodes/list",
      "/masternodes/validate/XbQSi51mTV5rKKLE6kuakNkz8Coc8nUHNv",
    ] {
      let answer = get(crate::tests::app_state(), path).await;
      assert_eq!(answer.status, StatusCode::OK, "{path}");
      assert_eq!(answer.content_type, "application/json; charset=utf-8");
      assert_eq!(answer.body, expected, "{path}");
    }
  }

  #[tokio::test]
  async fn estimate_fee_answers_with_the_nodes_missing_method() {
    let answer = get(crate::tests::app_state(), "/utils/estimatefee?nbBlocks=2,6").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.content_type, "text/html; charset=utf-8");
    assert_eq!(answer.body, "Method not found. Code:-32601");
  }
}
