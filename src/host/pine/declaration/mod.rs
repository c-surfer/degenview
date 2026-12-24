//! What a script declares, known without running it: its title, whether it draws over the price,
//! its inputs and the chart points they name. [`Declarations`] keeps it for each script on a chart,
//! compiled once and kept until the instance goes, its source changes or the script libraries it
//! compiles against do.

use crate::store::scripts::registry::LibraryRegistry;
use degenview_pine::compiler;
use degenview_pine::compiler::program::InputSchema;
use degenview_pine::inputs::points::{self, PointInput};
use degenview_pine::syntax::token::Limits;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Default)]
pub struct ScriptDeclaration {
    /// The `indicator()` / `strategy()` title, when it has one.
    pub title: Option<String>,
    /// `shorttitle`: what the legend calls the script, when it gives one.
    pub short_title: Option<String>,
    /// `format` and `precision`: how the script's values are written.
    pub format: Option<String>,
    pub precision: Option<i64>,
    pub overlay: bool,
    pub schema: InputSchema,
    pub points: Vec<PointInput>,
    /// Whether the script compiles. One that does not has nothing to ask for.
    pub valid: bool,
}

impl ScriptDeclaration {
    pub fn of(source: &str) -> Self {
        let program = crate::perf::timing("decl_compile.ns", || {
            crate::perf::count("decl_compile", 1);
            compiler::compile_cached(source, Limits::default(), &LibraryRegistry)
        });
        let valid = program.is_valid();
        let named = |title: &str| Some(title.trim().to_owned()).filter(|title| !title.is_empty());
        let declared = &program.declaration;
        Self {
            title: named(&declared.title),
            short_title: declared.short_title.as_deref().and_then(named),
            format: declared.format.clone(),
            precision: declared.precision,
            overlay: declared.overlay,
            points: points::points(&program.input_schema),
            schema: program.input_schema.clone(),
            valid,
        }
    }
}

/// The declarations of the scripts on one chart, against one state of the libraries.
#[derive(Default)]
pub struct Declarations(RefCell<Compiled>);

#[derive(Default)]
struct Compiled {
    libraries: u64,
    /// What each instance was last found to declare, with the text it was found in.
    by_instance: HashMap<u64, (String, Arc<ScriptDeclaration>)>,
}

impl Declarations {
    /// What the script of instance `id` declares. The legend asks every frame, so the text is
    /// compared with the last one of the instance, which costs far less than hashing it.
    pub fn of_instance(&self, id: u64, source: &str) -> Arc<ScriptDeclaration> {
        crate::perf::count("decl_calls", 1);
        let libraries = LibraryRegistry::revision();
        let mut compiled = self.0.borrow_mut();
        if compiled.libraries != libraries {
            compiled.libraries = libraries;
            compiled.by_instance.clear();
        }
        if let Some((text, declared)) = compiled.by_instance.get(&id)
            && crate::perf::timing("decl_source_cmp.ns", || text == source)
        {
            crate::perf::count("decl_hits", 1);
            return Arc::clone(declared);
        }
        crate::perf::count("decl_misses", 1);
        let declared = Arc::new(ScriptDeclaration::of(source));
        compiled
            .by_instance
            .insert(id, (source.to_owned(), Arc::clone(&declared)));
        declared
    }

    /// How many instances something is kept for.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.borrow().by_instance.len()
    }

    /// Forgets the instances `stays` says no to.
    pub fn retain(&self, stays: impl Fn(u64) -> bool) {
        self.0.borrow_mut().by_instance.retain(|id, _| stays(*id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::pine::script::{LocalScript, ScriptType};

    #[test]
    fn a_script_is_compiled_again_once_the_libraries_change() {
        let _restore = crate::store::scripts::registry::CatalogRestore::new();
        let declarations = Declarations::default();
        let source = "//@version=6\nindicator(\"T\")\nimport me/DeclarationCacheLib/1 as lib\n\
                      plot(lib.one())";
        let before = declarations.of_instance(1, source);
        assert!(!before.valid, "the library is not there yet");
        LibraryRegistry::publish(&[LocalScript {
            id: "declaration-cache-lib".into(),
            name: "DeclarationCacheLib".into(),
            script_type: ScriptType::Library,
            source: "//@version=6\nlibrary(\"DeclarationCacheLib\")\nexport one() =>\n    1\n"
                .into(),
            latest_revision_id: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            is_favorite: false,
            compile_record: None,
        }]);
        assert!(!Arc::ptr_eq(&before, &declarations.of_instance(1, source)));
    }

    #[test]
    fn an_instance_follows_its_source() {
        let _guard = crate::store::scripts::registry::test_lock();
        let declarations = Declarations::default();
        let one = "//@version=6\nindicator(\"One\")\nplot(close)";
        let two = "//@version=6\nindicator(\"Two\")\nplot(close)";
        let libraries = LibraryRegistry::revision();
        let first = declarations.of_instance(1, one);
        let again = declarations.of_instance(1, one);
        // Another test publishing a library in between compiles everything again, rightly.
        if LibraryRegistry::revision() == libraries {
            assert!(Arc::ptr_eq(&first, &again));
        }
        assert_eq!(
            declarations.of_instance(1, two).title.as_deref(),
            Some("Two")
        );
        assert_eq!(first.title.as_deref(), Some("One"));
    }

    #[test]
    fn a_declaration_uses_the_shared_compile_cache() {
        let _guard = crate::store::scripts::registry::test_lock();
        degenview_pine::perf::enable_for_tests();
        let source = "//@version=6\nindicator(\"DeclCacheHit\")\nplot(close)\n";
        let before = degenview_pine::perf::snapshot();
        let first = ScriptDeclaration::of(source);
        let after_first = degenview_pine::perf::snapshot();
        let second = ScriptDeclaration::of(source);
        let after_second = degenview_pine::perf::snapshot();
        assert_eq!(first.title.as_deref(), Some("DeclCacheHit"));
        assert_eq!(second.title, first.title);
        assert!(first.valid && second.valid);
        assert!(
            snapshot_value(&after_first, "compile_cache_misses")
                > snapshot_value(&before, "compile_cache_misses"),
            "the first declaration compiles"
        );
        assert!(
            snapshot_value(&after_second, "compile_cache_hits")
                > snapshot_value(&after_first, "compile_cache_hits"),
            "the second declaration reuses the cached program"
        );
    }

    #[test]
    fn a_forgotten_instance_and_a_replaced_source_are_released() {
        let _guard = crate::store::scripts::registry::test_lock();
        let declarations = Declarations::default();
        let one = "//@version=6\nindicator(\"One\")\nplot(close)";
        let two = "//@version=6\nindicator(\"Two\")\nplot(close)";
        let replaced = Arc::downgrade(&declarations.of_instance(1, one));
        let removed = Arc::downgrade(&declarations.of_instance(2, one));
        let kept = declarations.of_instance(1, two);
        assert!(replaced.upgrade().is_none());
        declarations.retain(|id| id == 1);
        assert!(removed.upgrade().is_none());
        assert_eq!(Arc::strong_count(&kept), 2);
    }

    fn snapshot_value(snapshot: &[(&'static str, u64)], name: &str) -> u64 {
        snapshot
            .iter()
            .find(|(key, _)| *key == name)
            .map_or(0, |(_, value)| *value)
    }

    /// Baseline of the declaration cache over 1 and 4 scripts. Counters are process-global, so
    /// run with `cargo test --release --lib perf_declaration_cache -- --ignored --nocapture
    /// --test-threads=1`; it does not touch the shared `LibraryRegistry`.
    #[test]
    #[ignore]
    fn perf_declaration_cache() {
        crate::perf::enable_for_tests();
        let sources: Vec<String> = (0..4)
            .map(|index| format!("//@version=6\nindicator(\"Perf{index}\")\nplot(close)\n"))
            .collect();
        for scripts in [1usize, 4] {
            let declarations = Declarations::default();
            for (id, source) in sources.iter().enumerate().take(scripts) {
                let _ = declarations.of_instance(id as u64, source);
            }
            let changed = format!("{}// changed\n", sources[0]);

            crate::perf::reset();
            let mut samples = Vec::with_capacity(1_000);
            for call in 0..1_000u64 {
                let id = call % scripts as u64;
                let start = std::time::Instant::now();
                let declared = declarations.of_instance(id, &sources[id as usize]);
                samples.push(start.elapsed().as_nanos() as u64);
                let _ = std::hint::black_box(&declared);
            }
            let hit_snapshot = crate::perf::snapshot();
            samples.sort_unstable();
            let hit_ns_med = samples[samples.len() / 2];
            let hits = snapshot_value(&hit_snapshot, "decl_hits");
            let compare_ns = snapshot_value(&hit_snapshot, "decl_source_cmp.ns");
            let warm_misses = snapshot_value(&hit_snapshot, "decl_misses");

            crate::perf::reset();
            let start = std::time::Instant::now();
            let _ = declarations.of_instance(0, &changed);
            let compile_ns = start.elapsed().as_nanos() as u64;
            let miss_snapshot = crate::perf::snapshot();
            let misses = snapshot_value(&miss_snapshot, "decl_misses");
            let compiles = snapshot_value(&miss_snapshot, "decl_compile");
            let compile_timed_ns = snapshot_value(&miss_snapshot, "decl_compile.ns");
            println!(
                "PERF decl scripts={scripts} hits={hits} misses={misses} hit_ns_med={hit_ns_med} compile_ns={compile_ns} compiles={compiles} compile_timed_ns={compile_timed_ns} compare_ns_avg={} warm_misses={warm_misses}",
                compare_ns / hits.max(1)
            );
            if hits == 0 || warm_misses != 0 {
                println!(
                    "PERF decl warning scripts={scripts} hits={hits} warm_misses={warm_misses} misses={misses} compiles={compiles}: cache hits were disturbed during the measurement"
                );
            }
        }
    }
}
