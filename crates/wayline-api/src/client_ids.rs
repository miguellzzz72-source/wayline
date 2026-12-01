//! REQ: API-010, OBS-001 (ADR-218) — `client` parameters and devices recognized by client ID.
//!
//! Such a device (`[[client]] match = ["id:…"]`) has a key of its own in the per-device analytics
//! and is given by its name wherever a `client` takes an address. An ID never names a device here
//! (an `id:` value gets the same refusal whatever it is and whether or not a device has it, so it
//! can't be used to test IDs). The query log's rows name such a device (ADR-231), but a read that
//! takes a device by its name from the query log still refuses it, with the reason.

use std::net::IpAddr;

use crate::Backend;
use crate::model::ClientInfo;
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

/// REQ: API-010, OBS-034 (ADR-218, condition 9; ADR-231) — the refusal of a read from the query log
/// that takes a device recognized by client ID by its name.
pub fn query_log_refused(name: &str) -> Problem {
    Problem::new(
        Code::ClientIdDeviceUnsupported,
        format!(
            "`{name}` is recognized by client ID: the query log can't be read by such a device's \
             name yet"
        ),
    )
    .hint(
        "The query log's rows show the device's name and the address each query came from (for \
         these devices often a proxy's): search by that address, or use the device's heatmap \
         and rhythm.",
    )
}

/// REQ: API-010, OBS-003, OBS-009 (ADR-218 condition 5; ADR-231) — the refusal of a read of the
/// query log by a device's name at privacy level 2 and above, as the other reads of a device refuse.
pub fn privacy_refused(privacy: u8) -> Problem {
    Problem::new(
        Code::PrivacyLevel,
        format!("the query log's privacy level ({privacy}) hides devices"),
    )
    .hint("The network's heatmap and flow work at every level.")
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

/// REQ: AGT-004 (ADR-231) — what a group-restricted principal may know exists: its group, and the way
/// to read the devices it is shown (`GET /clients`), which is read only when a name is a device.
pub type GroupDevices<'a> = (&'a str, &'a dyn Fn() -> Vec<ClientInfo>);

/// REQ: AGT-004 (ADR-231) — whether a principal restricted to a group may know that the device `name`
/// exists: `/clients` shows it to them (the group is one of the device's `groups` or
/// `effective_groups`, the test `/clients` makes). Without a restriction, always.
fn visible(restricted: Option<GroupDevices<'_>>, name: &str) -> bool {
    let Some((group, devices)) = restricted else {
        return true;
    };
    devices().iter().any(|c| {
        c.name == name
            && (c.groups.iter().any(|x| x == group)
                || c.effective_groups.iter().any(|x| x == group))
    })
}

/// REQ: AGT-004, API-010 (ADR-231) — [`analytics`] for a principal that may be restricted to a group: a
/// device the principal isn't shown is none (the caller then reads `client` as it reads any string
/// that is no device, so the answer doesn't tell the principal that the device exists). An `id:`
/// value is refused as ever. Reads the device list (a read of the cluster) only for a restricted
/// principal and a name that is a device: call it from a blocking thread.
pub fn analytics_for(
    b: &dyn Backend,
    client: &str,
    restricted: Option<GroupDevices<'_>>,
) -> Result<Option<(IpAddr, String)>, Problem> {
    Ok(analytics(b, client)?.filter(|(_, name)| visible(restricted, name)))
}

/// REQ: API-010, OBS-003, OBS-009, AGT-004 (ADR-218 condition 9; ADR-231) — for `GET /queries`: a
/// device recognized by client ID given by its name is refused (with the reason, or `privacy_level`
/// at level 2 and above) when the principal may know it exists. For a principal restricted to a
/// group that isn't shown the device, and for anything that is no such device, it passes, and the
/// read answers as it does for a string that is no device. An `id:` value is refused.
pub fn queries(
    b: &dyn Backend,
    client: &str,
    restricted: Option<GroupDevices<'_>>,
) -> Result<(), Problem> {
    let Some((_, name)) = analytics_for(b, client, restricted)? else {
        return Ok(());
    };
    let privacy = b.qlog_privacy_level();
    if privacy >= 2 {
        return Err(privacy_refused(privacy));
    }
    Err(query_log_refused(&name))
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
