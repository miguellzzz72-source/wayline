//! REQ: UPS-007, OPS-009 (ADR-204) — a reload that changes only `[[group]]` entries routes each
//! group's questions where the new configuration says: `[[group]] upstreams` and `priority` make
//! routes in the router. Each test runs the node binary with two stub upstreams on loopback that
//! count the questions they are asked, edits the configuration file, sends SIGHUP, and asks
//! again. A reload that leaves the groups' routes as they were keeps the running router, and one
//! that changes them keeps the running upstreams: their counters (and health state) go on.
//!
//! The tests take turns (one node at a time), and every failed check prints the node's log.

#![allow(clippy::expect_used)] // test helpers

use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// One node at a time: the tests take turns.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn turn() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
}

fn free_udp_port() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").expect("bind");
    s.local_addr().expect("addr").port()
}

fn free_tcp_port() -> u16 {
    let s = TcpListener::bind("127.0.0.1:0").expect("bind");
    s.local_addr().expect("addr").port()
}

/// A stub upstream on loopback: answers every question NOERROR with no records, and keeps the
/// names it was asked that end in `fwd.test` (the node's own health checks ask for `.`).
struct Stub {
    addr: SocketAddr,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn start() -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let addr = sock.local_addr().expect("addr");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let Some((name, end)) = question(&buf[..n]) else {
                    continue;
                };
                if name.ends_with("fwd.test") {
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(name);
                }
                // The header (an answer, recursion available, NOERROR, one question and nothing
                // else), then the question as asked.
                let mut out = buf[..end].to_vec();
                out[2] = 0x80 | (buf[2] & 0x01);
                out[3] = 0x80;
                out[6..12].fill(0);
                let _ = sock.send_to(&out, from);
            }
        });
        Self { addr, asked }
    }

    fn count(&self) -> usize {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// The first question's name (lowercase, dotted) and where the question ends.
fn question(msg: &[u8]) -> Option<(String, usize)> {
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let len = usize::from(*msg.get(at)?);
        at += 1;
        if len == 0 {
            break;
        }
        let label = msg.get(at..at + len)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        at += len;
    }
    let end = at + 4;
    (msg.len() >= end).then(|| (labels.join("."), end))
}

/// An A query for `name` to the node's DNS port; true when an answer comes back within 2 s.
fn ask(port: u16, name: &str) -> bool {
    let Ok(s) = UdpSocket::bind("127.0.0.1:0") else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut q = vec![0x52, 0x10, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        q.push(u8::try_from(label.len()).unwrap_or(0));
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    if s.send_to(&q, ("127.0.0.1", port)).is_err() {
        return false;
    }
    let mut buf = [0u8; 1500];
    matches!(s.recv(&mut buf), Ok(n) if n > 12 && buf[0..2] == [0x52, 0x10])
}

/// Where a node lives and listens, and its two upstreams.
struct Setup {
    cfg: PathBuf,
    data: PathBuf,
    log: PathBuf,
    dns: u16,
    metrics: u16,
    api: u16,
    a: SocketAddr,
    b: SocketAddr,
}

impl Setup {
    /// The configuration with `groups` (its `[[group]]` and `[[client]]` entries) at the end.
    fn config(&self, groups: &str) -> String {
        format!(
            r#"[node]
data_dir = "{data}"

[[listen]]
proto = "udp"
addr = "127.0.0.1:{dns}"

[[upstream]]
name = "a"
url = "udp://{a}"

[[upstream]]
name = "b"
url = "udp://{b}"

[[upstream_group]]
name = "default"
members = ["a"]

[[upstream_group]]
name = "via-a"
members = ["a"]

[[upstream_group]]
name = "via-b"
members = ["b"]

[[record]]
name = "ready.local.test"
type = "A"
value = "192.0.2.10"

[telemetry.metrics]
listen = "127.0.0.1:{metrics}"

[api]
listen = "127.0.0.1:{api}"

{groups}
"#,
            data = self.data.display(),
            dns = self.dns,
            a = self.a,
            b = self.b,
            metrics = self.metrics,
            api = self.api,
        )
    }
}

/// A running node with two stub upstreams, `a` (also `default`'s) and `b`. Fields drop in this
/// order: the node is stopped before its directory goes.
struct Case {
    child: Child,
    setup: Setup,
    asked: usize,
    a: Stub,
    b: Stub,
    _dir: tempfile::TempDir,
}

impl Case {
    /// Starts a node with `groups` and returns it once DNS answers.
    fn start(groups: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (Stub::start(), Stub::start());
        let setup = Setup {
            cfg: dir.path().join("t.toml"),
            data: dir.path().join("data"),
            log: dir.path().join("node.log"),
            dns: free_udp_port(),
            metrics: free_tcp_port(),
            api: free_tcp_port(),
            a: a.addr,
            b: b.addr,
        };
        std::fs::write(&setup.cfg, setup.config(groups)).expect("write config");
        let child = Command::new(env!("CARGO_BIN_EXE_wayline"))
            .args(["run", "-c"])
            .arg(&setup.cfg)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&setup.log).expect("log file"))
            .spawn()
            .expect("start");
        let mut case = Self {
            child,
            setup,
            asked: 0,
            a,
            b,
            _dir: dir,
        };
        let started = Instant::now();
        while !ask(case.setup.dns, "ready.local.test") {
            let exited = case.child.try_wait().expect("try_wait");
            assert!(
                exited.is_none(),
                "the node exited during start-up: {exited:?}; {}",
                case.tail()
            );
            assert!(
                started.elapsed() <= Duration::from_secs(60),
                "never answered; {}",
                case.tail()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        case
    }

    /// The last 30 lines of the node's log, newest first.
    fn tail(&self) -> String {
        let text = std::fs::read_to_string(&self.setup.log).unwrap_or_default();
        let tail: Vec<&str> = text.lines().rev().take(30).collect();
        format!("the node's log, last lines first:\n{}", tail.join("\n"))
    }

    fn logged(&self, what: &str) -> usize {
        std::fs::read_to_string(&self.setup.log).map_or(0, |t| t.matches(what).count())
    }

    /// Writes the configuration with `groups`, sends SIGHUP, and waits for the reload to end.
    fn reload(&self, groups: &str) {
        let before = self.logged("configuration reloaded");
        std::fs::write(&self.setup.cfg, self.setup.config(groups)).expect("write config");
        let status = Command::new("kill")
            .args(["-HUP", &self.child.id().to_string()])
            .status()
            .expect("kill");
        assert!(status.success(), "kill -HUP");
        let started = Instant::now();
        while self.logged("configuration reloaded") <= before {
            assert!(
                started.elapsed() <= Duration::from_secs(30),
                "no reload; {}",
                self.tail()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asks a name no one asked before (so no cache answers it): how many questions `a` and `b`
    /// got for it.
    fn ask_new(&mut self) -> (usize, usize) {
        self.asked += 1;
        let name = format!("q{}.fwd.test", self.asked);
        let (a0, b0) = (self.a.count(), self.b.count());
        assert!(
            ask(self.setup.dns, &name),
            "no answer for {name}; {}",
            self.tail()
        );
        (self.a.count() - a0, self.b.count() - b0)
    }

    /// `wayline_upstream_requests_total{upstream="<name>",outcome="success"}` on `/metrics`.
    fn upstream_requests(&self, name: &str) -> Option<u64> {
        use std::io::{Read, Write};
        let mut s = TcpStream::connect(("127.0.0.1", self.setup.metrics)).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        s.write_all(b"GET /metrics HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .ok()?;
        let mut text = String::new();
        s.read_to_string(&mut text).ok()?;
        let series =
            format!("wayline_upstream_requests_total{{upstream=\"{name}\",outcome=\"success\"}} ");
        text.lines()
            .find_map(|l| l.strip_prefix(&series)?.trim().parse().ok())
    }

    /// [`Self::upstream_requests`], read again until it is `at_least` or more (fails after 30 s).
    /// DNS answers before the metrics listener serves, and the count is the node's own, so one
    /// read right after some answers can find no endpoint yet or a count that has not caught up.
    fn wait_upstream_requests(&self, name: &str, at_least: u64) -> u64 {
        let started = Instant::now();
        loop {
            let seen = self.upstream_requests(name);
            if let Some(count) = seen.filter(|c| *c >= at_least) {
                return count;
            }
            assert!(
                started.elapsed() <= Duration::from_secs(30),
                "{name}'s request count never reached {at_least} (last read: {seen:?}); {}",
                self.tail()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const KIDS_VIA_A: &str =
    "[[group]]\nname = \"Kids\"\nnetworks = [\"127.0.0.1/32\"]\nupstreams = \"via-a\"\n";
const KIDS_VIA_B: &str =
    "[[group]]\nname = \"Kids\"\nnetworks = [\"127.0.0.1/32\"]\nupstreams = \"via-b\"\n";

/// What a reload logs when it keeps the running upstreams and builds only the routes again.
const ROUTES_BUILT: &str = "the routes are built again over the running upstreams";

/// Starts a node with `before`, checks that a question goes to `first` (`(1, 0)` for `a`,
/// `(0, 1)` for `b`), reloads with `after` (which builds only the routes again, over the running
/// upstreams: the log says so once), and returns where the next question went, and the running
/// case.
fn route_after(before: &str, after: &str, first: (usize, usize)) -> ((usize, usize), Case) {
    let mut case = Case::start(before);
    assert_eq!(case.ask_new(), first, "before the reload; {}", case.tail());
    case.reload(after);
    assert_eq!(
        case.logged(ROUTES_BUILT),
        1,
        "the routes built again over the running upstreams; {}",
        case.tail()
    );
    (case.ask_new(), case)
}

/// REQ: UPS-007, OPS-009, UPS-006 (ADR-204) — a reload that changes only a group's `upstreams`
/// sends its devices' questions to the new upstream group, and keeps the running upstreams: the
/// counters (and the health state) of `a`, whose configuration didn't change, go on.
#[test]
fn ups_007_a_reload_that_changes_a_groups_upstreams_routes_to_the_new_ones() {
    let _turn = turn();
    let mut case = Case::start(KIDS_VIA_A);
    for _ in 0..5 {
        assert_eq!(case.ask_new(), (1, 0), "before the reload; {}", case.tail());
    }
    let counted = case.wait_upstream_requests("a", 5);
    case.reload(KIDS_VIA_B);
    assert_eq!(
        case.logged(ROUTES_BUILT),
        1,
        "the routes built again over the running upstreams; {}",
        case.tail()
    );
    assert_eq!(
        case.ask_new(),
        (0, 1),
        "to b after the reload; {}",
        case.tail()
    );
    let now = case.upstream_requests("a").unwrap_or(0);
    assert!(
        now >= counted,
        "a's counters went from {counted} to {now}; {}",
        case.tail()
    );
}

/// REQ: UPS-007, OPS-009 (ADR-204) — a reload that adds a group with its own upstreams sends its
/// devices' questions there (they went to `default` before).
#[test]
fn ups_007_a_reload_that_adds_a_group_with_its_own_upstreams_routes_to_them() {
    let _turn = turn();
    let (went, case) = route_after("", KIDS_VIA_B, (1, 0));
    assert_eq!(went, (0, 1), "to b after the reload; {}", case.tail());
}

/// REQ: UPS-007, OPS-009 (ADR-204) — a reload that renames a group with its own upstreams keeps
/// its devices on those upstreams, under the new name.
#[test]
fn ups_007_a_reload_that_renames_a_group_keeps_its_route() {
    let _turn = turn();
    let teens = KIDS_VIA_B.replace("\"Kids\"", "\"Teens\"");
    let (went, case) = route_after(KIDS_VIA_B, &teens, (0, 1));
    assert_eq!(went, (0, 1), "still to b after the reload; {}", case.tail());
}

/// REQ: UPS-007, OPS-009 (ADR-204) — a device in two groups goes where the group with the higher
/// priority says; a reload that changes the priorities moves it.
#[test]
fn ups_007_a_reload_that_changes_a_priority_moves_a_device_in_two_groups() {
    let _turn = turn();
    let two = |second: i32| {
        format!(
            "[[group]]\nname = \"G1\"\nupstreams = \"via-a\"\npriority = 10\n\
             [[group]]\nname = \"G2\"\nupstreams = \"via-b\"\npriority = {second}\n\
             [[client]]\nname = \"tablet\"\nmatch = [\"127.0.0.1\"]\ngroups = [\"G1\", \"G2\"]\n"
        )
    };
    let (went, case) = route_after(&two(0), &two(20), (1, 0));
    assert_eq!(went, (0, 1), "to b after the reload; {}", case.tail());
}

/// REQ: UPS-007, OPS-009 (ADR-204) — a reload that removes a group's own upstreams sends its
/// devices' questions to `default`.
#[test]
fn ups_007_a_reload_that_removes_a_groups_upstreams_routes_to_default() {
    let _turn = turn();
    let plain = "[[group]]\nname = \"Kids\"\nnetworks = [\"127.0.0.1/32\"]\n";
    let (went, case) = route_after(KIDS_VIA_B, plain, (0, 1));
    assert_eq!(
        went,
        (1, 0),
        "to default (a) after the reload; {}",
        case.tail()
    );
}

/// REQ: OPS-009, UPS-006 (T2.7, ADR-204) — a reload that changes a group but not its routes (its
/// block mode, then back), and one that changes nothing at all (the same file again), keep the
/// running router: no routes are built again (the log says nothing of it), the questions go
/// where they went, and the upstream's counters go on rather than starting from zero (a guard:
/// the same before ADR-204).
#[test]
fn ops_009_a_reload_that_keeps_the_groups_routes_keeps_the_router() {
    let _turn = turn();
    let mut case = Case::start(KIDS_VIA_A);
    for _ in 0..5 {
        assert_eq!(case.ask_new(), (1, 0), "{}", case.tail());
    }
    let counted = case.wait_upstream_requests("a", 5);
    let nxdomain = format!("{KIDS_VIA_A}block_mode = \"nxdomain\"\n");
    for (i, groups) in [nxdomain.as_str(), KIDS_VIA_A, KIDS_VIA_A]
        .into_iter()
        .enumerate()
    {
        case.reload(groups);
        assert_eq!(
            case.logged(ROUTES_BUILT),
            0,
            "reload {i}: the running router is kept; {}",
            case.tail()
        );
        let now = case.upstream_requests("a").unwrap_or(0);
        assert!(
            now >= counted,
            "reload {i}: the upstream's counters went from {counted} to {now}; {}",
            case.tail()
        );
        assert_eq!(case.ask_new(), (1, 0), "reload {i}; {}", case.tail());
    }
}
