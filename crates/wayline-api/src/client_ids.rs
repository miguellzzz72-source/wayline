//! REQ: API-010, OBS-001 (ADR-218) — `client` parameters and devices recognized by client ID.
//!
//! Such a device (`[[client]] match = ["id:…"]`) has a key of its own in the per-device analytics
//! and is given by its name wherever a `client` takes an address. An ID never names a device here
//! (an `id:` value gets the same refusal whatever it is and whether or not a device has it, so it
//! can't be used to test IDs), and the query log, which keeps the address each query came from,
//! refuses such a device with the reason until it names it.

use std::net::IpAddr;

use crate::Backend;
use crate::problem::{Code, Problem};

/// Whether `client` is an `id:` value (any case).
pub fn is_id_value(client: &str) -> bool {
    client
        .trim()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("id:"))
}

/// REQ: API-010 (ADR-218, condition 2) — the refusal of an `id:` value as a `client`: the same
/// words whatever follows `id:`, and never the value itself.
pub fn id_value_refused() -> Problem {
    Problem::new(
        Code::ClientIdGiven,
        "a client ID doesn't name a device here: give the device's name or an address",
    )
    .hint("A device recognized by client ID is given by its name, as on the Clients page.")
}

/// REQ: API-010, OBS-034 (ADR-218, condition 9) — the refusal of a read from the query log for a
/// device recognized by client ID.
pub fn query_log_refused(name: &str) -> Problem {
    Problem::new(
        Code::ClientIdDeviceUnsupported,
        format!(
            "`{name}` is recognized by client ID: this isn't available for such a device until \
             the query log names it"
        ),
    )
    .hint(
        "The query log keeps the address each query came from (for these devices often a \
         proxy's): search by that address, or use the device's heatmap and rhythm.",
    )
}

/// REQ: API-010 (ADR-218) — an `id:` value is refused; anything else passes.
pub fn no_id(client: &str) -> Result<(), Problem> {
    if is_id_value(client) {
        Err(id_value_refused())
    } else {
        Ok(())
    }
}

/// REQ: API-010, OBS-001 (ADR-218) — for a read from the analytics: the device recognized by client
/// ID that `client` names, as (its key as an address, to read by; its name, to show), or `None` to
/// read `client` as before. An `id:` value is refused.
pub fn analytics(b: &dyn Backend, client: &str) -> Result<Option<(IpAddr, String)>, Problem> {
    no_id(client)?;
    Ok(b.client_id_device(client.trim()))
}

/// REQ: API-010, OBS-034 (ADR-218, condition 9) — for a read from the query log: refused for a
/// device recognized by client ID (with the reason) and for an `id:` value; anything else passes.
pub fn query_log(b: &dyn Backend, client: &str) -> Result<(), Problem> {
    match analytics(b, client)? {
        Some((_, name)) => Err(query_log_refused(&name)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // REQ: API-010 (ADR-218, condition 2) — an `id:` value, in any case and whatever follows it,
    // gets one refusal with the same words, which never repeat the value.
    #[test]
    fn api_010_an_id_value_gets_one_refusal() {
        for v in ["id:fake-one", "ID:Fake-Two", " id:", "Id:x"] {
            assert!(is_id_value(v), "{v}");
            let p = id_value_refused();
            assert_eq!(p.code, Code::ClientIdGiven);
            assert_eq!(p.status, 422);
            assert!(!p.detail.contains("fake"), "{}", p.detail);
        }
        for v in ["phone", "10.0.0.1", "idx:1", "i", ""] {
            assert!(!is_id_value(v), "{v}");
        }
        assert_eq!(id_value_refused().detail, id_value_refused().detail);
    }
}
