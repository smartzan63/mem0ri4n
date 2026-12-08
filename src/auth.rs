//! API keys and the scopes they grant. The server stores only SHA-256
//! digests; the `MEM0RI4N_KEYS` format is in docs/configuration.md ("API
//! keys"). Parsing is strict so a typo in the map fails startup instead of
//! silently locking a key out.

use crate::domain::is_valid_scope;
use anyhow::{bail, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write;

/// Who a request acts as, resolved from its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// `None` for a read-only key (no `w=` in the map): every write refuses it.
    pub write_scope: Option<String>,
    /// Every scope this key may read, never empty. The write scope, when
    /// there is one, comes first.
    pub read_scopes: Vec<String>,
    /// The one scope `share` copies into (`s=`), if granted. Publish-only:
    /// it is never added to `read_scopes`.
    pub share_scope: Option<String>,
}

impl Principal {
    /// The write scope, or the first `r=` scope of a read-only key.
    pub fn default_reads(&self) -> Vec<String> {
        vec![self.read_scopes[0].clone()]
    }

    /// Intersect a requested scope set with the grants, sorted and deduped.
    /// Anything outside `read_scopes` is dropped, never shown. An empty
    /// request or an empty intersection falls back to `default_reads`.
    pub fn select_reads<S: AsRef<str>>(&self, requested: &[S]) -> Vec<String> {
        let mut out: Vec<String> = requested
            .iter()
            .map(|s| s.as_ref().trim())
            .filter(|s| self.read_scopes.iter().any(|g| g == s))
            .map(str::to_string)
            .collect();
        out.sort();
        out.dedup();
        if out.is_empty() {
            self.default_reads()
        } else {
            out
        }
    }
}

/// Lowercase hex SHA-256 of `key`.
pub fn hash_key(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Digest -> principal. Empty when `MEM0RI4N_KEYS` is unset: every key is then
/// unknown and `/mcp` refuses everything.
#[derive(Debug, Clone, Default)]
pub struct KeyMap {
    by_hash: HashMap<String, Principal>,
}

impl KeyMap {
    pub fn is_empty(&self) -> bool {
        self.by_hash.is_empty()
    }

    pub fn len(&self) -> usize {
        self.by_hash.len()
    }

    pub fn resolve(&self, key: &str) -> Option<&Principal> {
        if key.is_empty() {
            return None;
        }
        self.by_hash.get(&hash_key(key))
    }

    pub fn parse(spec: &str) -> Result<KeyMap> {
        let mut by_hash = HashMap::new();
        let spec = spec.trim();
        if spec.is_empty() {
            bail!("MEM0RI4N_KEYS is empty");
        }
        for (i, entry) in spec.split(';').enumerate() {
            let n = i + 1;
            let entry = entry.trim();
            if entry.is_empty() {
                bail!("MEM0RI4N_KEYS entry {n} is empty (stray ';'?)");
            }
            let mut parts = entry.split(':');
            let hash = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!(
                    "MEM0RI4N_KEYS entry {n}: first field must be a 64-char sha256 hex digest \
                     (from `mem0ri4n hash-key <key>`), got {} chars",
                    hash.len()
                );
            }
            let mut write: Option<String> = None;
            let mut read: Option<Vec<String>> = None;
            let mut share: Option<String> = None;
            for field in parts {
                let field = field.trim();
                if let Some(w) = field.strip_prefix("w=") {
                    if write.is_some() {
                        bail!("MEM0RI4N_KEYS entry {n}: 'w=' given twice");
                    }
                    let w = w.trim();
                    if !is_valid_scope(w) {
                        bail!("MEM0RI4N_KEYS entry {n}: invalid write scope {w:?} (use [a-z0-9-], 1-64 chars)");
                    }
                    write = Some(w.to_string());
                } else if let Some(r) = field.strip_prefix("r=") {
                    if read.is_some() {
                        bail!("MEM0RI4N_KEYS entry {n}: 'r=' given twice");
                    }
                    let mut scopes = Vec::new();
                    for s in r.split(',') {
                        let s = s.trim();
                        if !is_valid_scope(s) {
                            bail!("MEM0RI4N_KEYS entry {n}: invalid read scope {s:?} (use [a-z0-9-], 1-64 chars)");
                        }
                        scopes.push(s.to_string());
                    }
                    read = Some(scopes);
                } else if let Some(sh) = field.strip_prefix("s=") {
                    if share.is_some() {
                        bail!("MEM0RI4N_KEYS entry {n}: 's=' given twice");
                    }
                    let sh = sh.trim();
                    if !is_valid_scope(sh) {
                        bail!("MEM0RI4N_KEYS entry {n}: invalid share scope {sh:?} (one scope, use [a-z0-9-], 1-64 chars)");
                    }
                    share = Some(sh.to_string());
                } else {
                    bail!("MEM0RI4N_KEYS entry {n}: unknown field {field:?} (expected w=<scope>, r=<scope>,... or s=<scope>)");
                }
            }
            if write.is_none() && read.is_none() {
                bail!("MEM0RI4N_KEYS entry {n}: needs 'w=<scope>' or, for a read-only key, 'r=<scope>,...'");
            }
            if write.is_none() && share.is_some() {
                bail!("MEM0RI4N_KEYS entry {n}: 's=' needs 'w=' (share copies out of the write scope)");
            }
            if share.is_some() && share == write {
                bail!("MEM0RI4N_KEYS entry {n}: 's=' must differ from 'w=' (a key cannot share into its own write scope)");
            }
            let mut read_scopes: Vec<String> = write.iter().cloned().collect();
            for s in read.unwrap_or_default() {
                if !read_scopes.contains(&s) {
                    read_scopes.push(s);
                }
            }
            if by_hash.contains_key(&hash) {
                bail!(
                    "MEM0RI4N_KEYS entry {n}: duplicate digest {}...",
                    &hash[..8]
                );
            }
            by_hash.insert(
                hash,
                Principal {
                    write_scope: write,
                    read_scopes,
                    share_scope: share,
                },
            );
        }
        Ok(KeyMap { by_hash })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_key_is_the_sha256_hex_digest() {
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_hashed_key_round_trips_through_the_map() {
        let spec = format!(
            "{}:w=alice:r=alice,project-a;{}:w=project-b",
            hash_key("alice-key"),
            hash_key("b-key").to_uppercase()
        );
        let map = KeyMap::parse(&spec).unwrap();
        assert_eq!(map.len(), 2);
        let alice = map.resolve("alice-key").unwrap();
        assert_eq!(alice.write_scope.as_deref(), Some("alice"));
        assert_eq!(alice.read_scopes, vec!["alice", "project-a"]);
        let b = map.resolve("b-key").unwrap();
        assert_eq!(b.read_scopes, vec!["project-b"]);
        // The digest itself is not a key.
        assert!(map.resolve(&hash_key("alice-key")).is_none());
        assert!(map.resolve("wrong").is_none());
        assert!(map.resolve("").is_none());
    }

    #[test]
    fn the_write_scope_is_always_readable() {
        let spec = format!("{}:w=alice:r=project-a", hash_key("k"));
        let p = KeyMap::parse(&spec).unwrap().resolve("k").unwrap().clone();
        assert_eq!(p.read_scopes, vec!["alice", "project-a"]);
    }

    #[test]
    fn malformed_maps_are_rejected() {
        let h = hash_key("k");
        let bad = [
            String::new(),
            "nothex:w=alice".to_string(),
            h[..63].to_string(),
            h.clone(),                              // neither w= nor r=
            format!("{h}:s=team"),                  // s without w
            format!("{h}:r=team:s=other"),          // s on a read-only key
            format!("{h}:w="),                      // empty scope
            format!("{h}:w=Alice"),                 // uppercase scope
            format!("{h}:w=alice:w=project-a"),     // w twice
            format!("{h}:w=alice:r=project-a,"),    // empty read scope
            format!("{h}:w=alice:x=1"),             // unknown field
            format!("{h}:w=alice;"),                // stray separator
            format!("{h}:w=alice;{h}:w=project-a"), // duplicate digest
            format!("{h}:w=alice:s=team:s=other"),  // s twice
            format!("{h}:w=alice:s=alice"),         // s equals w
            format!("{h}:w=alice:s="),              // empty share scope
            format!("{h}:w=alice:s=team,other"),    // more than one share scope
            format!("{h}:w=alice:s=Team"),          // uppercase share scope
        ];
        for spec in bad {
            assert!(KeyMap::parse(&spec).is_err(), "accepted {spec:?}");
        }
    }

    #[test]
    fn select_reads_never_widens_the_grants() {
        let p = Principal {
            write_scope: Some("alice".into()),
            read_scopes: vec!["alice".into(), "project-a".into()],
            share_scope: None,
        };
        assert_eq!(p.select_reads::<&str>(&[]), vec!["alice"]);
        assert_eq!(
            p.select_reads(&["project-a", "alice"]),
            vec!["alice", "project-a"]
        );
        assert_eq!(p.select_reads(&["project-b"]), vec!["alice"]);
        assert_eq!(
            p.select_reads(&["project-a", "project-b"]),
            vec!["project-a"]
        );
    }

    /// Maps written before `s=` existed must keep their exact meaning.
    #[test]
    fn maps_without_s_parse_exactly_as_before() {
        let h = hash_key("k");
        let cases: [(String, &str, &[&str]); 6] = [
            (format!("{h}:w=alice"), "alice", &["alice"]),
            (format!("{h}:w=home"), "home", &["home"]),
            (
                format!("{h}:w=alice:r=alice,project-a"),
                "alice",
                &["alice", "project-a"],
            ),
            (
                format!("{h}:w=alice:r=project-a"),
                "alice",
                &["alice", "project-a"],
            ),
            (
                format!("{h}:r=project-a,alice:w=alice"),
                "alice",
                &["alice", "project-a"],
            ),
            (
                format!(" {}:w=alice : r= alice , project-a ", h.to_uppercase()),
                "alice",
                &["alice", "project-a"],
            ),
        ];
        for (spec, write, reads) in cases {
            let p = KeyMap::parse(&spec).unwrap().resolve("k").unwrap().clone();
            assert_eq!(
                p,
                Principal {
                    write_scope: Some(write.to_string()),
                    read_scopes: reads.iter().map(std::string::ToString::to_string).collect(),
                    share_scope: None,
                },
                "{spec:?}"
            );
        }
        let spec = format!(
            "{}:w=alice:r=alice,project-a;{}:w=project-b",
            hash_key("a"),
            hash_key("b")
        );
        let map = KeyMap::parse(&spec).unwrap();
        assert_eq!(map.resolve("a").unwrap().share_scope, None);
        assert_eq!(map.resolve("b").unwrap().read_scopes, vec!["project-b"]);
    }

    #[test]
    fn s_names_the_share_scope_and_grants_no_reads() {
        let spec = format!("{}:w=me:s=team", hash_key("k"));
        let p = KeyMap::parse(&spec).unwrap().resolve("k").unwrap().clone();
        assert_eq!(p.share_scope.as_deref(), Some("team"));
        assert_eq!(p.read_scopes, vec!["me"]);
        // Asking to read the share scope falls back to the write scope.
        assert_eq!(p.select_reads(&["team"]), vec!["me"]);

        // Reading the team scope needs r= as well; field order is free.
        let spec = format!("{}:s=team:w=me:r=me,team", hash_key("k"));
        let p = KeyMap::parse(&spec).unwrap().resolve("k").unwrap().clone();
        assert_eq!(p.share_scope.as_deref(), Some("team"));
        assert_eq!(p.read_scopes, vec!["me", "team"]);
        assert_eq!(p.select_reads(&["team"]), vec!["team"]);
    }

    #[test]
    fn a_key_without_w_is_read_only() {
        let spec = format!("{}:r=team", hash_key("ro"));
        let p = KeyMap::parse(&spec).unwrap().resolve("ro").unwrap().clone();
        assert_eq!(p.write_scope, None);
        assert_eq!(p.read_scopes, vec!["team"]);
        assert_eq!(p.share_scope, None);
        assert_eq!(p.default_reads(), vec!["team"]);
        assert_eq!(p.select_reads::<&str>(&[]), vec!["team"]);

        let spec = format!("{}:r=team,docs", hash_key("ro"));
        let p = KeyMap::parse(&spec).unwrap().resolve("ro").unwrap().clone();
        assert_eq!(p.default_reads(), vec!["team"]);
        assert_eq!(p.select_reads(&["docs"]), vec!["docs"]);
        assert_eq!(p.select_reads(&["me"]), vec!["team"]);
    }
}
