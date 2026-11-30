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

/// A Hosts action at `base` `path`; with a `login`, signed in when the box asks (HTTP 401).
async fn action(
    client: &Client,
    (base, path): (&str, &str),
    name: &str,
    args: &str,
    login: Option<&Login>,
) -> Result<(http::StatusCode, String), String> {
    let body = format!(
        "<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:{name} xmlns:u=\"{HOSTS}\">{args}</u:{name}></s:Body></s:Envelope>"
    );
    let build = |auth: Option<&str>| {
        let mut req = http::Request::post(format!("{base}{path}"))
            .header("content-type", "text/xml; charset=utf-8")
            .header("soapaction", format!("\"{HOSTS}#{name}\""));
        if let Some(auth) = auth {
            req = req.header(http::header::AUTHORIZATION, auth);
        }
        req.body(body.clone().into_bytes())
            .map_err(|_| "invalid TR-064 request".to_owned())
    };
    let Some(login) = login else {
        return request(client, build(None)?, ANSWER_MAX).await;
    };
    let first = exchange(client, build(None)?, ANSWER_MAX).await?;
    if first.status() != http::StatusCode::UNAUTHORIZED {
        return text(first);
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
    let auth = authorization(login, "POST", path, &digest, &cnonce)?;
    let answer = request(client, build(Some(&auth))?, ANSWER_MAX).await?;
    if answer.0 == http::StatusCode::UNAUTHORIZED {
        return Err("TR-064 HTTP 401: the box refused the username and password".into());
    }
    Ok(answer)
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

/// REQ: T8.2, FLT-006 (ADR-208) — the host list file, at most [`LIST_MAX`] bytes. The box sends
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
    tokio::time::timeout(REQUEST_TIMEOUT, read)
        .await
        .map_err(|_| "TR-064 request timed out".to_owned())?
}

/// REQ: T8.2, FLT-006 (ADR-208) — signed in: the path of the whole host list, from
/// `X_AVM-DE_GetHostListPath`. It is local and carries a session ID.
async fn host_list_path(
    client: &Client,
    control: (&str, &str),
    login: &Login,
) -> Result<String, String> {
    let answer = action(client, control, "X_AVM-DE_GetHostListPath", "", Some(login)).await?;
    let answer = ok(answer)?;
    let doc = xml(&answer)?;
    field(
        response(&doc, "X_AVM-DE_GetHostListPathResponse")?,
        "NewX_AVM-DE_HostListPath",
    )
    .filter(|path| path.starts_with('/') && !path.starts_with("//"))
    .map(str::to_owned)
    .ok_or_else(|| "FRITZ!Box did not return a local host list path".into())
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
/// list) or before them (the description, the count or the signed-in list path: a request or two,
/// asked again at the routers' quick pace).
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
        let list = host_list_path(client, control, login)
            .await
            .map_err(step("X_AVM-DE_GetHostListPath"))
            .map_err(Failed::before)?;
        return host_list(client, &format!("{base}{list}"), &networks)
            .await
            .map_err(step("host list"))
            .map_err(Failed::in_entries);
    }
    let count = async {
        let count = ok(action(client, control, "GetHostNumberOfEntries", "", None).await?)?;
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
            let answer = action(client, control, "GetGenericHostEntry", &args, None).await?;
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
/// out (over the size limits). The description, the count and each signed-in request have
/// [`REQUEST_TIMEOUT`] each, so a read that reaches the ceiling is in the host entries.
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

    /// RFC 2617 §3.5's example, and RFC 2069's form when the box offers no `qop`.
    #[test]
    fn t8_2_fritzbox_digest_answers_the_challenge() {
        let login = ("Mufasa".to_owned(), "Circle Of Life".to_owned());
        let digest = challenge(
            "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
        )
        .unwrap();
        let header = authorization(&login, "GET", "/dir/index.html", &digest, "0a4f113b").unwrap();
        assert!(
            header.contains("response=\"6629fae49393a05397450978507c4ef1\""),
            "{header}"
        );
        assert!(
            header.contains("qop=auth, nc=00000001, cnonce=\"0a4f113b\""),
            "{header}"
        );
        assert!(
            header.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""),
            "{header}"
        );
        let plain = challenge("Digest realm=\"r\", nonce=\"n\", algorithm=MD5").unwrap();
        let header = authorization(&login, "POST", "/x", &plain, "c").unwrap();
        let ha1 = md5_hex("Mufasa:r:Circle Of Life");
        let expected = md5_hex(&format!("{ha1}:n:{}", md5_hex("POST:/x")));
        assert!(
            header.contains(&format!("response=\"{expected}\"")),
            "{header}"
        );
        assert!(!header.contains("qop"), "{header}");
        let sha = challenge("Digest realm=\"r\", nonce=\"n\", algorithm=SHA-256").unwrap();
        assert!(authorization(&login, "POST", "/x", &sha, "c").is_err());
        assert!(challenge("Basic realm=\"r\"").is_none());
        let escaped = challenge(r#"Digest realm="a \"b\", c", nonce=n"#).unwrap();
        assert_eq!(escaped["realm"], "a \"b\", c");
        assert_eq!(escaped["nonce"], "n");
    }

    /// A signed-in box: the Hosts action answers 401 with a Digest challenge until signed in
    /// with `secret`, then gives the host list's path, which needs no sign-in and answers `list`.
    async fn poll_signed_in(password: &str, list: Vec<u8>) -> Result<(Polled, usize), Failed> {
        use axum::{
            Router,
            extract::RawQuery,
            http::{HeaderMap, StatusCode, header},
            response::IntoResponse,
            routing::{get, post},
        };
        use std::sync::Arc;
        use wayline_filter::fetch::SystemResolver;

        let app = Router::new()
            .route("/tr64desc.xml", get(|| async {
                format!("<root><device><serviceList><service><serviceType>{HOSTS}</serviceType><controlURL>/upnp/control/hosts</controlURL></service></serviceList></device></root>")
            }))
            .route("/upnp/control/hosts", post(|headers: HeaderMap| async move {
                let refuse = (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Digest realm=\"F!Box SOAP-Auth\", nonce=\"5E1F\", algorithm=MD5, qop=\"auth\"")],
                )
                    .into_response();
                let Some(auth) = headers.get(header::AUTHORIZATION) else {
                    return refuse;
                };
                let got = challenge(auth.to_str().unwrap()).unwrap();
                let ha1 = md5_hex("wayline:F!Box SOAP-Auth:secret");
                let ha2 = md5_hex("POST:/upnp/control/hosts");
                let want = md5_hex(&format!("{ha1}:5E1F:00000001:{}:auth:{ha2}", got["cnonce"]));
                if got["response"] != want || got["uri"] != "/upnp/control/hosts" {
                    return refuse;
                }
                assert_eq!(headers["soapaction"], format!("\"{HOSTS}#X_AVM-DE_GetHostListPath\"").as_str());
                let body = format!("<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:X_AVM-DE_GetHostListPathResponse xmlns:u=\"{HOSTS}\"><NewX_AVM-DE_HostListPath>/devicehostlist.lua?sid=0123</NewX_AVM-DE_HostListPath></u:X_AVM-DE_GetHostListPathResponse></s:Body></s:Envelope>");
                body.into_response()
            }))
            .route("/devicehostlist.lua", get(move |RawQuery(query): RawQuery| {
                let list = list.clone();
                async move {
                    assert_eq!(query.as_deref(), Some("sid=0123"));
                    list
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = std::env::temp_dir().join(format!(
            "wayline-fritz-{}",
            crate::router_secrets::random_hex().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("password");
        std::fs::write(&file, format!("{password}\n")).unwrap();
        let router: RouterConfig = serde_json::from_value(serde_json::json!({
            "name": "site-a",
            "type": "fritzbox",
            "url": format!("http://{}", listener.local_addr().unwrap()),
            "client_subnets": ["192.168.40.0/24"],
            "username": "wayline",
            "password_file": file.to_str().unwrap(),
        }))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::new(Arc::new(SystemResolver), &[]).unwrap();
        let result = poll(&client, &router).await;
        server.abort();
        std::fs::remove_dir_all(&dir).unwrap();
        result
    }

    /// The box closes the list's connection without ending it cleanly (TLS: no
    /// `close_notify`): a whole document still counts, one cut short doesn't.
    #[tokio::test]
    async fn t8_2_fritzbox_host_list_ending_in_an_error_counts_only_whole() {
        use std::sync::Arc;
        use wayline_filter::fetch::SystemResolver;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        for (body, whole) in [("<List><Item/></List>", true), ("<List><Item/>", false)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await.unwrap();
                // The length promises more than is sent: the read ends in an error.
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len() + 10
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            });
            let client = Client::new(Arc::new(SystemResolver), &[]).unwrap();
            let req = http::Request::get(format!("http://{addr}/devicehostlist.lua?sid=1"))
                .body(Vec::new())
                .unwrap();
            let got = list_body(&client, req).await;
            server.await.unwrap();
            assert_eq!(got.is_ok(), whole, "{body}: {got:?}");
        }
    }

    /// A host list row at 192.168.`net`.`last`.
    fn item(net: u8, last: u8, active: u8, name: &str) -> String {
        format!(
            "<Item><IPAddress>192.168.{net}.{last}</IPAddress><MACAddress>02:AA:BB:CC:DD:{last:02X}</MACAddress><Active>{active}</Active><HostName>{name}</HostName></Item>"
        )
    }

    fn list(rows: &[String]) -> Vec<u8> {
        wire(&format!("<List>\n{}\n</List>", rows.join("\n")))
    }

    #[tokio::test]
    async fn t8_2_fritzbox_signed_in_reads_the_whole_host_list() {
        let rows = [
            item(40, 2, 1, "Tablet"),
            item(40, 3, 0, "Away"),
            item(50, 2, 1, "Elsewhere"),
        ];
        let (polled, left_out) = poll_signed_in("secret", list(&rows)).await.unwrap();
        assert_eq!(left_out, 0);
        assert_eq!(
            polled.now,
            [(
                "02:aa:bb:cc:dd:02".into(),
                Ipv4Addr::new(192, 168, 40, 2),
                Some("Tablet".into())
            )]
        );
        let refused = poll_signed_in("wrong", list(&rows)).await.unwrap_err();
        assert!(!refused.in_entries, "{refused:?}");
        assert!(
            refused.message.starts_with("X_AVM-DE_GetHostListPath: ")
                && refused.message.contains("username and password"),
            "{refused:?}"
        );
    }

    /// REQ: T8.2, FLT-006 (ADR-208, ADR-207) — the size limits hold for the signed-in list too: a
    /// row over [`ANSWER_MAX`] bytes or not UTF-8 leaves out only that row, and a list that leaves
    /// out every row, or is over the list's own limits, fails in the entries (so it backs off).
    #[tokio::test]
    async fn t8_2_fritzbox_signed_in_list_is_held_to_the_size_limits() {
        let long = "a".repeat(usize::try_from(ANSWER_MAX).unwrap());
        for bad in [long.as_str(), "Tablet%FF%"] {
            let rows = [item(40, 2, 1, bad), item(40, 3, 1, "Phone")];
            let (polled, left_out) = poll_signed_in("secret", list(&rows)).await.unwrap();
            assert_eq!((polled.now.len(), left_out), (1, 1));
            let failed = poll_signed_in("secret", list(&rows[..1]))
                .await
                .unwrap_err();
            assert!(failed.in_entries, "{failed:?}");
            assert!(
                failed.message.contains("no usable host entries"),
                "{failed:?}"
            );
        }
        let many = |n: usize| vec![item(40, 2, 1, "Tablet"); n];
        let (polled, _) = poll_signed_in("secret", list(&many(MAX_HOSTS)))
            .await
            .unwrap();
        assert_eq!(polled.now.len(), MAX_HOSTS);
        let nodes = "<a/>".repeat(usize::try_from(LIST_NODES_MAX).unwrap());
        let attributes = "=".repeat(LIST_ATTRIBUTES_MAX + 1);
        for (body, why) in [
            (list(&many(MAX_HOSTS + 1)), "host count"),
            (list(&[nodes]), "XML nodes"),
            (list(&[attributes]), "attributes"),
            (vec![b' '; LIST_MAX + 1], "bytes"),
        ] {
            let failed = poll_signed_in("secret", body).await.unwrap_err();
            assert!(failed.in_entries, "{failed:?}");
            assert!(
                failed.message.starts_with("host list: ") && failed.message.contains(why),
                "{failed:?}"
            );
        }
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
            .filter_map(|node| host(node, "New", &networks))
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
            host(doc.root_element(), "New", &networks).unwrap()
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
