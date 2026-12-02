//! REQ: OBS-041 (ADR-225 decision 15) — the key distinct-clients sets are hashed under.
//!
//! Derived from the cluster's privacy key (the one level-1 names are hashed with, one per
//! cluster: the primary's, which the other nodes adopt) with a context of its own, so the hash
//! of a client's address under it is unrelated to the hash of a name under the privacy key. No
//! new secret and no new file: it is derived in [`set_master_key`], called from
//! [`crate::event::set_privacy_key`], and never leaves the process. Only a two-byte identifier
//! of it ([`ClientKey::kid`]) is stored and sent with a set, so a reader can tell sets made
//! under another key (a replica that has not yet adopted the primary's) and not merge them.
//!
//! The hash key and its identifier are one value: they are written together under one lock and
//! read together. No `Debug` output carries the key. Without a key no set is built.

use std::fmt;
use std::sync::{PoisonError, RwLock};

/// The context the hash key is derived with: its own, so no other use of the privacy key
/// (the hashed names, trace IDs) shares a PRF with it.
const HASH_CONTEXT: &str = "wayline 2026-12 distinct-clients sketch hash key v1";
/// The context of the key identifier.
const ID_CONTEXT: &str = "wayline 2026-12 distinct-clients key id v1";

/// The key sets are hashed under, and its identifier: both derived from the privacy key by
/// [`ClientKey::derive`], and always used together.
#[derive(Clone, Copy)]
pub struct ClientKey {
    dk: [u8; 32],
    kid: u16,
}

impl ClientKey {
    /// The key for a set made under `master` (the privacy key). The identifier comes from a
    /// derivation of its own, never from a part of the hash key.
    pub fn derive(master: &[u8; 32]) -> Self {
        let id = blake3::derive_key(ID_CONTEXT, master);
        Self {
            dk: blake3::derive_key(HASH_CONTEXT, master),
            kid: u16::from_le_bytes([id[0], id[1]]),
        }
    }

    /// Two bytes that tell sets made under different keys apart (they can't be merged).
    pub fn kid(&self) -> u16 {
        self.kid
    }

    /// The 64-bit hash of a client's analytics key.
    pub fn hash(&self, client: &[u8; 16]) -> u64 {
        let h = blake3::keyed_hash(&self.dk, client);
        let b = h.as_bytes();
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }
}

// Never prints the key.
impl fmt::Debug for ClientKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientKey")
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

/// The process-wide key and its identifier, written together by [`set_master_key`] and read as
/// one value.
static CLIENT_KEY: RwLock<Option<ClientKey>> = RwLock::new(None);

/// Derives the set key from the privacy key and keeps it from now on (called by
/// [`crate::event::set_privacy_key`], the one place the privacy key is set).
pub fn set_master_key(master: &[u8; 32]) {
    *CLIENT_KEY.write().unwrap_or_else(PoisonError::into_inner) = Some(ClientKey::derive(master));
}

/// The key in force, or `None` before one is set: no set is built without one.
pub fn client_key() -> Option<ClientKey> {
    *CLIENT_KEY.read().unwrap_or_else(PoisonError::into_inner)
}

/// Tests that set the process-wide key take this first: the key is one static for the whole test
/// binary.
#[cfg(test)]
pub(crate) static TEST_KEY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    // REQ: OBS-041, OBS-003 — the hash key has a derivation of its own: it differs from the
    // privacy key and from the key `hidden_name` hashes with, changes with the privacy key and
    // is stable; the key identifier is not a part of it; and it never prints.
    #[test]
    fn obs_041_the_key_is_derived_from_the_privacy_key_with_its_own_context() {
        let master = [0x11u8; 32];
        let other = [0x12u8; 32];
        let k = ClientKey::derive(&master);
        let client = [7u8; 16];
        assert_eq!(
            k.hash(&client),
            ClientKey::derive(&master).hash(&client),
            "stable"
        );
        assert_ne!(
            k.hash(&client),
            ClientKey::derive(&other).hash(&client),
            "changes with the key"
        );
        // `hidden_name` hashes with the privacy key itself: the same bytes under it differ.
        let direct = blake3::keyed_hash(&master, &client);
        let direct = u64::from_le_bytes(direct.as_bytes()[..8].try_into().unwrap());
        assert_ne!(k.hash(&client), direct, "not the privacy key's own hash");
        assert_ne!(k.dk, master);
        // Another context (the one `hidden_name`'s neighbours would use) gives another key.
        assert_ne!(
            blake3::derive_key("wayline 2026-12 something else", &master),
            k.dk
        );
        // The identifier is not a slice of the hash key, and differs between keys.
        assert_ne!(k.kid.to_le_bytes(), [k.dk[0], k.dk[1]]);
        assert_ne!(k.kid, ClientKey::derive(&other).kid);
        // No Debug output carries the key.
        let shown = format!("{k:?}");
        assert!(shown.contains("kid"), "{shown}");
        let hex = k.dk.iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        });
        assert!(
            !shown.contains(&hex[..8]) && !shown.contains(&format!("{:?}", k.dk)),
            "{shown}"
        );
    }

    // REQ: OBS-041 — the key and its identifier are one value: a reader never pairs the hash key
    // of one privacy key with the identifier of another, whatever a key change is doing.
    #[test]
    fn obs_041_the_key_and_its_identifier_are_set_and_read_together() {
        let _g = TEST_KEY_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let keys = [[1u8; 32], [2u8; 32]];
        let derived: Vec<ClientKey> = keys.iter().map(ClientKey::derive).collect();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let readers: Vec<_> = (0..3)
                .map(|_| {
                    s.spawn(|| {
                        let mut seen = 0u32;
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                            if let Some(k) = client_key() {
                                assert!(
                                    derived.iter().any(|d| d.dk == k.dk && d.kid == k.kid),
                                    "a mixed key"
                                );
                                seen += 1;
                            }
                        }
                        seen
                    })
                })
                .collect();
            for i in 0..2_000 {
                set_master_key(&keys[i % 2]);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            for r in readers {
                r.join().unwrap();
            }
        });
        set_master_key(&keys[0]);
        assert_eq!(client_key().map(|k| k.kid), Some(derived[0].kid));
    }
}
