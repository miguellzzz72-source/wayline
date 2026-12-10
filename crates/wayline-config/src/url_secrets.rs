//! REQ: API-002, FLT-004, UPS-011 (ADR-261) — where the credentials are in an address, and the text
//! of an address without them.
//!
//! An address (`scheme://[user[:password]@]host[:port][/path][?query][#fragment]`) can carry a
//! credential in two places: the password of its user part, and the values of its query. This is the
//! one place that takes an address apart for that, so the API (which hides them in what it shows,
//! and puts them back where a client writes what it read) and the upstream transports (which name an
//! address in a log line) say the same thing. The marker is [`HIDDEN`]; hiding twice gives the same
//! text.
//!
//! How the user part is found depends on who reads the address, because the readers differ:
//! [`Shape::Web`] is an HTTP address (`http::Uri`: the host ends at the first `/`, `?` or `#`), and
//! [`Shape::Proxy`] is a proxy's (the proxy parser takes everything before the LAST `@` after `://`,
//! so its password may hold `/`, `?`, `#`, `+`, `=`, `%` and `@`).

/// What stands in for a value that is not shown.
pub const HIDDEN: &str = "(hidden)";

/// Which reader's rule finds the user part of an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// An upstream's `url`, a list's, a forwarded domain's server: the host ends at the first `/`,
    /// `?` or `#`, and the user part is what precedes the last `@` before that. A user part whose
    /// password holds one of those characters is found as well when what precedes the first of
    /// them cannot be a host and port (a `:` followed by something that is not a port number) and an
    /// `@` follows: it is read as the proxy parser would.
    Web,
    /// A proxy's (and a relay's): the user part is everything between `://` and the last `@`.
    Proxy,
}

/// An address taken apart at the places credentials are.
#[derive(Debug, Clone, Copy)]
pub struct Parts<'a> {
    pub scheme: &'a str,
    /// The text before the `@`, if there is one.
    pub userinfo: Option<&'a str>,
    /// The host and its port, as written.
    pub host: &'a str,
    pub path: &'a str,
    /// The text after the `?`, if there is one (an empty one included).
    pub query: Option<&'a str>,
    pub fragment: Option<&'a str>,
}

/// The schemes whose text is not an address with a user part: a DNS stamp, a program, a socket.
const OPAQUE: [&str; 4] = ["sdns", "exec", "unix", "recursive"];

/// The user part of `rest` (what follows `://`) and the text after it, read as `shape` says.
fn user_and_rest(rest: &str, shape: Shape) -> (Option<&str>, &str) {
    let last_at = |s: &str| s.rfind('@');
    match shape {
        Shape::Proxy => match last_at(rest) {
            Some(i) => (Some(&rest[..i]), &rest[i + 1..]),
            None => (None, rest),
        },
        Shape::Web => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = &rest[..end];
            if let Some(i) = last_at(authority) {
                return (Some(&authority[..i]), &rest[i + 1..]);
            }
            // `user:pass/word@host/...`: the part before the first `/` has a colon that is not a
            // port's, and an `@` comes later. (`[`: an IPv6 address has colons of its own.)
            let not_a_port = !authority.starts_with('[')
                && authority
                    .rsplit_once(':')
                    .is_some_and(|(_, p)| !p.bytes().all(|b| b.is_ascii_digit()));
            if end < rest.len()
                && not_a_port
                && let Some(i) = last_at(rest)
            {
                return (Some(&rest[..i]), &rest[i + 1..]);
            }
            (None, rest)
        }
    }
}

/// Takes `url` apart, or `None` for anything that isn't an address with a scheme and an authority: a
/// bare address, a DNS stamp (`sdns://`), a program or a socket (`exec://`, `unix://`), `recursive://`.
#[must_use]
pub fn split(url: &str, shape: Shape) -> Option<Parts<'_>> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme_ok = !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    if !scheme_ok || OPAQUE.iter().any(|s| scheme.eq_ignore_ascii_case(s)) {
        return None;
    }
    let (userinfo, after) = user_and_rest(rest, shape);
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (host, tail) = after.split_at(end);
    let (tail, fragment) = match tail.split_once('#') {
        Some((t, f)) => (t, Some(f)),
        None => (tail, None),
    };
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (tail, None),
    };
    Some(Parts {
        scheme,
        userinfo,
        host,
        path,
        query,
        fragment,
    })
}

impl Parts<'_> {
    /// The address with `userinfo` and `query` as given instead of its own.
    #[must_use]
    pub fn render(&self, userinfo: Option<&str>, query: Option<&str>) -> String {
        let mut out = String::with_capacity(self.host.len() + self.path.len() + 32);
        out.push_str(self.scheme);
        out.push_str("://");
        if let Some(u) = userinfo {
            out.push_str(u);
            out.push('@');
        }
        out.push_str(self.host);
        out.push_str(self.path);
        if let Some(q) = query {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = self.fragment {
            out.push('#');
            out.push_str(f);
        }
        out
    }
}

/// A query's `name=value` pairs; a pair with no `=` has a name only.
pub fn pairs(query: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    query.split('&').map(|p| match p.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (p, None),
    })
}

/// The user part with its password hidden (`user:(hidden)`), or all of it when it has no colon (a
/// token used as the user name); an empty one has nothing to hide.
#[must_use]
pub fn hide_userinfo(userinfo: &str) -> String {
    if userinfo.is_empty() {
        return String::new();
    }
    match userinfo.split_once(':') {
        Some((user, _)) => format!("{user}:{HIDDEN}"),
        None => HIDDEN.to_owned(),
    }
}

/// A query with every value hidden and the names kept; a pair with no `=` (a bare token) is hidden
/// whole, since it can't be told from a value; an empty value has nothing to hide.
#[must_use]
pub fn hide_query(query: &str) -> String {
    pairs(query)
        .map(|(name, value)| match value {
            Some("") => format!("{name}="),
            Some(_) => format!("{name}={HIDDEN}"),
            None if name.is_empty() => String::new(),
            None => HIDDEN.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// `url` without the credentials in it: the password of its user part and every value of its query
/// are [`HIDDEN`]; the scheme, host, port, path and fragment are as written. A string that is not an
/// address with a user part or a query (a bare address, a DNS stamp, a program path, text) is
/// returned as it is. Hiding twice gives the same text.
#[must_use]
pub fn hide_url(url: &str, shape: Shape) -> String {
    let Some(p) = split(url, shape) else {
        return url.to_owned();
    };
    let userinfo = p.userinfo.map(hide_userinfo);
    let query = p.query.map(hide_query);
    p.render(userinfo.as_deref(), query.as_deref())
}

/// REQ: API-014 (ADR-268) — a query without its values: each `name=value` pair is `name=` (the name
/// says what a person has to supply), and a pair with no `=` (a bare token, which can't be told from
/// a value, as [`hide_query`] reads it) is left out. `None` when nothing is left.
#[must_use]
pub fn strip_query(query: &str) -> Option<String> {
    let kept: Vec<String> = pairs(query)
        .filter_map(|(name, value)| value.map(|_| format!("{name}=")))
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("&"))
    }
}

/// REQ: API-014 (ADR-268) — `url` without the credentials in it, where [`hide_url`] would write the
/// marker: the whole user part (the name and the password, with or without a colon: either can be
/// the credential, as in `https://TOKEN:@host/` and `TOKEN:x-oauth-basic@host`), every value of the
/// query (see [`strip_query`]) and the fragment are left out; the scheme, host, port and path are as
/// written. A string that is not an address with a user part, a query or a fragment (a bare
/// address, a DNS stamp, a program path) is returned as it is. Stripping twice gives the same text,
/// and the marker is never written.
#[must_use]
pub fn strip_url(url: &str, shape: Shape) -> String {
    let Some(p) = split(url, shape) else {
        return url.to_owned();
    };
    if p.userinfo.is_none() && p.query.is_none() && p.fragment.is_none() {
        return url.to_owned();
    }
    let query = p.query.and_then(strip_query);
    Parts {
        fragment: None,
        ..p
    }
    .render(None, query.as_deref())
}

/// Whether `c` can stand in a scheme name: a letter, a digit, `+`, `-` or `.`.
fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// Where the run of scheme characters that ends `before` (the text in front of a `://`) starts;
/// `before.len()` when it ends with another character.
fn scheme_start(before: &str) -> usize {
    before
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_scheme_char(*c))
        .last()
        .map_or(before.len(), |(at, _)| at)
}

/// Whether `text` is a plain scheme name: a letter, then letters, digits, `+`, `-` or `.`. This is the
/// text [`hide_urls_in_text`] finds before a `://`, so a sentence that quotes the text before a `://`
/// quotes it only when this is true: a reader finds an address that starts with a plain scheme, and
/// does not find one whose first part holds a login, a path or a query.
///
/// REQ: API-002, UPS-011 (ADR-261)
#[must_use]
pub fn is_plain_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.all(is_scheme_char)
}

/// `text` with every address in it (`scheme://` and what follows up to a space, a quote, a backtick or
/// an angle bracket) as [`hide_url`] (web) says: for a sentence that quotes an address.
#[must_use]
pub fn hide_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        // The scheme is the run of scheme characters before the `://`.
        let start = scheme_start(&rest[..i]);
        let after = &rest[i + 3..];
        let len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '<' | '>'))
            .unwrap_or(after.len());
        out.push_str(&rest[..start]);
        out.push_str(&hide_url(&rest[start..i + 3 + len], Shape::Web));
        rest = &rest[i + 3 + len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: API-002 (ADR-261) — each reader's rule finds its user part.
    #[test]
    fn api_002_the_user_part_is_found_as_the_reader_finds_it() {
        let user = |url: &str, shape| split(url, shape).and_then(|p| p.userinfo.map(str::to_owned));
        // A proxy's: everything before the last `@`.
        assert_eq!(
            user("socks5://u:ab/cd@10.0.0.1:1080", Shape::Proxy).as_deref(),
            Some("u:ab/cd")
        );
        assert_eq!(
            user("socks5://u:p@ss@10.0.0.1:1080", Shape::Proxy).as_deref(),
            Some("u:p@ss")
        );
        assert_eq!(user("socks5://10.0.0.1:1080", Shape::Proxy), None);
        // A web address': before the last `@` ahead of the first `/`, `?` or `#`.
        assert_eq!(
            user("https://u:p@h.example/x@y", Shape::Web).as_deref(),
            Some("u:p")
        );
        assert_eq!(user("https://h.example/x@y?e=a@b", Shape::Web), None);
        assert_eq!(user("https://h.example:8443/x@y", Shape::Web), None);
        assert_eq!(user("https://[::1]:853/x@y", Shape::Web), None);
        // A password that holds `/`, `?` or `#`: what precedes isn't a host and port.
        assert_eq!(
            user("https://u:ab/cd@h.example/x", Shape::Web).as_deref(),
            Some("u:ab/cd")
        );
        assert_eq!(
            user("https://u:ab?cd@h.example/x", Shape::Web).as_deref(),
            Some("u:ab?cd")
        );
        // Not addresses with a user part.
        for s in [
            "sdns://AgcAAA",
            "exec:///usr/bin/x",
            "unix:///run/a@b",
            "10.0.0.1",
            "",
        ] {
            assert!(split(s, Shape::Web).is_none(), "{s}");
        }
    }

    /// REQ: API-002 (ADR-261) — an address inside a sentence is hidden where it stands, and the
    /// rest of the sentence is as it was.
    #[test]
    fn api_002_addresses_in_a_sentence_are_hidden() {
        for (input, want) in [
            (
                "upstream `c`: `https://u:SECRET@dns.example:99999/dns-query?token=T`: invalid port",
                "upstream `c`: `https://u:(hidden)@dns.example:99999/dns-query?token=(hidden)`: invalid port",
            ),
            ("no address here", "no address here"),
            ("sdns://AgcAAA is a stamp", "sdns://AgcAAA is a stamp"),
            (
                "from https://a.example/x?k=1 to tls://b.example",
                "from https://a.example/x?k=(hidden) to tls://b.example",
            ),
            ("a :// alone and ://x", "a :// alone and ://x"),
            (
                "ünïcode https://h.example/p?k=ü ok",
                "ünïcode https://h.example/p?k=(hidden) ok",
            ),
        ] {
            assert_eq!(hide_urls_in_text(input), want, "{input}");
            assert_eq!(hide_urls_in_text(want), want, "again: {want}");
        }
    }

    /// REQ: API-002, UPS-011 (ADR-261) — a plain scheme is a letter and then letters, digits, `+`,
    /// `-` or `.`, and it is the text the reader finds before a `://`: a text is a plain scheme
    /// exactly when the reader's run of scheme characters covers all of it and it starts with a letter.
    #[test]
    fn api_002_a_plain_scheme_is_what_the_reader_finds_before_the_separator() {
        for yes in [
            "a",
            "udp",
            "h3",
            "socks5h",
            "sdns+x.y-z",
            "HTTPS",
            "x-1.2+3",
        ] {
            assert!(is_plain_scheme(yes), "{yes}");
        }
        for no in [
            "",
            "1x",
            "+x",
            "-",
            ".",
            "a b",
            "a:b",
            "a/b",
            "a?b=c",
            "gu:SECRET@dns3.example",
            "dns.example/dns-query?token=T&next=https",
            "a_b",
            "é",
            "aé",
            " udp",
        ] {
            assert!(!is_plain_scheme(no), "{no:?}");
        }
        // The same definition as the reader's run, for every text of up to four characters over an
        // alphabet that holds each kind of character.
        let alphabet = [
            'a', 'Z', '7', '+', '-', '.', ':', '@', '/', '?', '_', ' ', 'é',
        ];
        let mut texts = vec![String::new()];
        let mut from = 0;
        for _ in 0..4 {
            let to = texts.len();
            for i in from..to {
                for c in alphabet {
                    texts.push(format!("{}{c}", texts[i]));
                }
            }
            from = to;
        }
        for t in &texts {
            let covered = !t.is_empty() && scheme_start(t) == 0;
            assert_eq!(
                is_plain_scheme(t),
                covered && t.starts_with(|c: char| c.is_ascii_alphabetic()),
                "{t:?}"
            );
        }
        // What a reader does with a text before `://` that is not a plain scheme: its first part,
        // which may hold a login, stays as it is; a plain scheme starts the address.
        let said =
            hide_urls_in_text("`gu:SECRET@dns3.example://x/y?k=V` `ftp://gu:SECRET@h/y?k=V`");
        assert_eq!(
            said,
            "`gu:SECRET@dns3.example://x/y?k=(hidden)` `ftp://gu:(hidden)@h/y?k=(hidden)`"
        );
    }

    /// REQ: API-014 (ADR-268) — a file that leaves credentials out writes none of them and not the
    /// marker: the whole user part (a name, a password, and a token used as either), every value of
    /// the query and the fragment are gone; hosts, ports and paths stay; stripping twice changes
    /// nothing.
    #[test]
    fn api_014_strip_url_leaves_credentials_out_and_never_writes_the_marker() {
        for (url, shape, want) in [
            (
                "https://u:SECRET@dns.example:8443/q/abc?token=SECRET&x=1#f",
                Shape::Web,
                "https://dns.example:8443/q/abc?token=&x=",
            ),
            (
                "https://TOKEN@dns.example/q",
                Shape::Web,
                "https://dns.example/q",
            ),
            (
                "https://dns.example/q?SECRET",
                Shape::Web,
                "https://dns.example/q",
            ),
            (
                "https://dns.example/q?a=1&SECRET&b=2",
                Shape::Web,
                "https://dns.example/q?a=&b=",
            ),
            (
                "https://dns.example/q?k=",
                Shape::Web,
                "https://dns.example/q?k=",
            ),
            (
                "socks5://bob:p%40ss@10.0.0.1:1080",
                Shape::Proxy,
                "socks5://10.0.0.1:1080",
            ),
            // A fragment can hold a token too.
            (
                "https://dns.example/q#SECRET",
                Shape::Web,
                "https://dns.example/q",
            ),
            (
                "https://dns.example/q?a=#SECRET",
                Shape::Web,
                "https://dns.example/q?a=",
            ),
            (
                "https://dns.example/q#",
                Shape::Web,
                "https://dns.example/q",
            ),
            // Nothing to strip: as written.
            (
                "https://dns.example/dns-query",
                Shape::Web,
                "https://dns.example/dns-query",
            ),
            (
                "sdns://AgcAAAAAAAAABzEuMS4xLjE",
                Shape::Web,
                "sdns://AgcAAAAAAAAABzEuMS4xLjE",
            ),
            ("10.0.0.53", Shape::Web, "10.0.0.53"),
            ("udp://10.0.0.53", Shape::Web, "udp://10.0.0.53"),
        ] {
            let got = strip_url(url, shape);
            assert_eq!(got, want, "{url}");
            assert!(
                !got.contains("SECRET") && !got.contains(HIDDEN),
                "{url}: {got}"
            );
            assert_eq!(strip_url(&got, shape), got, "{url}: stripping twice");
        }
    }

    /// REQ: API-014 (ADR-268) — no part of a user part survives, whatever its shape: a token used as
    /// the name with a password, with an empty password or with none, a name and a password, and a
    /// bare name. The user name is dropped with the password because either can be the credential
    /// (`TOKEN:x-oauth-basic@host`, `https://SECRET:@host/`). The host, port and path stay.
    #[test]
    fn api_014_strip_url_drops_the_whole_user_part() {
        for (url, shape, want) in [
            ("https://SECRET:@h/x", Shape::Web, "https://h/x"),
            ("https://TOKEN:x-oauth-basic@h/x", Shape::Web, "https://h/x"),
            ("https://user:pw@h/x", Shape::Web, "https://h/x"),
            ("https://bare@h/x", Shape::Web, "https://h/x"),
            ("https://:pw@h/x", Shape::Web, "https://h/x"),
            (
                "https://u:ab/cd@h.example:8443/x",
                Shape::Web,
                "https://h.example:8443/x",
            ),
            (
                "socks5://SECRET:@10.0.0.1:1080",
                Shape::Proxy,
                "socks5://10.0.0.1:1080",
            ),
            (
                "socks5://TOKEN:x-oauth-basic@10.0.0.1:1080",
                Shape::Proxy,
                "socks5://10.0.0.1:1080",
            ),
            (
                "socks5://u:ab/cd@e@10.0.0.1:1080",
                Shape::Proxy,
                "socks5://10.0.0.1:1080",
            ),
            (
                "socks5://bare@10.0.0.1:1080",
                Shape::Proxy,
                "socks5://10.0.0.1:1080",
            ),
        ] {
            let got = strip_url(url, shape);
            assert_eq!(got, want, "{url}");
            assert!(
                !got.contains("SECRET") && !got.contains("TOKEN") && !got.contains('@'),
                "{url}: {got}"
            );
            assert_eq!(strip_url(&got, shape), got, "{url}: stripping twice");
        }
    }
}
