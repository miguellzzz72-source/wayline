//! REQ: OBS-040, OBS-033 (ADR-225) — the links a change marker may carry into the overview. A
//! marker's link comes from the server's data (another node's part included), and only the web
//! UI's own pages are links.

/// The longest link kept, in characters (the length a part gives any name).
pub const MAX_LINK: usize = 64;

/// The web UI's pages a marker's link may open: the paths of `ui/src/App.svelte`'s route table,
/// which a test compares this list with. Left out: `/`, the dashboard (the page the charts are on),
/// `/health`, the Service health page (the page the markers are shown on), and the full-screen
/// displays `/display` and `/wall`, which no marker opens.
pub const ROUTES: &[&str] = &[
    "/traffic",
    "/heatmap",
    "/flow",
    "/queries",
    "/analyze",
    "/explain",
    "/anomalies",
    "/clients",
    "/groups",
    "/lists",
    "/rules",
    "/upstreams",
    "/local-dns",
    "/cluster",
    "/alerts",
    "/agent-changes",
    "/cache",
    "/settings",
];

/// A character of a link's query: a letter, a digit, or one of `_ . : = & , -`.
fn plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'=' | b'&' | b',' | b'-')
}

/// Whether `link` opens one of the web UI's own pages: `#` and one of [`ROUTES`] as written
/// (nothing after it, no other case, no percent-encoding), then optionally `?` and a query of
/// plain characters, in at most [`MAX_LINK`] characters. Anything else (a second `#`, a `..`
/// step, an absolute URL, a script, white space or a control character) is not.
#[must_use]
pub fn is_app_link(link: &str) -> bool {
    if link.len() > MAX_LINK {
        return false;
    }
    let Some(rest) = link.strip_prefix('#') else {
        return false;
    };
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    ROUTES.contains(&path) && query.is_none_or(|q| !q.is_empty() && q.bytes().all(plain))
}
