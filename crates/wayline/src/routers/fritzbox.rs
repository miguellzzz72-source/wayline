//! REQ: T8.2, API-010, FLT-006 — FRITZ!Box TR-064 Hosts on a configured private route.

use std::net::Ipv4Addr;
use std::time::Duration;

use roxmltree::{Document, Node, ParsingOptions};
use wayline_config::{Cidr, RouterConfig};
use wayline_filter::fetch::Client;

use super::{Device, Polled};

const HOSTS: &str = "urn:dslforum-org:service:Hosts:1";
const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
/// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: the most bytes of its
/// description (`tr64desc.xml`, which lists every service).
const DESCRIPTION_MAX: u64 = 256 * 1024;
/// The most bytes of one SOAP answer (a count or one host entry is well under 1 KiB).
const ANSWER_MAX: u64 = 16 * 1024;
/// The most namespace declarations in one document (a SOAP answer has two).
const NAMESPACES_MAX: usize = 32;
/// The most attributes in one document, namespace declarations included (a SOAP answer has three).
const ATTRIBUTES_MAX: usize = 256;
/// The most nodes in one document.
const NODES_MAX: u32 = 8_192;
/// REQ: T8.2, FLT-006 (ADR-207) — size limits on host names: the longest name kept (that of a DNS
/// name); the row of a longer one stays, without a name.
const HOST_NAME_MAX: usize = 253;
/// The longest MAC field kept; a longer one is no MAC, and its row stays with none (so it
/// identifies nothing).
const MAC_MAX: usize = 64;
/// A box that claims more fails the poll: nothing of a partial list is used.
/// 1,024 at about 70 ms a request (a VPN) fits [`POLL_CEILING`].
const MAX_HOSTS: usize = 1_024;
/// Hosts are read one request each (a few ms to a few hundred over a VPN), so the budget is
/// per request, not per poll.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// ponytail: a ceiling on the whole read, so a crawling box can't hold up the other routers;
/// read in parallel or use `X_AVM-DE_GetHostListPath` (needs sign-in) if boxes ever reach it.
const POLL_CEILING: Duration = Duration::from_secs(120);

fn field<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.has_tag_name(name))
        .and_then(|child| child.text())
        .map(str::trim)
}

fn control_path<'a>(doc: &'a Document<'_>) -> Result<&'a str, String> {
    doc.descendants()
        .filter(|node| node.has_tag_name("service"))
        .find(|node| field(*node, "serviceType") == Some(HOSTS))
        .and_then(|node| field(node, "controlURL"))
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
        .ok_or_else(|| "FRITZ!Box does not advertise a local TR-064 Hosts control path".into())
}

fn host(row: Node<'_, '_>, networks: &[Cidr]) -> Option<Device> {
    if !matches!(field(row, "NewActive"), Some("1" | "true")) {
        return None;
    }
    let ip: Ipv4Addr = field(row, "NewIPAddress")?.parse().ok()?;
    if !networks.iter().any(|net| net.contains(ip.into())) {
        return None;
    }
    let mac = mac_text(field(row, "NewMACAddress").unwrap_or_default());
    let name = field(row, "NewHostName").and_then(host_name);
    Some((mac, ip, name))
}

/// REQ: T8.2, FLT-006 (ADR-207) — a host name as kept: not empty, and at most [`HOST_NAME_MAX`]
/// bytes; a longer one is not kept.
fn host_name(name: &str) -> Option<String> {
    (!name.is_empty() && name.len() <= HOST_NAME_MAX).then(|| name.to_owned())
}

/// REQ: T8.2, FLT-006 (ADR-207) — a MAC field as kept: lower case, or empty when it is longer than
/// [`MAC_MAX`] bytes (such a row identifies nothing, like any MAC that doesn't parse).
fn mac_text(mac: &str) -> String {
    if mac.len() <= MAC_MAX {
        mac.to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// One exchange within [`REQUEST_TIMEOUT`], of at most `max` bytes; the status and the body (a
/// SOAP fault comes as HTTP 500 with a body).
async fn request(
    client: &Client,
    request: http::Request<Vec<u8>>,
    max: u64,
) -> Result<(http::StatusCode, String), String> {
    let response = tokio::time::timeout(REQUEST_TIMEOUT, client.request(request, max))
        .await
        .map_err(|_| "TR-064 request timed out")?
        .map_err(|e| {
            // The fetch client's words for a body over `max`, which it stops reading.
            if e.message.starts_with("response larger than") {
                format!("TR-064 answer {OVER_LIMITS}: more than {max} bytes")
            } else {
                e.message
            }
        })?;
    let status = response.status();
    let body = String::from_utf8(response.into_body())
        .map_err(|_| format!("TR-064 answer {UNREADABLE}: not UTF-8"))?;
    Ok((status, body))
}

fn ok((status, body): (http::StatusCode, String)) -> Result<String, String> {
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!("TR-064 HTTP {status}"))
    }
}

/// `UPnP` error 713, `SpecifiedArrayIndexInvalid`: the list ended (a host left since the count).
fn past_the_end((status, body): &(http::StatusCode, String)) -> bool {
    *status == http::StatusCode::INTERNAL_SERVER_ERROR
        && xml(body).is_ok_and(|doc| {
            doc.descendants()
                .any(|n| n.has_tag_name("errorCode") && n.text() == Some("713"))
        })
}

/// REQ: T8.2, FLT-006 (ADR-207) — the words in every error of an answer over the size limits
/// ([`within_limits`], the node limit, the byte caps), so that a host entry over them leaves out
/// only that entry ([`leaves_out_entry`]).
const OVER_LIMITS: &str = "over the size limits";

/// Whether `error` says an answer is over the size limits.
fn over_limits(error: &str) -> bool {
    error.contains(OVER_LIMITS)
}

/// REQ: T8.2, FLT-006 (ADR-207) — the words in the error of an answer that isn't UTF-8 or isn't
/// XML, so that a host entry like that leaves out only that entry too ([`leaves_out_entry`]).
const UNREADABLE: &str = "can't be read";

/// REQ: T8.2, FLT-006 (ADR-207) — whether a host entry's `error` leaves out only that entry: its
/// answer is over the size limits, or can't be read.
fn leaves_out_entry(error: &str) -> bool {
    over_limits(error) || error.contains(UNREADABLE)
}

/// REQ: T8.2, FLT-006 (ADR-207) — the size limits counted before parsing: at most
/// [`NAMESPACES_MAX`] namespace declarations (every one is written `xmlns`) and
/// [`ATTRIBUTES_MAX`] attributes (every one is written with `=`, so an `=` elsewhere only counts
/// against the document).
fn within_limits(body: &str) -> Result<(), String> {
    if body.match_indices("xmlns").nth(NAMESPACES_MAX).is_some() {
        return Err(format!(
            "TR-064 answer {OVER_LIMITS}: more than {NAMESPACES_MAX} namespace declarations"
        ));
    }
    if body
        .bytes()
        .filter(|b| *b == b'=')
        .nth(ATTRIBUTES_MAX)
        .is_some()
    {
        return Err(format!(
            "TR-064 answer {OVER_LIMITS}: more than {ATTRIBUTES_MAX} attributes"
        ));
    }
    Ok(())
}

/// REQ: T8.2, FLT-006 (ADR-207) — a document of the box, parsed within the size limits: those
/// [`within_limits`] counts first, and at most [`NODES_MAX`] nodes. DTDs are refused (the
/// parser's default).
fn xml(body: &str) -> Result<Document<'_>, String> {
    within_limits(body)?;
    let options = ParsingOptions {
        nodes_limit: NODES_MAX,
        ..ParsingOptions::default()
    };
    Document::parse_with_options(body, options).map_err(|e| {
        if matches!(e, roxmltree::Error::NodesLimitReached) {
            format!("TR-064 answer {OVER_LIMITS}: more than {NODES_MAX} XML nodes")
        } else {
            format!("TR-064 answer {UNREADABLE}: invalid XML")
        }
    })
}

async fn action(
    client: &Client,
    uri: &str,
    name: &str,
    args: &str,
) -> Result<(http::StatusCode, String), String> {
    let body = format!(
        "<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:{name} xmlns:u=\"{HOSTS}\">{args}</u:{name}></s:Body></s:Envelope>"
    );
    let req = http::Request::post(uri)
        .header("content-type", "text/xml; charset=utf-8")
        .header("soapaction", format!("\"{HOSTS}#{name}\""))
        .body(body.into_bytes())
        .map_err(|_| "invalid TR-064 request")?;
    request(client, req, ANSWER_MAX).await
}

fn response<'a, 'input>(doc: &'a Document<'input>, name: &str) -> Result<Node<'a, 'input>, String> {
    doc.root_element()
        .children()
        .find(|node| node.has_tag_name((SOAP, "Body")))
        .and_then(|body| {
            body.children()
                .find(|node| node.has_tag_name((HOSTS, name)))
        })
        .ok_or_else(|| format!("TR-064 did not return {name}"))
}

/// REQ: T8.2, FLT-006 (ADR-207) — a read that failed: what went wrong, and whether it failed in
/// the host entries (a full read, so it is asked again only after a backoff) or before them (the
/// description or the count: a request or two, asked again at the routers' quick pace).
#[derive(Debug)]
pub(super) struct Failed {
    pub(super) message: String,
    pub(super) in_entries: bool,
}

impl Failed {
    fn before(message: String) -> Self {
        Self {
            message,
            in_entries: false,
        }
    }

    fn in_entries(message: String) -> Self {
        Self {
            message,
            in_entries: true,
        }
    }
}

/// The hosts in `client_subnets`, and how many host entries were left out (over the size limits).
async fn hosts(client: &Client, router: &RouterConfig) -> Result<(Polled, usize), Failed> {
    let networks = router
        .client_subnets
        .iter()
        .map(|subnet| Cidr::parse(subnet.as_str()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(Failed::before)?;
    let base = router.url.trim_end_matches('/');
    let uri = async {
        let desc = http::Request::get(format!("{base}/tr64desc.xml"))
            .body(Vec::new())
            .map_err(|_| "invalid FRITZ!Box URL")?;
        let desc = ok(request(client, desc, DESCRIPTION_MAX).await?)?;
        let doc = xml(&desc)?;
        Ok::<_, String>(format!("{base}{}", control_path(&doc)?))
    }
    .await
    .map_err(step("tr64desc.xml"))
    .map_err(Failed::before)?;
    let count = async {
        let count = ok(action(client, &uri, "GetHostNumberOfEntries", "").await?)?;
        let doc = xml(&count)?;
        let count = field(
            response(&doc, "GetHostNumberOfEntriesResponse")?,
            "NewHostNumberOfEntries",
        )
        .and_then(|count| count.parse::<usize>().ok())
        .filter(|count| *count <= MAX_HOSTS)
        .ok_or("invalid TR-064 host count")?;
        Ok::<_, String>(count)
    }
    .await
    .map_err(step("GetHostNumberOfEntries"))
    .map_err(Failed::before)?;
    let mut seen = Vec::with_capacity(count);
    let mut left_out = 0;
    // The entries read, with a row or not (inactive, outside the networks).
    let mut answered = 0;
    for index in 0..count {
        // `None`: the list ended (713).
        let row = async {
            let args = format!("<NewIndex>{index}</NewIndex>");
            let answer = action(client, &uri, "GetGenericHostEntry", &args).await?;
            within_limits(&answer.1)?;
            if past_the_end(&answer) {
                return Ok(None);
            }
            let body = ok(answer)?;
            let doc = xml(&body)?;
            Ok::<_, String>(Some(host(
                response(&doc, "GetGenericHostEntryResponse")?,
                &networks,
            )))
        }
        .await;
        // REQ: T8.2, FLT-006 (ADR-207) — a host entry over the size limits, or one whose answer
        // can't be read, leaves out only that entry; anything else that goes wrong with an entry
        // fails the read.
        if matches!(&row, Err(e) if leaves_out_entry(e)) {
            left_out += 1;
            continue;
        }
        let row = row
            .map_err(step(format!("GetGenericHostEntry {index}")))
            .map_err(Failed::in_entries)?;
        let Some(device) = row else {
            break;
        };
        answered += 1;
        seen.extend(device);
    }
    // REQ: T8.2, FLT-006 (ADR-207) — a read that leaves out every entry fails, so the box keeps its
    // last list (and the backoff applies), rather than an empty list replacing it.
    if left_out > 0 && answered == 0 {
        return Err(Failed::in_entries(format!(
            "GetGenericHostEntry: no usable host entries (all {left_out} left out: over the size limits, or their answer can't be read)"
        )));
    }
    Ok((Polled::now(seen), left_out))
}

/// REQ: T8.2, FLT-006 (ADR-207) — an error of one step of a read, named by the step
/// (`tr64desc.xml`, `GetHostNumberOfEntries`, `GetGenericHostEntry <index>`), as the other routers'
/// errors name the URL. It says what went wrong, never what the box answered.
fn step(name: impl std::fmt::Display) -> impl FnOnce(String) -> String {
    move |e| format!("{name}: {e}")
}

/// One read of the box, within [`POLL_CEILING`]: its hosts, and how many host entries were left
/// out (over the size limits). The description and the count have [`REQUEST_TIMEOUT`] each, so a
/// read that reaches the ceiling is in the host entries.
pub(super) async fn poll(
    client: &Client,
    router: &RouterConfig,
) -> Result<(Polled, usize), Failed> {
    tokio::time::timeout(POLL_CEILING, hosts(client, router))
        .await
        .map_err(|_| Failed::in_entries("TR-064 host poll timed out".to_owned()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Polls a fake box that reports `count` hosts and answers entry `i` with `entry(i)`.
    async fn poll_fake(count: usize, entry: fn(usize) -> (u16, String)) -> Result<Polled, String> {
        poll_fake_with(advertised, count, entry)
            .await
            .map(|(polled, _)| polled)
            .map_err(|f| f.message)
    }

    /// What the fake box sends for `body`: its bytes, with each `%FF%` as the byte 0xFF (which is
    /// never UTF-8).
    fn wire(body: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len());
        for (i, part) in body.split("%FF%").enumerate() {
            if i > 0 {
                out.push(0xFF);
            }
            out.extend_from_slice(part.as_bytes());
        }
        out
    }

    /// The fake box's description: the Hosts service at `/hosts`.
    fn advertised() -> (u16, String) {
        (
            200,
            format!(
                "<root><device><serviceList><service><serviceType>{HOSTS}</serviceType><controlURL>/hosts</controlURL></service></serviceList></device></root>"
            ),
        )
    }

    /// [`poll_fake`], with the description `description` gives.
    async fn poll_fake_with(
        description: fn() -> (u16, String),
        count: usize,
        entry: fn(usize) -> (u16, String),
    ) -> Result<(Polled, usize), Failed> {
        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            routing::{get, post},
        };
        use std::sync::Arc;
        use wayline_filter::fetch::SystemResolver;

        let app = Router::new()
            .route("/tr64desc.xml", get(move || async move {
                let (status, body) = description();
                (StatusCode::from_u16(status).unwrap(), body)
            }))
            .route("/hosts", post(move |headers: HeaderMap, body: String| async move {
                let action = headers["soapaction"].to_str().unwrap();
                let envelope = |name: &str, output: &str| {
                    format!("<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:{name}Response xmlns:u=\"{HOSTS}\">{output}</u:{name}Response></s:Body></s:Envelope>")
                };
                if action == format!("\"{HOSTS}#GetHostNumberOfEntries\"") {
                    let output = format!("<NewHostNumberOfEntries>{count}</NewHostNumberOfEntries>");
                    return (StatusCode::OK, wire(&envelope("GetHostNumberOfEntries", &output)));
                }
                assert_eq!(action, format!("\"{HOSTS}#GetGenericHostEntry\""));
                let index = body.split("<NewIndex>").nth(1).and_then(|s| s.split('<').next());
                let (status, output) = entry(index.unwrap().parse().unwrap());
                let body = if status == 200 {
                    envelope("GetGenericHostEntry", &output)
                } else {
                    format!("<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><s:Fault><detail><UPnPError xmlns=\"urn:dslforum-org:control-1-0\"><errorCode>{output}</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>")
                };
                (StatusCode::from_u16(status).unwrap(), wire(&body))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let router: RouterConfig = serde_json::from_value(serde_json::json!({
            "name": "site-a",
            "type": "fritzbox",
            "url": format!("http://{}", listener.local_addr().unwrap()),
            "client_subnets": ["192.168.40.0/24"]
        }))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::new(Arc::new(SystemResolver), &[]).unwrap();
        let result = poll(&client, &router).await;
        server.abort();
        result
    }

    fn tablet(_: usize) -> (u16, String) {
        (200, "<NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewHostName>Tablet</NewHostName><NewMACAddress>02:AA:BB:CC:DD:EE</NewMACAddress>".into())
    }

    #[tokio::test]
    async fn flt_006_fritzbox_polls_the_advertised_hosts_service() {
        let result = poll_fake(1, tablet).await.unwrap();
        assert_eq!(
            result.now,
            [(
                "02:aa:bb:cc:dd:ee".into(),
                Ipv4Addr::new(192, 168, 40, 2),
                Some("Tablet".into())
            )]
        );
    }

    #[tokio::test]
    async fn flt_006_fritzbox_ends_the_list_at_a_713_fault_and_fails_on_others() {
        let shrunk = |i| {
            if i < 2 {
                tablet(i)
            } else {
                (500, "713".into())
            }
        };
        assert_eq!(poll_fake(5, shrunk).await.unwrap().now.len(), 2);
        let broken = |i| {
            if i < 2 {
                tablet(i)
            } else {
                (500, "501".into())
            }
        };
        assert!(poll_fake(5, broken).await.is_err());
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a box that claims more than [`MAX_HOSTS`] hosts fails the
    /// read before any entry is asked for (the fake counts the entry requests it answers).
    #[tokio::test]
    async fn flt_006_fritzbox_over_the_host_cap_fails_closed() {
        static READ: AtomicUsize = AtomicUsize::new(0);
        fn counted(i: usize) -> (u16, String) {
            READ.fetch_add(1, Ordering::SeqCst);
            tablet(i)
        }
        let err = poll_fake(MAX_HOSTS + 1, counted).await.unwrap_err();
        assert_eq!(READ.load(Ordering::SeqCst), 0, "no entry is read: {err}");
        assert!(err.contains("host count"), "{err}");
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — an error names the step of the read it comes from (the
    /// description, the count, or entry N), never what the box answered.
    #[tokio::test]
    async fn flt_006_fritzbox_errors_name_the_step() {
        fn missing() -> (u16, String) {
            (404, "no description here".into())
        }
        let err = poll_fake_with(missing, 1, tablet)
            .await
            .unwrap_err()
            .message;
        assert!(err.starts_with("tr64desc.xml: TR-064 HTTP 404"), "{err}");
        assert!(!err.contains("no description here"), "{err}");
        let err = poll_fake(MAX_HOSTS + 1, tablet).await.unwrap_err();
        assert!(
            err.starts_with("GetHostNumberOfEntries: invalid TR-064 host count"),
            "{err}"
        );
        let err = poll_fake(3, fault_on_1).await.unwrap_err();
        assert!(
            err.starts_with("GetGenericHostEntry 1: TR-064 HTTP 500"),
            "{err}"
        );
        assert!(!err.contains("UPnPError") && !err.contains("501"), "{err}");
    }

    /// Entry 0 is the tablet; every later entry faults with `UPnP` error 501.
    fn fault_on_1(i: usize) -> (u16, String) {
        if i < 1 {
            tablet(i)
        } else {
            (500, "501".into())
        }
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a read that fails before the host entries (the description,
    /// the count) is told apart from one that fails in them (an entry, or the whole read's
    /// ceiling), which is asked again only after a backoff.
    #[tokio::test]
    async fn flt_006_fritzbox_tells_a_failure_in_the_entries_apart() {
        fn missing() -> (u16, String) {
            (404, String::new())
        }
        assert!(
            !poll_fake_with(missing, 1, tablet)
                .await
                .unwrap_err()
                .in_entries
        );
        assert!(
            !poll_fake_with(advertised, MAX_HOSTS + 1, tablet)
                .await
                .unwrap_err()
                .in_entries
        );
        assert!(
            poll_fake_with(advertised, 3, fault_on_1)
                .await
                .unwrap_err()
                .in_entries
        );
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a box with exactly [`MAX_HOSTS`] hosts is read in full.
    #[tokio::test]
    async fn flt_006_fritzbox_at_the_host_cap_is_read() {
        static READ: AtomicUsize = AtomicUsize::new(0);
        fn counted(i: usize) -> (u16, String) {
            READ.fetch_add(1, Ordering::SeqCst);
            tablet(i)
        }
        let polled = poll_fake(MAX_HOSTS, counted).await.unwrap();
        assert_eq!(polled.now.len(), MAX_HOSTS);
        assert_eq!(READ.load(Ordering::SeqCst), MAX_HOSTS);
    }

    #[test]
    fn flt_006_fritzbox_uses_only_active_hosts_in_the_configured_network() {
        let doc = xml("<rows>
            <row><NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewHostName>Tablet &amp; keyboard</NewHostName><NewMACAddress>02:AA:BB:CC:DD:EE</NewMACAddress></row>
            <row><NewIPAddress>192.168.40.3</NewIPAddress><NewActive>true</NewActive><NewHostName>Phone</NewHostName></row>
            <row><NewIPAddress>192.168.40.4</NewIPAddress><NewActive>0</NewActive></row>
            <row><NewIPAddress>192.168.50.2</NewIPAddress><NewActive>1</NewActive></row>
        </rows>").unwrap();
        let networks = [Cidr::parse("192.168.40.0/24").unwrap()];
        let rows: Vec<_> = doc
            .root_element()
            .children()
            .filter_map(|node| host(node, &networks))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "02:aa:bb:cc:dd:ee".into(),
                    Ipv4Addr::new(192, 168, 40, 2),
                    Some("Tablet & keyboard".into())
                ),
                (
                    String::new(),
                    Ipv4Addr::new(192, 168, 40, 3),
                    Some("Phone".into())
                ),
            ]
        );
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a document with more
    /// than [`NAMESPACES_MAX`] namespace declarations is refused before it is parsed.
    #[test]
    fn flt_006_fritzbox_refuses_a_document_with_many_namespace_declarations() {
        use std::fmt::Write as _;
        let nested = |n: usize| {
            let mut doc = String::new();
            for i in 0..n {
                let _ = write!(doc, "<p{i}:e xmlns:p{i}=\"urn:example:{i}\">");
            }
            for i in (0..n).rev() {
                let _ = write!(doc, "</p{i}:e>");
            }
            doc
        };
        assert!(xml(&nested(NAMESPACES_MAX)).is_ok());
        let err = xml(&nested(NAMESPACES_MAX + 1)).unwrap_err();
        assert!(err.contains("namespace declarations"), "{err}");
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a document with more than
    /// [`ATTRIBUTES_MAX`] attributes is refused before it is parsed.
    #[test]
    fn flt_006_fritzbox_refuses_a_document_with_many_attributes() {
        use std::fmt::Write as _;
        let element = |n: usize| {
            let mut doc = String::from("<r");
            for i in 0..n {
                let _ = write!(doc, " a{i}=\"\"");
            }
            doc + "/>"
        };
        assert!(xml(&element(ATTRIBUTES_MAX)).is_ok());
        let err = xml(&element(ATTRIBUTES_MAX + 1)).unwrap_err();
        assert!(err.contains("attributes"), "{err}");
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a document of more than
    /// [`NODES_MAX`] nodes is refused.
    #[test]
    fn flt_006_fritzbox_refuses_a_document_over_the_node_limit() {
        let doc = |n: usize| format!("<r>{}</r>", "<a/>".repeat(n));
        assert!(xml(&doc(1_000)).is_ok());
        let err = xml(&doc(usize::try_from(NODES_MAX).unwrap())).unwrap_err();
        assert!(err.contains("XML nodes"), "{err}");
    }

    /// An entry answer over [`ANSWER_MAX`] bytes.
    fn padded(_: usize) -> (u16, String) {
        let pad = "x".repeat(usize::try_from(ANSWER_MAX).unwrap());
        (
            200,
            format!(
                "<NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewX>{pad}</NewX>"
            ),
        )
    }

    /// Entry 0 is over [`ANSWER_MAX`] bytes; the others are the tablet.
    fn padded_first(i: usize) -> (u16, String) {
        if i == 0 { padded(i) } else { tablet(i) }
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a SOAP answer over
    /// [`ANSWER_MAX`] bytes is refused (a host entry's leaves out only that entry), and a
    /// description over [`DESCRIPTION_MAX`] fails the read.
    #[tokio::test]
    async fn flt_006_fritzbox_refuses_an_answer_over_16_kib() {
        fn huge() -> (u16, String) {
            let (status, body) = advertised();
            let pad = " ".repeat(usize::try_from(DESCRIPTION_MAX).unwrap());
            (status, body + &pad)
        }
        let (polled, left_out) = poll_fake_with(advertised, 2, padded_first).await.unwrap();
        assert_eq!((polled.now.len(), left_out), (1, 1));
        let err = poll_fake_with(huge, 1, tablet).await.unwrap_err().message;
        assert!(
            err.starts_with("tr64desc.xml: ")
                && err.contains(&format!(
                    "over the size limits: more than {DESCRIPTION_MAX} bytes"
                )),
            "{err}"
        );
    }

    /// Entry 1 is over the size limits by its host name: 40 `xmlns`.
    fn named_xmlns(i: usize) -> (u16, String) {
        named(i, &"xmlns".repeat(40))
    }

    /// Entry 1 is over the size limits by its host name: 300 `=`.
    fn named_equals(i: usize) -> (u16, String) {
        named(i, &"=".repeat(300))
    }

    /// Entry `i` at 192.168.40.(10 + i), entry 1 named `name`, the others by their index.
    fn named(i: usize, name: &str) -> (u16, String) {
        let name = if i == 1 {
            name.to_owned()
        } else {
            format!("host-{i}")
        };
        (
            200,
            format!(
                "<NewIPAddress>192.168.40.{}</NewIPAddress><NewActive>1</NewActive><NewHostName>{name}</NewHostName><NewMACAddress>02:00:00:00:00:{i:02x}</NewMACAddress>",
                10 + i
            ),
        )
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a host entry over the size limits leaves out only that entry:
    /// the read succeeds with every other host, and says how many were left out.
    #[tokio::test]
    async fn flt_006_fritzbox_a_host_entry_over_the_limits_leaves_out_only_its_row() {
        let entries: [fn(usize) -> (u16, String); 2] = [named_xmlns, named_equals];
        for entry in entries {
            let (polled, left_out) = poll_fake_with(advertised, 3, entry).await.unwrap();
            let names: Vec<_> = polled.now.iter().map(|d| d.2.clone()).collect();
            assert_eq!(
                names,
                [Some("host-0".to_owned()), Some("host-2".to_owned())],
                "{polled:?}"
            );
            assert_eq!(left_out, 1);
        }
    }

    /// Every entry is inactive: read, with no row.
    fn inactive(_: usize) -> (u16, String) {
        (
            200,
            "<NewIPAddress>192.168.40.2</NewIPAddress><NewActive>0</NewActive>".into(),
        )
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a read that leaves out every entry it asked for fails (in the
    /// entries), so the box keeps its last list and the backoff applies; a box that reports no hosts,
    /// or whose entries give no row (inactive), still reads as an empty list.
    #[tokio::test]
    async fn flt_006_fritzbox_a_read_that_leaves_out_every_entry_fails() {
        let failed = poll_fake_with(advertised, 2, padded).await.unwrap_err();
        assert!(failed.in_entries, "{failed:?}");
        assert!(
            failed.message.contains("no usable host entries"),
            "{failed:?}"
        );
        let (polled, left_out) = poll_fake_with(advertised, 0, padded).await.unwrap();
        assert_eq!((polled.now.len(), left_out), (0, 0));
        let (polled, left_out) = poll_fake_with(advertised, 2, inactive).await.unwrap();
        assert_eq!((polled.now.len(), left_out), (0, 0));
    }

    /// Entry 1's host name holds a raw control character, which XML doesn't allow.
    fn named_control(i: usize) -> (u16, String) {
        named(i, "Tablet\u{1}")
    }

    /// Entry 1's host name holds a byte that is never UTF-8 (the fake sends `%FF%` as 0xFF).
    fn named_not_utf8(i: usize) -> (u16, String) {
        named(i, "Tablet%FF%")
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a host entry whose answer can't be read (not XML, or not
    /// UTF-8) leaves out only that entry, as one over the size limits does: the read succeeds with
    /// every other host, and says how many were left out.
    #[tokio::test]
    async fn flt_006_fritzbox_an_unreadable_host_entry_leaves_out_only_its_row() {
        let entries: [fn(usize) -> (u16, String); 2] = [named_control, named_not_utf8];
        for entry in entries {
            let (polled, left_out) = poll_fake_with(advertised, 3, entry).await.unwrap();
            let names: Vec<_> = polled.now.iter().map(|d| d.2.clone()).collect();
            assert_eq!(
                names,
                [Some("host-0".to_owned()), Some("host-2".to_owned())],
                "{polled:?}"
            );
            assert_eq!(left_out, 1);
        }
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — size limits on host names: a name of up to 253 bytes is kept,
    /// a longer one (bytes, not characters) is not, and the row stays with its address and MAC; a
    /// MAC field longer than [`MAC_MAX`] bytes is kept as no MAC.
    #[test]
    fn flt_006_fritzbox_host_name_is_bounded() {
        let networks = [Cidr::parse("192.168.40.0/24").unwrap()];
        let one = |name: &str, mac: &str| {
            let body = format!(
                "<row><NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewHostName>{name}</NewHostName><NewMACAddress>{mac}</NewMACAddress></row>"
            );
            let doc = xml(&body).unwrap();
            host(doc.root_element(), &networks).unwrap()
        };
        let mac = "02:AA:BB:CC:DD:EE";
        let longest = "a".repeat(HOST_NAME_MAX);
        assert_eq!(one(&longest, mac).2.as_deref(), Some(longest.as_str()));
        let row = one(&"a".repeat(HOST_NAME_MAX + 1), mac);
        assert_eq!(
            row,
            (
                "02:aa:bb:cc:dd:ee".into(),
                Ipv4Addr::new(192, 168, 40, 2),
                None
            )
        );
        // 127 two-byte characters are 254 bytes.
        assert_eq!(one(&"\u{e9}".repeat(127), mac).2, None);
        assert_eq!(one("Tablet", &"0".repeat(MAC_MAX)).0.len(), MAC_MAX);
        let row = one("Tablet", &"0".repeat(MAC_MAX + 1));
        assert_eq!((row.0.as_str(), row.2.as_deref()), ("", Some("Tablet")));
    }
}
