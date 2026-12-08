//! REQ: DNS-004 (ADR-259) — what the `doq` and `doh3` listeners share about the life of a
//! connection: how many handshakes may be unfinished at once, how long one may take, and the
//! place a finished connection holds.
//!
//! A connection goes through three states, each with its own limit:
//! 1. *Pending* (its handshake is not done): one of [`MAX_PENDING_HANDSHAKES`] places, for at most
//!    [`HANDSHAKE_TIMEOUT`]. It holds no place of `max_connections`, so handshakes that never finish
//!    leave the places of established connections alone. ADR-099 still holds: nothing is counted
//!    per source address before the handshake, since that address is not yet proved.
//! 2. *Established*: one place of `max_connections` and of its address's `max_connections_per_address`,
//!    taken when the handshake is done.
//! 3. *Idle*: an established connection with no stream open for `idle_timeout` is closed, however
//!    many PINGs it answers.

use std::time::Duration;

use tokio::time::timeout;

/// Connections whose handshake is unfinished, at most, on one listener.
pub(crate) const MAX_PENDING_HANDSHAKES: usize = 128;

/// A QUIC handshake is given up after this long: the time a DoH client has for its TLS handshake
/// (`handshake_timeout` in `doh.rs`).
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How a handshake ended.
#[derive(Debug)]
pub(crate) enum Handshake {
    Done(quinn::Connection),
    Failed(quinn::ConnectionError),
    TimedOut,
}

/// Runs a connection's handshake for at most `limit`. A handshake that is given up is dropped
/// with its future, which closes the connection.
pub(crate) async fn complete(incoming: quinn::Incoming, limit: Duration) -> Handshake {
    match timeout(limit, incoming).await {
        Ok(Ok(conn)) => Handshake::Done(conn),
        Ok(Err(e)) => Handshake::Failed(e),
        Err(_) => Handshake::TimedOut,
    }
}
