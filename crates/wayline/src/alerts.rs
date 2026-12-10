//! Alerts (REQ: OBS-010, `spec/06` §8; T7.12): rules over the node's own read model (the same
//! data the API serves, federated in a cluster), checked every `[alerts] interval_secs` on the
//! primary (or a standalone node), sent to webhooks, ntfy, Gotify, Telegram, or Slack-compatible
//! hooks when a condition has held for the rule's `for_secs`, and again when it clears.
//!
//! Nothing here is on the DNS path: the task reads the API backend on a blocking thread and
//! sends from its own task, with a timeout per delivery. A failing destination is logged and
//! retried at the next change, never queued without bound.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use wayline_api::Backend;
use wayline_api::model::Step;
use wayline_config::{AlertDestination, AlertKind, AlertRule, AlertWhen, Config};
use tracing::{info, warn};

/// What a rule sees right now: `(subject, summary)` pairs (one per upstream, node, list, ...).
pub(crate) type Observed = Vec<(String, String)>;

/// REQ: OPS-010 (ADR-118) — the nodes in maintenance at this evaluation: their conditions are
/// left out, and an alert about one that was firing resolves with "(maintenance)".
#[derive(Default)]
pub(crate) struct Paused {
    /// Node IDs.
    ids: HashSet<String>,
    /// How conditions name them: pod, site, or ID.
    labels: HashSet<String>,
    /// This node (standalone or the evaluating cluster node) is in maintenance.
    me: bool,
    /// The windows, labelled (the `maintenance` rule and the Alerts page).
    pub(crate) windows: Vec<wayline_api::model::NodeMaintenance>,
    /// The same reads without the nodes in maintenance (cluster-wide shares such as
    /// SERVFAIL), when there are any and this is a cluster.
    without: Option<wayline_api::Shared>,
}

impl std::fmt::Debug for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paused")
            .field("ids", &self.ids)
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl Paused {
    /// From the cluster view (or, standalone, this node's own window).
    pub(crate) fn new(
        view: &wayline_api::model::ClusterView,
        local: Option<wayline_api::model::NodeMaintenance>,
        standalone_label: &str,
    ) -> Self {
        let mut p = Self::default();
        if view.enabled {
            for n in &view.nodes {
                let Some(m) = &n.maintenance else { continue };
                let label = n.pod.clone().filter(|x| !x.is_empty()).unwrap_or_else(|| {
                    if n.site.is_empty() {
                        n.node_id.clone()
                    } else {
                        n.site.clone()
                    }
                });
                p.ids.insert(n.node_id.clone());
                p.labels.insert(label.clone());
                p.labels.insert(n.node_id.clone());
                if !n.site.is_empty() {
                    p.labels.insert(n.site.clone());
                }
                p.me |= n.this_node;
                let mut m = m.clone();
                m.node = Some(label);
                p.windows.push(m);
            }
        } else if let Some(mut m) = local {
            p.me = true;
            p.labels.insert("this node".to_owned());
            m.node = Some(standalone_label.to_owned());
            p.windows.push(m);
        }
        p
    }

    fn node(n: &wayline_api::model::ClusterNode) -> bool {
        n.maintenance.is_some()
    }

    /// Whether `label` (a probe's or reason's node) is in maintenance.
    fn label(&self, label: &str) -> bool {
        self.labels.contains(label)
    }

    /// Whether an alert subject is about a node in maintenance: the node itself, or
    /// `<node>|<target>`.
    fn covers(&self, subject: &str) -> bool {
        self.label(subject)
            || subject
                .split_once('|')
                .is_some_and(|(node, _)| self.label(node))
    }
}

/// One alert to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) rule: usize,
    pub(crate) subject: String,
    pub(crate) summary: String,
    /// `true` when it starts, `false` when it clears.
    pub(crate) firing: bool,
}

/// Which conditions hold since when, which alerts are out, and which one-off subjects (a
/// finding, a version) were already sent.
#[derive(Debug, Default)]
pub(crate) struct Engine {
    since: HashMap<(usize, String), u64>,
    firing: HashMap<(usize, String), String>,
    sent_once: HashSet<(usize, String)>,
    /// `sent_once` in the order sent, so the oldest go first past [`SENT_ONCE_CAP`].
    sent_order: std::collections::VecDeque<(usize, String)>,
}

/// One-off subjects remembered (REQ: OBS-010, review 04-10).
const SENT_ONCE_CAP: usize = 5000;

/// Conditions that go out once per subject and never "clear".
fn one_off(w: AlertWhen) -> bool {
    matches!(
        w,
        AlertWhen::Anomaly
            | AlertWhen::ChattyLoop
            | AlertWhen::UpdateAvailable
            | AlertWhen::NewDevice
            | AlertWhen::PlanPending
            | AlertWhen::RolloutFailed
            | AlertWhen::DrillReport
    )
}

impl Engine {
    /// One evaluation at `now` (Unix seconds): `observed[i]` is what rule `i` sees. Returns
    /// the alerts that start and clear. Pure, so it's tested without timers or HTTP.
    #[cfg(test)]
    pub(crate) fn step(
        &mut self,
        now: u64,
        rules: &[AlertRule],
        observed: &[Observed],
    ) -> Vec<Notice> {
        self.step_with(now, rules, observed, &Paused::default())
    }

    /// [`Engine::step`], with `paused` naming the nodes in maintenance: an alert about one of
    /// them that stops being seen resolves with "(maintenance)" (OPS-010).
    pub(crate) fn step_with(
        &mut self,
        now: u64,
        rules: &[AlertRule],
        observed: &[Observed],
        paused: &Paused,
    ) -> Vec<Notice> {
        let mut out = Vec::new();
        for (i, (rule, seen)) in rules.iter().zip(observed).enumerate() {
            if one_off(rule.when) {
                for (subject, summary) in seen {
                    if self.sent_once.insert((i, subject.clone())) {
                        self.sent_order.push_back((i, subject.clone()));
                        out.push(Notice {
                            rule: i,
                            subject: subject.clone(),
                            summary: summary.clone(),
                            firing: true,
                        });
                    }
                }
                // Bounded: keep the most recent few thousand. Forgetting only the oldest means
                // subjects still being observed (the last hour's) aren't sent again
                // (review 04-10: clearing the whole set re-sent all of them at once).
                while self.sent_order.len() > SENT_ONCE_CAP {
                    if let Some(old) = self.sent_order.pop_front() {
                        self.sent_once.remove(&old);
                    }
                }
                continue;
            }
            let now_subjects: HashSet<&str> = seen.iter().map(|(s, _)| s.as_str()).collect();
            for (subject, summary) in seen {
                let key = (i, subject.clone());
                let since = *self.since.entry(key.clone()).or_insert(now);
                if now.saturating_sub(since) >= u64::from(rule.for_secs)
                    && !self.firing.contains_key(&key)
                {
                    self.firing.insert(key, summary.clone());
                    out.push(Notice {
                        rule: i,
                        subject: subject.clone(),
                        summary: summary.clone(),
                        firing: true,
                    });
                }
            }
            // Cleared: not seen any more.
            self.since
                .retain(|(r, s), _| *r != i || now_subjects.contains(s.as_str()));
            let cleared: Vec<(usize, String)> = self
                .firing
                .keys()
                .filter(|(r, s)| *r == i && !now_subjects.contains(s.as_str()))
                .cloned()
                .collect();
            for key in cleared {
                if let Some(summary) = self.firing.remove(&key) {
                    // REQ: OPS-010 — not fixed: its node went into maintenance.
                    let summary = if rule.when != AlertWhen::Maintenance && paused.covers(&key.1) {
                        format!("{summary} (maintenance)")
                    } else {
                        summary
                    };
                    out.push(Notice {
                        rule: i,
                        subject: key.1,
                        summary,
                        firing: false,
                    });
                }
            }
        }
        out
    }
}

impl Engine {
    /// REQ: OBS-010 (T9.6) — the alerts firing now, for the status API.
    pub(crate) fn firing_now(&self, rules: &[AlertRule]) -> Vec<wayline_api::model::FiringAlert> {
        let mut v: Vec<wayline_api::model::FiringAlert> = self
            .firing
            .iter()
            .filter_map(|((r, subject), summary)| {
                Some(wayline_api::model::FiringAlert {
                    rule: rules.get(*r)?.name.to_string(),
                    subject: subject.clone(),
                    summary: summary.clone(),
                })
            })
            .collect();
        v.sort_by(|a, b| (&a.rule, &a.subject).cmp(&(&b.rule, &b.subject)));
        v
    }
}

/// REQ: OBS-010 (T9.6) — a test message to `d`, from `node`.
pub(crate) async fn send_test(d: &AlertDestination, node: &str) -> Result<(), String> {
    let n = Notice {
        rule: 0,
        subject: "test".to_owned(),
        summary: format!(
            "This is a test alert from Wayline on {node}. If you can read it, the destination `{}` works.",
            d.name.as_str()
        ),
        firing: true,
    };
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])?;
    deliver(&client, d, "Test", &n, node).await
}

/// REQ: OBS-010 (ADR-179) — why this node doesn't send to some alert destinations, by name: a
/// credential file that isn't in a folder meant for secrets ([`crate::secret_path`]), on a
/// destination this node's own sources (`own`, [`own_destinations`]) don't define the same way.
/// That covers one made through the API here (stored by an older version, restored from a
/// backup), one this node took from another (a replica, a primary promoted after a failover or
/// pinned to a version), and an API override of a file's destination. Such a file isn't read.
/// Blocking (the check may look at the filesystem).
pub(crate) fn refused(cfg: &Config, own: &[AlertDestination]) -> HashMap<String, String> {
    let data_dir = cfg.node.data_dir.as_str();
    cfg.alerts
        .destination
        .iter()
        .filter(|d| !own.contains(d))
        .filter_map(|d| {
            let field = d
                .credential_files()
                .find(|(_, p)| !crate::secret_path::allowed(p.as_str(), data_dir))
                .map(|(f, _)| f)?;
            Some((
                d.name.to_string(),
                format!(
                    "not sent: `{field}` isn't in a folder meant for secrets; an administrator can save this destination again with {}",
                    crate::secret_path::places()
                ),
            ))
        })
        .collect()
}

/// REQ: OBS-010 (ADR-179) — the alert destinations this node's administrators control: its
/// config files' and, on a node that takes the cluster's configuration from Git, the commit in
/// use (`<data_dir>/cluster/git-shared.toml`). None while the files couldn't be read at start-up
/// (`file_config` then holds the running configuration, API entries and all): every destination
/// with a credential file is checked. Blocking (the commit is read from disk).
pub(crate) fn own_destinations(src: &crate::http::Sources) -> Vec<AlertDestination> {
    if src.files_unread.load(std::sync::atomic::Ordering::Acquire) {
        return Vec::new();
    }
    let file = src.file_config.load_full();
    let mut own = file.alerts.destination.clone();
    if file.cluster.git.is_some()
        && let Some(list) = crate::gitsource::shared(&file)
            .as_ref()
            .and_then(|s| s.get("alerts"))
            .and_then(|a| a.get("destination"))
        && let Ok(git) = serde_json::from_value::<Vec<AlertDestination>>(list.clone())
    {
        own.extend(git);
    }
    own
}

/// Why a destination with a credential file isn't sent while the check can't run.
const UNCHECKED: &str = "not sent: its credential file couldn't be checked; it is checked again at the next alert check";

/// REQ: OBS-010 (ADR-179) — the destinations [`refused`] for the configuration in effect, worked
/// out again only when it changes, so each refusal is logged once per change rather than at
/// every check.
#[derive(Debug, Default)]
struct Refusals {
    for_config: Option<Arc<Config>>,
    by_name: HashMap<String, String>,
    /// The last check couldn't run (logged once, until one runs again).
    failing: bool,
}

impl Refusals {
    fn stale(&self, cfg: &Arc<Config>) -> bool {
        self.for_config
            .as_ref()
            .is_none_or(|c| !Arc::ptr_eq(c, cfg))
    }

    /// Takes what the check for `cfg` found (`None`: it couldn't run). Returns the refusals that
    /// are new or say something new. Fails closed: without an answer, no destination with a
    /// credential file is sent, and `cfg` is checked again next time.
    fn take(
        &mut self,
        cfg: &Arc<Config>,
        checked: Option<HashMap<String, String>>,
    ) -> Vec<(String, String)> {
        let Some(now) = checked else {
            self.failing = true;
            self.for_config = None;
            self.by_name = cfg
                .alerts
                .destination
                .iter()
                .filter(|d| d.credential_files().next().is_some())
                .map(|d| (d.name.to_string(), UNCHECKED.to_owned()))
                .collect();
            return Vec::new();
        };
        self.failing = false;
        self.update(cfg, now)
    }

    /// Takes the refusals for `cfg`; returns the ones that are new or say something new.
    fn update(&mut self, cfg: &Arc<Config>, now: HashMap<String, String>) -> Vec<(String, String)> {
        let mut fresh: Vec<(String, String)> = now
            .iter()
            .filter(|(k, v)| self.by_name.get(*k) != Some(*v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        fresh.sort();
        self.by_name = now;
        self.for_config = Some(Arc::clone(cfg));
        fresh
    }

    fn reason(&self, name: &str) -> Option<&str> {
        self.by_name.get(name).map(String::as_str)
    }

    /// For a configuration not looked at yet: the destinations not to send to, each new one
    /// logged and shown as its last delivery on the Alerts page. Off the runtime's worker.
    async fn refresh(&mut self, sources: &Arc<crate::http::Sources>, cfg: &Arc<Config>) {
        if !self.stale(cfg) {
            return;
        }
        let (src, c) = (Arc::clone(sources), Arc::clone(cfg));
        let checked = tokio::task::spawn_blocking(move || refused(&c, &own_destinations(&src)))
            .await
            .ok();
        if checked.is_none() && !self.failing {
            warn!("{UNCHECKED} (the check's worker failed)");
        }
        for (name, why) in self.take(cfg, checked) {
            warn!(destination = %name, "{why}");
            record_delivery(sources, &name, &Err(why));
        }
    }
}

/// Records a delivery's outcome for the status API (the latest per destination).
fn record_delivery(sources: &crate::http::Sources, destination: &str, r: &Result<(), String>) {
    let mut s = sources
        .alerts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    s.deliveries.retain(|x| x.destination != destination);
    s.deliveries.push(wayline_api::model::AlertDelivery {
        destination: destination.to_owned(),
        unix_seconds: crate::pipeline::unix_now(),
        ok: r.is_ok(),
        error: r.as_ref().err().cloned(),
    });
    s.deliveries
        .sort_by(|a, b| a.destination.cmp(&b.destination));
}

/// What `rule` sees now, read from `b` (blocking: run it on a blocking thread). `pending`:
/// agents' plans waiting for approval on this node, as `(id, summary)`.
#[allow(clippy::too_many_lines)] // one arm per condition
fn observe(
    b: &dyn Backend,
    rule: &AlertRule,
    now: u64,
    pending: &[(String, String)],
    m: &Paused,
) -> Observed {
    let node_label = |n: &wayline_api::model::ClusterNode| {
        if let Some(pod) = n.pod.as_ref().filter(|p| !p.is_empty()) {
            pod.clone()
        } else if n.site.is_empty() {
            n.node_id.clone()
        } else {
            n.site.clone()
        }
    };
    match rule.when {
        // REQ: OBS-010 (T9.5) — the new conditions.
        // REQ: OPS-010 — nodes in maintenance are left out of every per-node condition.
        AlertWhen::SyncLag => b
            .cluster()
            .nodes
            .into_iter()
            // REQ: CLU-008 (ADR-056) — a witness applies no configuration.
            .filter(|n| {
                !n.this_node
                    && !n.witness
                    && n.connected
                    && n.config_lag > 0
                    && !Paused::node(n)
            })
            .map(|n| {
                let s = format!(
                    "{} is {} configuration version(s) behind the primary{}",
                    node_label(&n),
                    n.config_lag,
                    n.behind_seconds
                        .map_or(String::new(), |s| format!(" (for {s} s)"))
                );
                (node_label(&n), s)
            })
            .collect(),
        AlertWhen::NewDevice => {
            // REQ: OBS-025 — say what it looks like, when that's known.
            let ids: std::collections::HashMap<String, wayline_api::model::DeviceIdentity> = b
                .identities()
                .into_iter()
                .map(|i| (i.client.clone(), i))
                .collect();
            b.new_devices(now.saturating_sub(3600))
                .into_iter()
                .map(|d| {
                    let who = d
                        .client_name
                        .clone()
                        .map_or_else(|| d.client.clone(), |n| format!("{n} ({})", d.client));
                    let like = ids
                        .get(&d.client)
                        .and_then(crate::identify::looks_like)
                        .map_or_else(String::new, |l| format!(", which {l}"));
                    (
                        d.client.clone(),
                        format!("a new device started using DNS: {who}{like}"),
                    )
                })
                .collect()
        }
        AlertWhen::DiskFull => {
            let limit = rule.threshold.unwrap_or(90.0);
            let c = b.cluster();
            let mut hosts: Vec<(String, wayline_api::model::HostReport)> = c
                .nodes
                .iter()
                .filter(|n| !Paused::node(n))
                .filter_map(|n| n.host.clone().map(|h| (node_label(n), h)))
                .collect();
            if hosts.is_empty()
                && !c.enabled
                && !m.me
                && let Some(h) = c.host.clone()
            {
                hosts.push(("this node".to_owned(), h));
            }
            hosts
                .into_iter()
                .filter_map(|(name, h)| {
                    let used = h.latest.disk_used_percent?;
                    (used > limit).then(|| {
                        let free = h
                            .latest
                            .disk_free_bytes
                            .map_or(String::new(), |f| format!(", {} MiB free", f / (1 << 20)));
                        (
                            name.clone(),
                            format!(
                                "{name}'s data disk is {used:.0}% full{free} (threshold {limit}%)"
                            ),
                        )
                    })
                })
                .collect()
        }
        AlertWhen::PlanPending => pending
            .iter()
            .map(|(id, summary)| {
                (
                    id.clone(),
                    format!("an AI agent's change waits for approval: {summary}"),
                )
            })
            .collect(),
        AlertWhen::UpstreamDown => b
            .upstreams()
            .into_iter()
            .filter(|u| u.breaker == "open")
            .map(|u| {
                let s = upstream_down_text(&u.name, &u.endpoint);
                (u.name, s)
            })
            .collect(),
        AlertWhen::NodeDown => {
            let c = b.cluster();
            c.nodes
                .into_iter()
                .filter(|n| !n.this_node && !n.ephemeral && !n.connected && !Paused::node(n))
                .map(|n| {
                    let name = if n.site.is_empty() {
                        n.node_id.clone()
                    } else {
                        n.site.clone()
                    };
                    let s = format!(
                        "cluster node {name} is unreachable (last seen {} s ago)",
                        n.last_seen_seconds_ago
                    );
                    (name, s)
                })
                .collect()
        }
        AlertWhen::ListFailing => b
            .lists()
            .into_iter()
            .filter(|l| l.enabled && l.error.is_some())
            .map(|l| {
                // REQ: FLT-004 (ADR-180) — a local file's error stays on the node.
                let s = crate::health::list_failing_summary(&l);
                (l.name, s)
            })
            .collect(),
        // REQ: OBS-023 (T12.3) — downloads fine, but the content stopped changing.
        AlertWhen::ListStale => b
            .lists()
            .into_iter()
            .filter(|l| l.enabled && l.error.is_none())
            .filter_map(|l| {
                let days = l.stale_days?;
                let s = format!(
                    "list {} hasn't changed in {days} days: its source may be abandoned",
                    l.name
                );
                Some((l.name, s))
            })
            .collect(),
        // REQ: OBS-013, OBS-014 — every node's findings (federated), except ones someone
        // already acknowledged.
        // REQ: OBS-036 — informational findings only for a rule that asks for them by kind.
        AlertWhen::Anomaly | AlertWhen::ChattyLoop => b
            .anomalies(now.saturating_sub(3600))
            .into_iter()
            .filter(|f| f.acknowledged.is_none())
            // REQ: OBS-038 — a finding a mute matched never alerts.
            .filter(|f| f.muted_by.is_none())
            .filter(|f| {
                if rule.when == AlertWhen::ChattyLoop {
                    f.kind == "chatty_loop"
                } else {
                    !f.informational
                }
            })
            .map(|f| {
                let who = f.client_name.clone().unwrap_or_else(|| f.client.clone());
                let key = format!(
                    "{}|{}|{}|{}",
                    f.kind,
                    f.client,
                    f.domain.as_deref().unwrap_or(""),
                    f.window_start
                );
                (key, format!("{who}: {}", f.detail))
            })
            .collect(),
        AlertWhen::ServfailRate => {
            // REQ: OPS-010 — the share of the nodes not in maintenance (a standalone node in
            // maintenance has none).
            if m.me && m.without.is_none() {
                return Vec::new();
            }
            let b = m.without.as_deref().unwrap_or(b);
            let buckets = b.timeseries(Step::Minute, now.saturating_sub(300), now);
            let total: u64 = buckets.iter().map(|x| u64::from(x.total)).sum();
            let servfail: u64 = buckets
                .iter()
                .map(|x| u64::from(x.by_rcode.get("SERVFAIL").copied().unwrap_or(0)))
                .sum();
            let threshold = rule.threshold.unwrap_or(5.0);
            #[allow(clippy::cast_precision_loss)] // query counts
            let pct = if total > 0 {
                servfail as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            if total >= 50 && pct > threshold {
                vec![(
                    "servfail".to_owned(),
                    format!(
                        "SERVFAIL for {pct:.1}% of {total} queries in the last 5 minutes (threshold {threshold}%)"
                    ),
                )]
            } else {
                Vec::new()
            }
        }
        // REQ: OBS-020 (ADR-107) — every node's probes and certificates.
        AlertWhen::ProbeFailing => b
            .probes()
            .into_iter()
            .filter(|p| {
                p.skipped.is_none() && p.consecutive_failures >= crate::probes::FAILING_AFTER
            })
            .map(|p| {
                let node = p.node.clone().unwrap_or_else(|| "this node".to_owned());
                (node, p)
            })
            .filter(|(node, _)| !m.label(node))
            .map(|(node, p)| {
                (
                    format!("{node}|{}", p.target),
                    format!(
                        "{} on {node} doesn't answer its probe ({} in a row: {})",
                        p.target,
                        p.consecutive_failures,
                        p.error.as_deref().unwrap_or("no answer")
                    ),
                )
            })
            .collect(),
        AlertWhen::CertExpiring => {
            let days = rule.threshold.unwrap_or(14.0);
            b.probes()
                .into_iter()
                .filter_map(|p| {
                    let left = p.cert_days_left?;
                    #[allow(clippy::cast_precision_loss)] // days
                    let soon = (left as f64) < days;
                    let node = p.node.clone().unwrap_or_else(|| "this node".to_owned());
                    (soon && !m.label(&node)).then(|| {
                        let when = if left < 0 {
                            format!("expired {} day(s) ago", -left)
                        } else {
                            format!("expires in {left} day(s)")
                        };
                        (
                            format!("{node}|{}", p.target),
                            format!("the certificate of {} on {node} {when}", p.target),
                        )
                    })
                })
                .collect()
        }
        // REQ: OBS-016 (ADR-105) — an objective spending its error budget fast (every node).
        AlertWhen::SloBurn => {
            let s = b.slo_settings();
            if !s.enabled {
                return Vec::new();
            }
            let minutes = b.timeseries(
                Step::Minute,
                now.saturating_sub(wayline_api::slo::MINUTE_SPAN_S),
                now + 1,
            );
            wayline_api::slo::burning(&s, now, &minutes)
                .into_iter()
                .map(|(name, _, summary)| (name, summary))
                .collect()
        }
        // REQ: CLU-013 — once per failed version; and while pinned.
        AlertWhen::RolloutFailed => b
            .cluster()
            .rollout
            .and_then(|r| r.last_failure)
            .map(|f| {
                (
                    f.version.clone(),
                    format!(
                        "a staged rollout failed: version {} ({}); the cluster is pinned to the version before it",
                        f.version, f.reason
                    ),
                )
            })
            .into_iter()
            .collect(),
        AlertWhen::ClusterPinned => b
            .cluster()
            .rollout
            .and_then(|r| r.pinned)
            .map(|p| {
                (
                    "cluster".to_owned(),
                    format!(
                        "the cluster is pinned to version {} since {} by {}: {}",
                        p.to, p.since, p.by, p.reason
                    ),
                )
            })
            .into_iter()
            .collect(),
        // REQ: OPS-010 — once when a node enters maintenance, resolved when it leaves.
        AlertWhen::Maintenance => m
            .windows
            .iter()
            .map(|w| {
                let node = w.node.clone().unwrap_or_else(|| "this node".to_owned());
                let s = format!(
                    "{node} is in maintenance until {} ({}), started by {}; it keeps answering DNS",
                    time_text(now + w.seconds_left),
                    w.reason,
                    w.by
                );
                (node, s)
            })
            .collect(),
        AlertWhen::UpdateAvailable => {
            let u = b.system_info().update;
            match (u.state.as_str(), u.latest) {
                ("available", Some(v)) => vec![(
                    v.clone(),
                    format!("Wayline {v} is available. {}", u.how),
                )],
                _ => Vec::new(),
            }
        }
        AlertWhen::DrillReport => drill_reports(b, now),
    }
}

/// REQ: CLU-004, CLU-014 (ADR-174) — how long the drill-report alert waits for the drill
/// reports; the bridge adds its 250 ms grace. The alert runs only on the primary or a standalone
/// node (`run`), where the read asks each member for 2 s at most (`drill::READ_DEADLINE`) and
/// relays nothing (`drill::via_primary` is a replica's): a second to spare. A node that stops being
/// the primary during the round relays through the new one, 2.5 s (its 2 s and a hop), which
/// still fits.
const DRILL_READ_DEADLINE: Duration = Duration::from_secs(3);

/// REQ: CLU-014 (owner 2026-10-19) — the `drill_report` alert's subjects: once per drill report,
/// from every node, for reports that ended in the last 2 hours (a restart doesn't send old ones
/// again). Blocking: run it on a blocking-pool thread, as [`observe`] is.
pub(crate) fn drill_reports(b: &dyn Backend, now: u64) -> Observed {
    let Ok(h) = tokio::runtime::Handle::try_current() else {
        return Vec::new();
    };
    // REQ: CLU-004 (ADR-174's known leftover; GitHub issue #7) — through the bridge, with a
    // deadline of the operating system's, never `Handle::block_on`: a runtime that can't run the
    // read costs this round its reports (each is sent once, so the next round sends it), never
    // this thread for as long as the runtime is stuck. The debug log says why a round had none.
    let page = crate::federated::read_within(
        &h,
        "the drill reports",
        b.drills(20, 0),
        DRILL_READ_DEADLINE,
    )
    .unwrap_or_default();
    let since = i64::try_from(now).unwrap_or(i64::MAX) - 2 * 3600;
    page.items
        .into_iter()
        .filter(|d| d.status == "complete")
        .filter(|d| {
            d.ended
                .as_deref()
                .and_then(wayline_config::parse_rfc3339)
                .is_some_and(|t| t >= since)
        })
        .map(|d| (d.id.clone(), drill_text(&d)))
        .collect()
}

/// REQ: API-002, FLT-004 (ADR-261) — the `upstream_down` alert's sentence. It goes to a webhook, a
/// chat or a topic, so the address is named without the credentials in it (a DoH token in the
/// query, a login in the user part).
fn upstream_down_text(name: &str, endpoint: &str) -> String {
    format!(
        "upstream {name} ({}) isn't answering: its circuit breaker is open",
        wayline_api::secret_fields::hide_url_credentials(endpoint)
    )
}

/// REQ: CLU-014 — a drill report in one sentence (the `drill_report` alert).
fn drill_text(d: &wayline_api::model::DrillSummary) -> String {
    let how = if d.by == "schedule" {
        "scheduled failover drill"
    } else {
        "failover drill"
    };
    let coverage = d
        .coverage_percent
        .map_or_else(String::new, |c| format!("; coverage {c:.0} %"));
    let missing = if d.missing_nodes.is_empty() {
        String::new()
    } else {
        format!(" (no answer from {})", d.missing_nodes.join(", "))
    };
    format!(
        "{how} on {} ({}): {} followed, {} stuck, {} quiet{coverage}{missing}. The report: Cluster → Drills.",
        d.node, d.targets, d.followed, d.stuck, d.quiet
    )
}

/// The message for a destination: (body, content type, extra headers).
fn render(
    d: &AlertDestination,
    token: Option<&str>,
    rule: &str,
    n: &Notice,
    node: &str,
) -> (String, &'static str, Vec<(String, String)>) {
    let state = if n.firing { "firing" } else { "resolved" };
    let title = if n.firing {
        format!("{rule}: {}", n.subject)
    } else {
        format!("Resolved: {rule}: {}", n.subject)
    };
    let text = if n.firing {
        n.summary.clone()
    } else {
        format!("Cleared: {}", n.summary)
    };
    match d.kind {
        AlertKind::Webhook => (
            serde_json::json!({
                "rule": rule, "status": state, "subject": n.subject, "summary": n.summary,
                "node": node, "time": crate::pipeline::unix_now(),
            })
            .to_string(),
            "application/json",
            Vec::new(),
        ),
        AlertKind::Ntfy => {
            let mut h = vec![
                ("Title".to_owned(), title),
                ("Priority".to_owned(), if n.firing { "high" } else { "default" }.to_owned()),
                ("Tags".to_owned(), if n.firing { "warning" } else { "white_check_mark" }.to_owned()),
            ];
            if let Some(t) = token {
                h.push(("Authorization".to_owned(), format!("Bearer {t}")));
            }
            (text, "text/plain", h)
        }
        AlertKind::Gotify => (
            serde_json::json!({ "title": title, "message": text, "priority": if n.firing { 8 } else { 4 } }).to_string(),
            "application/json",
            Vec::new(),
        ),
        AlertKind::Telegram => (format!("{title}\n{text}"), "text/plain", Vec::new()),
        AlertKind::Slack => (
            serde_json::json!({ "text": format!("*{title}*\n{text}") }).to_string(),
            "application/json",
            Vec::new(),
        ),
        // Sent by `deliver_email`, not as HTTP.
        AlertKind::Email => (text, "text/plain", Vec::new()),
    }
}

/// REQ: OBS-010 (T9.4) — an alert as an email.
async fn deliver_email(
    d: &AlertDestination,
    rule: &str,
    n: &Notice,
    node: &str,
) -> Result<(), String> {
    let (host, port, security) = crate::smtp::parse_url(d.url.as_str())?;
    let login = match (&d.username, &d.password_file) {
        (Some(u), Some(f)) => Some((
            u.to_string(),
            std::fs::read_to_string(f.as_str())
                .map_err(|e| format!("{}: {e}", f.as_str()))?
                .trim()
                .to_owned(),
        )),
        _ => None,
    };
    let extra_roots = match &d.tls_ca {
        Some(f) => {
            use rustls::pki_types::pem::PemObject as _;
            rustls::pki_types::CertificateDer::pem_file_iter(f.as_str())
                .map_err(|e| format!("{}: {e}", f.as_str()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("{}: {e}", f.as_str()))?
        }
        None => Vec::new(),
    };
    let subject = if n.firing {
        format!("[Wayline] {rule}: {}", n.subject)
    } else {
        format!("[Wayline] Resolved: {rule}: {}", n.subject)
    };
    let body = format!(
        "{}\n\nRule: {rule}\nStatus: {}\nSubject: {}\nNode: {node}\nTime: {}\n\n-- \nSent by Wayline alerts ([alerts] in the configuration).\n",
        if n.firing {
            n.summary.clone()
        } else {
            format!("Cleared: {}", n.summary)
        },
        if n.firing { "firing" } else { "resolved" },
        n.subject,
        crate::alerts::time_text(crate::pipeline::unix_now()),
    );
    let server = crate::smtp::Server {
        host,
        port,
        security,
        login,
        extra_roots,
    };
    let m = crate::smtp::Message {
        from: d.from.as_ref().map(ToString::to_string).unwrap_or_default(),
        to: d.to.iter().map(ToString::to_string).collect(),
        subject,
        body,
    };
    tokio::time::timeout(Duration::from_secs(60), crate::smtp::send(&server, &m))
        .await
        .map_err(|_| "timed out".to_owned())?
}

/// `2026-10-06 17:05:52 UTC`.
pub(crate) fn time_text(unix: u64) -> String {
    let t = wayline_store::qlog::format_ts(unix.saturating_mul(1_000_000));
    t.get(..19)
        .map_or(t.clone(), |s| format!("{} UTC", s.replace('T', " ")))
}

/// REQ: OBS-010 — Telegram counts characters in the complete plain-text message. REQ: OBS-010
/// (ADR-209) — link previews are off, so a name in an alert (a device's, a domain a device asked
/// for) never makes Telegram fetch it.
fn telegram_payload(chat: &str, text: &str) -> Result<String, String> {
    if text.chars().count() > 4096 {
        return Err("the message is longer than Telegram's 4096 characters".into());
    }
    Ok(serde_json::json!({
        "chat_id": chat,
        "text": text,
        "link_preview_options": {"is_disabled": true},
    })
    .to_string())
}

/// REQ: OBS-010 (ADR-209) — where Telegram messages go, always (tests point a delivery at a local
/// fake instead, through [`deliver_with`]).
const TELEGRAM_API: &str = "https://api.telegram.org";

/// REQ: OBS-010 (ADR-209) — the Bot API address at `api` for `token` (what the token file holds),
/// which goes in the path: anything but `<digits>:<letters, digits, - and _>` is refused, without
/// repeating it.
fn telegram_url(api: &str, token: &str) -> Result<String, String> {
    let token = token.trim();
    let valid = token.split_once(':').is_some_and(|(id, key)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    });
    if !valid {
        return Err("`bot_token_file` doesn't hold a Telegram bot token".into());
    }
    Ok(format!("{api}/bot{token}/sendMessage"))
}

/// REQ: OBS-010 (ADR-209) — the most `bot_token_file` may hold, in bytes (a bot token is about 46).
const BOT_TOKEN_FILE_MAX: u64 = 4096;

/// REQ: OBS-010 (ADR-209) — what `bot_token_file` at `path` holds. It must be a regular file of
/// at most [`BOT_TOKEN_FILE_MAX`] bytes, checked before it is opened, so a FIFO or a device is
/// refused and never opened. The open never waits (what the name points at may change after the
/// check), the file is checked again as opened, and at most one byte more than the limit is read.
/// Blocking: the delivery calls it on a blocking thread. The errors name the path, never what the
/// file holds.
fn read_bot_token(path: &str) -> Result<String, String> {
    use std::io::Read as _;
    let not_regular = || format!("{path}: not a regular file (`bot_token_file` must name one)");
    let too_big = || {
        format!(
            "{path}: larger than {BOT_TOKEN_FILE_MAX} bytes (`bot_token_file` holds only the bot's token)"
        )
    };
    let meta = std::fs::metadata(path).map_err(|e| format!("{path}: {e}"))?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    if meta.len() > BOT_TOKEN_FILE_MAX {
        return Err(too_big());
    }
    let file = open_without_waiting(path).map_err(|e| format!("{path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("{path}: {e}"))?
        .is_file()
    {
        return Err(not_regular());
    }
    let mut held = Vec::new();
    file.take(BOT_TOKEN_FILE_MAX + 1)
        .read_to_end(&mut held)
        .map_err(|e| format!("{path}: {e}"))?;
    if !u64::try_from(held.len()).is_ok_and(|n| n <= BOT_TOKEN_FILE_MAX) {
        return Err(too_big());
    }
    String::from_utf8(held).map_err(|_| format!("{path}: not UTF-8 text"))
}

/// Opens `path` to read without waiting: a FIFO put there after the check opens at once (and is
/// refused as not a regular file) instead of blocking until a writer comes.
#[cfg(unix)]
fn open_without_waiting(path: &str) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_without_waiting(path: &str) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// REQ: OBS-010 (ADR-209) — why the Bot API refused a message, in its own words when it gives
/// them (`chat not found`, `Too Many Requests: retry after 5`), on one line. The description is
/// cleaned first: control characters become spaces, and the Unicode bidirectional controls
/// (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069) and the line and paragraph
/// separators (U+2028, U+2029) are left out, so the line reads in the order it was sent. Then the
/// secret part of `token` (what the token file holds), should the description quote it, becomes
/// `(token)`; then it is trimmed and cut to 200 characters. A description with nothing left gives
/// the status alone (`HTTP 400 Bad Request`).
fn telegram_error(status: http::StatusCode, body: &[u8], token: &str) -> String {
    let key = token
        .trim()
        .split_once(':')
        .map_or("", |(_, key)| key)
        .trim();
    let said = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| Some(v.get("description")?.as_str()?.to_owned()))
        .map(|s| {
            let cleaned: String = s
                .chars()
                .filter(|c| {
                    !matches!(
                        c,
                        '\u{061c}'
                            | '\u{200e}'
                            | '\u{200f}'
                            | '\u{2028}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                    )
                })
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let cleaned = if key.is_empty() {
                cleaned
            } else {
                cleaned.replace(key, "(token)")
            };
            cleaned.trim().chars().take(200).collect::<String>()
        })
        .filter(|s| !s.is_empty());
    match said {
        // The code alone: Telegram's description starts with the reason phrase already.
        Some(s) => format!("HTTP {}: {s}", status.as_u16()),
        None => format!("HTTP {status}"),
    }
}

/// Sends one alert to one destination.
async fn deliver(
    client: &wayline_filter::fetch::Client,
    d: &AlertDestination,
    rule: &str,
    n: &Notice,
    node: &str,
) -> Result<(), String> {
    deliver_with(client, d, rule, n, node, TELEGRAM_API).await
}

/// [`deliver`], with Telegram's messages sent to `telegram_api` (always [`TELEGRAM_API`] outside
/// tests).
async fn deliver_with(
    client: &wayline_filter::fetch::Client,
    d: &AlertDestination,
    rule: &str,
    n: &Notice,
    node: &str,
    telegram_api: &str,
) -> Result<(), String> {
    if d.kind == AlertKind::Email {
        return deliver_email(d, rule, n, node).await;
    }
    // REQ: OBS-010 — only ntfy and Gotify send a token: other kinds never read `token_file`.
    let token = match (&d.token_file, d.kind) {
        (Some(f), AlertKind::Ntfy | AlertKind::Gotify) => Some(
            std::fs::read_to_string(f.as_str())
                .map_err(|e| format!("{}: {e}", f.as_str()))?
                .trim()
                .to_owned(),
        ),
        _ => None,
    };
    // The delivery's 10 s: Telegram's token read and the request share them.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut body, mut ct, headers) = render(d, token.as_deref(), rule, n, node);
    let mut url = d.url.to_string();
    // Telegram's bot token, kept to leave it out of a refusal's text.
    let mut bot_token = String::new();
    if d.kind == AlertKind::Telegram {
        let chat = d.chat_id.as_ref().ok_or("set chat_id")?;
        body = telegram_payload(chat.as_str(), &body)?;
        let path = d
            .bot_token_file
            .as_ref()
            .ok_or("set bot_token_file")?
            .to_string();
        // REQ: OBS-010 (ADR-209) — read on a blocking thread, never on a runtime worker, and
        // within the delivery's time.
        let read = tokio::task::spawn_blocking(move || read_bot_token(&path));
        let secret = match tokio::time::timeout_at(deadline, read).await {
            Ok(Ok(held)) => held?,
            Ok(Err(_)) => return Err("reading `bot_token_file` failed".to_owned()),
            Err(_) => return Err("timed out reading `bot_token_file`".to_owned()),
        };
        url = telegram_url(telegram_api, &secret)?;
        bot_token = secret;
        ct = "application/json";
    }
    if d.kind == AlertKind::Gotify {
        url = format!(
            "{}/message?token={}",
            url.trim_end_matches('/'),
            token.as_deref().unwrap_or_default()
        );
    }
    let mut req = http::Request::post(url)
        .header("content-type", ct)
        .header("user-agent", "Wayline");
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let req = req.body(body.into_bytes()).map_err(|e| e.to_string())?;
    let resp = tokio::time::timeout_at(deadline, client.request(req, 64 * 1024))
        .await
        .map_err(|_| "timed out".to_owned())?
        // The client's errors name the host, never the path or the query (which hold a token).
        .map_err(|e| e.message)?;
    if resp.status().is_success() {
        Ok(())
    } else if d.kind == AlertKind::Telegram {
        Err(telegram_error(resp.status(), resp.body(), &bot_token))
    } else {
        Err(format!("HTTP {}", resp.status()))
    }
}

/// REQ: OBS-010 (T9.6) — the status API's view after a check.
fn publish_status(
    sources: &crate::http::Sources,
    engine: &Engine,
    rules: &[AlertRule],
    cfg: &Config,
    primary: bool,
    paused: &Paused,
) {
    let mut s = sources
        .alerts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    s.evaluating = primary;
    // REQ: OPS-010 — the Alerts page says whose alerts are paused, until when.
    s.maintenance.clone_from(&paused.windows);
    s.firing = if s.evaluating {
        engine.firing_now(rules)
    } else {
        Vec::new()
    };
    let names: Vec<&str> = cfg
        .alerts
        .destination
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    s.deliveries
        .retain(|x| names.contains(&x.destination.as_str()));
}

/// REQ: OBS-010 (T9.5) — plans waiting for approval on this node, as `(id, summary)`.
fn pending_plans(sources: &crate::http::Sources) -> Vec<(String, String)> {
    sources
        .auth
        .get()
        .map(|a| {
            a.plans()
                .list(None)
                .into_iter()
                .filter(|p| p.state == "pending")
                .map(|p| (p.id, format!("{} (by {})", p.summary, p.requested_by)))
                .collect()
        })
        .unwrap_or_default()
}

/// REQ: OPS-010 — which nodes are in maintenance now (from heartbeats, or this node's own
/// window when standalone), and the reads without them.
async fn paused_now(
    sources: &Arc<crate::http::Sources>,
    backend: &wayline_api::Shared,
    federated: Option<&Arc<crate::federated::Federated>>,
) -> Arc<Paused> {
    let (b, fed, src) = (Arc::clone(backend), federated.cloned(), Arc::clone(sources));
    let paused = tokio::task::spawn_blocking(move || {
        let now = crate::maintenance::now_ms();
        let mut paused = Paused::new(
            &b.cluster(),
            src.maintenance
                .current(now)
                .map(|w| crate::maintenance::api_window(&w.cluster_window(), now, None)),
            &crate::maintenance::label(&src),
        );
        if let Some(fed) = fed.filter(|_| !paused.ids.is_empty()) {
            paused.without = Some(Arc::new(fed.excluding(&paused.ids)));
        }
        paused
    })
    .await
    .unwrap_or_default();
    Arc::new(paused)
}

/// The alert task: every `interval_secs`, evaluate (on the primary or a standalone node) and
/// send what started or cleared.
pub(crate) async fn run(
    sources: Arc<crate::http::Sources>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let local: wayline_api::Shared = Arc::new(crate::api_backend::ApiBackend {
        src: Arc::clone(&sources),
    });
    let federated = sources.cluster.as_ref().map(|c| {
        Arc::new(crate::federated::Federated::new(
            local.clone(),
            Arc::clone(c),
        ))
    });
    let backend: wayline_api::Shared = match &federated {
        Some(f) => Arc::clone(f) as wayline_api::Shared,
        None => local,
    };
    let client = match wayline_filter::fetch::Client::new(
        Arc::new(wayline_filter::fetch::SystemResolver),
        &[],
    ) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            warn!("alerts disabled: {e}");
            return;
        }
    };
    let mut engine = Engine::default();
    let mut rules_for: Option<Vec<AlertRule>> = None;
    let mut refusals = Refusals::default();
    loop {
        let cfg: Arc<Config> = sources.config.load_full();
        let interval = Duration::from_secs(u64::from(cfg.alerts.interval_secs.max(5)));
        refusals.refresh(&sources, &cfg).await;
        let rules: Vec<AlertRule> = cfg
            .alerts
            .rule
            .iter()
            .filter(|r| r.enabled)
            .cloned()
            .collect();
        // New rules: start over (indexes changed).
        if rules_for.as_ref() != Some(&rules) {
            engine = Engine::default();
            rules_for = Some(rules.clone());
        }
        let primary = sources.cluster.as_ref().is_none_or(|c| c.is_primary());
        let paused = paused_now(&sources, &backend, federated.as_ref()).await;
        if primary && !rules.is_empty() {
            let now = crate::pipeline::unix_now();
            let b = Arc::clone(&backend);
            let rs = rules.clone();
            let in_maintenance = Arc::clone(&paused);
            let pending = pending_plans(&sources);
            let observed = tokio::task::spawn_blocking(move || {
                rs.iter()
                    .map(|r| observe(b.as_ref(), r, now, &pending, &in_maintenance))
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let node = crate::http::node_name(&cfg);
            for n in engine.step_with(now, &rules, &observed, &paused) {
                let rule = &rules[n.rule];
                info!(rule = %rule.name, subject = %n.subject, firing = n.firing, "alert");
                for to in &rule.to {
                    let Some(d) = cfg
                        .alerts
                        .destination
                        .iter()
                        .find(|d| d.name == *to)
                        .cloned()
                    else {
                        continue;
                    };
                    // REQ: OBS-010 (ADR-179) — not read, not sent; the Alerts page says why.
                    if let Some(why) = refusals.reason(d.name.as_str()) {
                        record_delivery(&sources, d.name.as_str(), &Err(why.to_owned()));
                        continue;
                    }
                    let (client, rname, n, node, src) = (
                        Arc::clone(&client),
                        rule.name.to_string(),
                        n.clone(),
                        node.clone(),
                        Arc::clone(&sources),
                    );
                    tokio::spawn(async move {
                        let r = deliver(&client, &d, &rname, &n, &node).await;
                        if let Err(e) = &r {
                            warn!(destination = %d.name, error = %e, "alert not delivered");
                        }
                        record_delivery(&src, d.name.as_str(), &r);
                    });
                }
            }
        }
        publish_status(&sources, &engine, &rules, &cfg, primary, &paused);
        tokio::select! {
            _ = stop.changed() => return,
            () = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // REQ: API-002, FLT-004 (ADR-261) — an alert about an upstream that stopped answering names its
    // address without a token in the query or a password in the user part.
    #[test]
    fn api_002_the_upstream_down_alert_names_no_credentials() {
        let t = upstream_down_text(
            "work",
            "https://u:SECRET4@dns.example/dns-query?token=SECRET5",
        );
        assert_eq!(
            t,
            "upstream work (https://u:(hidden)@dns.example/dns-query?token=(hidden)) isn't answering: its circuit breaker is open"
        );
        assert_eq!(
            upstream_down_text("plain", "udp://9.9.9.9:53"),
            "upstream plain (udp://9.9.9.9:53) isn't answering: its circuit breaker is open"
        );
    }

    // REQ: CLU-014 (owner 2026-10-19) — a drill report goes out once (a one-off, like a failed
    // rollout), saying scheduled or not, the counts, coverage, and missing nodes.
    #[test]
    fn clu_014_drill_report_alert() {
        assert!(one_off(AlertWhen::DrillReport));
        let d = wayline_api::model::DrillSummary {
            node: "home-pi".into(),
            targets: "everyone".into(),
            by: "schedule".into(),
            followed: 9,
            stuck: 1,
            quiet: 4,
            coverage_percent: Some(90.0),
            missing_nodes: vec!["wayline-resolver-x".into()],
            ..Default::default()
        };
        let t = drill_text(&d);
        assert!(t.starts_with("scheduled failover drill on home-pi (everyone): 9 followed, 1 stuck, 4 quiet; coverage 90 %"), "{t}");
        assert!(t.contains("no answer from wayline-resolver-x"), "{t}");
        let mut e = Engine::default();
        let rules = [rule(AlertWhen::DrillReport, 0)];
        let seen = vec![vec![("d1".to_owned(), t.clone())]];
        assert_eq!(e.step(100, &rules, &seen).len(), 1);
        assert!(e.step(200, &rules, &seen).is_empty(), "once");
    }

    fn rule(when: AlertWhen, for_secs: u32) -> AlertRule {
        AlertRule {
            name: wayline_config::SafeString::new("r").unwrap(),
            when,
            for_secs,
            threshold: None,
            to: Vec::new(),
            enabled: true,
        }
    }

    fn seen(subjects: &[&str]) -> Observed {
        subjects
            .iter()
            .map(|s| ((*s).to_owned(), format!("{s} is down")))
            .collect()
    }

    /// REQ: OBS-010 — an alert starts once a condition has held `for_secs`, once per subject,
    /// and clears when it stops; one-off conditions go out once each.
    #[test]
    fn obs_010_alerts_start_after_for_and_clear() {
        let rules = vec![
            rule(AlertWhen::UpstreamDown, 60),
            rule(AlertWhen::Anomaly, 0),
        ];
        let mut e = Engine::default();
        assert!(
            e.step(1000, &rules, &[seen(&["quad9"]), seen(&[])])
                .is_empty(),
            "not for 60 s yet"
        );
        assert!(
            e.step(1030, &rules, &[seen(&["quad9"]), seen(&[])])
                .is_empty(),
            "still not"
        );
        let n = e.step(1060, &rules, &[seen(&["quad9"]), seen(&["tv-burst"])]);
        assert_eq!(n.len(), 2);
        assert!(n.iter().all(|x| x.firing));
        assert!(
            e.step(1090, &rules, &[seen(&["quad9"]), seen(&["tv-burst"])])
                .is_empty(),
            "sent once"
        );
        let n = e.step(1120, &rules, &[seen(&[]), seen(&["tv-burst"])]);
        assert_eq!(
            n,
            vec![Notice {
                rule: 0,
                subject: "quad9".into(),
                summary: "quad9 is down".into(),
                firing: false
            }]
        );
        // A blip shorter than `for_secs` never alerts.
        assert!(
            e.step(1150, &rules, &[seen(&["cloudflare"]), seen(&[])])
                .is_empty(),
            "too soon"
        );
        assert!(
            e.step(1180, &rules, &[seen(&[]), seen(&[])]).is_empty(),
            "never fired"
        );
        assert!(
            e.step(1300, &rules, &[seen(&["cloudflare"]), seen(&[])])
                .is_empty(),
            "the timer restarted"
        );
    }

    /// REQ: OBS-036 — the `anomaly` rule leaves informational findings out; `chatty_loop`
    /// takes only those.
    #[test]
    fn obs_036_chatty_loops_alert_only_by_kind() {
        let finding = |kind: &str, informational: bool| wayline_api::model::AnomalyFinding {
            id: kind.into(),
            kind: kind.into(),
            client: "192.168.2.14".into(),
            client_name: None,
            domain: Some("ntp.org".into()),
            window_start: "2026-10-17T03:00:00.000Z".into(),
            window_seconds: 3600,
            observed: 1440.0,
            baseline: 2.5,
            spread: 98.0,
            threshold: 120.0,
            detail: format!("{kind} detail"),
            nodes: Vec::new(),
            acknowledged: None,
            rhythm: None,
            informational,
            muted_by: None,
            storm_mute: None,
        };
        let b = Stub {
            view: wayline_api::model::ClusterView {
                enabled: false,
                cluster_id: None,
                name: None,
                this_node: None,
                newest_config_seq: 0,
                healthy: true,
                checks: Vec::new(),
                nodes: Vec::new(),
                events: Vec::new(),
                authority: None,
                conflicts: Vec::new(),
                failover: None,
                source: None,
                host: None,
                rollout: None,
            },
            probes: Vec::new(),
            findings: vec![finding("beacon", false), finding("chatty_loop", true)],
        };
        let o = |w: AlertWhen| observe(&b, &rule(w, 0), 1000, &[], &Paused::default());
        let anomaly = o(AlertWhen::Anomaly);
        let chatty = o(AlertWhen::ChattyLoop);
        assert_eq!(anomaly.len(), 1, "{anomaly:?}");
        assert!(anomaly.iter().all(|(k, _)| k.starts_with("beacon|")));
        assert_eq!(chatty.len(), 1, "{chatty:?}");
        assert!(chatty.iter().all(|(k, _)| k.starts_with("chatty_loop|")));
    }

    /// REQ: OBS-013, OBS-009 (ADR-186) — a sweep of private reverse names is counted, not
    /// informational: the `anomaly` rule takes it, as it takes a storm; `chatty_loop` doesn't.
    #[test]
    fn obs_013_the_anomaly_rule_alerts_on_a_reverse_sweep() {
        let sweep = wayline_api::model::AnomalyFinding {
            id: "reverse_sweep".into(),
            kind: "reverse_sweep".into(),
            client: "192.168.1.30".into(),
            client_name: Some("lg-tv".into()),
            domain: None,
            window_start: "2026-11-23T10:14:00.000Z".into(),
            window_seconds: 60,
            observed: 247.0,
            baseline: 254.0,
            spread: 0.0,
            threshold: 30.0,
            detail: "247 NXDOMAIN answers to reverse lookups of private addresses in a minute"
                .into(),
            nodes: Vec::new(),
            acknowledged: None,
            rhythm: None,
            informational: false,
            muted_by: None,
            storm_mute: None,
        };
        let b = Stub {
            view: wayline_api::model::ClusterView {
                enabled: false,
                cluster_id: None,
                name: None,
                this_node: None,
                newest_config_seq: 0,
                healthy: true,
                checks: Vec::new(),
                nodes: Vec::new(),
                events: Vec::new(),
                authority: None,
                conflicts: Vec::new(),
                failover: None,
                source: None,
                host: None,
                rollout: None,
            },
            probes: Vec::new(),
            findings: vec![sweep],
        };
        let o = |w: AlertWhen| observe(&b, &rule(w, 0), 1000, &[], &Paused::default());
        let anomaly = o(AlertWhen::Anomaly);
        assert_eq!(anomaly.len(), 1, "{anomaly:?}");
        assert!(anomaly[0].0.starts_with("reverse_sweep|192.168.1.30|"));
        assert!(
            anomaly[0].1.starts_with("lg-tv: 247 NXDOMAIN"),
            "{anomaly:?}"
        );
        assert_eq!(o(AlertWhen::ChattyLoop), Vec::<(String, String)>::new());
    }

    /// REQ: OBS-010 (review 04-10) — past the cap, only the oldest one-off subjects are
    /// forgotten: one still being observed isn't sent again.
    #[test]
    fn obs_010_one_off_alerts_forget_only_the_oldest() {
        let rules = vec![rule(AlertWhen::Anomaly, 0)];
        let mut e = Engine::default();
        let all: Vec<String> = (0..=SENT_ONCE_CAP)
            .map(|i| format!("finding-{i}"))
            .collect();
        for chunk in all.chunks(500) {
            let names: Vec<&str> = chunk.iter().map(String::as_str).collect();
            assert_eq!(e.step(0, &rules, &[seen(&names)]).len(), chunk.len());
        }
        let newest = format!("finding-{SENT_ONCE_CAP}");
        assert!(
            e.step(1, &rules, &[seen(&[newest.as_str()])]).is_empty(),
            "still remembered"
        );
        assert_eq!(
            e.step(2, &rules, &[seen(&["finding-0"])]).len(),
            1,
            "the oldest was forgotten"
        );
    }

    /// A read model with a cluster view and probes, nothing else.
    struct Stub {
        view: wayline_api::model::ClusterView,
        probes: Vec<wayline_api::model::ProbeResult>,
        findings: Vec<wayline_api::model::AnomalyFinding>,
    }

    impl Backend for Stub {
        fn system_info(&self) -> wayline_api::model::SystemInfo {
            unreachable!("not read by these rules")
        }
        fn cluster(&self) -> wayline_api::model::ClusterView {
            self.view.clone()
        }
        fn probes(&self) -> Vec<wayline_api::model::ProbeResult> {
            self.probes.clone()
        }
        fn anomalies(&self, _: u64) -> Vec<wayline_api::model::AnomalyFinding> {
            self.findings.clone()
        }
        fn timeseries(&self, _: Step, _: u64, _: u64) -> Vec<wayline_api::model::TimeBucket> {
            Vec::new()
        }
        fn top(
            &self,
            _: wayline_api::model::TopKind,
            _: wayline_api::model::Hour,
            _: usize,
            _: Option<std::net::IpAddr>,
        ) -> Vec<wayline_api::model::TopItem> {
            Vec::new()
        }
        fn latency(
            &self,
            _: wayline_api::model::LatencyBy,
            _: wayline_api::model::Hour,
        ) -> Vec<wayline_api::model::LatencyRow> {
            Vec::new()
        }
        fn queries(
            &self,
            _: &wayline_api::model::QueryParams,
            _: u64,
            _: u64,
            _: usize,
        ) -> Result<wayline_api::model::QueryPage, wayline_api::problem::Problem> {
            Err(wayline_api::problem::Problem::unavailable("stub"))
        }
        fn explain(
            &self,
            _: &wayline_api::model::ExplainParams,
        ) -> Result<wayline_api::model::Explanation, wayline_api::problem::Problem> {
            Err(wayline_api::problem::Problem::unavailable("stub"))
        }
        fn lists(&self) -> Vec<wayline_api::model::ListInfo> {
            Vec::new()
        }
        fn groups(&self) -> Vec<wayline_api::model::GroupInfo> {
            Vec::new()
        }
        fn clients(&self) -> Vec<wayline_api::model::ClientInfo> {
            Vec::new()
        }
        fn upstreams(&self) -> Vec<wayline_api::model::UpstreamInfo> {
            Vec::new()
        }
    }

    /// REQ: CLU-008 (ADR-056) — `sync_lag` names a replica that is behind but never a witness,
    /// which applies no configuration; a witness that isn't connected still raises `node_down`.
    #[test]
    fn clu_008_sync_lag_alert_leaves_a_witness_out() {
        use wayline_api::model::{ClusterNode, ClusterView};
        let node = |id: &str, site: &str| ClusterNode {
            node_id: id.into(),
            site: site.into(),
            connected: true,
            up: true,
            ..ClusterNode::default()
        };
        let mut me = node("id-pi", "home");
        me.this_node = true;
        me.role = "primary".into();
        let mut replica = node("id-hall", "hall");
        replica.config_lag = 3;
        // What a healthy witness reports: version 0, so behind for as long as it runs.
        let mut witness = node("id-attic", "attic");
        witness.witness = true;
        witness.config_lag = 12;
        witness.behind_seconds = Some(86_400);
        let stub = |nodes: Vec<ClusterNode>| Stub {
            view: ClusterView {
                enabled: true,
                cluster_id: None,
                name: None,
                this_node: None,
                newest_config_seq: 12,
                healthy: true,
                checks: Vec::new(),
                nodes,
                events: Vec::new(),
                authority: None,
                conflicts: Vec::new(),
                failover: None,
                source: None,
                rollout: None,
                host: None,
            },
            probes: Vec::new(),
            findings: Vec::new(),
        };
        let o = |b: &Stub, w: AlertWhen| observe(b, &rule(w, 0), 1000, &[], &Paused::default());
        let subjects = |found: &Observed| found.iter().map(|(x, _)| x.clone()).collect::<Vec<_>>();
        let connected = stub(vec![me.clone(), replica.clone(), witness.clone()]);
        assert_eq!(
            o(&connected, AlertWhen::SyncLag),
            [(
                "hall".to_owned(),
                "hall is 3 configuration version(s) behind the primary".to_owned()
            )]
        );
        assert_eq!(o(&connected, AlertWhen::NodeDown), Observed::new());
        // A witness that isn't connected is still reported, by `node_down`.
        witness.connected = false;
        witness.up = false;
        let away = stub(vec![me, replica, witness]);
        assert_eq!(subjects(&o(&away, AlertWhen::SyncLag)), ["hall"]);
        assert_eq!(subjects(&o(&away, AlertWhen::NodeDown)), ["attic"]);
    }

    /// REQ: OPS-010 (ADR-118) — a node in maintenance raises no `node_down` or probe alert;
    /// one that was firing resolves with "(maintenance)"; the `maintenance` rule fires while
    /// it lasts; after the window, `for_secs` counts from zero again.
    #[test]
    #[allow(clippy::too_many_lines)] // one scenario, step by step
    fn ops_010_alerts_skip_nodes_in_maintenance() {
        use wayline_api::model::{ClusterNode, ClusterView, NodeMaintenance, ProbeResult};
        let node = |id: &str, connected: bool| ClusterNode {
            node_id: id.into(),
            site: id.into(),
            connected,
            up: connected,
            ..ClusterNode::default()
        };
        let mut me = node("pi", true);
        me.this_node = true;
        let view = |maint: bool| {
            let mut away = node("pi2", false);
            if maint {
                away.maintenance = Some(NodeMaintenance {
                    until: "2026-10-09T14:00:00Z".into(),
                    reason: "SD card swap".into(),
                    by: "alice".into(),
                    seconds_left: 1800,
                    ..NodeMaintenance::default()
                });
            }
            ClusterView {
                enabled: true,
                cluster_id: None,
                name: None,
                this_node: None,
                newest_config_seq: 0,
                healthy: true,
                checks: Vec::new(),
                nodes: vec![me.clone(), away, node("k3s", false)],
                events: Vec::new(),
                authority: None,
                conflicts: Vec::new(),
                failover: None,
                source: None,
                rollout: None,
                host: None,
            }
        };
        let probe = |who: &str| ProbeResult {
            node: Some(who.into()),
            target: "udp://127.0.0.1:53".into(),
            listener: true,
            consecutive_failures: 3,
            ..ProbeResult::default()
        };
        let stub = |maint: bool| Stub {
            view: view(maint),
            probes: vec![probe("pi2"), probe("k3s")],
            findings: Vec::new(),
        };
        let rules = vec![
            rule(AlertWhen::NodeDown, 60),
            rule(AlertWhen::ProbeFailing, 0),
            rule(AlertWhen::Maintenance, 0),
        ];
        let seen = |backend: &Stub, paused: &Paused| -> Vec<Observed> {
            rules
                .iter()
                .map(|r| observe(backend, r, 1000, &[], paused))
                .collect()
        };
        let subjects = |o: &Observed| o.iter().map(|(x, _)| x.clone()).collect::<Vec<_>>();
        // Before maintenance: both nodes are down and failing their probes.
        let before = stub(false);
        let quiet = Paused::new(&before.view, None, "pi");
        let observed = seen(&before, &quiet);
        assert_eq!(subjects(&observed[0]), ["pi2", "k3s"]);
        assert_eq!(
            subjects(&observed[1]),
            ["pi2|udp://127.0.0.1:53", "k3s|udp://127.0.0.1:53"]
        );
        assert_eq!(observed[2], Observed::new());
        let mut engine = Engine::default();
        engine.step_with(0, &rules, &observed, &quiet);
        assert_eq!(
            engine.step_with(60, &rules, &observed, &quiet).len(),
            2,
            "both node_down alerts fire"
        );
        // pi2 enters maintenance.
        let during = stub(true);
        let paused = Paused::new(&during.view, None, "pi");
        let observed = seen(&during, &paused);
        assert_eq!(subjects(&observed[0]), ["k3s"]);
        assert_eq!(subjects(&observed[1]), ["k3s|udp://127.0.0.1:53"]);
        assert_eq!(subjects(&observed[2]), ["pi2"]);
        assert!(
            observed[2][0].1.contains("SD card swap"),
            "{}",
            observed[2][0].1
        );
        let notices = engine.step_with(90, &rules, &observed, &paused);
        let resolved: Vec<&Notice> = notices.iter().filter(|x| !x.firing).collect();
        assert_eq!(
            resolved.len(),
            2,
            "node_down and the probe, both pi2's: {resolved:?}"
        );
        assert!(
            resolved
                .iter()
                .all(|x| x.subject.starts_with("pi2") && x.summary.ends_with("(maintenance)")),
            "{resolved:?}"
        );
        assert!(
            notices
                .iter()
                .any(|x| x.firing && x.rule == 2 && x.subject == "pi2")
        );
        // Maintenance ends with pi2 still down: node_down counts its 60 s from now.
        let after = stub(false);
        let observed = seen(&after, &quiet);
        let notices = engine.step_with(120, &rules, &observed, &quiet);
        assert!(
            notices.iter().any(|x| !x.firing && x.rule == 2),
            "the maintenance alert resolves"
        );
        assert!(
            !notices.iter().any(|x| x.firing && x.rule == 0),
            "not before for_secs"
        );
        let notices = engine.step_with(180, &rules, &observed, &quiet);
        assert!(
            notices
                .iter()
                .any(|x| x.firing && x.rule == 0 && x.subject == "pi2")
        );
    }

    #[test]
    fn obs_010_telegram_payload_preserves_text_and_checks_character_limit() {
        let text = "é".repeat(4096);
        let json: serde_json::Value =
            serde_json::from_str(&telegram_payload("-1001", &text).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "chat_id": "-1001",
                "text": text,
                "link_preview_options": {"is_disabled": true},
            })
        );
        assert!(
            telegram_payload("-1001", &(text + "x"))
                .unwrap_err()
                .contains("4096")
        );
    }

    /// REQ: OBS-010 (ADR-209) — the token goes in the path, so only a token's characters may, and
    /// a refusal doesn't repeat what the file holds.
    #[test]
    fn obs_010_telegram_url_takes_only_a_bot_token() {
        assert_eq!(
            telegram_url(TELEGRAM_API, " 123456:AA-b_C9\n").unwrap(),
            "https://api.telegram.org/bot123456:AA-b_C9/sendMessage"
        );
        for bad in [
            "",
            "123456",
            ":AAbb",
            "123456:",
            "12a:AAbb",
            "123456:AA/../x",
            "123456:AA?x=1",
            "123456:AA#x",
            "123456:AA bb",
            "123456:AA\nbb",
            "123456:AA:bb",
            "root:x:0:0",
        ] {
            let e = telegram_url(TELEGRAM_API, bad).unwrap_err();
            assert!(e.contains("bot_token_file"), "{bad:?}: {e}");
            assert!(bad.len() < 5 || !e.contains(bad), "{bad:?}: {e}");
        }
    }

    /// REQ: OBS-010 (ADR-209) — a refusal says why in Telegram's words, on one bounded line; a
    /// body that isn't the Bot API's is left out.
    #[test]
    fn obs_010_telegram_error_says_why() {
        let bad = http::StatusCode::BAD_REQUEST;
        let token = "123456:AA-b_C9";
        assert_eq!(
            telegram_error(
                bad,
                br#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#,
                token
            ),
            "HTTP 400: Bad Request: chat not found"
        );
        for body in [
            &b""[..],
            b"<html>proxy</html>",
            br#"{"description":7}"#,
            br#"{"description":" "}"#,
        ] {
            assert_eq!(telegram_error(bad, body, token), "HTTP 400 Bad Request");
        }
        let long = serde_json::json!({ "description": format!("a\r\n{}", "é".repeat(500)) });
        let e = telegram_error(bad, long.to_string().as_bytes(), token);
        assert!(e.chars().count() < 250 && !e.contains(['\r', '\n']), "{e}");
    }

    /// A Telegram destination whose bot token is in `file`.
    fn telegram_to(file: &std::path::Path) -> AlertDestination {
        serde_json::from_value(serde_json::json!({
            "name": "tg", "type": "telegram", "chat_id": "-1001",
            "bot_token_file": file.to_str().unwrap(),
        }))
        .unwrap()
    }

    /// A local fake of the Bot API: its origin, and the one request it takes (the head and the
    /// body), answered with `status` (`200 OK`) and the JSON `answer`.
    async fn bot_api_fake(
        status: &'static str,
        answer: String,
    ) -> (String, tokio::task::JoinHandle<(String, Vec<u8>)>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fake = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", fake.local_addr().unwrap());
        let got = tokio::spawn(async move {
            let (mut s, _) = fake.accept().await.unwrap();
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
            // The head, then as many bytes of body as it says.
            let (head, len) = loop {
                let n = s.read(&mut chunk).await.unwrap();
                assert!(n > 0, "the request ended early");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8(buf[..end].to_vec()).unwrap();
                    let len = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, v)| v.trim().parse::<usize>().unwrap());
                    buf.drain(..end + 4);
                    break (head, len);
                }
            };
            while buf.len() < len {
                let n = s.read(&mut chunk).await.unwrap();
                assert!(n > 0, "the body ended early");
                buf.extend_from_slice(&chunk[..n]);
            }
            let head_out = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                answer.len()
            );
            s.write_all(head_out.as_bytes()).await.unwrap();
            s.write_all(answer.as_bytes()).await.unwrap();
            (head, buf)
        });
        (api, got)
    }

    /// A delivery of a firing `upstreams` alert to a Telegram destination whose token file holds
    /// `123456:AA-b_C9`, sent to `api`.
    async fn deliver_to_bot(api: &str) -> Result<(), String> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bot-token");
        std::fs::write(&file, "123456:AA-b_C9\n").unwrap();
        let client = wayline_filter::fetch::Client::new(
            Arc::new(wayline_filter::fetch::SystemResolver),
            &[],
        )
        .unwrap();
        let n = Notice {
            rule: 0,
            subject: "quad9".into(),
            summary: "quad9 is down, see status.example".into(),
            firing: true,
        };
        deliver_with(&client, &telegram_to(&file), "upstreams", &n, "pi", api).await
    }

    /// REQ: OBS-010 (ADR-209) — a message asks Telegram for no link preview, so a name in an alert
    /// (a device's, a domain a device asked for) never makes Telegram fetch it. Checked on what a
    /// local fake of the Bot API receives: the token in the path, the chat, the text and the option.
    #[tokio::test]
    async fn obs_010_telegram_asks_the_bot_api_for_no_link_preview() {
        let (api, got) = bot_api_fake("200 OK", r#"{"ok":true,"result":{}}"#.to_owned()).await;
        deliver_to_bot(&api).await.unwrap();
        let (head, body) = tokio::time::timeout(Duration::from_secs(10), got)
            .await
            .unwrap()
            .unwrap();
        assert!(
            head.starts_with("POST /bot123456:AA-b_C9/sendMessage HTTP/1.1\r\n"),
            "{head}"
        );
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["link_preview_options"],
            serde_json::json!({"is_disabled": true}),
            "{v}"
        );
        assert_eq!(v["chat_id"], "-1001");
        assert_eq!(
            v["text"],
            "upstreams: quad9\nquad9 is down, see status.example"
        );
    }

    /// REQ: OBS-010 (ADR-209) — a refusal never shows the bot token, even when Telegram's
    /// description quotes it, whole or split by characters that are left out.
    #[tokio::test]
    async fn obs_010_telegram_refusal_never_shows_the_token() {
        for said in [
            "Unauthorized: bot123456:AA-b_C9 isn't valid",
            "Unauthorized: AA\u{200e}-b_\u{2066}C9",
        ] {
            let answer = serde_json::json!({"ok": false, "error_code": 401, "description": said});
            let (api, got) = bot_api_fake("401 Unauthorized", answer.to_string()).await;
            let e = deliver_to_bot(&api).await.unwrap_err();
            got.await.unwrap();
            assert!(e.starts_with("HTTP 401: Unauthorized: "), "{e:?}");
            assert!(!e.contains("AA-b_C9"), "{e:?}");
        }
    }

    /// REQ: OBS-010 (ADR-209) — Telegram's description is cleaned first (the bidirectional controls,
    /// the Arabic letter mark and the line and paragraph separators left out, control characters
    /// turned into spaces), then trimmed, then cut to 200 characters: characters that are left out
    /// don't push the text past the cut, and a description made only of them shows the status alone.
    #[tokio::test]
    async fn obs_010_telegram_refusal_is_cleaned_then_cut() {
        let marks = "\u{200e}\u{2066}".repeat(150);
        let cases = [
            (
                format!("{marks}chat not found"),
                "HTTP 400: chat not found".to_owned(),
            ),
            (marks.clone(), "HTTP 400 Bad Request".to_owned()),
            (
                "chat\u{061c} not\u{2028} found\u{2029}".to_owned(),
                "HTTP 400: chat not found".to_owned(),
            ),
            (
                format!("{}{}", "\u{2066}".repeat(50), "é".repeat(300)),
                format!("HTTP 400: {}", "é".repeat(200)),
            ),
        ];
        for (said, shown) in cases {
            let answer = serde_json::json!({"ok": false, "error_code": 400, "description": said});
            let (api, got) = bot_api_fake("400 Bad Request", answer.to_string()).await;
            let e = deliver_to_bot(&api).await.unwrap_err();
            got.await.unwrap();
            assert_eq!(e, shown);
        }
    }

    /// An origin nothing listens on: a request to it fails at once, and nothing leaves the host.
    fn closed_api() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    /// REQ: OBS-010 (ADR-209) — `bot_token_file` must name a regular file: a FIFO, a device or a
    /// folder is refused before it is opened, at once and saying why (a FIFO with no writer would
    /// otherwise hold the delivery, and a thread, until one came). Bounded: a delivery that waits
    /// fails the test instead of hanging it.
    #[cfg(target_os = "linux")]
    #[test]
    fn obs_010_a_telegram_token_file_must_be_a_regular_file() {
        use rustix::fs::{CWD, FileType, Mode};
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        rustix::fs::mknodat(CWD, &fifo, FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
        let api = closed_api();
        let mut wrong = Vec::new();
        for path in [
            fifo.clone(),
            std::path::PathBuf::from("/dev/null"),
            dir.path().to_owned(),
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            let (d, api) = (telegram_to(&path), api.clone());
            drop(std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let client = wayline_filter::fetch::Client::new(
                    Arc::new(wayline_filter::fetch::SystemResolver),
                    &[],
                )
                .unwrap();
                let n = Notice {
                    rule: 0,
                    subject: "test".into(),
                    summary: "a test".into(),
                    firing: true,
                };
                let _ = tx.send(rt.block_on(deliver_with(&client, &d, "Test", &n, "pi", &api)));
            }));
            match rx.recv_timeout(Duration::from_secs(5)) {
                Err(_) => {
                    // Stuck on the FIFO: a writer lets that read end, and the test fails.
                    if path == fifo {
                        drop(std::fs::OpenOptions::new().write(true).open(&fifo));
                    }
                    wrong.push(format!("{}: the delivery waited 5 s", path.display()));
                }
                Ok(Ok(())) => wrong.push(format!("{}: sent", path.display())),
                Ok(Err(e)) if !e.contains("regular file") => {
                    wrong.push(format!("{}: {e}", path.display()));
                }
                Ok(Err(_)) => {}
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// REQ: OBS-010 (ADR-209) — at most 4 KiB is read from `bot_token_file` (a bot token is about 46
    /// bytes): a larger file is refused before anything is sent, and the error doesn't repeat what
    /// it holds; a file of exactly 4 KiB is read and sent.
    #[tokio::test]
    async fn obs_010_a_telegram_token_file_over_4_kib_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let client = wayline_filter::fetch::Client::new(
            Arc::new(wayline_filter::fetch::SystemResolver),
            &[],
        )
        .unwrap();
        let n = Notice {
            rule: 0,
            subject: "test".into(),
            summary: "a test".into(),
            firing: true,
        };
        let api = closed_api();
        let big = dir.path().join("big");
        std::fs::write(&big, format!("123456:{}", "A".repeat(5000))).unwrap();
        let e = deliver_with(&client, &telegram_to(&big), "Test", &n, "pi", &api)
            .await
            .unwrap_err();
        assert!(e.contains("4096") && !e.contains("AAAA"), "{e}");
        let fits = dir.path().join("fits");
        std::fs::write(&fits, format!("123456:{}", "A".repeat(4096 - 7))).unwrap();
        let e = deliver_with(&client, &telegram_to(&fits), "Test", &n, "pi", &api)
            .await
            .unwrap_err();
        assert!(
            e.starts_with("connect "),
            "read, then sent to a closed port: {e}"
        );
    }

    /// REQ: OBS-010 (ADR-209) — Telegram's description is shown without the Unicode bidirectional
    /// controls and isolates (U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069), which could make
    /// the line on the Alerts page or in the log read in another order than it was sent.
    #[test]
    fn obs_010_telegram_error_leaves_out_bidirectional_controls() {
        let bidi = [
            '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}',
            '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let said = format!(
            "Bad Request: {}chat not found",
            bidi.iter().collect::<String>()
        );
        let body = serde_json::json!({ "description": said }).to_string();
        let e = telegram_error(
            http::StatusCode::BAD_REQUEST,
            body.as_bytes(),
            "123456:AA-b_C9",
        );
        assert!(!e.contains(bidi), "{e:?}");
        assert!(e.ends_with("Bad Request: chat not found"), "{e:?}");
    }

    /// REQ: OBS-010 — destination formats.
    #[test]
    fn obs_010_destination_formats() {
        let d = |kind| AlertDestination {
            name: wayline_config::SafeString::new("d").unwrap(),
            kind,
            url: wayline_config::SafeString::new("https://example.test/x").unwrap(),
            chat_id: None,
            bot_token_file: None,
            token_file: None,
            from: None,
            to: Vec::new(),
            username: None,
            password_file: None,
            tls_ca: None,
        };
        let n = Notice {
            rule: 0,
            subject: "quad9".into(),
            summary: "quad9 is down".into(),
            firing: true,
        };
        let (body, ct, _) = render(&d(AlertKind::Webhook), None, "upstreams", &n, "pi");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (v["status"].as_str(), v["subject"].as_str(), ct),
            (Some("firing"), Some("quad9"), "application/json")
        );
        let (telegram, _, _) = render(&d(AlertKind::Telegram), None, "upstreams", &n, "pi");
        assert_eq!(telegram, "upstreams: quad9\nquad9 is down");
        let (body, ct, h) = render(&d(AlertKind::Ntfy), Some("tk"), "upstreams", &n, "pi");
        assert_eq!((body.as_str(), ct), ("quad9 is down", "text/plain"));
        assert!(h.contains(&("Title".into(), "upstreams: quad9".into())));
        assert!(h.contains(&("Authorization".into(), "Bearer tk".into())));
        let (body, _, _) = render(
            &d(AlertKind::Slack),
            None,
            "upstreams",
            &Notice { firing: false, ..n },
            "pi",
        );
        assert!(body.contains("Resolved: upstreams: quad9"), "{body}");
    }

    /// REQ: OBS-010 (ADR-179) — the destinations not to send to are those in effect whose
    /// credential file isn't in a folder for secrets and that this node's own sources don't define
    /// the same way: the files' with the same file are sent, and one that differs from the files'
    /// entry of its name (an API override, another node's) is held.
    #[test]
    fn obs_010_refused_are_destinations_not_the_nodes_own_outside_the_secrets_folders() {
        let dest = |name: &str, token: Option<&str>, password: Option<&str>| AlertDestination {
            name: wayline_config::SafeString::new(name).unwrap(),
            kind: if password.is_some() {
                AlertKind::Email
            } else {
                AlertKind::Ntfy
            },
            url: wayline_config::SafeString::new("https://example.test/x").unwrap(),
            chat_id: None,
            bot_token_file: None,
            token_file: token.map(|t| wayline_config::SafeString::new(t).unwrap()),
            from: None,
            to: Vec::new(),
            username: password.map(|_| wayline_config::SafeString::new("me").unwrap()),
            password_file: password.map(|p| wayline_config::SafeString::new(p).unwrap()),
            tls_ca: None,
        };
        let bot = |name: &str, file: &str| AlertDestination {
            kind: AlertKind::Telegram,
            url: wayline_config::SafeString::default(),
            chat_id: Some(wayline_config::SafeString::new("-1001").unwrap()),
            bot_token_file: Some(wayline_config::SafeString::new(file).unwrap()),
            ..dest(name, None, None)
        };
        let mut cfg = Config::default();
        cfg.node.data_dir = wayline_config::SafeString::new("/var/lib/wayline-test").unwrap();
        let own = vec![
            dest("file", Some("/etc/wayline/ntfy-token"), None),
            dest("overridden", Some("/etc/wayline/a"), None),
        ];
        cfg.alerts.destination = vec![
            dest("api-out", Some("/etc/wayline/ntfy-token"), None),
            dest("api-mail", None, Some("/var/lib/wayline-test/state.db")),
            dest("api-ok", Some("/run/secrets/ntfy-token"), None),
            dest("api-data", Some("/var/lib/wayline-test/secrets/t"), None),
            dest("api-none", None, None),
            dest("file", Some("/etc/wayline/ntfy-token"), None),
            dest("overridden", Some("/etc/wayline/b"), None),
            bot("api-bot", "/etc/wayline/bot-token"),
            bot("api-bot-ok", "/run/secrets/bot-token"),
        ];
        let r = refused(&cfg, &own);
        let mut names: Vec<&str> = r.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["api-bot", "api-mail", "api-out", "overridden"]);
        assert!(r["api-out"].contains("`token_file`"), "{r:?}");
        assert!(r["api-mail"].contains("`password_file`"), "{r:?}");
        assert!(r["api-bot"].contains("`bot_token_file`"), "{r:?}");
        assert!(r["api-out"].contains("/run/secrets/"), "{r:?}");

        // Worked out once per configuration; each refusal reported once.
        let mut s = Refusals::default();
        let a = Arc::new(cfg.clone());
        assert!(s.stale(&a));
        let fresh = s.take(&a, Some(r.clone()));
        assert_eq!(fresh.len(), 4);
        assert!(!s.stale(&a));
        assert!(s.reason("api-out").is_some() && s.reason("file").is_none());
        let b = Arc::new(cfg.clone());
        assert!(s.stale(&b), "a new configuration is looked at again");
        assert!(
            s.update(&b, r.clone()).is_empty(),
            "the same refusals aren't logged again"
        );
        assert!(
            s.update(&b, HashMap::new()).is_empty(),
            "nothing to log when a refusal goes away"
        );
        assert!(s.reason("api-out").is_none(), "saved again: sent again");

        // Fails closed: when the check can't run, no destination with a credential file goes
        // out (whatever the last configuration's answer was), the rest do, and the configuration
        // is checked again next time; an answer then replaces the stopgap.
        let third = Arc::new(cfg);
        assert!(
            s.take(&third, None).is_empty(),
            "nothing per destination to log"
        );
        assert!(s.failing);
        for name in [
            "api-out",
            "api-mail",
            "api-ok",
            "api-data",
            "api-bot-ok",
            "file",
            "overridden",
        ] {
            assert_eq!(s.reason(name), Some(UNCHECKED), "{name}");
        }
        assert_eq!(s.reason("api-none"), None);
        assert!(s.stale(&third), "looked at again at the next check");
        let fresh = s.take(&third, Some(r));
        assert!(!s.failing);
        assert_eq!(fresh.len(), 4, "the real answer is logged");
        assert_eq!(s.reason("api-ok"), None);
        assert!(!s.stale(&third));
    }

    /// REQ: OBS-010, API-002, OPS-011 (ADR-179, ADR-209) — every credential file an alert
    /// destination of any kind can name is guarded at each place that lists them: the API's
    /// administrator rule (`credential_fields`) and folder rule (`credential_place`), the check
    /// before sending (`refused`), its fail-closed stand-in when that check can't run
    /// (`Refusals::take`), and the support package's table, which keeps the destination's other
    /// secrets out too. Each of those places reads the one declared list of a destination's fields
    /// (`wayline_config::alert_fields`), which a test in `wayline-config` holds to the schema's
    /// fields; the table of kinds here is held to the schema's kinds and to that list's credential
    /// files, so a new kind or credential file fails this test until it is placed in it.
    #[test]
    #[allow(clippy::too_many_lines)] // one table, checked at every place that lists the fields
    fn obs_010_every_alert_credential_field_is_guarded() {
        use serde_json::Value;
        use wayline_support::classify::{Class, class_of};

        /// Every string under an `enum` or a `const` in `v`.
        fn words(v: &Value, out: &mut Vec<String>) {
            match v {
                Value::Object(m) => {
                    for (k, x) in m {
                        match (k.as_str(), x) {
                            ("enum", Value::Array(a)) => {
                                out.extend(a.iter().filter_map(Value::as_str).map(str::to_owned));
                            }
                            ("const", Value::String(s)) => out.push(s.clone()),
                            _ => words(x, out),
                        }
                    }
                }
                Value::Array(a) => a.iter().for_each(|x| words(x, out)),
                _ => {}
            }
        }

        // Each kind with the credential files it reads (the node sends what they hold).
        let kinds: &[(&str, &[&str])] = &[
            ("webhook", &[]),
            ("ntfy", &["token_file"]),
            ("gotify", &["token_file"]),
            ("telegram", &["bot_token_file"]),
            ("slack", &[]),
            ("email", &["password_file"]),
        ];
        // A destination's other secrets, which the support package leaves out: they are read, with
        // every other field's classification, from the one declared list (`alert_fields`), which a
        // test in `wayline-config` holds to the type's schema.
        let secrets: Vec<&str> = wayline_config::alert_fields::ALERT_FIELDS
            .iter()
            .filter(|f| f.support == wayline_config::alert_fields::Support::Secret)
            .map(|f| f.name)
            .collect();

        let schema = serde_json::to_value(wayline_config::json_schema()).unwrap();
        let defs = schema
            .get("$defs")
            .or_else(|| schema.get("definitions"))
            .unwrap();
        let mut in_schema = Vec::new();
        words(&defs["AlertKind"], &mut in_schema);
        in_schema.sort_unstable();
        let mut here: Vec<&str> = kinds.iter().map(|(k, _)| *k).collect();
        here.sort_unstable();
        assert_eq!(
            in_schema, here,
            "every kind of destination is in this table"
        );
        let credentials: HashSet<&str> =
            kinds.iter().flat_map(|(_, f)| f.iter().copied()).collect();
        // The files the kinds read are exactly the fields the declared list says name a credential
        // file: a field added there is a field this test has to know a kind reads.
        let declared: HashSet<&str> =
            wayline_config::alert_fields::credential_file_names().collect();
        assert_eq!(
            credentials, declared,
            "every credential file is read by a kind in this table, and by no field the list does not name"
        );

        let data_dir = "/var/lib/wayline-test";
        let config = |d: Value| {
            let mut cfg = Config::default();
            cfg.node.data_dir = wayline_config::SafeString::new(data_dir).unwrap();
            cfg.alerts.destination = vec![serde_json::from_value(d).unwrap()];
            cfg
        };
        for (kind, files) in kinds {
            // Without a credential file: none of the guards holds it.
            let plain = serde_json::json!({ "name": "d", "type": kind });
            assert!(
                crate::api_backend::credential_fields(&plain).is_empty(),
                "{kind}"
            );
            let cfg = config(plain);
            assert!(refused(&cfg, &[]).is_empty(), "{kind}");
            let mut s = Refusals::default();
            s.take(&Arc::new(cfg), None);
            assert_eq!(s.reason("d"), None, "{kind}");

            for field in *files {
                let at = format!("{kind}.{field}");
                let mut d = serde_json::json!({ "name": "d", "type": kind });
                d[*field] = "/etc/wayline/secret".into();
                // The API: only an administrator sets it, and only in a folder for secrets.
                assert!(
                    crate::api_backend::credential_fields(&d).contains(field),
                    "{at}: credential_fields"
                );
                let outside = serde_json::from_value(d.clone()).unwrap();
                let p = crate::api_backend::credential_place(&outside, data_dir).unwrap_err();
                assert!(
                    p.detail.contains(&format!("`{field}`")),
                    "{at}: credential_place: {}",
                    p.detail
                );
                // Before sending: a file outside those folders isn't read or sent to.
                let r = refused(&config(d.clone()), &[]);
                assert!(
                    r.get("d")
                        .is_some_and(|why| why.contains(&format!("`{field}`"))),
                    "{at}: refused: {r:?}"
                );
                // When that check can't run, it isn't sent either, wherever the file is.
                d[*field] = "/run/secrets/secret".into();
                let cfg = config(d);
                assert!(
                    refused(&cfg, &[]).is_empty(),
                    "{at}: in a folder for secrets"
                );
                let mut s = Refusals::default();
                s.take(&Arc::new(cfg), None);
                assert_eq!(s.reason("d"), Some(UNCHECKED), "{at}: Refusals::take");
                // The support package: a path, redacted, never shown as it is.
                assert!(
                    matches!(
                        class_of(&format!("alerts.destination[].{field}")),
                        Some(Class::Scan | Class::Secret)
                    ),
                    "{at}: the support package's table"
                );
            }
        }
        for field in secrets {
            assert_eq!(
                class_of(&format!("alerts.destination[].{field}")),
                Some(Class::Secret),
                "{field}: the support package's table"
            );
        }
    }

    /// REQ: CLU-013 — `rollout_failed` goes out once per failed version; `cluster_pinned` fires
    /// while pinned (after its `for_secs`) and resolves when unpinned.
    #[test]
    fn clu_013_rollout_failed_and_cluster_pinned() {
        use wayline_api::model::{ClusterPin, ClusterRollout, ClusterView, RolloutFailure};
        let view = |r: Option<ClusterRollout>| ClusterView {
            enabled: true,
            cluster_id: None,
            name: None,
            this_node: None,
            newest_config_seq: 0,
            healthy: true,
            checks: Vec::new(),
            nodes: Vec::new(),
            events: Vec::new(),
            authority: None,
            conflicts: Vec::new(),
            failover: None,
            source: None,
            rollout: r,
            host: None,
        };
        let pinned = |failed: &str| ClusterRollout {
            stage: "pinned".into(),
            pinned: Some(ClusterPin {
                to: "1.6".into(),
                since: "2026-10-10T12:00:00Z".into(),
                by: "the guard".into(),
                reason: "SERVFAIL 28%".into(),
                ..ClusterPin::default()
            }),
            last_failure: Some(RolloutFailure {
                version: failed.into(),
                reason: "SERVFAIL 28%".into(),
                at: "2026-10-10T12:00:00Z".into(),
            }),
            ..ClusterRollout::default()
        };
        let rules = vec![
            rule(AlertWhen::RolloutFailed, 0),
            rule(AlertWhen::ClusterPinned, 60),
        ];
        let seen = |r: Option<ClusterRollout>| -> Vec<Observed> {
            let b = Stub {
                view: view(r),
                probes: Vec::new(),
                findings: Vec::new(),
            };
            rules
                .iter()
                .map(|x| observe(&b, x, 1000, &[], &Paused::default()))
                .collect()
        };
        let mut e = Engine::default();
        let first = e.step(0, &rules, &seen(Some(pinned("1.7"))));
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(
            first[0].summary.contains("version 1.7") && first[0].summary.contains("SERVFAIL 28%")
        );
        // Still pinned a minute later: the pin alert fires; the failure isn't sent again.
        let later = e.step(60, &rules, &seen(Some(pinned("1.7"))));
        assert_eq!(later.len(), 1, "{later:?}");
        assert_eq!(
            (later[0].rule, later[0].subject.as_str(), later[0].firing),
            (1, "cluster", true)
        );
        assert!(later[0].summary.contains("pinned to version 1.6"));
        // Unpinned: the pin alert resolves. A later failure of another version goes out.
        let cleared = e.step(120, &rules, &seen(None));
        assert_eq!(cleared.len(), 1);
        assert!(!cleared[0].firing);
        let again = e.step(180, &rules, &seen(Some(pinned("1.9"))));
        assert!(
            again.iter().any(|n| n.rule == 0 && n.subject == "1.9"),
            "{again:?}"
        );
    }
}
