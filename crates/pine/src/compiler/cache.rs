//! The bounded compile cache: one `Arc<CompiledProgram>` per source, limits, library catalog and
//! compiler version, shared by every chart card, alert, editor, preview and MCP tool.
//!
//! Pure std (plus the workspace lock helper): the cache is process-wide and thread-safe, and a
//! miss compiles outside the lock so a slow script does not hold up lookups of others. The cache
//! itself is bounded by entry count and estimated program bytes, evicting the least recently used
//! entries.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{Arc, Mutex, OnceLock};

use degenview_market_core::lock::lock;

use super::{COMPILER_VERSION, LibraryResolver, normalize_source};
use crate::Limits;
use crate::compiler::program::{CompiledProgram, StatementEnd};
use crate::perf::{self, PineCounter};

/// Most compiled programs kept in memory at once.
const MAX_ENTRIES: usize = 128;
/// Estimated bytes kept across all cached programs: source, AST, diagnostics, recursive imports
/// and the prepared runtime form a shared program can hold.
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct LimitsKey {
    source_characters: usize,
    tokens: usize,
    ast_nodes: usize,
    instructions_per_bar: usize,
    call_depth: usize,
    deadline_bits: u64,
}

impl From<Limits> for LimitsKey {
    fn from(limits: Limits) -> Self {
        Self {
            source_characters: limits.source_characters,
            tokens: limits.tokens,
            ast_nodes: limits.ast_nodes,
            instructions_per_bar: limits.instructions_per_bar,
            call_depth: limits.call_depth,
            deadline_bits: limits.deadline_seconds.to_bits(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    source_hash: u64,
    source_len: usize,
    limits: LimitsKey,
    libraries_namespace: u64,
    libraries_revision: u64,
    compiler_version: &'static str,
}

impl CacheKey {
    fn of(source: &str, limits: Limits, libraries_namespace: u64, libraries_revision: u64) -> Self {
        Self {
            source_hash: fnv1a(source.as_bytes()),
            source_len: source.len(),
            limits: limits.into(),
            libraries_namespace,
            libraries_revision,
            compiler_version: COMPILER_VERSION,
        }
    }
}

/// FNV-1a over the normalized source, only to route lookups; a hit also compares the source
/// text exactly, so a hash collision never returns another program.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

struct CachedEntry {
    program: Arc<CompiledProgram>,
    bytes: usize,
}

#[derive(Default)]
struct ProgramCache {
    entries: HashMap<CacheKey, CachedEntry>,
    /// Keys from least to most recently used.
    order: Vec<CacheKey>,
    bytes: usize,
}

impl ProgramCache {
    fn touch(&mut self, key: CacheKey) {
        self.order.retain(|known| *known != key);
        self.order.push(key);
    }

    fn get(&mut self, key: CacheKey, source: &str) -> Option<Arc<CompiledProgram>> {
        match self
            .entries
            .get(&key)
            .map(|entry| entry.program.source == source)
        {
            None => None,
            Some(false) => {
                // A hash collision, not the same source: drop the other entry rather than return it.
                self.remove(key);
                None
            }
            Some(true) => {
                let program = Arc::clone(&self.entries[&key].program);
                self.touch(key);
                Some(program)
            }
        }
    }

    fn remove(&mut self, key: CacheKey) {
        if let Some(entry) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(entry.bytes);
        }
        self.order.retain(|known| *known != key);
    }

    fn insert(
        &mut self,
        key: CacheKey,
        source: &str,
        program: Arc<CompiledProgram>,
    ) -> Arc<CompiledProgram> {
        let existing = self
            .entries
            .get(&key)
            .filter(|entry| entry.program.source == source)
            .map(|entry| Arc::clone(&entry.program));
        if let Some(existing) = existing {
            self.touch(key);
            return existing;
        }
        if self.entries.contains_key(&key) {
            self.remove(key);
        }
        let bytes = cached_program_bytes(&program);
        if bytes > MAX_BYTES {
            return program;
        }
        while self.entries.len() >= MAX_ENTRIES || self.bytes.saturating_add(bytes) > MAX_BYTES {
            let Some(oldest) = self.order.first().copied() else {
                break;
            };
            self.remove(oldest);
            perf::add(PineCounter::CompileCacheEvictions, 1);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedEntry {
                program: Arc::clone(&program),
                bytes,
            },
        );
        self.order.push(key);
        program
    }
}

/// Approximate heap bytes of one compiled tree (without its imports' recursive bodies).
fn program_own_bytes(program: &CompiledProgram) -> usize {
    const BASE: usize = 1024;
    let source = program.source.len();
    // AST nodes and their owned names/ranges scale with the source; this is a rough upper bound,
    // not an exact allocator measurement.
    let ast = source.saturating_mul(2);
    let diagnostics: usize = program
        .diagnostics
        .iter()
        .map(|diagnostic| {
            size_of::<crate::Diagnostic>() + diagnostic.code.len() + diagnostic.message.len()
        })
        .sum();
    let tables = program
        .statement_ends
        .len()
        .saturating_mul(size_of::<StatementEnd>())
        .saturating_add(
            (program.input_sites.len()
                + program.method_names.len()
                + program.resolutions.len()
                + program.overload_calls.len()
                + program.constant_fills.len()
                + program.request_blanks.len()
                + program.exported_names.len())
            .saturating_mul(64),
        );
    BASE.saturating_add(source)
        .saturating_add(ast)
        .saturating_add(diagnostics)
        .saturating_add(tables)
}

/// Approximate bytes of a compiled program and every library it imports.
fn tree_bytes(program: &CompiledProgram) -> usize {
    let own = program_own_bytes(program);
    let imports = program
        .imports
        .iter()
        .filter_map(|import| import.library.as_deref())
        .fold(own, |total, library| {
            total.saturating_add(tree_bytes(library))
        });
    imports
}

/// Bytes charged to a cache entry: the compiled tree plus either its already shared prepared
/// runtime form or the deep clone a session will attach to a shared program.
fn cached_program_bytes(program: &CompiledProgram) -> usize {
    let compiled = tree_bytes(program);
    if let Some(prepared) = program.runtime.shared() {
        compiled.saturating_add(tree_bytes(prepared))
    } else if program.runtime.is_prepared_in_place() {
        compiled
    } else {
        compiled.saturating_mul(2)
    }
}

fn cache() -> &'static Mutex<ProgramCache> {
    static CACHE: OnceLock<Mutex<ProgramCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ProgramCache::default()))
}

/// Compiles `source` if no equal program is cached, and returns the shared compiled program.
/// The key covers the normalized source, `limits`, the resolver's namespace and cache revision,
/// and the compiler version; a library catalog change, a different limit, a source edit or an
/// eviction compiles again, while every other caller of the same program shares the same `Arc`.
pub fn compile_cached(
    source: &str,
    limits: Limits,
    libraries: &dyn LibraryResolver,
) -> Arc<CompiledProgram> {
    let normalized = normalize_source(source);
    let key = CacheKey::of(
        &normalized,
        limits,
        libraries.cache_namespace(),
        libraries.cache_revision(),
    );
    if let Some(program) = lock(cache()).get(key, &normalized) {
        perf::add(PineCounter::CompileCacheHits, 1);
        return program;
    }
    perf::add(PineCounter::CompileCacheMisses, 1);
    let program = Arc::new(super::compile_normalized(
        normalized.clone(),
        limits,
        libraries,
        &[],
    ));
    lock(cache()).insert(key, &normalized, program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{NoLibraries, compile};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};

    fn test_guard() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        lock(LOCK.get_or_init(|| Mutex::new(())))
    }

    struct Library {
        revision: AtomicU64,
        source: Mutex<String>,
    }

    impl LibraryResolver for Library {
        fn source_for_library(&self, path: &str) -> Option<String> {
            (path == "user/TestLib/1").then(|| lock(&self.source).clone())
        }

        fn cache_revision(&self) -> u64 {
            self.revision.load(Ordering::Acquire)
        }
    }

    struct EmptyA;
    struct EmptyB;

    impl LibraryResolver for EmptyA {
        fn source_for_library(&self, _: &str) -> Option<String> {
            None
        }
    }

    impl LibraryResolver for EmptyB {
        fn source_for_library(&self, _: &str) -> Option<String> {
            None
        }
    }

    fn library_source(value: &str) -> String {
        format!("//@version=6\nlibrary(\"TestLib\")\nexport value() =>\n    {value}\n")
    }

    fn program_with_source(source: &str) -> Arc<CompiledProgram> {
        let mut program = compile(
            "//@version=6\nindicator(\"Evict\")\nplot(close)\n",
            Limits::default(),
            &NoLibraries,
        );
        program.source = source.to_owned();
        Arc::new(program)
    }

    #[test]
    fn the_same_compilation_is_one_cached_program() {
        let _guard = test_guard();
        let source = "//@version=6\nindicator(\"CacheHit\")\nplot(close)\n";
        let first = compile_cached(source, Limits::default(), &NoLibraries);
        let second = compile_cached(source, Limits::default(), &NoLibraries);
        assert!(Arc::ptr_eq(&first, &second), "the same program is reused");
        assert!(first.is_valid());
    }

    #[test]
    fn compile_cached_normalizes_once_and_matches_line_endings() {
        let _guard = test_guard();
        let lf = "//@version=6\nindicator(\"Normalized\")\nplot(close)\n";
        let crlf = lf.replace('\n', "\r\n");
        let normalized = normalize_source(&crlf);
        assert_eq!(normalized, lf);
        let first = compile_cached(&crlf, Limits::default(), &NoLibraries);
        let second = compile_cached(lf, Limits::default(), &NoLibraries);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.source, lf);
        assert!(!first.source.contains('\r'));
    }

    #[test]
    fn source_limits_and_library_changes_are_different_programs() {
        let _guard = test_guard();
        let source = "//@version=6\nindicator(\"CacheKey\")\nplot(close)\n";
        let limits = Limits::default();
        let base = compile_cached(source, limits, &NoLibraries);
        let changed_source = "//@version=6\nindicator(\"CacheKey\")\nplot(open)\n";
        let changed_source = compile_cached(changed_source, limits, &NoLibraries);
        assert!(!Arc::ptr_eq(&base, &changed_source));
        let changed_limits = compile_cached(
            source,
            Limits {
                tokens: limits.tokens / 2,
                ..limits
            },
            &NoLibraries,
        );
        assert!(!Arc::ptr_eq(&base, &changed_limits));

        let library = Library {
            revision: AtomicU64::new(1),
            source: Mutex::new(library_source("1")),
        };
        let importing = "//@version=6\nindicator(\"Imports\")\nimport user/TestLib/1 as lib\nplot(lib.value())\n";
        let one = compile_cached(importing, limits, &library);
        let again = compile_cached(importing, limits, &library);
        assert!(Arc::ptr_eq(&one, &again));
        assert!(one.is_valid(), "{:?}", one.diagnostics);
        *lock(&library.source) = library_source("2");
        library.revision.fetch_add(1, Ordering::AcqRel);
        let two = compile_cached(importing, limits, &library);
        assert!(!Arc::ptr_eq(&one, &two));
        assert!(two.is_valid(), "{:?}", two.diagnostics);
        assert!(
            one.imports[0]
                .library
                .as_ref()
                .is_some_and(|program| program.source.contains("1"))
        );
        assert!(
            two.imports[0]
                .library
                .as_ref()
                .is_some_and(|program| program.source.contains("2"))
        );
        let direct = compile(importing, limits, &library);
        assert_eq!(direct.diagnostics, two.diagnostics);
    }

    #[test]
    fn different_resolvers_with_default_revision_do_not_share_a_program() {
        let _guard = test_guard();
        let source = "//@version=6\nindicator(\"NamespaceKey\")\nplot(close)\n";
        let limits = Limits::default();
        let a1 = compile_cached(source, limits, &EmptyA);
        let a2 = compile_cached(source, limits, &EmptyA);
        assert!(Arc::ptr_eq(&a1, &a2), "one resolver reuses its program");
        let b = compile_cached(source, limits, &EmptyB);
        let none = compile_cached(source, limits, &NoLibraries);
        assert!(!Arc::ptr_eq(&a1, &b));
        assert!(!Arc::ptr_eq(&a1, &none));
        assert!(!Arc::ptr_eq(&b, &none));
    }

    #[test]
    fn the_cache_is_bounded_by_estimated_bytes_and_evicts_lru() {
        perf::enable_for_tests();
        perf::reset();
        let mut cache = ProgramCache::default();
        let size = MAX_BYTES / 16;
        let source_a = "a".repeat(size);
        let source_b = "b".repeat(size);
        let source_c = "c".repeat(size);
        let key_a = CacheKey::of(&source_a, Limits::default(), 1, 0);
        let key_b = CacheKey::of(&source_b, Limits::default(), 1, 0);
        let key_c = CacheKey::of(&source_c, Limits::default(), 1, 0);
        let program_a = cache.insert(key_a, &source_a, program_with_source(&source_a));
        let program_b = cache.insert(key_b, &source_b, program_with_source(&source_b));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.bytes > 0 && cache.bytes <= MAX_BYTES);
        assert_eq!(cache.entries[&key_a].program.source, source_a);
        assert_eq!(cache.entries[&key_b].program.source, source_b);
        assert!(Arc::ptr_eq(&cache.entries[&key_b].program, &program_b));

        // A hit touches A, so B is now the least recently used entry.
        let touched = cache.get(key_a, &source_a).expect("A is cached");
        assert!(Arc::ptr_eq(&touched, &program_a));
        assert_eq!(cache.order.last(), Some(&key_a));

        let program_c = cache.insert(key_c, &source_c, program_with_source(&source_c));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.bytes <= MAX_BYTES);
        assert!(cache.get(key_b, &source_b).is_none(), "B was evicted");
        assert!(!cache.entries.contains_key(&key_b));
        assert!(Arc::ptr_eq(
            &cache
                .get(key_a, &source_a)
                .expect("A survived the LRU touch"),
            &program_a
        ));
        assert_eq!(
            cache.get(key_c, &source_c).expect("C is cached").source,
            source_c
        );
        assert!(Arc::ptr_eq(&cache.entries[&key_c].program, &program_c));

        // A program larger than the whole budget is returned but never cached.
        let huge = "h".repeat(MAX_BYTES);
        let huge_key = CacheKey::of(&huge, Limits::default(), 1, 0);
        let huge_program = program_with_source(&huge);
        let returned = cache.insert(huge_key, &huge, Arc::clone(&huge_program));
        assert!(Arc::ptr_eq(&returned, &huge_program));
        assert!(cache.get(huge_key, &huge).is_none());
        assert!(!cache.entries.contains_key(&huge_key));
        assert!(cache.bytes <= MAX_BYTES);
        let evictions = perf::snapshot()
            .into_iter()
            .find(|(name, _)| *name == "compile_cache_evictions")
            .map_or(0, |(_, value)| value);
        assert!(evictions >= 1, "the byte limit eviction is counted");
    }

    #[test]
    fn repeated_and_colliding_inserts_keep_one_key_one_program_and_its_charge() {
        let mut cache = ProgramCache::default();
        let source = "s".repeat(512);
        let key = CacheKey::of(&source, Limits::default(), 1, 0);
        let first = program_with_source(&source);
        let second = program_with_source(&source);
        let inserted = cache.insert(key, &source, Arc::clone(&first));
        assert!(Arc::ptr_eq(&inserted, &first));
        let bytes = cache.bytes;
        let again = cache.insert(key, &source, Arc::clone(&second));
        assert!(Arc::ptr_eq(&again, &first), "the first program wins");
        assert_eq!(cache.bytes, bytes, "the second insert is not charged twice");
        assert_eq!(cache.entries.len(), 1);

        // Two different sources that share a key: one must not answer for the other.
        let left = "aaaa".repeat(128);
        let right = "bbbb".repeat(128);
        let colliding = CacheKey {
            source_hash: fnv1a(left.as_bytes()),
            source_len: left.len(),
            limits: Limits::default().into(),
            libraries_namespace: 2,
            libraries_revision: 0,
            compiler_version: COMPILER_VERSION,
        };
        cache.remove(key);
        cache.insert(colliding, &left, program_with_source(&left));
        assert!(
            cache.get(colliding, &right).is_none(),
            "a collision is rejected"
        );
        assert!(!cache.entries.contains_key(&colliding));
        assert_eq!(cache.bytes, 0);
        let right_program = cache.insert(colliding, &right, program_with_source(&right));
        assert_eq!(
            cache
                .get(colliding, &right)
                .expect("right is cached")
                .source,
            right
        );
        assert!(cache.get(colliding, &left).is_none());
        assert_eq!(right_program.source, right);
    }

    #[test]
    fn concurrent_misses_of_one_source_return_one_program() {
        let _guard = test_guard();
        {
            let mut cache = lock(cache());
            cache.entries.clear();
            cache.order.clear();
            cache.bytes = 0;
        }
        let source = "//@version=6\nindicator(\"ConcurrentMiss\")\nplot(close)\n";
        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(move || compile_cached(source, Limits::default(), &NoLibraries))
            })
            .collect();
        let programs: Vec<Arc<CompiledProgram>> = handles
            .into_iter()
            .map(|handle| handle.join().expect("compile thread"))
            .collect();
        for program in &programs[1..] {
            assert!(
                Arc::ptr_eq(&programs[0], program),
                "a duplicate insert returns the first program"
            );
        }
        assert_eq!(
            lock(cache()).entries.len(),
            1,
            "the duplicate miss did not add a second entry"
        );
    }

    #[test]
    fn cached_bytes_include_recursive_imports_and_the_prepared_form() {
        let _guard = test_guard();
        let plain = compile(
            "//@version=6\nindicator(\"Plain\")\nplot(close)\n",
            Limits::default(),
            &NoLibraries,
        );
        assert_eq!(cached_program_bytes(&plain), tree_bytes(&plain) * 2);

        let library = "//@version=6\nlibrary(\"CountLib\")\nexport value() => 1\n";
        struct OneLibrary(String);
        impl LibraryResolver for OneLibrary {
            fn source_for_library(&self, path: &str) -> Option<String> {
                (path == "user/CountLib/1").then(|| self.0.clone())
            }
        }
        let importing = compile(
            "//@version=6\nindicator(\"Imports\")\nimport user/CountLib/1 as lib\nplot(lib.value())\n",
            Limits::default(),
            &OneLibrary(library.into()),
        );
        assert!(importing.is_valid(), "{:?}", importing.diagnostics);
        let imported = importing.imports[0].library.as_deref().expect("imported");
        assert!(
            tree_bytes(&importing) >= program_own_bytes(&importing) + tree_bytes(imported),
            "the imported library is charged to the cache entry"
        );
    }

    #[test]
    fn sessions_of_one_cached_program_share_it_and_run_independently() {
        let _guard = test_guard();
        use crate::compiler::program::InputValue;
        use crate::fixtures::{bars, limits, symbol};
        use crate::runtime::session::Session;
        use std::collections::HashMap;

        let source =
            "//@version=6\nindicator(\"Shared\")\nlen = input.int(1, \"Len\")\nplot(close * len)\n";
        let cached = compile_cached(source, limits(), &NoLibraries);
        let data = bars(8, 60_000);
        let mut one_inputs = HashMap::new();
        one_inputs.insert("len".to_owned(), InputValue::Int(1));
        let mut two_inputs = HashMap::new();
        two_inputs.insert("len".to_owned(), InputValue::Int(2));
        let mut one = Session::new(
            Arc::clone(&cached),
            one_inputs,
            limits(),
            Some(0.01),
            symbol(),
            None,
            None,
        );
        let mut two = Session::new(
            Arc::clone(&cached),
            two_inputs,
            limits(),
            Some(0.01),
            symbol(),
            None,
            Some((data[0].open_time, data[3].open_time)),
        );
        assert!(
            Arc::ptr_eq(&one.program, &two.program),
            "both sessions share the prepared runtime program"
        );
        one.evaluate(&data).expect("first session runs");
        two.evaluate(&data).expect("second session runs");
        let close = data.last().expect("a bar").close;
        assert_eq!(
            one.output().plots[0].values.last().copied().flatten(),
            Some(close)
        );
        assert_eq!(
            two.output().plots[0].values.last().copied().flatten(),
            Some(close * 2.0)
        );
        // The cached program itself is still the untouched compiled form.
        assert_eq!(cached.source, source);
        assert!(!cached.statements.is_empty());
        assert!(cached.runtime.shared().is_some());
    }
}
