//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! Live governance proposal state backed by node JSON-RPC.

pub(crate) mod rest;
pub(crate) mod rpc;
mod state;
pub(crate) mod zmq;

pub use rpc::refresh_loop;
/// How the refresh turns one of the node's objects into a live row, for
/// tests elsewhere that start from the node's recorded answers.
#[cfg(test)]
pub(crate) use state::build_object_row;
pub use zmq::refresh_from_zmq_loop;
