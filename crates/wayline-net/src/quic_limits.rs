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
//!
//! Address validation (QUIC Retry, RFC 9000 §8.1.2) sits in front of the pending places: while the
//! pending places are at least half in use ([`RETRY_SHARE_DENOMINATOR`]), a new connection from an
//! address the listener has not validated is answered with one small Retry packet instead of
//! taking a pending place, and takes one only when it comes back with the token. Below that, a new
//! connection takes a place at once and no client sees an extra round trip. Quinn's own settings
//! stay: a Retry token is good for 15 s and is keyed with a random per-listener key. quinn is built
//! without its `bloom` feature (`default-features = false`), so it sends no `NEW_TOKEN` tokens and
//! accepts none: an address is validated only by answering a Retry, each time the places are busy
//! (turning the feature on adds one small crate and would let a returning client skip that round
//! trip; not done here). Since an address that has come back is proved, a count of pending
//! connections per address is possible on top of this; it is not done here.

use std::time::Duration;

use tokio::time::timeout;

/// Connections whose handshake is unfinished, at most, on one listener.
pub(crate) const MAX_PENDING_HANDSHAKES: usize = 128;

/// The pending places are "busy" when at least `1 / RETRY_SHARE_DENOMINATOR` of them are in use
/// (2: half); from then on a connection from an unvalidated address is asked for a Retry.
pub(crate) const RETRY_SHARE_DENOMINATOR: usize = 2;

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

/// Whether a pool of `capacity` pending places with `available` free is busy: at least half of
/// them (`RETRY_SHARE_DENOMINATOR`) are in use.
pub(crate) fn pool_is_busy(capacity: usize, available: usize) -> bool {
    capacity.saturating_sub(available) >= capacity.div_ceil(RETRY_SHARE_DENOMINATOR)
}

/// REQ: DNS-004 (ADR-259) — while the pending places are busy, a connection from an address that
/// is not validated (and may still be asked, `may_retry`) gets a Retry packet: no connection, no
/// pending place, no handshake work. An address that is validated (a Retry answered, or a token
/// from an earlier connection) goes on, as does everything while the places are not busy.
///
/// `Some` is the connection to go on with; `None`: a Retry was sent and it is gone.
pub(crate) fn admit(
    incoming: quinn::Incoming,
    capacity: usize,
    available: usize,
) -> Option<quinn::Incoming> {
    if !pool_is_busy(capacity, available)
        || incoming.remote_address_validated()
        || !incoming.may_retry()
    {
        return Some(incoming);
    }
    match incoming.retry() {
        Ok(()) => None,
        Err(e) => Some(e.into_incoming()),
    }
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

#[cfg(test)]
mod tests {
    use super::pool_is_busy;

    /// REQ: DNS-004 (ADR-259) — the pending places are busy from half in use.
    #[test]
    fn dns_004_the_pending_places_are_busy_from_half_in_use() {
        // 128 places: places 0..=63 in use is not busy, 64 is.
        assert!(!pool_is_busy(128, 128));
        assert!(!pool_is_busy(128, 65));
        assert!(pool_is_busy(128, 64));
        assert!(pool_is_busy(128, 0));
        // Odd and tiny pools round the threshold up: 1 of 1, 2 of 3, 1 of 2.
        assert!(!pool_is_busy(1, 1));
        assert!(pool_is_busy(1, 0));
        assert!(!pool_is_busy(3, 3));
        assert!(!pool_is_busy(3, 2));
        assert!(pool_is_busy(3, 1));
        assert!(!pool_is_busy(2, 2));
        assert!(pool_is_busy(2, 1));
    }
}
