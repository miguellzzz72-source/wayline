// REQ: T8.2, FLT-006 — tests of the MikroTik router (RouterOS REST) in `routers.rs`, against a fake
// RouterOS on loopback, in a file of their own (CodeQL ignores test paths). Nothing leaves the
// machine.
use super::fritzbox::Failed;
use super::*;
use crate::routers::tests::{Read, fritz, simulate};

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

/// REQ: T8.2, FLT-006 (ADR-224) — every MikroTik read carries the password, and RouterOS logs each
/// as a login, so a read the router refuses (HTTP 401) backs off whatever the router's own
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
