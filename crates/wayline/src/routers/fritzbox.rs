//! REQ: T8.2, API-010, FLT-006 — FRITZ!Box TR-064 Hosts on a configured private route.
//! Without a sign-in (the box's "allow access for applications"), one request a host; with a
//! user and its password (ADR-208), HTTP Digest and the whole list in one file.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::Duration;

use md5::Digest as _;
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
/// REQ: T8.2, FLT-006 (ADR-208) — the signed-in host list is every host in one document: its most
/// bytes, attributes and nodes, for [`MAX_HOSTS`] rows (namespace declarations: as for any
/// document). One row has [`ANSWER_MAX`] bytes at most, like the entry it stands for.
const LIST_MAX: usize = 4 << 20;
const LIST_ATTRIBUTES_MAX: usize = 8 * MAX_HOSTS;
const LIST_NODES_MAX: u32 = 128 * 1_024;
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
/// REQ: T8.2, FLT-006 (ADR-208) — the time the signed-in host list file has, its request and its
/// body: up to [`LIST_MAX`] bytes over a slow VPN need more than one SOAP answer's
/// [`REQUEST_TIMEOUT`]. [`POLL_CEILING`] still bounds the whole read.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// ponytail: a ceiling on the whole read, so a crawling box can't hold up the other routers;
/// a box that reaches it without a sign-in is read faster with one (the whole list at once).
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

/// One host: a `GetGenericHostEntry` answer (`prefix` `New`) or a row of the host list (no
/// prefix). Only active hosts in `networks`.
fn host(row: Node<'_, '_>, prefix: &str, networks: &[Cidr]) -> Option<Device> {
    let get = |name: &str| field(row, &format!("{prefix}{name}"));
    if !matches!(get("Active"), Some("1" | "true")) {
        return None;
    }
    let ip: Ipv4Addr = get("IPAddress")?.parse().ok()?;
    if !networks.iter().any(|net| net.contains(ip.into())) {
        return None;
    }
    let mac = mac_text(get("MACAddress").unwrap_or_default());
    let name = get("HostName").and_then(host_name);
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

/// One exchange within [`REQUEST_TIMEOUT`], of at most `max` bytes.
async fn exchange(
    client: &Client,
    request: http::Request<Vec<u8>>,
    max: u64,
) -> Result<http::Response<Vec<u8>>, String> {
    tokio::time::timeout(REQUEST_TIMEOUT, client.request(request, max))
        .await
        .map_err(|_| "TR-064 request timed out")?
        .map_err(|e| {
            // The fetch client's words for a body over `max`, which it stops reading.
            if e.message.starts_with("response larger than") {
                format!("TR-064 answer {OVER_LIMITS}: more than {max} bytes")
            } else {
                e.message
            }
        })
}

/// The status and the body (a SOAP fault comes as HTTP 500 with a body).
fn text(response: http::Response<Vec<u8>>) -> Result<(http::StatusCode, String), String> {
    let status = response.status();
    let body = String::from_utf8(response.into_body())
        .map_err(|_| format!("TR-064 answer {UNREADABLE}: not UTF-8"))?;
    Ok((status, body))
}

async fn request(
    client: &Client,
    request: http::Request<Vec<u8>>,
    max: u64,
) -> Result<(http::StatusCode, String), String> {
    text(exchange(client, request, max).await?)
}

/// A user and its password.
type Login = (String, String);

/// The parameters of a `WWW-Authenticate: Digest` challenge (names lower-cased), or `None`
/// for another scheme.
fn challenge(header: &str) -> Option<HashMap<String, String>> {
    let (scheme, mut rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("digest") {
        return None;
    }
    let mut params = HashMap::new();
    loop {
        rest = rest.trim_start_matches([' ', ',']);
        let Some((name, after)) = rest.split_once('=') else {
            break;
        };
        let (value, after) = if let Some(quoted) = after.strip_prefix('"') {
            // A quoted string: `\` escapes the next character.
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let mut end = None;
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next().map(|(_, c)| c)),
                    '"' => {
                        end = Some(i + 1);
                        break;
                    }
                    c => value.push(c),
                }
            }
            (value, &quoted[end?..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_owned(), &after[end..])
        };
        params.insert(name.trim().to_ascii_lowercase(), value);
        rest = after;
    }
    Some(params)
}

/// The FRITZ!Box answers HTTP Digest with MD5 only (AVM, "TR-064 - First Steps", the
/// authentication chapter; RFC 7616 §3.2 and §3.4.1 to §3.4.2 keep MD5 for compatibility). The
/// password isn't stored as this hash: it only answers the box's challenge. `CodeQL`
/// `rust/weak-sensitive-data-hashing` can't be satisfied here, and its alert is dismissed.
fn md5_hex(input: &str) -> String {
    md5::Md5::digest(input.as_bytes())
        .iter()
        .fold(String::new(), |mut hex, b| {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
            hex
        })
}

/// A quoted-string's content (RFC 7616 §3.4).
fn quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The `Authorization` answering `challenge` for `method` `uri` (RFC 7616, MD5: the one
/// algorithm FRITZ!OS offers; `qop=auth` when the box offers it, else RFC 2069's form).
/// RFC 2069's form has no client nonce, so only the box's nonce varies the answer; it is what the
/// protocol has for a box that offers no `qop=auth` (FRITZ!OS offers it), and either form can be
/// guessed offline from a captured exchange, which is why the API takes a password only over
/// `https://` (ADR-208).
fn authorization(
    (user, password): &Login,
    method: &str,
    uri: &str,
    challenge: &HashMap<String, String>,
    cnonce: &str,
) -> Result<String, String> {
    let get = |name: &str| challenge.get(name).map(String::as_str);
    if !get("algorithm").is_none_or(|a| a.eq_ignore_ascii_case("md5")) {
        return Err("TR-064 asks for a digest algorithm other than MD5".into());
    }
    let (Some(realm), Some(nonce)) = (get("realm"), get("nonce")) else {
        return Err("TR-064 sent a Digest challenge without realm or nonce".into());
    };
    let ha1 = md5_hex(&format!("{user}:{realm}:{password}"));
    let ha2 = md5_hex(&format!("{method}:{uri}"));
    let auth = get("qop").is_some_and(|q| q.split(',').any(|q| q.trim() == "auth"));
    let (qop, response) = if auth {
        (
            format!(", qop=auth, nc=00000001, cnonce=\"{cnonce}\""),
            md5_hex(&format!("{ha1}:{nonce}:00000001:{cnonce}:auth:{ha2}")),
        )
    } else {
        (String::new(), md5_hex(&format!("{ha1}:{nonce}:{ha2}")))
    };
    let opaque = get("opaque")
        .map(|o| format!(", opaque=\"{}\"", quoted(o)))
        .unwrap_or_default();
    Ok(format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", algorithm=MD5{qop}, response=\"{response}\"{opaque}",
        quoted(user),
        quoted(realm),
        quoted(nonce),
        quoted(uri)
    ))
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
/// `attributes_max` attributes (every one is written with `=`, so an `=` elsewhere only counts
/// against the document).
fn within_limits(body: &str, attributes_max: usize) -> Result<(), String> {
    if body.match_indices("xmlns").nth(NAMESPACES_MAX).is_some() {
        return Err(format!(
            "TR-064 answer {OVER_LIMITS}: more than {NAMESPACES_MAX} namespace declarations"
        ));
    }
    if body
        .bytes()
        .filter(|b| *b == b'=')
        .nth(attributes_max)
        .is_some()
    {
        return Err(format!(
            "TR-064 answer {OVER_LIMITS}: more than {attributes_max} attributes"
        ));
    }
    Ok(())
}

/// REQ: T8.2, FLT-006 (ADR-207) — a document of the box, parsed within the size limits: those
/// [`within_limits`] counts first, and at most [`NODES_MAX`] nodes. DTDs are refused (the
/// parser's default).
fn xml(body: &str) -> Result<Document<'_>, String> {
    parse(body, ATTRIBUTES_MAX, NODES_MAX)
}

/// [`xml`] for the signed-in host list, which holds every host.
fn list_xml(body: &str) -> Result<Document<'_>, String> {
    parse(body, LIST_ATTRIBUTES_MAX, LIST_NODES_MAX)
}

fn parse(body: &str, attributes_max: usize, nodes_max: u32) -> Result<Document<'_>, String> {
    within_limits(body, attributes_max)?;
    let options = ParsingOptions {
        nodes_limit: nodes_max,
        ..ParsingOptions::default()
    };
    Document::parse_with_options(body, options).map_err(|e| {
        if matches!(e, roxmltree::Error::NodesLimitReached) {
            format!("TR-064 answer {OVER_LIMITS}: more than {nodes_max} XML nodes")
        } else {
            format!("TR-064 answer {UNREADABLE}: invalid XML")
        }
    })
}

/// REQ: T8.2, FLT-006 (ADR-208) — the error of a sign-in the box refused: HTTP 401 again after the
/// Digest answer (a wrong username or password). Like every failure after the Digest answer, it
/// backs off ([`Failed::after_sign_in`]), so a wrong password isn't sent every 15 s from every full
/// member.
const SIGN_IN_REFUSED: &str = "TR-064 HTTP 401: the box refused the username and password";

/// The SOAP request of the Hosts action `name` at `base` `path`, with `auth` as its
/// `Authorization` when signed in.
fn soap(
    (base, path): (&str, &str),
    name: &str,
    args: &str,
    auth: Option<&str>,
) -> Result<http::Request<Vec<u8>>, String> {
    let body = format!(
        "<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:{name} xmlns:u=\"{HOSTS}\">{args}</u:{name}></s:Body></s:Envelope>"
    );
    let mut req = http::Request::post(format!("{base}{path}"))
        .header("content-type", "text/xml; charset=utf-8")
        .header("soapaction", format!("\"{HOSTS}#{name}\""));
    if let Some(auth) = auth {
        req = req.header(http::header::AUTHORIZATION, auth);
    }
    req.body(body.into_bytes())
        .map_err(|_| "invalid TR-064 request".to_owned())
}

/// A Hosts action at `base` `path`, without a sign-in.
async fn action(
    client: &Client,
    control: (&str, &str),
    name: &str,
    args: &str,
) -> Result<(http::StatusCode, String), String> {
    request(client, soap(control, name, args, None)?, ANSWER_MAX).await
}

/// The first try of a signed-in action: answered without a sign-in, or challenged (HTTP 401
/// with HTTP Digest), with the request that answers the challenge.
enum First {
    Answered(http::Response<Vec<u8>>),
    Challenged(http::Request<Vec<u8>>),
}

/// The first try of a signed-in action, before any credentials are sent.
async fn first_try(
    client: &Client,
    control: (&str, &str),
    name: &str,
    login: &Login,
) -> Result<First, String> {
    let first = exchange(client, soap(control, name, "", None)?, ANSWER_MAX).await?;
    if first.status() != http::StatusCode::UNAUTHORIZED {
        return Ok(First::Answered(first));
    }
    let digest = first
        .headers()
        .get_all(http::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(challenge)
        .ok_or("TR-064 asks for a sign-in other than HTTP Digest")?;
    let cnonce =
        crate::router_secrets::random_hex().ok_or("no random source for TR-064 sign-in")?;
    let auth = authorization(login, "POST", control.1, &digest, &cnonce)?;
    Ok(First::Challenged(soap(control, name, "", Some(&auth))?))
}

/// REQ: T8.2, FLT-006 (ADR-208) — a Hosts action signed in: sent once without credentials, and a
/// `401` Digest challenge answered. What it answered, or what went wrong, and whether the box was
/// sent the credentials (the Digest answer) by then: from that point any failure of the read backs
/// off ([`Failed::after_sign_in`]), so a wrong password, a user without the right or a box that
/// stops answering isn't signed in to every 15 s.
async fn signed_in(
    client: &Client,
    control: (&str, &str),
    name: &str,
    login: &Login,
) -> (Result<(http::StatusCode, String), String>, bool) {
    let signed = match first_try(client, control, name, login).await {
        Err(e) => return (Err(e), false),
        Ok(First::Answered(first)) => return (text(first), false),
        Ok(First::Challenged(signed)) => signed,
    };
    let answer = request(client, signed, ANSWER_MAX)
        .await
        .and_then(|answer| {
            if answer.0 == http::StatusCode::UNAUTHORIZED {
                Err(SIGN_IN_REFUSED.to_owned())
            } else {
                Ok(answer)
            }
        });
    (answer, true)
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

/// REQ: T8.2, FLT-006 (ADR-208) — the host list file, at most [`LIST_MAX`] bytes within
/// [`LIST_TIMEOUT`]. The box sends
/// it with `Connection: close` and no length, and over TLS closes without `close_notify`, which
/// reads as an error after the last byte (a cut the TLS layer can't rule out). So a body that ends
/// in an error counts only if it is a whole XML document: one cut short doesn't parse. Bytes that
/// aren't UTF-8 become U+FFFD, and the flag says there were some.
async fn list_body(client: &Client, req: http::Request<Vec<u8>>) -> Result<(String, bool), String> {
    let read = async {
        let (head, mut body) = client.request_stream(req).await.map_err(|e| e.message)?;
        if !head.status.is_success() {
            return Err(format!("TR-064 HTTP {}", head.status));
        }
        let mut data = Vec::new();
        let mut cut = None;
        while let Some(chunk) = body.next_chunk().await {
            match chunk {
                Ok(chunk) if data.len() + chunk.len() > LIST_MAX => {
                    return Err(format!(
                        "TR-064 answer {OVER_LIMITS}: more than {LIST_MAX} bytes"
                    ));
                }
                Ok(chunk) => data.extend_from_slice(&chunk),
                Err(e) => {
                    cut = Some(e.message);
                    break;
                }
            }
        }
        let (list, lossy) = match String::from_utf8(data) {
            Ok(list) => (list, false),
            Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
        };
        match cut {
            Some(e) if list_xml(&list).is_err() => {
                Err(format!("TR-064 host list ended early: {e}"))
            }
            _ => Ok((list, lossy)),
        }
    };
    tokio::time::timeout(LIST_TIMEOUT, read)
        .await
        .map_err(|_| {
            format!(
                "TR-064 host list not read within {} s",
                LIST_TIMEOUT.as_secs()
            )
        })?
}

/// REQ: T8.2, FLT-006 (ADR-208) — signed in: the path of the whole host list, from
/// `X_AVM-DE_GetHostListPath`. It is local and carries a session ID. A failure once the box was
/// sent the credentials backs off ([`Failed::after_sign_in`]); one before them (no answer to the
/// first request, no Digest challenge, an algorithm other than MD5) counts as before the entries.
async fn host_list_path(
    client: &Client,
    control: (&str, &str),
    login: &Login,
) -> Result<String, Failed> {
    let (answer, sent) = signed_in(client, control, "X_AVM-DE_GetHostListPath", login).await;
    let path = answer.and_then(|answer| {
        let answer = ok(answer)?;
        let doc = xml(&answer)?;
        field(
            response(&doc, "X_AVM-DE_GetHostListPathResponse")?,
            "NewX_AVM-DE_HostListPath",
        )
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
        .map(str::to_owned)
        .ok_or_else(|| "FRITZ!Box did not return a local host list path".to_owned())
    });
    path.map_err(|e| {
        let e = step("X_AVM-DE_GetHostListPath")(e);
        if sent {
            Failed::after_sign_in(e)
        } else {
            Failed::before(e)
        }
    })
}

/// REQ: T8.2, FLT-006 (ADR-208, ADR-207) — the hosts of the list at `url` (it needs no sign-in)
/// and how many rows were left out: over [`ANSWER_MAX`] bytes, or not UTF-8. As with entries read
/// one at a time, a list that leaves out every row fails.
async fn host_list(
    client: &Client,
    url: &str,
    networks: &[Cidr],
) -> Result<(Polled, usize), String> {
    let req = http::Request::get(url)
        .body(Vec::new())
        .map_err(|_| "invalid TR-064 host list path")?;
    let (list, lossy) = list_body(client, req).await?;
    let doc = list_xml(&list)?;
    // REQ: T8.2, FLT-006 (ADR-208) — XML that isn't a host list (an error document, a page) fails
    // the read, so the box keeps its last list, rather than an empty list replacing it. A root
    // named `List` (AVM's name) is a host list, an empty one a box with no hosts; so is a root
    // named otherwise whose `Item` rows carry an address, should a box name it differently.
    let root = doc.root_element();
    let rows_with_addresses = || {
        root.children()
            .filter(|node| node.has_tag_name("Item"))
            .any(|row| {
                row.children()
                    .any(|f| f.has_tag_name("IPAddress") || f.has_tag_name("MACAddress"))
            })
    };
    if !root.has_tag_name("List") && !rows_with_addresses() {
        return Err("TR-064 answer is not a host list".into());
    }
    let rows: Vec<_> = doc
        .root_element()
        .children()
        .filter(|node| node.has_tag_name("Item"))
        .collect();
    if rows.len() > MAX_HOSTS {
        return Err("invalid TR-064 host count".into());
    }
    let (kept, left_out): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| {
        let raw = &list[row.range()];
        raw.len() as u64 <= ANSWER_MAX && !(lossy && raw.contains('\u{fffd}'))
    });
    if kept.is_empty() && !left_out.is_empty() {
        return Err(format!(
            "no usable host entries (all {} left out: over the size limits, or can't be read)",
            left_out.len()
        ));
    }
    let seen = kept
        .into_iter()
        .filter_map(|row| host(row, "", networks))
        .collect();
    Ok((Polled::now(seen), left_out.len()))
}

/// REQ: T8.2, FLT-006 (ADR-207) — a read that failed: what went wrong, and whether it failed in
/// the host entries (a full read, so it is asked again only after a backoff; signed in, the host
/// list, or anything after the box was sent the credentials, ADR-208) or before them (the
/// description, the count, or the signed-in list path before the credentials went out: a request
/// or two, asked again at the routers' quick pace). A MikroTik router's read fails in the same
/// three ways (ADR-224, `routers::mikrotik_answer`).
#[derive(Debug)]
pub(super) struct Failed {
    pub(super) message: String,
    pub(super) in_entries: bool,
    /// REQ: T8.2, FLT-006 (ADR-208) — it failed after the box was sent the credentials (the
    /// Digest answer), before the host list: its backoff isn't cut to the box's own interval.
    pub(super) sign_in: bool,
}

impl Failed {
    pub(super) fn before(message: String) -> Self {
        Self {
            message,
            in_entries: false,
            sign_in: false,
        }
    }

    pub(super) fn in_entries(message: String) -> Self {
        Self {
            message,
            in_entries: true,
            sign_in: false,
        }
    }

    /// REQ: T8.2, FLT-006 (ADR-208) — a read that failed after the box was sent the credentials.
    pub(super) fn after_sign_in(message: String) -> Self {
        Self {
            message,
            in_entries: true,
            sign_in: true,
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
    // REQ: T8.2 (ADR-208) — a user and its password, or neither (the validation pairs them).
    let login: Option<Login> = match router.username.as_deref() {
        Some(user) => Some((
            user.to_owned(),
            super::secret(router.password_file.as_ref())
                .and_then(|p| p.ok_or_else(|| "set password_file".into()))
                .map_err(Failed::before)?,
        )),
        None => None,
    };
    let base = router.url.trim_end_matches('/');
    let path = async {
        let desc = http::Request::get(format!("{base}/tr64desc.xml"))
            .body(Vec::new())
            .map_err(|_| "invalid FRITZ!Box URL")?;
        let desc = ok(request(client, desc, DESCRIPTION_MAX).await?)?;
        let doc = xml(&desc)?;
        Ok::<_, String>(control_path(&doc)?.to_owned())
    }
    .await
    .map_err(step("tr64desc.xml"))
    .map_err(Failed::before)?;
    let control = (base, path.as_str());
    if let Some(login) = &login {
        // REQ: T8.2, FLT-006 (ADR-208) — any failure after the sign-in backs off.
        let list = host_list_path(client, control, login).await?;
        return host_list(client, &format!("{base}{list}"), &networks)
            .await
            .map_err(step("host list"))
            .map_err(Failed::in_entries);
    }
    let count = async {
        let count = ok(action(client, control, "GetHostNumberOfEntries", "").await?)?;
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
            let answer = action(client, control, "GetGenericHostEntry", &args).await?;
            within_limits(&answer.1, ATTRIBUTES_MAX)?;
            if past_the_end(&answer) {
                return Ok(None);
            }
            let body = ok(answer)?;
            let doc = xml(&body)?;
            Ok::<_, String>(Some(host(
                response(&doc, "GetGenericHostEntryResponse")?,
                "New",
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
/// (`tr64desc.xml`, `GetHostNumberOfEntries`, `GetGenericHostEntry <index>`; signed in,
/// `X_AVM-DE_GetHostListPath` and `host list`), as the other routers'
/// errors name the URL. It says what went wrong, never what the box answered.
fn step(name: impl std::fmt::Display) -> impl FnOnce(String) -> String {
    move |e| format!("{name}: {e}")
}

/// One read of the box, within [`POLL_CEILING`]: its hosts, and how many host entries were left
/// out (over the size limits). The description, the count and each SOAP request have
/// [`REQUEST_TIMEOUT`] each, and the signed-in list file [`LIST_TIMEOUT`], so a read that reaches
/// the ceiling is in the host entries.
pub(super) async fn poll(
    client: &Client,
    router: &RouterConfig,
) -> Result<(Polled, usize), Failed> {
    tokio::time::timeout(POLL_CEILING, hosts(client, router))
        .await
        .map_err(|_| Failed::in_entries("TR-064 host poll timed out".to_owned()))?
}

#[cfg(test)]
#[path = "fritzbox_tests.rs"]
mod tests;
