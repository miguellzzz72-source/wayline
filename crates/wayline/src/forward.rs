//! Write forwarding (REQ: CLU-002; T5.7, ADR-054): a configuration change made on a replica's
//! API goes to the primary over the cluster channel, carrying who made it. The primary trusts
//! the entry node by its mTLS certificate, applies the change as if it had been made locally,
//! stores `<user> via <node>` with the entry, and audits it; the change then reaches every node
//! with the next published version. The entry node audits it too, under the user's name.
//!
//! Forwarding never involves DNS answering (CLU-004): with the primary unreachable, a write on
//! a replica fails fast with 503 and nothing else changes.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use wayline_api::auth::Actor;
use wayline_api::model::{ClientChange, ClientInput, ConfigChange};
use wayline_api::problem::{Code, Problem};
use wayline_api::{AnomalyAckWrite, ClientWrite, ManagedKind, ManagedWrite, Shared, SimulateOpts};
use wayline_cluster::net::Cluster;

use crate::http::Sources;

/// The RPC for forwarded writes; its body is a JSON [`Write`].
pub(crate) const KIND: &str = "api.write";
/// Writes validate, store, and apply on the primary before answering.
const DEADLINE: Duration = Duration::from_secs(10);
/// REQ: OBS-024 — a dry run with `simulate` also replays the cluster's logs: at most
/// `[simulate] max_secs` (300 s at most), plus the peers' list downloads.
const SIMULATE_DEADLINE: Duration = Duration::from_secs(10 + 300 + 30);

/// A configuration write, as sent to the primary.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "write", rename_all = "snake_case")]
pub(crate) enum Write {
    Managed {
        kind: ManagedKind,
        name: String,
        body: Option<serde_json::Value>,
        dry_run: bool,
        expect: Option<u64>,
        by: String,
        /// REQ: OBS-024 — absent from older nodes (N−1): no simulation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        simulate: Option<SimulateOpts>,
        /// REQ: OBS-010, API-002 (ADR-179) — the entry node found the caller to be an
        /// administrator. Absent from older nodes (N−1): not an administrator's write, so the
        /// primary refuses it whatever needs one (it trusts the entry node for who the caller
        /// is, as it does for `by`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        by_admin: bool,
    },
    Client {
        name: String,
        input: Option<ClientInput>,
        dry_run: bool,
        expect: Option<u64>,
        by: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        simulate: Option<SimulateOpts>,
    },
    /// REQ: OBS-014 (ADR-103) — acknowledging anomalies (not configuration, so a Git-managed cluster takes it too).
    AnomalyAck(AnomalyAckWrite),
}

impl From<ManagedWrite> for Write {
    fn from(w: ManagedWrite) -> Self {
        Self::Managed {
            kind: w.kind,
            name: w.name,
            body: w.body,
            dry_run: w.dry_run,
            expect: w.expect,
            by: w.by,
            simulate: w.simulate,
            by_admin: w.by_admin,
        }
    }
}

impl From<ClientWrite> for Write {
    fn from(w: ClientWrite) -> Self {
        Self::Client {
            name: w.name,
            input: w.input,
            dry_run: w.dry_run,
            expect: w.expect,
            by: w.by,
            simulate: w.simulate,
        }
    }
}

/// A [`Problem`] across the channel (its code, so the entry node answers with the same status).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WireProblem {
    code: Code,
    detail: String,
    hint: Option<String>,
    /// REQ: CLU-013 — a `cluster_pinned` refusal's diff (absent from older primaries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diff: Option<Box<serde_json::Value>>,
    /// REQ: FLT-005, AGT-004 (issue #73) — `hint` with what the primary's own tables told it, for
    /// the node that answers the caller to give to whoever may see it. `hint` is the plain text, so
    /// a node that doesn't know this field (an older one: an unknown field is ignored) shows only
    /// that. Absent from older primaries, and when the hint says nothing of the tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fuller_hint: Option<String>,
    /// REQ: FLT-004 (ADR-206) — the `Retry-After` seconds of a refusal that has them (a list
    /// checked or refreshed too often on the primary). Absent from older nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_after: Option<u64>,
}

impl From<Problem> for WireProblem {
    fn from(p: Problem) -> Self {
        Self {
            code: p.code,
            detail: p.detail,
            hint: p.hint,
            diff: p.diff,
            fuller_hint: p.fuller_hint.map(|b| *b),
            retry_after: p.retry_after,
        }
    }
}

impl From<WireProblem> for Problem {
    fn from(w: WireProblem) -> Self {
        let mut p = Problem::new(w.code, w.detail);
        p.hint = w.hint;
        p.diff = w.diff;
        p.fuller_hint = w.fuller_hint.map(Box::new);
        p.retry_after = w.retry_after;
        p
    }
}

/// The primary's answer: the change, or why it was refused.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    Ok(serde_json::Value),
    Err(WireProblem),
}

/// Applies a peer's forwarded write on this node (the primary), with the user's identity.
pub(crate) async fn handle(
    src: Arc<Sources>,
    local: Shared,
    cluster: Arc<Cluster>,
    peer: String,
    body: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let write: Write = serde_json::from_slice(&body).map_err(|e| format!("bad write: {e}"))?;
    let answer = if cluster.is_primary() {
        let via = cluster
            .members()
            .into_iter()
            .find(|m| m.node_id == peer)
            .map(|m| m.site)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| peer.clone());
        apply(&src, &local, &peer, &via, write).await
    } else {
        Answer::Err(
            Problem::new(Code::Conflict, "this node isn't the primary any more")
                .hint("retry: the entry node forwards to the current primary")
                .into(),
        )
    };
    serde_json::to_vec(&answer).map_err(|e| e.to_string())
}

/// Applies a forwarded write from `peer` (named `via`: its site, or its ID) on this node, the
/// primary, through the same planning as a local write (REQ: OBS-010, API-002 — so the
/// credential-file rule of ADR-179 is the primary's to apply, with the entry node's `by_admin`).
fn managed_action(kind: ManagedKind) -> &'static str {
    match kind {
        ManagedKind::Record => "record",
        ManagedKind::Forward => "forward",
        ManagedKind::Rule => "rule",
        ManagedKind::Upstream => "upstream",
        ManagedKind::UpstreamGroup => "upstream_group",
        ManagedKind::List => "list",
        ManagedKind::Group => "group",
        ManagedKind::AlertDestination => "alert_destination",
        ManagedKind::AlertRule => "alert_rule",
        ManagedKind::Schedule => "schedule",
        ManagedKind::AnomalyMute => "anomaly_mute",
        ManagedKind::RateLimit => "ratelimit",
        ManagedKind::Exclusions => "exclusions",
        ManagedKind::Simulate => "simulate",
        ManagedKind::ReverseDns => "reverse_dns",
        ManagedKind::Rollout => "rollout_settings",
        ManagedKind::KubernetesMap => "kubernetes_map",
        ManagedKind::Router => "router",
        ManagedKind::ListenInterfaces => "listen_interfaces",
        ManagedKind::OutboundProxy => "outbound_proxy",
    }
}

pub(crate) async fn apply(
    src: &Sources,
    local: &Shared,
    peer: &str,
    via: &str,
    w: Write,
) -> Answer {
    let (action, target, result) = match w {
        Write::Managed {
            kind,
            name,
            body,
            dry_run,
            expect,
            by,
            simulate,
            by_admin,
        } => {
            let deleting = body.is_none();
            if kind == ManagedKind::ListenInterfaces {
                (
                    verb("listen_interfaces", deleting),
                    (name, by),
                    Err(Problem::new(
                        Code::Forbidden,
                        "listening interfaces are node-local and cannot be forwarded",
                    )),
                )
            } else {
                let action = managed_action(kind);
                let r = local
                    .write_managed(ManagedWrite {
                        kind,
                        name: name.clone(),
                        body,
                        dry_run,
                        expect,
                        by: format!("{by} via {via}"),
                        simulate,
                        by_admin,
                    })
                    .await
                    .map(|c| serde_json::to_value(c).unwrap_or_default());
                (verb(action, deleting), (name, by), r)
            }
        }
        Write::Client {
            name,
            input,
            dry_run,
            expect,
            by,
            simulate,
        } => {
            let deleting = input.is_none();
            let r = local
                .write_client(ClientWrite {
                    name: name.clone(),
                    input,
                    dry_run,
                    expect,
                    by: format!("{by} via {via}"),
                    simulate,
                })
                .await
                .map(|c| serde_json::to_value(c).unwrap_or_default());
            (verb("client", deleting), (name, by), r)
        }
        Write::AnomalyAck(w) => return apply_ack(src, local, peer, via, w).await,
    };
    match result {
        Ok(c) => {
            // REQ: CLU-002 — the primary's audit log shows both the user and the entry node.
            if c["applied"].as_bool() == Some(true)
                && let Some(auth) = src.auth.get()
            {
                let actor = Actor {
                    name: format!("{} via {via}", target.1),
                    kind: "cluster",
                    remote: Some(format!("node {peer}")),
                    reason: None,
                };
                auth.record(
                    &actor,
                    &action,
                    &target.0,
                    &serde_json::json!({ "before": c["before"], "after": c["after"], "configVersion": c["configVersion"] }),
                );
            }
            Answer::Ok(c)
        }
        Err(p) => Answer::Err(p.into()),
    }
}

/// REQ: OBS-014 — a forwarded acknowledge or unacknowledge, recorded here (the primary) and
/// audited with the user and the entry node.
async fn apply_ack(
    src: &Sources,
    local: &Shared,
    peer: &str,
    via: &str,
    mut w: AnomalyAckWrite,
) -> Answer {
    let action = if w.ack {
        "anomaly.ack"
    } else {
        "anomaly.unack"
    };
    let by = w.by.clone();
    let ids = w.ids.clone();
    w.by = format!("{by} via {via}");
    let r = local.anomaly_ack(w).await;
    if let (Ok(res), Some(auth)) = (&r, src.auth.get()) {
        let actor = Actor {
            name: format!("{by} via {via}"),
            kind: "cluster",
            remote: Some(format!("node {peer}")),
            reason: None,
        };
        let target = match ids.as_slice() {
            [one] => one.clone(),
            _ => format!("{} findings", ids.len()),
        };
        auth.record(
            &actor,
            action,
            &target,
            &serde_json::json!({ "ids": ids, "changed": res.changed }),
        );
    }
    match r {
        Ok(res) => Answer::Ok(serde_json::to_value(res).unwrap_or_default()),
        Err(p) => Answer::Err(p.into()),
    }
}

/// An answer to a peer's request, with the problem's code kept (REQ: OPS-010 reuses it).
pub(crate) fn encode_answer<T: Serialize>(r: Result<T, Problem>) -> Result<Vec<u8>, String> {
    let a = match r {
        Ok(v) => Answer::Ok(serde_json::to_value(v).map_err(|e| e.to_string())?),
        Err(p) => Answer::Err(p.into()),
    };
    serde_json::to_vec(&a).map_err(|e| e.to_string())
}

/// A peer's answer, decoded (its problem as the same code).
pub(crate) fn decode_answer<T: serde::de::DeserializeOwned>(reply: &[u8]) -> Result<T, Problem> {
    match serde_json::from_slice::<Answer>(reply) {
        Ok(Answer::Ok(v)) => serde_json::from_value(v)
            .map_err(|e| Problem::internal(format!("unreadable answer from the node: {e}"))),
        Ok(Answer::Err(p)) => Err(p.into()),
        Err(e) => Err(Problem::internal(format!(
            "unreadable answer from the node: {e}"
        ))),
    }
}

fn verb(kind: &str, deleting: bool) -> String {
    format!("{kind}.{}", if deleting { "delete" } else { "put" })
}

/// Sends a write to the primary and decodes its answer.
async fn send<T: serde::de::DeserializeOwned>(
    cluster: &Cluster,
    primary: Option<String>,
    w: Write,
) -> Result<T, Problem> {
    let Some(primary) = primary else {
        return Err(Problem::unavailable(
            "this node is a cluster replica and can't reach the primary to make the change",
        )
        .hint("retry when the primary is back, or make the change on the primary; DNS keeps working meanwhile"));
    };
    let deadline = match &w {
        Write::Managed {
            simulate: Some(_), ..
        }
        | Write::Client {
            simulate: Some(_), ..
        } => SIMULATE_DEADLINE,
        _ => DEADLINE,
    };
    let body = serde_json::to_vec(&w).map_err(|e| Problem::internal(e.to_string()))?;
    let reply = cluster
        .call(&primary, KIND, body, deadline)
        .await
        .map_err(|e| {
            Problem::unavailable(format!("the primary didn't take the change: {e}"))
                .hint("retry; if it keeps failing, check the Cluster page")
        })?;
    match serde_json::from_slice::<Answer>(&reply) {
        Ok(Answer::Ok(v)) => serde_json::from_value(v)
            .map_err(|e| Problem::internal(format!("unreadable answer from the primary: {e}"))),
        Ok(Answer::Err(p)) => Err(p.into()),
        Err(e) => Err(Problem::internal(format!(
            "unreadable answer from the primary: {e}"
        ))),
    }
}

/// Forwards a local-name or forwarded-domain write.
pub(crate) async fn managed(
    cluster: Arc<Cluster>,
    primary: Option<String>,
    w: ManagedWrite,
) -> Result<ConfigChange, Problem> {
    send(&cluster, primary, w.into()).await
}

/// REQ: OBS-014 — forwards an acknowledge or unacknowledge.
pub(crate) async fn anomaly_ack(
    cluster: Arc<Cluster>,
    primary: Option<String>,
    w: AnomalyAckWrite,
) -> Result<wayline_api::model::AnomalyAckResult, Problem> {
    send(&cluster, primary, Write::AnomalyAck(w)).await
}

/// Forwards a device write.
pub(crate) async fn client(
    cluster: Arc<Cluster>,
    primary: Option<String>,
    w: ClientWrite,
) -> Result<ClientChange, Problem> {
    send(&cluster, primary, w.into()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // REQ: CLU-002 — a refused write keeps its code across the channel (409 stays 409).
    #[test]
    fn clu_002_problems_keep_their_code_across_the_channel() {
        let p = Problem::new(Code::Conflict, "version moved").hint("re-read");
        let wire = serde_json::to_vec(&Answer::Err(p.into())).unwrap();
        let back: Answer = serde_json::from_slice(&wire).unwrap();
        let Answer::Err(w) = back else {
            panic!("expected an error")
        };
        let p: Problem = w.into();
        assert_eq!(p.code, Code::Conflict);
        assert_eq!(p.hint.as_deref(), Some("re-read"));
    }

    // REQ: FLT-005, AGT-004 (issue #73) — a refusal's fuller hint (what it says with the refusing
    // node's device tables) crosses the channel beside the plain `hint`, so the node that answers
    // the caller can give it to whoever may see it; a refusal with none sends nothing extra (an
    // older node reads it as before), and an older primary's answer has no fuller hint.
    #[test]
    fn flt_005_a_fuller_hint_crosses_the_channel_beside_the_plain_one() {
        let p = Problem::new(Code::InvalidConfig, "no")
            .hint("Use the address.")
            .fuller_hint("`tv` is what your router calls 192.168.1.2. Use the address.");
        let wire = serde_json::to_string(&Answer::Err(p.into())).unwrap();
        assert!(wire.contains("fuller_hint"), "{wire}");
        let Answer::Err(w) = serde_json::from_str(&wire).unwrap() else {
            panic!("expected an error")
        };
        let p: Problem = w.into();
        assert_eq!(p.hint.as_deref(), Some("Use the address."));
        assert!(
            p.fuller_hint
                .as_deref()
                .is_some_and(|h| h.contains("192.168.1.2"))
        );

        // No fuller hint: nothing extra on the wire, which is also what an older primary sends.
        let none =
            serde_json::to_string(&Answer::Err(Problem::new(Code::Conflict, "x").into())).unwrap();
        assert!(!none.contains("fuller_hint"), "{none}");
        let Answer::Err(w) = serde_json::from_str(&none).unwrap() else {
            panic!("expected an error")
        };
        assert_eq!(Problem::from(w).fuller_hint, None);
    }

    // REQ: OBS-014 — an acknowledgement crosses the channel intact.
    #[test]
    fn obs_014_acks_round_trip() {
        let w = Write::AnomalyAck(AnomalyAckWrite {
            ids: vec!["6ab0f180a1b2c3d4".into()],
            note: Some("seen".into()),
            ack: true,
            by: "alice".into(),
        });
        let back: Write = serde_json::from_slice(&serde_json::to_vec(&w).unwrap()).unwrap();
        let Write::AnomalyAck(a) = back else {
            panic!("expected an acknowledgement")
        };
        assert_eq!((a.ids.len(), a.ack, a.by.as_str()), (1, true, "alice"));
    }

    #[test]
    fn clu_002_writes_round_trip() {
        let w: Write = ManagedWrite {
            kind: ManagedKind::Forward,
            name: "corp.example".into(),
            body: Some(serde_json::json!({"servers": ["10.0.0.1"]})),
            dry_run: true,
            expect: Some(7),
            by: "alice".into(),
            simulate: Some(SimulateOpts {
                window: Some("24h".into()),
                auto: false,
                until_s: None,
            }),
            by_admin: false,
        }
        .into();
        let back: Write = serde_json::from_slice(&serde_json::to_vec(&w).unwrap()).unwrap();
        let Write::Managed {
            kind,
            expect,
            by,
            simulate,
            ..
        } = back
        else {
            panic!("expected managed")
        };
        assert_eq!(
            (kind, expect, by.as_str()),
            (ManagedKind::Forward, Some(7), "alice")
        );
        assert_eq!(simulate.and_then(|s| s.window).as_deref(), Some("24h"));
        // REQ: OBS-024 — a write from an older node (no `simulate`) still reads.
        let old = br#"{"write":"managed","kind":"forward","name":"x","body":null,"dry_run":true,"expect":null,"by":"bob"}"#;
        let Write::Managed { simulate, .. } = serde_json::from_slice(old).unwrap() else {
            panic!("expected managed")
        };
        assert!(simulate.is_none());
    }

    // REQ: OBS-010, API-002 (ADR-179) — whether the caller is an administrator crosses the
    // channel; a write from an older node, which doesn't say, is not an administrator's, and a
    // write that isn't one's sends nothing new (an older primary reads it as before).
    #[test]
    fn obs_010_a_forwarded_write_says_whether_an_admin_made_it() {
        let w = |by_admin| -> Write {
            ManagedWrite {
                kind: ManagedKind::AlertDestination,
                name: "phone".into(),
                body: Some(serde_json::json!({"type": "ntfy", "url": "https://ntfy.sh/x"})),
                dry_run: false,
                expect: None,
                by: "root".into(),
                simulate: None,
                by_admin,
            }
            .into()
        };
        let admin = serde_json::to_vec(&w(true)).unwrap();
        let Write::Managed { by_admin, .. } = serde_json::from_slice(&admin).unwrap() else {
            panic!("expected managed")
        };
        assert!(by_admin);
        let plain = serde_json::to_string(&w(false)).unwrap();
        assert!(!plain.contains("by_admin"), "{plain}");
        let old = br#"{"write":"managed","kind":"alert_destination","name":"x","body":null,"dry_run":false,"expect":null,"by":"bob"}"#;
        let Write::Managed { by_admin, .. } = serde_json::from_slice(old).unwrap() else {
            panic!("expected managed")
        };
        assert!(!by_admin, "an older node's write isn't an administrator's");
    }
}
