//
// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT
//

//! One engine.io connection: what is waiting to be written to it, which
//! transport carries it, and when it was last heard from.
//!
//! A session has no task of its own. Requests of the polling transport and
//! the task of a websocket lock it for a moment at a time; whichever of them
//! is waiting to write sleeps on `wake`. The hub's housekeeping pass ends
//! sessions that went quiet.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// How often a client pings, as the handshake tells it.
pub(super) const PING_INTERVAL: Duration = Duration::from_millis(25_000);
/// How long a client waits for the pong, as the handshake tells it. The
/// server ends a session it has not heard from for the sum of the two.
pub(super) const PING_TIMEOUT: Duration = Duration::from_millis(20_000);
/// How long a websocket may take to finish an upgrade it began.
pub(super) const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a session the server closed waits for a poll to say so.
pub(super) const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// While an upgrade is being probed, a waiting poll is released this often
/// so the client can move over.
pub(super) const PROBE_RELEASE: Duration = Duration::from_millis(100);

/// The most packets one session may have waiting. The reference server has
/// no bound; a client that stops reading is ended here instead of growing.
const MAX_WAITING_PACKETS: usize = 4_096;
/// The most text one session may have waiting, in bytes.
const MAX_WAITING_BYTES: usize = 8 * 1024 * 1024;

/// The transport a session runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Transport {
  /// Long polling. `jsonp` holds the digits of the `j` parameter when the
  /// client asked for script responses.
  Polling {
    jsonp: Option<String>,
  },
  WebSocket,
}

/// Who ended a session. It decides what a waiting poll is answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ended {
  /// The client sent a close packet: a waiting poll gets a `noop`.
  ByClient,
  /// The server ended it: a waiting poll gets a `close`.
  ByServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
  Open,
  /// The server closed the session while no poll was waiting. The next poll
  /// is told; nothing else is read or written.
  Closing {
    since: Instant,
  },
  Closed(Ended),
}

/// What a poll finds when it looks for something to send.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PollStep {
  /// Packets to send. `last` says the session is over after them.
  Send { packets: Vec<Arc<str>>, last: bool },
  /// Nothing yet. `release_after` is set while an upgrade is being probed.
  Wait { release_after: Option<Duration> },
}

#[derive(Debug)]
pub(super) struct Inner {
  pub(super) phase: Phase,
  pub(super) transport: Transport,
  waiting: VecDeque<Arc<str>>,
  waiting_bytes: usize,
  /// A poll request is being held open.
  pub(super) polling: bool,
  /// A data request is being read.
  pub(super) posting: bool,
  /// A websocket is trying to take the session over.
  pub(super) upgrading: bool,
  /// That websocket has answered the probe.
  pub(super) probed: bool,
  pub(super) upgraded: bool,
  last_heard: Instant,
  /// An upgrade took the session away from a poll that was still waiting;
  /// that poll is answered with a `close`, once.
  pub(super) dismiss_poll: bool,
  /// The client is in the root namespace. It is from the start; it can
  /// leave and come back.
  pub(super) joined: bool,
  /// The binary event being read, until its attachments have arrived.
  pub(super) binary: Option<PendingBinary>,
}

/// A socket.io event or acknowledgement whose bytes follow in packets of
/// their own.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PendingBinary {
  /// Attachments still to come.
  pub(super) due: usize,
  pub(super) id: Option<f64>,
  /// The arguments, placeholders included, when this is an event of the
  /// root namespace.
  pub(super) event: Option<Vec<serde_json::Value>>,
}

/// One connection.
#[derive(Debug)]
pub(crate) struct Session {
  pub(super) sid: String,
  inner: Mutex<Inner>,
  wake: Notify,
}

impl Session {
  pub(super) fn new(sid: String, transport: Transport) -> Self {
    Self {
      sid,
      inner: Mutex::new(Inner {
        phase: Phase::Open,
        transport,
        waiting: VecDeque::new(),
        waiting_bytes: 0,
        polling: false,
        posting: false,
        upgrading: false,
        probed: false,
        upgraded: false,
        last_heard: Instant::now(),
        dismiss_poll: false,
        joined: true,
        binary: None,
      }),
      wake: Notify::new(),
    }
  }

  /// Lock the session's state. A panic elsewhere must not take every other
  /// connection down with it, so a poisoned lock is used as it is.
  pub(super) fn lock(&self) -> MutexGuard<'_, Inner> {
    self.inner.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// The handle writers sleep on.
  pub(super) fn wake(&self) -> &Notify {
    &self.wake
  }

  /// Queue one encoded engine.io packet. `false` when the session has more
  /// waiting than it may: the caller ends it.
  pub(super) fn push(&self, packet: Arc<str>) -> bool {
    {
      let mut inner = self.lock();
      if inner.phase != Phase::Open {
        return true;
      }
      if inner.waiting.len() >= MAX_WAITING_PACKETS
        || inner.waiting_bytes.saturating_add(packet.len()) > MAX_WAITING_BYTES
      {
        return false;
      }
      inner.waiting_bytes += packet.len();
      inner.waiting.push_back(packet);
    }
    self.wake.notify_one();
    true
  }

  /// Note that the client sent something, which is what keeps a session
  /// alive.
  pub(super) fn heard(&self) {
    self.lock().last_heard = Instant::now();
  }

  /// Whether the session should be ended for silence at `now`.
  pub(super) fn overdue(&self, now: Instant) -> bool {
    let inner = self.lock();
    match inner.phase {
      Phase::Open => now.duration_since(inner.last_heard) > PING_INTERVAL + PING_TIMEOUT,
      Phase::Closing { since } => now.duration_since(since) > CLOSE_TIMEOUT,
      Phase::Closed(_) => false,
    }
  }

  /// Wake everything that sleeps on the session, now or next.
  pub(super) fn rouse(&self) {
    self.wake.notify_waiters();
    self.wake.notify_one();
  }
}

impl Inner {
  /// Take everything that is waiting to be written.
  pub(super) fn drain(&mut self) -> Vec<Arc<str>> {
    self.waiting_bytes = 0;
    self.waiting.drain(..).collect()
  }

  pub(super) fn discard_waiting(&mut self) {
    self.waiting_bytes = 0;
    self.waiting.clear();
  }

  /// What a poll should do now. Sending the last packets of a session that
  /// is closing completes the close.
  pub(super) fn poll_step(&mut self) -> PollStep {
    if std::mem::take(&mut self.dismiss_poll) {
      return PollStep::Send {
        packets: vec![Arc::from("1")],
        last: false,
      };
    }
    match self.phase {
      Phase::Closed(Ended::ByClient) => PollStep::Send {
        packets: vec![Arc::from("6")],
        last: true,
      },
      Phase::Closed(Ended::ByServer) => PollStep::Send {
        packets: vec![Arc::from("1")],
        last: true,
      },
      Phase::Closing { .. } => {
        let mut packets = self.drain();
        if packets.is_empty() {
          packets.push(Arc::from("6"));
        }
        packets.push(Arc::from("1"));
        self.phase = Phase::Closed(Ended::ByServer);
        PollStep::Send {
          packets,
          last: true,
        }
      }
      Phase::Open if !self.waiting.is_empty() => PollStep::Send {
        packets: self.drain(),
        last: false,
      },
      Phase::Open => PollStep::Wait {
        release_after: self.probed.then_some(PROBE_RELEASE),
      },
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::time::{Duration, Instant};

  use super::{Ended, Phase, PollStep, Session, Transport, PROBE_RELEASE};

  fn polling() -> Session {
    Session::new("sid".to_owned(), Transport::Polling { jsonp: None })
  }

  #[test]
  fn a_poll_takes_everything_that_waits() {
    let session = polling();
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Wait {
        release_after: None
      }
    );
    assert!(session.push(Arc::from("40")));
    assert!(session.push(Arc::from("3")));
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Send {
        packets: vec![Arc::from("40"), Arc::from("3")],
        last: false,
      }
    );
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Wait {
        release_after: None
      }
    );
  }

  #[test]
  fn a_poll_is_told_how_the_session_ended() {
    let session = polling();
    session.lock().phase = Phase::Closed(Ended::ByClient);
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Send {
        packets: vec![Arc::from("6")],
        last: true,
      }
    );
    session.lock().phase = Phase::Closed(Ended::ByServer);
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Send {
        packets: vec![Arc::from("1")],
        last: true,
      }
    );
  }

  #[test]
  fn a_closing_session_hands_over_a_noop_and_the_close() {
    let session = polling();
    session.lock().phase = Phase::Closing {
      since: Instant::now(),
    };
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Send {
        packets: vec![Arc::from("6"), Arc::from("1")],
        last: true,
      }
    );
    assert_eq!(session.lock().phase, Phase::Closed(Ended::ByServer));
  }

  #[test]
  fn a_probed_upgrade_releases_the_poll_quickly() {
    let session = polling();
    session.lock().probed = true;
    assert_eq!(
      session.lock().poll_step(),
      PollStep::Wait {
        release_after: Some(PROBE_RELEASE)
      }
    );
  }

  #[test]
  fn silence_past_interval_and_timeout_is_overdue() {
    let session = polling();
    let now = Instant::now();
    assert!(!session.overdue(now + Duration::from_secs(44)));
    assert!(session.overdue(now + Duration::from_secs(46)));
    session.lock().phase = Phase::Closing { since: now };
    assert!(!session.overdue(now + Duration::from_secs(29)));
    assert!(session.overdue(now + Duration::from_secs(31)));
  }

  #[test]
  fn a_session_that_stops_reading_is_refused_more() {
    let session = polling();
    let big: Arc<str> = Arc::from("x".repeat(1024 * 1024));
    let accepted = (0..16).filter(|_| session.push(Arc::clone(&big))).count();
    assert_eq!(accepted, 8);
    // Nothing is queued once a session is over, and that is not an error.
    session.lock().phase = Phase::Closed(Ended::ByServer);
    assert!(session.push(big));
  }
}
