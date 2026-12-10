//! Config made through the API/UI (REQ: API-002, API-010; ADR-040): named entries by kind
//! (`client` today), stored as JSON and merged with the config files at load. Every change
//! bumps one config version (`If-Match`, AGT-001 §7 optimistic concurrency). Idempotency keys
//! (AGT-003) keep the first response for 24 hours.

use rusqlite::{OptionalExtension, params};

use super::{Result, State, StateError, i, u};

/// One stored entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Managed {
    pub kind: String,
    pub name: String,
    /// JSON of the entry (the config section's fields).
    pub body: String,
    pub updated: u64,
    pub updated_by: String,
}

/// Why a write was refused.
#[derive(Debug, thiserror::Error)]
pub enum ManagedError {
    #[error("the configuration changed (version {current}); reload and try again")]
    VersionConflict { current: u64 },
    #[error("no {kind} named `{name}` was created through the API")]
    NotFound { kind: String, name: String },
    #[error(transparent)]
    State(#[from] StateError),
}

impl From<rusqlite::Error> for ManagedError {
    fn from(e: rusqlite::Error) -> Self {
        Self::State(StateError::Db(e))
    }
}

/// An idempotent response kept for replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replay {
    /// Hash of the request it answered (a different request with the same key is refused).
    pub request: Vec<u8>,
    pub status: u16,
    pub response: String,
}

const DAY: u64 = 86_400;

fn version(c: &rusqlite::Connection) -> rusqlite::Result<u64> {
    c.query_row(
        "SELECT value FROM meta WHERE key = 'config_version'",
        [],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map(|v| v.and_then(|v| v.parse().ok()).unwrap_or(0))
}

impl State {
    /// The current config version (0 until the first API change).
    pub fn config_version(&self) -> Result<u64> {
        self.with(version)
    }

    /// Every entry of `kind`, by name.
    pub fn managed(&self, kind: &str) -> Result<Vec<Managed>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT kind, name, body, updated, updated_by FROM managed WHERE kind = ?1 ORDER BY name",
            )?;
            st.query_map([kind], |r| {
                Ok(Managed {
                    kind: r.get(0)?,
                    name: r.get(1)?,
                    body: r.get(2)?,
                    updated: u(r.get(3)?),
                    updated_by: r.get(4)?,
                })
            })?
            .collect()
        })
    }

    /// Creates or replaces `name` (removing `rename_from` in the same transaction), if the
    /// version is still `expect` (when given). Returns the new version.
    #[allow(clippy::too_many_arguments)]
    pub fn put_managed(
        &self,
        kind: &str,
        name: &str,
        body: &str,
        rename_from: Option<&str>,
        expect: Option<u64>,
        now: u64,
        by: &str,
    ) -> std::result::Result<u64, ManagedError> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let current = version(&tx)?;
        if let Some(v) = expect
            && v != current
        {
            return Err(ManagedError::VersionConflict { current });
        }
        if let Some(old) = rename_from.filter(|o| *o != name) {
            tx.execute(
                "DELETE FROM managed WHERE kind = ?1 AND name = ?2",
                params![kind, old],
            )?;
        }
        tx.execute(
            "INSERT INTO managed (kind, name, body, updated, updated_by) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(kind, name) DO UPDATE SET body = excluded.body,
                 updated = excluded.updated, updated_by = excluded.updated_by",
            params![kind, name, body, i(now), by],
        )?;
        let next = current + 1;
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'config_version'",
            [next.to_string()],
        )?;
        tx.commit()?;
        Ok(next)
    }

    /// REQ: API-014 (ADR-268; GitHub issue #196) — creates or replaces several entries (`kind`,
    /// `name`, `body`) in ONE transaction with ONE version bump, if the version is still `expect`
    /// (when given): either every row is in, or none (a failure part way rolls the transaction
    /// back). Returns the new version. An empty list changes nothing and bumps nothing.
    pub fn put_managed_batch(
        &self,
        rows: &[(&str, &str, &str)],
        expect: Option<u64>,
        now: u64,
        by: &str,
    ) -> std::result::Result<u64, ManagedError> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let current = version(&tx)?;
        if let Some(v) = expect
            && v != current
        {
            return Err(ManagedError::VersionConflict { current });
        }
        if rows.is_empty() {
            return Ok(current);
        }
        for (kind, name, body) in rows {
            tx.execute(
                "INSERT INTO managed (kind, name, body, updated, updated_by) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(kind, name) DO UPDATE SET body = excluded.body,
                     updated = excluded.updated, updated_by = excluded.updated_by",
                params![kind, name, body, i(now), by],
            )?;
        }
        let next = current + 1;
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'config_version'",
            [next.to_string()],
        )?;
        tx.commit()?;
        Ok(next)
    }

    /// REQ: API-014 (ADR-268) — a throw-away copy of every stored entry, in memory, with the config
    /// version it was read at (rows and version are read in one step, so they belong together). A
    /// settings import plans each entry on the copy (so the next entry sees it) and stores nothing
    /// until every entry has passed; the copy never touches this database or its file.
    pub fn scratch_copy(&self) -> Result<(State, u64)> {
        let (rows, current) = self.with(|c| {
            let mut st = c.prepare(
                "SELECT kind, name, body, updated, updated_by FROM managed ORDER BY kind, name",
            )?;
            let rows = st
                .query_map([], |r| {
                    Ok(Managed {
                        kind: r.get(0)?,
                        name: r.get(1)?,
                        body: r.get(2)?,
                        updated: u(r.get(3)?),
                        updated_by: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((rows, version(c)?))
        })?;
        let copy = State::in_memory()?;
        copy.with(|c| {
            for m in &rows {
                c.execute(
                    "INSERT INTO managed (kind, name, body, updated, updated_by) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![m.kind, m.name, m.body, i(m.updated), m.updated_by],
                )?;
            }
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('config_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [current.to_string()],
            )?;
            Ok(())
        })?;
        Ok((copy, current))
    }

    /// Deletes `name` if the version is still `expect` (when given). Returns the new version.
    pub fn delete_managed(
        &self,
        kind: &str,
        name: &str,
        expect: Option<u64>,
    ) -> std::result::Result<u64, ManagedError> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let current = version(&tx)?;
        if let Some(v) = expect
            && v != current
        {
            return Err(ManagedError::VersionConflict { current });
        }
        let n = tx.execute(
            "DELETE FROM managed WHERE kind = ?1 AND name = ?2",
            params![kind, name],
        )?;
        if n == 0 {
            return Err(ManagedError::NotFound {
                kind: kind.to_owned(),
                name: name.to_owned(),
            });
        }
        let next = current + 1;
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'config_version'",
            [next.to_string()],
        )?;
        tx.commit()?;
        Ok(next)
    }

    /// The stored response for `key`, if it is younger than 24 hours.
    pub fn idempotent(&self, key: &str, now: u64) -> Result<Option<Replay>> {
        self.with(|c| {
            c.query_row(
                "SELECT request, status, response FROM idempotency WHERE key = ?1 AND created > ?2",
                params![key, i(now.saturating_sub(DAY))],
                |r| {
                    Ok(Replay {
                        request: r.get(0)?,
                        status: u16::try_from(r.get::<_, i64>(1)?).unwrap_or(500),
                        response: r.get(2)?,
                    })
                },
            )
            .optional()
        })
    }

    /// Keeps the response for `key` (expired keys are purged on the way).
    pub fn remember_idempotent(&self, key: &str, r: &Replay, now: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM idempotency WHERE created <= ?1",
                [i(now.saturating_sub(DAY))],
            )?;
            c.execute(
                "INSERT INTO idempotency (key, request, status, response, created)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(key) DO NOTHING",
                params![key, r.request, i64::from(r.status), r.response, i(now)],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_010_put_rename_delete_and_versions() {
        let s = State::in_memory().unwrap();
        assert_eq!(s.config_version().unwrap(), 0);
        let v1 = s
            .put_managed(
                "client",
                "tv",
                r#"{"match":["192.168.1.5"]}"#,
                None,
                Some(0),
                10,
                "admin",
            )
            .unwrap();
        assert_eq!(v1, 1);
        // Stale version: refused, nothing changes.
        assert!(matches!(
            s.put_managed("client", "tv", "{}", None, Some(0), 11, "admin"),
            Err(ManagedError::VersionConflict { current: 1 })
        ));
        // Rename in one step.
        let v2 = s
            .put_managed(
                "client",
                "Living room TV",
                r#"{"match":["192.168.1.5"]}"#,
                Some("tv"),
                None,
                12,
                "admin",
            )
            .unwrap();
        assert_eq!(v2, 2);
        let all = s.managed("client").unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(
            (all[0].name.as_str(), all[0].updated_by.as_str()),
            ("Living room TV", "admin")
        );
        assert_eq!(s.managed("group").unwrap().len(), 0);
        assert!(matches!(
            s.delete_managed("client", "tv", None),
            Err(ManagedError::NotFound { .. })
        ));
        assert_eq!(
            s.delete_managed("client", "Living room TV", Some(2))
                .unwrap(),
            3
        );
        assert_eq!(s.managed("client").unwrap().len(), 0);
    }

    /// REQ: API-014 (ADR-268) — a batch is all-or-nothing and bumps the version once.
    #[test]
    fn api_014_a_batch_put_stores_every_row_with_one_version_bump() {
        let s = State::in_memory().unwrap();
        let v = s
            .put_managed_batch(
                &[
                    ("group", "kids", "{}"),
                    ("client", "tv", r#"{"a":1}"#),
                    ("group", "adults", "{}"),
                ],
                Some(0),
                10,
                "import",
            )
            .unwrap();
        assert_eq!(v, 1, "three rows, one version bump");
        assert_eq!(s.config_version().unwrap(), 1);
        assert_eq!(s.managed("group").unwrap().len(), 2);
        assert_eq!(s.managed("client").unwrap().len(), 1);
        assert_eq!(s.managed("client").unwrap()[0].updated_by, "import");
        // A second batch replaces a row of the same name (still one bump).
        let v = s
            .put_managed_batch(&[("client", "tv", r#"{"a":2}"#)], None, 11, "import")
            .unwrap();
        assert_eq!(v, 2);
        assert_eq!(s.managed("client").unwrap()[0].body, r#"{"a":2}"#);
    }

    /// REQ: API-014 (ADR-268) — a stale version stores nothing at all; an empty batch changes
    /// nothing and leaves the version where it was.
    #[test]
    fn api_014_a_batch_put_on_a_stale_version_stores_nothing() {
        let s = State::in_memory().unwrap();
        s.put_managed("client", "tv", "{}", None, Some(0), 1, "admin")
            .unwrap();
        let before = s.config_version().unwrap();
        assert!(matches!(
            s.put_managed_batch(
                &[("group", "kids", "{}"), ("group", "adults", "{}")],
                Some(0),
                2,
                "import"
            ),
            Err(ManagedError::VersionConflict { current: 1 })
        ));
        assert_eq!(
            s.managed("group").unwrap().len(),
            0,
            "no row of a refused batch"
        );
        assert_eq!(s.config_version().unwrap(), before);
        assert_eq!(
            s.put_managed_batch(&[], Some(before), 3, "import").unwrap(),
            before
        );
        assert_eq!(
            s.config_version().unwrap(),
            before,
            "an empty batch bumps nothing"
        );
    }

    /// REQ: API-014 (ADR-268) — the scratch copy holds every row and the version, and changing
    /// it never changes the database it was taken from.
    #[test]
    fn api_014_a_scratch_copy_is_a_separate_database_with_the_same_rows() {
        let s = State::in_memory().unwrap();
        s.put_managed("client", "tv", r#"{"x":1}"#, None, Some(0), 1, "admin")
            .unwrap();
        s.put_managed("group", "kids", "{}", None, None, 2, "admin")
            .unwrap();
        let (copy, at) = s.scratch_copy().unwrap();
        assert_eq!(at, 2);
        assert_eq!(copy.config_version().unwrap(), 2);
        assert_eq!(
            copy.managed("client").unwrap(),
            s.managed("client").unwrap()
        );
        assert_eq!(copy.managed("group").unwrap(), s.managed("group").unwrap());
        copy.put_managed("group", "adults", "{}", None, None, 3, "import")
            .unwrap();
        copy.delete_managed("client", "tv", None).unwrap();
        assert_eq!(
            s.managed("group").unwrap().len(),
            1,
            "the original has no new row"
        );
        assert_eq!(
            s.managed("client").unwrap().len(),
            1,
            "the original keeps its row"
        );
        assert_eq!(s.config_version().unwrap(), 2);
    }

    #[test]
    fn agt_003_idempotency_keys_expire_after_a_day() {
        let s = State::in_memory().unwrap();
        let r = Replay {
            request: vec![1, 2],
            status: 200,
            response: "{}".into(),
        };
        s.remember_idempotent("k", &r, 1_000).unwrap();
        assert_eq!(s.idempotent("k", 1_000 + DAY - 1).unwrap(), Some(r.clone()));
        assert_eq!(s.idempotent("k", 1_000 + DAY).unwrap(), None);
        // The first response wins.
        let other = Replay {
            status: 500,
            ..r.clone()
        };
        s.remember_idempotent("k", &other, 1_001).unwrap();
        assert_eq!(
            s.idempotent("k", 1_002).unwrap().map(|x| x.status),
            Some(200)
        );
    }
}
