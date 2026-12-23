//! Answers `import user/Library/version` from the library scripts the script store last listed,
//! so the compiler can run anywhere (editor, preview, chart, MCP) without reading the files again. Port of
//! `PineLibraryRegistry.swift`.
//!
//! A path is matched on its library name alone: the user and version parts address a published
//! TradingView library, a local library has neither, so both are accepted and ignored. The name
//! is the script's file name, or failing that the title in its `library("…")` declaration.

use crate::model::pine::script::{LocalScript, ScriptType};
use degenview_pine::compiler::LibraryResolver;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

/// How many times the catalog has changed.
static REVISION: AtomicU64 = AtomicU64::new(0);
/// The current catalog's stable fingerprint, kept in step with `CATALOG` so frame-time readers
/// (`RunIdentity`, `PineStudio::begin_frame`) read one atomic instead of hashing the catalog.
static FINGERPRINT: OnceLock<AtomicU64> = OnceLock::new();

#[derive(Clone, Default, PartialEq)]
struct Catalog {
    by_name: HashMap<String, String>,
    by_title: HashMap<String, String>,
}

static CATALOG: OnceLock<RwLock<Catalog>> = OnceLock::new();

fn catalog() -> &'static RwLock<Catalog> {
    CATALOG.get_or_init(Default::default)
}

/// The process-wide registry the editor, preview and charts compile against.
#[derive(Clone, Copy, Default)]
pub struct LibraryRegistry;

impl LibraryRegistry {
    /// Replaces the catalog with the library scripts among `scripts`.
    pub fn publish(scripts: &[LocalScript]) {
        let mut next = Catalog::default();
        for script in scripts
            .iter()
            .filter(|s| s.script_type == ScriptType::Library)
        {
            next.by_name
                .insert(script.name.clone(), script.source.clone());
            if let Some(title) = title_of(&script.source) {
                next.by_title
                    .entry(title)
                    .or_insert_with(|| script.source.clone());
            }
        }
        if let Ok(mut guard) = catalog().write()
            && *guard != next
        {
            let fingerprint = catalog_fingerprint(&next);
            *guard = next;
            fingerprint_slot().store(fingerprint, Ordering::Release);
            REVISION.fetch_add(1, Ordering::Release);
        }
    }

    /// Moves when a library appears, changes or goes: what was compiled against the catalog
    /// before may compile differently now. Process-local; written to disk it would restart at 0.
    pub fn revision() -> u64 {
        REVISION.load(Ordering::Acquire)
    }

    /// A stable fingerprint of the catalog's contents (names, titles and sources), independent
    /// of the process-local [`revision`](Self::revision). Stored compile records and the compile
    /// cache compare this, so a record from another run is stale unless the catalog is identical.
    pub fn fingerprint() -> u64 {
        fingerprint_slot().load(Ordering::Acquire)
    }
}

fn fingerprint_slot() -> &'static AtomicU64 {
    FINGERPRINT.get_or_init(|| AtomicU64::new(catalog_fingerprint(&Catalog::default())))
}

fn catalog_fingerprint(catalog: &Catalog) -> u64 {
    fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // A separator keeps ("a", "bc") and ("ab", "c") apart.
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    fn hash_map(hash: &mut u64, map: &HashMap<String, String>) {
        let mut entries: Vec<(&String, &String)> = map.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        hash_bytes(hash, &(entries.len() as u64).to_le_bytes());
        for (key, value) in entries {
            hash_bytes(hash, key.as_bytes());
            hash_bytes(hash, value.as_bytes());
        }
    }

    // "LIBCAT" domain tag, then both lookup maps in sorted key order.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash_bytes(&mut hash, b"LIBCAT");
    hash_map(&mut hash, &catalog.by_name);
    hash_map(&mut hash, &catalog.by_title);
    hash
}

impl LibraryResolver for LibraryRegistry {
    fn cache_revision(&self) -> u64 {
        LibraryRegistry::fingerprint()
    }

    fn cache_namespace(&self) -> u64 {
        // "LIBREG", distinct from NoLibraries and other resolvers.
        0x4c49_4252_4547_0001
    }

    fn source_for_library(&self, path: &str) -> Option<String> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() != 3 {
            return None;
        }
        let guard = catalog().read().ok()?;
        guard
            .by_name
            .get(parts[1])
            .or_else(|| guard.by_title.get(parts[1]))
            .cloned()
    }
}

/// Serializes tests that touch the process-wide catalog, compile cache or their performance
/// counters. Tests that take a [`CatalogRestore`] already hold this lock.
#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    degenview_market_core::lock::lock(LOCK.get_or_init(|| std::sync::Mutex::new(())))
}

/// Saves the published catalog and restores it on drop, for tests that publish temporary
/// libraries without leaking them into other tests. Holds the shared test lock for its lifetime,
/// so no other test can publish over the saved catalog before it is restored.
#[cfg(test)]
pub(crate) struct CatalogRestore {
    saved: Catalog,
    saved_fingerprint: u64,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl CatalogRestore {
    pub(crate) fn new() -> Self {
        let lock = test_lock();
        let (saved, saved_fingerprint) = match catalog().read() {
            Ok(catalog) => (catalog.clone(), fingerprint_slot().load(Ordering::Acquire)),
            Err(_) => (Catalog::default(), LibraryRegistry::fingerprint()),
        };
        Self {
            saved,
            saved_fingerprint,
            _lock: lock,
        }
    }
}

#[cfg(test)]
impl Drop for CatalogRestore {
    fn drop(&mut self) {
        if let Ok(mut guard) = catalog().write()
            && *guard != self.saved
        {
            *guard = self.saved.clone();
            fingerprint_slot().store(self.saved_fingerprint, Ordering::Release);
            REVISION.fetch_add(1, Ordering::Release);
        }
    }
}

/// The name a `library("Title")` declaration gives, which is what an import path uses.
pub fn title_of(source: &str) -> Option<String> {
    for line in source.lines() {
        let Some(rest) = line.trim_start_matches([' ', '\t']).strip_prefix("library") else {
            continue;
        };
        let Some(rest) = rest.trim_start_matches([' ', '\t']).strip_prefix('(') else {
            continue;
        };
        let rest = rest.trim_start_matches([' ', '\t']);
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let inner = &rest[1..];
        let end = inner.find(quote)?;
        if end > 0 {
            return Some(inner[..end].to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(name: &str, value: &str) -> LocalScript {
        LocalScript {
            id: format!("id-{name}"),
            name: name.to_owned(),
            script_type: ScriptType::Library,
            source: format!("//@version=6\nlibrary(\"{name}\")\nexport value() =>\n    {value}\n"),
            latest_revision_id: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            is_favorite: false,
            compile_record: None,
        }
    }

    #[test]
    fn reads_library_title() {
        assert_eq!(
            title_of("//@version=6\nlibrary(\"Math Utils\")\n").as_deref(),
            Some("Math Utils")
        );
        assert_eq!(title_of("library( 'x' )").as_deref(), Some("x"));
        assert_eq!(title_of("indicator(\"x\")"), None);
    }

    #[test]
    fn fingerprint_is_stable_across_restarts_and_changes_with_the_catalog() {
        let _restore = CatalogRestore::new();
        let empty = LibraryRegistry::fingerprint();
        let one = library("FingerprintA", "1");
        let two = library("FingerprintB", "2");
        LibraryRegistry::publish(&[one.clone(), two.clone()]);
        let first = LibraryRegistry::fingerprint();
        assert_ne!(first, empty);
        // Publication order does not matter.
        LibraryRegistry::publish(&[two.clone(), one.clone()]);
        assert_eq!(LibraryRegistry::fingerprint(), first);
        // A source change changes the fingerprint, not merely the process-local revision.
        let changed = library("FingerprintA", "3");
        LibraryRegistry::publish(&[changed, two]);
        assert_ne!(LibraryRegistry::fingerprint(), first);
        // Going back to the same catalog reproduces the same fingerprint even after a restart,
        // while the process-local revision number keeps moving.
        let revision = LibraryRegistry::revision();
        LibraryRegistry::publish(&[one, library("FingerprintB", "2")]);
        assert_eq!(LibraryRegistry::fingerprint(), first);
        assert!(LibraryRegistry::revision() > revision);
    }
}
