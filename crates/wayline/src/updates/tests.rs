use super::*;

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/updates")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn test_key() -> String {
    String::from_utf8(fixture("test.pub"))
        .unwrap()
        .trim()
        .to_owned()
}

// REQ: OPS-004 (ADR-046) — a signed index is read; a tampered one, or one signed with another
// key, is rejected.
#[test]
fn ops_004_index_signature_is_checked() {
    let ix = verified(
        &test_key(),
        &fixture("releases.json"),
        &fixture("releases.json.minisig"),
    )
    .unwrap();
    assert_eq!(ix.version, "0.1.0-edge.60");
    assert_eq!(ix.channel, "edge");
    assert!(
        verified(
            &test_key(),
            &fixture("releases-tampered.json"),
            &fixture("releases.json.minisig")
        )
        .is_err()
    );
    // The real release key doesn't vouch for the test index.
    assert!(
        verified(
            RELEASE_KEY,
            &fixture("releases.json"),
            &fixture("releases.json.minisig")
        )
        .is_err()
    );
}

// An older edge build sees the newer one; same version is up to date; a dev build is newer.
#[test]
fn ops_004_versions_compare_within_a_channel() {
    assert_eq!(compare("0.1.0-edge.47", "0.1.0-edge.60"), "available");
    assert_eq!(compare("0.1.0-edge.60", "0.1.0-edge.60"), "up_to_date");
    assert_eq!(compare("0.1.0-edge.61", "0.1.0-edge.60"), "newer");
    assert_eq!(compare("0.1.0", "0.1.1"), "available");
    assert_eq!(compare("0.2.0", "0.1.9"), "newer");
    assert_eq!(
        compare("0.1.0-edge.99", "0.1.0"),
        "available",
        "the release beats its edge builds"
    );
    assert_eq!(compare("dev", "0.1.0-edge.60"), "newer");
}

#[test]
fn ops_004_update_instructions_per_install_type() {
    assert!(how("native", "edge").contains("self-update --channel edge"));
    assert!(how("native", "stable").contains("self-update --restart"));
    assert!(how("container", "edge").contains(":edge"));
    assert!(how("helm", "stable").contains("helm upgrade"));
}

/// REQ: OPS-004 — "Check now" with checks off fetches nothing and keeps the status `off`.
#[tokio::test]
async fn ops_004_check_now_respects_check_off() {
    let status = Arc::new(Mutex::new(initial(false)));
    // An unreachable index: a fetch would fail and set `error`.
    let st = check_now(
        Arc::clone(&status),
        false,
        Some("http://127.0.0.1:9/releases.json".into()),
        None,
    )
    .await;
    assert_eq!(st.state, "off");
    assert_eq!(st.error, None);
    assert_eq!(st.checked_unix_seconds, None);
}

/// REQ: OPS-004 (ADR-240) — a proxy URL the check can't use is reported as the check's error,
/// without fetching anything.
#[tokio::test]
async fn ops_004_bad_proxy_is_reported() {
    let e = check_once(
        Some("http://127.0.0.1:9/releases.json"),
        Some("ftp://127.0.0.1:9"),
    )
    .await
    .unwrap_err();
    assert!(e.contains("[outbound] proxy"), "{e}");
    assert!(e.contains("isn't supported"), "{e}");
}

/// REQ: OPS-004 (ADR-240) — the index and its signature are both read through `[outbound] proxy`,
/// and only then verified: a proxy that carries the bytes changes nothing about trust.
#[tokio::test]
async fn ops_004_index_and_signature_are_read_through_the_proxy() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for (path, body) in [
            ("/releases.json", fixture("releases.json")),
            ("/releases.json.minisig", fixture("releases.json.minisig")),
        ] {
            let (mut s, _) = listener.accept().await.unwrap();
            let head = read_head(&mut s).await;
            assert!(
                head.starts_with("CONNECT updates.example:80 HTTP/1.1\r\n"),
                "{head}"
            );
            s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let head = read_head(&mut s).await;
            assert!(
                head.starts_with(&format!("GET {path} HTTP/1.1\r\n")),
                "{head}"
            );
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            s.write_all(resp.as_bytes()).await.unwrap();
            s.write_all(&body).await.unwrap();
        }
    });
    let proxy = format!("http://{addr}");
    let ix = check_once_with_key(
        &test_key(),
        Some("http://updates.example/releases.json"),
        Some(&proxy),
    )
    .await
    .unwrap();
    assert_eq!(ix.version, "0.1.0-edge.60");
    server.await.unwrap();
}

/// The request head (up to the blank line) of one connection.
async fn read_head(s: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt as _;
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).await.unwrap();
        head.push(b[0]);
    }
    String::from_utf8(head).unwrap()
}
