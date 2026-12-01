// REQ: T8.2, FLT-006 — tests of the MikroTik router (RouterOS REST) in `routers.rs`, against a fake
// RouterOS on loopback, in a file of their own (CodeQL ignores test paths). Nothing leaves the
// machine.
use super::fritzbox::Failed;
use super::*;
use crate::routers::tests::{Read, at, fritz, parts, simulate, view_of};

/// The RouterOS user and password the fake router takes.
const USER: &str = "rest-reader";
const PASS: &str = "ros-pass-0d1e";

/// A router of `kind` named `name` at `url`, as the configuration file gives it.
fn router_of(kind: &str, name: &str, url: &str) -> RouterConfig {
    serde_json::from_value(serde_json::json!({"name": name, "type": kind, "url": url})).unwrap()
}

/// A MikroTik router at `url`, signed in as [`USER`] with the password in `password_file`.
fn mikrotik(name: &str, url: &str, password_file: &str, interval_secs: u32) -> RouterConfig {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "type": "mikrotik",
        "url": url,
        "username": USER,
        "password_file": password_file,
        "interval_secs": interval_secs,
    }))
    .unwrap()
}

/// One poll of a fake RouterOS: its address, the password file the router was read with, and how
/// the poll ended.
#[derive(Debug)]
struct Fake {
    base: String,
    file: String,
    result: Result<Polled, Failed>,
}

/// Polls a fake RouterOS REST service on loopback with `password` in the password file: a lease
/// request signed in as [`USER`] and [`PASS`] (HTTP Basic) is answered `status` and `body`, any
/// other request 401.
async fn poll_fake(password: &str, status: u16, body: Vec<u8>) -> Fake {
    use axum::{
        Router,
        extract::RawQuery,
        http::{HeaderMap, StatusCode, header},
        response::IntoResponse,
        routing::get,
    };
    let body = Arc::new(body);
    let signed_in = format!("Basic {}", base64(format!("{USER}:{PASS}").as_bytes()));
    let app = Router::new().route(
        "/rest/ip/dhcp-server/lease",
        get(move |headers: HeaderMap, RawQuery(query): RawQuery| {
            let body = Arc::clone(&body);
            let signed_in = signed_in.clone();
            async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok());
                if auth != Some(signed_in.as_str()) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        "{\"error\":401,\"message\":\"Unauthorized\"}",
                    )
                        .into_response();
                }
                if !query.is_some_and(|q| q.starts_with(".proplist=")) {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                (
                    StatusCode::from_u16(status).unwrap(),
                    [(header::CONTENT_TYPE, "application/json")],
                    body.as_ref().clone(),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("password");
    std::fs::write(&file, format!("{password}\n")).unwrap();
    let file = file.to_str().unwrap().to_owned();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .unwrap();
    let result = poll_mikrotik(&client, &mikrotik("mt", &base, &file, 300)).await;
    server.abort();
    Fake { base, file, result }
}

/// How the poll failed, checked to name none of the sign-in's secrets: the username, the password
/// (as typed, or as the Basic header carries it), the password file.
fn failure(fake: &Fake) -> &Failed {
    let failed = fake.result.as_ref().unwrap_err();
    let basic = base64(format!("{USER}:{PASS}").as_bytes());
    for private in [
        USER,
        PASS,
        "not-the-password",
        basic.as_str(),
        fake.file.as_str(),
    ] {
        assert!(!failed.message.contains(private), "{private}: {failed:?}");
    }
    failed
}

/// How `run` counts a failed read on the routers' schedule (`simulate`).
fn read_of(failed: &Failed) -> Read {
    if failed.sign_in {
        Read::FailsSignIn
    } else if failed.in_entries {
        Read::FailsInEntries
    } else {
        Read::FailsBefore
    }
}

fn gaps(at: &[u64]) -> Vec<u64> {
    at.windows(2).map(|w| w[1] - w[0]).collect()
}

/// A lease answer: a JSON array of `rows`.
fn answer(rows: &[serde_json::Value]) -> Vec<u8> {
    serde_json::to_vec(rows).unwrap()
}

/// A lease bound now, as RouterOS gives a dynamic one (every value a string): at
/// 10.0.(i / 250).(i % 250 + 1), with a MAC made from `i`.
fn bound(i: usize) -> serde_json::Value {
    let mac = format!("02:00:00:00:{:02X}:{:02X}", i / 256, i % 256);
    serde_json::json!({
        ".id": format!("*{i:X}"),
        "address": "dhcp_pool0",
        "active-address": format!("10.0.{}.{}", i / 250, i % 250 + 1),
        "mac-address": mac,
        "active-mac-address": mac,
        "status": "bound",
        "dynamic": "true",
        "disabled": "false",
    })
}

/// REQ: T8.2, FLT-006 (ADR-224) — every MikroTik read sends the password, and RouterOS logs each
/// one it refuses, so a read the router refuses (HTTP 401) backs off whatever the router's own
/// interval: on the routers' schedule (`simulate`, the decisions of `run` on a monotonic clock) it
/// is asked again after 15, 30, 60 and 120 s, then every 240 s, at `interval_secs` 30 and 300,
/// identifying devices or not: 19 tries in the first hour. The error names the router's address,
/// and neither the username nor the password nor its file. A read that got no answer at all
/// (nothing listening) backs off up to the router's interval; a new `password_file` is tried in
/// the next round.
#[tokio::test]
async fn t8_2_mikrotik_a_refused_sign_in_backs_off() {
    let refused = poll_fake("not-the-password", 200, b"[]".to_vec()).await;
    let failed = failure(&refused);
    let ended = read_of(failed);
    for interval in [30, 300] {
        for identifies in [false, true] {
            let mt = mikrotik("mt", "https://192.0.2.1", "/p", interval);
            let reads = simulate(&[mt], identifies, 3_599, &|_, _| ended);
            let at = &reads["mt"];
            let got = gaps(at);
            assert_eq!(
                got.get(..6),
                Some(&[15, 30, 60, 120, 240, 240][..]),
                "interval {interval}, identifies {identifies}: {failed:?} {at:?}"
            );
            assert!(got[4..].iter().all(|g| *g == 240), "{at:?}");
            assert_eq!(at.len(), 19, "the tries in the first hour: {at:?}");
        }
    }
    assert!(failed.in_entries && failed.sign_in, "{failed:?}");
    assert!(failed.message.starts_with(&refused.base), "{failed:?}");
    // Nothing listening: no answer, so the router may not have seen the password; it waits up to
    // its interval, not past it.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("password");
    std::fs::write(&file, PASS).unwrap();
    let silent = mikrotik("mt", "http://127.0.0.1:1", file.to_str().unwrap(), 300);
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .unwrap();
    let silent = poll_mikrotik(&client, &silent).await.unwrap_err();
    assert!(silent.in_entries && !silent.sign_in, "{silent:?}");
    assert!(!silent.message.contains(PASS), "{silent:?}");
    // A new password file is read in the next round, not after the wait.
    let before = mikrotik(
        "mt",
        "https://192.0.2.1",
        "/data/secrets/router-mt.password.0a",
        30,
    );
    let after = mikrotik(
        "mt",
        "https://192.0.2.1",
        "/data/secrets/router-mt.password.1b",
        30,
    );
    let waiting = Backoff {
        failures: 5,
        sign_in: true,
    };
    assert!(
        !read_in_round(&before, true, waiting, Some(600), 615, 15, false),
        "the same password waits"
    );
    let mut backoff = HashMap::from([("mt".to_owned(), waiting)]);
    let mut read_at = HashMap::from([("mt".to_owned(), 600_u64)]);
    new_sign_in(
        &[before],
        std::slice::from_ref(&after),
        &mut backoff,
        &mut read_at,
    );
    assert!(backoff.is_empty() && read_at.is_empty());
    assert!(read_in_round(
        &after,
        true,
        Backoff::default(),
        None,
        615,
        15,
        false
    ));
}

/// REQ: T8.2, FLT-006 (ADR-207, ADR-224) — a MikroTik router keeps its own `interval_secs` while
/// the rounds come faster (another router failing: every 15 s; another router's shorter interval),
/// is never read later than that interval allows, and is read at least every 600 s while the
/// routers feed identification, as a FRITZ!Box is. A round reads UniFi and OPNsense first, then the
/// FRITZ!Boxes and MikroTik routers, the failing ones first.
#[test]
fn t8_2_mikrotik_keeps_its_interval_while_another_router_fails() {
    // The seconds within an hour at which `r` is read, with a round every `pace` seconds.
    let reads = |r: &RouterConfig, pace: u32, identifies: bool| -> Vec<u64> {
        let mut last = None;
        let mut at = Vec::new();
        for now in (0..=3_600_u64).step_by(usize::try_from(pace).unwrap()) {
            if read_in_round(r, false, Backoff::default(), last, now, pace, identifies) {
                last = Some(now);
                at.push(now);
            }
        }
        at
    };
    let mut mt = mikrotik("mt", "https://192.168.88.1", "/p", 300);
    assert_eq!(gaps(&reads(&mt, 15, false)), vec![300; 12]);
    assert_eq!(gaps(&reads(&mt, 30, false)), vec![300; 12]);
    assert!(gaps(&reads(&mt, 200, false)).iter().all(|g| *g <= 300));
    // A UniFi console that keeps failing makes the rounds come every 15 s, not this router.
    let udm = router_of("unifi", "udm", "https://192.168.1.1");
    let both = simulate(&[udm, mt.clone()], false, 3_600, &|name, _| {
        if name == "udm" {
            Read::FailsBefore
        } else {
            Read::Ok
        }
    });
    assert_eq!(gaps(&both["mt"]), vec![300; 12], "{both:?}");
    assert_eq!(both["udm"].len(), 241);
    // Feeding identification: at least every 600 s, whatever its interval says.
    mt.interval_secs = 3_600;
    assert_eq!(gaps(&reads(&mt, 15, true)), vec![600; 6]);
    assert_eq!(gaps(&reads(&mt, 15, false)), vec![3_600]);
    // The order of a round.
    let names =
        |order: Vec<&RouterConfig>| order.iter().map(|r| r.name.to_string()).collect::<Vec<_>>();
    let file = vec![
        mikrotik("a", "https://192.168.88.1", "/p", 300),
        router_of("unifi", "udm", "https://192.168.1.1"),
        fritz("b", 300),
        mikrotik("c", "https://192.168.89.1", "/p", 300),
        router_of("opnsense", "opn", "https://opnsense.lan"),
    ];
    assert_eq!(
        names(round_order(&file, &HashMap::new())),
        ["udm", "opn", "a", "b", "c"]
    );
    let failing = HashMap::from([("c".to_owned(), true), ("a".to_owned(), false)]);
    assert_eq!(
        names(round_order(&file, &failing)),
        ["udm", "opn", "c", "a", "b"]
    );
}

/// REQ: T8.2, FLT-006 (ADR-224) — a lease answer may have 4 MiB; one byte more fails the read
/// after the router checked the password (so it backs off), and the router keeps its last list,
/// as with any failed read.
#[tokio::test]
async fn t8_2_mikrotik_an_answer_over_4_mib_fails() {
    // One lease whose comment fills the answer to `n` bytes: `[{"comment":"…"}]`.
    let sized = |n: usize| format!("[{{\"comment\":\"{}\"}}]", "a".repeat(n - 16)).into_bytes();
    assert_eq!(sized(4 << 20).len(), 4 << 20);
    let at_cap = poll_fake(PASS, 200, sized(4 << 20)).await;
    assert!(at_cap.result.is_ok(), "{:?}", at_cap.result.err());
    let over = poll_fake(PASS, 200, sized((4 << 20) + 1)).await;
    let failed = failure(&over);
    assert_eq!(
        failed.message,
        format!(
            "{}/rest/ip/dhcp-server/lease: the answer is larger than 4194304 bytes",
            over.base
        )
    );
    assert!(failed.in_entries && failed.sign_in, "{failed:?}");
}

/// REQ: T8.2, FLT-006 (ADR-224) — at most 4,096 lease rows of any status are read: a 4,097th
/// fails the read before it is built (the rows are counted while they are parsed).
#[tokio::test]
async fn t8_2_mikrotik_more_than_4096_leases_fail_the_read() {
    let rows = |n: usize| {
        let mut s = String::from("[");
        for i in 0..n {
            if i > 0 {
                s.push(',');
            }
            s.push_str("{\"status\":\"waiting\",\"dynamic\":\"true\"}");
        }
        s.push(']');
        s.into_bytes()
    };
    let full = poll_fake(PASS, 200, rows(4_096)).await;
    assert!(full.result.is_ok(), "{:?}", full.result.err());
    let over = poll_fake(PASS, 200, rows(4_097)).await;
    let failed = failure(&over);
    assert_eq!(
        failed.message,
        format!(
            "{}/rest/ip/dhcp-server/lease: more than 4096 leases",
            over.base
        )
    );
    assert!(failed.in_entries && failed.sign_in, "{failed:?}");
}

/// REQ: T8.2, FLT-006 (ADR-207, ADR-224) — at most 1,024 bound leases (they ride in every full
/// member's answer to `devices.names`, against the cluster channel's 1 MiB frame): 1,024 are read,
/// 1,025 fail the read, which keeps the last list.
#[tokio::test]
async fn t8_2_mikrotik_reads_1024_bound_leases_and_fails_on_1025() {
    let leases = |n: usize| answer(&(0..n).map(bound).collect::<Vec<_>>());
    let full = poll_fake(PASS, 200, leases(1_024)).await;
    assert_eq!(full.result.as_ref().map(|p| p.now.len()).ok(), Some(1_024));
    let over = poll_fake(PASS, 200, leases(1_025)).await;
    let failed = failure(&over);
    assert_eq!(
        failed.message,
        format!(
            "{}/rest/ip/dhcp-server/lease: more than 1024 bound leases",
            over.base
        )
    );
    assert!(failed.in_entries && failed.sign_in, "{failed:?}");
}

/// REQ: T8.2 (ADR-207, ADR-224) — a name is at most 253 bytes (a DNS name's, as a FRITZ!Box's
/// host names): a longer comment line falls back to the host name, a longer host name to no name.
#[tokio::test]
async fn t8_2_mikrotik_a_name_over_253_bytes_is_not_used() {
    let lease = |i: usize, comment: Option<&str>, host: Option<&str>| {
        let mut l = bound(i);
        if let Some(c) = comment {
            l["comment"] = c.into();
        }
        if let Some(h) = host {
            l["host-name"] = h.into();
        }
        l
    };
    let (comment_fits, comment_over) = ("c".repeat(253), "c".repeat(254));
    let (host_fits, host_over) = ("h".repeat(253), "h".repeat(254));
    let long_first_line = format!("{comment_over}\nshort second line");
    let rows = [
        lease(0, Some(&comment_fits), Some("host-0")),
        lease(1, Some(&comment_over), Some("host-1")),
        lease(2, Some(&long_first_line), Some("host-2")),
        lease(3, None, Some(&host_fits)),
        lease(4, None, Some(&host_over)),
        lease(5, Some(&comment_over), Some(&host_over)),
    ];
    let fake = poll_fake(PASS, 200, answer(&rows)).await;
    let names: Vec<Option<String>> = fake.result.unwrap().now.into_iter().map(|d| d.2).collect();
    assert_eq!(
        names,
        [
            Some(comment_fits),
            Some("host-1".to_owned()),
            Some("host-2".to_owned()),
            Some(host_fits),
            None,
            None
        ]
    );
}

/// REQ: T8.2, FLT-006 (ADR-224) — 1,024 leases shaped like a real answer (every field `.proplist`
/// asks for, with realistic lengths: a 37-character comment and a 40-character host name) are well
/// inside the 4 MiB answer, so the count of bound leases is the limit that binds. Prints the size.
#[tokio::test]
async fn t8_2_mikrotik_reads_1024_real_shaped_leases() {
    let comment = |i: usize| format!("Living room smart speaker {i:04}, shelf");
    let rows: Vec<serde_json::Value> = (0..1_024)
        .map(|i| {
            let mut l = bound(i);
            l["comment"] = comment(i).into();
            l["host-name"] = format!("Galaxy-S23-Ultra-von-Maximilian-{i:08}").into();
            l["last-seen"] = "1m2s".into();
            l
        })
        .collect();
    let body = answer(&rows);
    eprintln!(
        "1,024 real-shaped leases: {} bytes of 4194304 ({} a row)",
        body.len(),
        body.len() / 1_024
    );
    assert!(body.len() < 1 << 20);
    let fake = poll_fake(PASS, 200, body).await;
    let polled = fake.result.unwrap();
    assert_eq!(polled.now.len(), 1_024);
    for (i, d) in polled.now.iter().enumerate() {
        assert_eq!(d.2.as_deref(), Some(comment(i).as_str()));
    }
}

/// REQ: FLT-006 (ADR-183, ADR-224) — a bound lease reported without its `active-address` or its
/// `active-mac-address` takes the lease's configured `address` or `mac-address`: where the device
/// was given an address, not necessarily where it is now. It names that address, but a device
/// there isn't identified by it (`unsure`), as UniFi's last-known address; a bound lease with both
/// stays sure.
#[tokio::test]
async fn flt_006_a_mikrotik_lease_without_an_active_address_is_unsure() {
    let rows = [
        serde_json::json!({"address": "192.168.88.10", "active-address": "192.168.88.10",
            "mac-address": "02:aa:00:00:00:01", "active-mac-address": "02:aa:00:00:00:01",
            "comment": "Desk", "status": "bound", "dynamic": "false", "disabled": "false"}),
        serde_json::json!({"address": "192.168.88.11", "mac-address": "02:aa:00:00:00:02",
            "active-mac-address": "02:aa:00:00:00:02", "comment": "Phone", "status": "bound",
            "dynamic": "false", "disabled": "false"}),
        serde_json::json!({"address": "192.168.88.12", "active-address": "192.168.88.12",
            "mac-address": "02:aa:00:00:00:03", "comment": "TV", "status": "bound",
            "dynamic": "false", "disabled": "false"}),
    ];
    let fake = poll_fake(PASS, 200, answer(&rows)).await;
    let v = view_of(&parts(vec![("mt", fake.result.unwrap())]), &[]);
    assert_eq!(
        at(&v, [192, 168, 88, 10]),
        (Some("Desk".into()), false, true),
        "a bound lease with its active address and MAC"
    );
    for (ip, name) in [(11, "Phone"), (12, "TV")] {
        assert_eq!(
            at(&v, [192, 168, 88, ip]),
            (Some(name.into()), true, false),
            "{name} names its address, and identifies nothing there"
        );
    }
}

/// REQ: T8.2 (ADR-224) — a failed read's error says what to check, by the REST API's status: 401
/// the username, the password, the group's policies or the user's address; 403 the REST API turned
/// off for the service; 500 a group without the `api` policy; 404 a RouterOS before 7.1; a 200 that
/// isn't a list of leases says so; another status is named. None of them names the username, the
/// password or its file.
#[tokio::test]
async fn t8_2_mikrotik_errors_follow_the_rest_status() {
    let lease_path = "/rest/ip/dhcp-server/lease";
    let cases: [(&str, u16, &str, &str); 7] = [
        (
            "not-the-password",
            200,
            "[]",
            "{base}: HTTP 401 Unauthorized (check the username, the password, the group's rest-api and api policies, or the user's address)",
        ),
        (
            PASS,
            403,
            "{\"error\":403,\"message\":\"Forbidden\"}",
            "{base}: HTTP 403 Forbidden (the REST API is turned off for this service)",
        ),
        (
            PASS,
            500,
            "{\"error\":500,\"message\":\"Internal Server Error\",\"detail\":\"std failure: not allowed (9)\"}",
            "{base}: HTTP 500 Internal Server Error (the user's group needs the api and read policies)",
        ),
        (
            PASS,
            404,
            "{\"error\":404,\"message\":\"Not Found\"}",
            "{base}/rest: HTTP 404 (the REST API needs RouterOS v7.1 or later)",
        ),
        (
            PASS,
            200,
            "{\"error\":401}",
            "{base}{leases}: the answer isn't a lease list",
        ),
        (
            PASS,
            200,
            "<html>Sign in</html>",
            "{base}{leases}: the answer isn't a lease list",
        ),
        (
            PASS,
            503,
            "",
            "{base}{leases}: HTTP 503 Service Unavailable",
        ),
    ];
    let mut got = Vec::new();
    let mut want = Vec::new();
    let mut backs_off = Vec::new();
    for (password, status, body, text) in cases {
        let fake = poll_fake(password, status, body.as_bytes().to_vec()).await;
        let failed = failure(&fake);
        got.push(failed.message.replace(&fake.base, "{base}"));
        want.push(text.replace("{leases}", lease_path));
        backs_off.push((status, failed.in_entries && failed.sign_in));
    }
    assert_eq!(got, want);
    assert!(backs_off.iter().all(|(_, b)| *b), "{backs_off:?}");
}

/// The (address, name) of each connected device a poll found.
fn named(p: &Polled) -> Vec<(String, Option<String>)> {
    p.now
        .iter()
        .map(|d| (d.1.to_string(), d.2.clone()))
        .collect()
}

/// REQ: T8.2, FLT-006 (ADR-224) — an odd value in one lease affects only that lease: a host name
/// with a byte that isn't UTF-8 (read with U+FFFD in its place), a boolean, a number, `null`, a
/// list or an object where RouterOS sends a string. The answer's shape stays strict: a list of
/// objects, or the read fails.
#[tokio::test]
async fn t8_2_mikrotik_an_odd_value_affects_only_its_row() {
    let lease = |n: u8, rest: &str| {
        format!(
            "{{\"active-address\":\"10.0.0.{n}\",\"active-mac-address\":\"02:00:00:00:00:0{n}\",\"status\":\"bound\",{rest}}}"
        )
    };
    let mut body = b"[".to_vec();
    body.extend_from_slice(lease(1, "\"host-name\":\"tv-").as_bytes());
    body.truncate(body.len() - 1);
    body.extend_from_slice(b"\xFF\"},");
    body.extend_from_slice(
        [
            lease(2, "\"disabled\":false,\"comment\":\"Desk\""),
            lease(3, "\"dynamic\":true,\"host-name\":12345"),
            lease(
                4,
                "\"comment\":null,\"host-name\":[\"a\"],\"last-seen\":{\"x\":1}",
            ),
            lease(5, "\"disabled\":true,\"comment\":\"Turned off\""),
            lease(6, "\"comment\":\"Phone\""),
        ]
        .join(",")
        .as_bytes(),
    );
    body.push(b']');
    let fake = poll_fake(PASS, 200, body).await;
    let polled = fake.result.unwrap();
    let name = |s: &str| Some(s.to_owned());
    assert_eq!(
        named(&polled),
        [
            ("10.0.0.1".to_owned(), name("tv-\u{fffd}")),
            ("10.0.0.2".to_owned(), name("Desk")),
            ("10.0.0.3".to_owned(), name("12345")),
            ("10.0.0.4".to_owned(), None),
            ("10.0.0.6".to_owned(), name("Phone")),
        ]
    );
    // The shape: a list of objects.
    for odd in ["{}", "[1, 2]", "[\"lease\"]", "{\"leases\": []}", "null"] {
        let fake = poll_fake(PASS, 200, odd.as_bytes().to_vec()).await;
        assert!(
            failure(&fake)
                .message
                .ends_with(": the answer isn't a lease list"),
            "{odd}: {:?}",
            fake.result
        );
    }
}

/// REQ: T8.2, FLT-006 (ADR-224) — control characters are dropped from a name (C0 and C1, the
/// line break of a comment's first line included); a name of nothing else is no name, and the
/// host name stands in for a comment that was.
#[tokio::test]
async fn t8_2_mikrotik_names_drop_control_characters() {
    let lease = |n: u8, comment: Option<&str>, host: Option<&str>| {
        let mut l = bound(usize::from(n));
        if let Some(c) = comment {
            l["comment"] = c.into();
        }
        if let Some(h) = host {
            l["host-name"] = h.into();
        }
        l
    };
    let rows = [
        lease(0, Some("Desk\u{7}\u{1b}[1m lamp"), None),
        lease(1, Some("\u{85}Tab\tbed\r\nsecond line"), None),
        lease(2, Some("\u{1}\u{2}"), Some("host-2")),
        lease(3, None, Some("\u{1}\u{1f}")),
    ];
    let fake = poll_fake(PASS, 200, answer(&rows)).await;
    let names: Vec<Option<String>> = fake.result.unwrap().now.into_iter().map(|d| d.2).collect();
    assert_eq!(
        names,
        [
            Some("Desk[1m lamp".to_owned()),
            Some("Tabbed".to_owned()),
            Some("host-2".to_owned()),
            None
        ]
    );
}

/// `n` bound and `n` offline static leases for router `r` (0..), at addresses of 15 characters
/// (200.2rr.1xx.1yy), each with the MAC `mac(k)` and the name `name(k)` (`k` unique across routers).
fn rows_at_every_cap(
    r: usize,
    mac: &dyn Fn(usize) -> String,
    name: &dyn Fn(usize) -> String,
) -> Vec<serde_json::Value> {
    (0..2_048)
        .map(|j| {
            let k = r * 2_048 + j;
            let ip = format!("200.{}.{}.{}", 200 + r, 100 + j / 150, 100 + j % 150);
            if j < 1_024 {
                serde_json::json!({"active-address": ip, "active-mac-address": mac(k),
                    "status": "bound", "comment": name(k)})
            } else {
                serde_json::json!({"address": ip, "mac-address": mac(k), "status": "waiting",
                    "dynamic": "false", "comment": name(k), "last-seen": "1m"})
            }
        })
        .collect()
}

/// A 17-byte "MAC" of control characters (each 6 bytes in JSON, the most), unique for `k`.
fn control_mac(k: usize) -> String {
    (0..17)
        .map(|i| {
            let digit = if i < 4 { (k / 18_usize.pow(i)) % 18 } else { 0 };
            char::from(u8::try_from(0x0e + digit).unwrap())
        })
        .collect()
}

/// A real-looking MAC, unique for `k`.
fn plain_mac(k: usize) -> String {
    format!(
        "02:00:00:{:02x}:{:02x}:{:02x}",
        k / 65_536,
        (k / 256) % 256,
        k % 256
    )
}

/// The size of this node's answer to `devices.names` with these routers' leases, as
/// `devices::own` writes it.
fn names_answer(parts: &HashMap<String, Polled>) -> usize {
    let names = crate::devices::Names {
        routers: view_of(parts, &[]),
        mdns: crate::devices::Leases::new(),
        vetted: true,
    };
    serde_json::to_vec(&names).unwrap().len()
}

/// REQ: T8.2, FLT-006, CLU-002 (ADR-224) — a MikroTik router at every cap (1,024 bound and 1,024
/// offline leases, 253-byte names) takes at most 512 KiB of this node's answer to
/// `devices.names`, whatever the names and MACs hold (names of `"`, MACs of control characters:
/// the most JSON escaping), so two such routers fit the cluster channel's answer limit (1 MiB less
/// 1 KiB). Past the router's budget, names are left out and the rows stay. With real-looking names
/// and MACs every lease keeps its name. Prints the sizes.
#[tokio::test]
async fn t8_2_mikrotik_names_fit_the_cluster_frame() {
    const HALF: usize = 512 << 10;
    const MAX_RPC: usize = (1 << 20) - 1024;
    let quotes = |_: usize| "\"".repeat(253);
    let worst = |r: usize| answer(&rows_at_every_cap(r, &control_mac, &quotes));
    let a = poll_fake(PASS, 200, worst(0)).await.result.unwrap();
    let b = poll_fake(PASS, 200, worst(1)).await.result.unwrap();
    assert_eq!((a.now.len(), a.offline.len()), (1_024, 1_024));
    let kept = a
        .now
        .iter()
        .chain(&a.offline)
        .filter(|d| d.2.is_some())
        .count();
    let mut one = parts(vec![("a", a)]);
    let one_size = names_answer(&one);
    let two_size = {
        one.insert("b".to_owned(), b);
        names_answer(&one)
    };
    eprintln!(
        "devices.names: one router at every cap {one_size} bytes ({kept} of 2048 names kept), two {two_size} bytes"
    );
    assert!(one_size <= HALF, "{one_size}");
    assert!(two_size <= MAX_RPC, "{two_size}");
    assert!(kept > 0 && kept < 2_048, "{kept}");
    // Real-looking leases: every name kept.
    let real = |k: usize| format!("Living room smart speaker {k:04}, shelf");
    let fake = poll_fake(PASS, 200, answer(&rows_at_every_cap(2, &plain_mac, &real))).await;
    let p = fake.result.unwrap();
    assert!(p.now.iter().chain(&p.offline).all(|d| d.2.is_some()));
    let size = names_answer(&parts(vec![("c", p)]));
    eprintln!("devices.names: 2048 real-looking leases {size} bytes");
}

/// REQ: T8.2, FLT-006 (ADR-224) — a router that takes the request and never answers: after 15 s
/// the read fails as one with no answer ("timed out"), which backs off up to the router's
/// interval: at `interval_secs = 30` it is tried after 15 s, then every 30 s. On tokio's paused
/// clock, held still while the sockets work (as the FRITZ!Box list's budget test).
#[tokio::test(start_paused = true)]
async fn t8_2_mikrotik_a_read_with_no_answer_times_out() {
    use tokio::io::AsyncReadExt as _;
    let (stop, gate) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let _ = gate.recv();
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 2048];
        let _ = socket.read(&mut request).await;
        let _ = asked_tx.send(());
        std::future::pending::<()>().await;
    });
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("password");
    std::fs::write(&file, PASS).unwrap();
    let router = mikrotik("mt", &base, file.to_str().unwrap(), 30);
    let poll = tokio::spawn(async move {
        let client = wayline_filter::fetch::Client::new(
            Arc::new(wayline_filter::fetch::SystemResolver),
            &[],
        )
        .unwrap();
        poll_mikrotik(&client, &router).await
    });
    asked.recv().await.unwrap();
    tokio::time::advance(Duration::from_secs(16)).await;
    let failed = poll.await.unwrap().unwrap_err();
    assert_eq!(
        failed.message,
        format!("{base}/rest/ip/dhcp-server/lease: timed out")
    );
    assert!(failed.in_entries && !failed.sign_in, "{failed:?}");
    let ended = read_of(&failed);
    let reads = simulate(
        &[mikrotik("mt", "https://192.0.2.1", "/p", 30)],
        false,
        3_599,
        &|_, _| ended,
    );
    let got = gaps(&reads["mt"]);
    assert_eq!(got.get(..4), Some(&[15, 30, 30, 30][..]), "{got:?}");
    server.abort();
    drop(stop);
    holder.await.unwrap();
}
