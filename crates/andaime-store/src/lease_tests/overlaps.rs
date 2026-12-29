//! Whether two leases, or two paths of them, meet.

use super::*;

#[test]
fn scopes_keep_the_existing_overlap_matrix_and_name_resources() {
    assert_eq!(literal_prefix("src/links/**/*.py"), "src/links/");
    assert_eq!(literal_prefix("./tests/test_[ab].py"), "tests/test_");
    assert!(leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links/store.py"])));
    assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/links/*.py"])));
    assert!(!leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links.py"])));
    assert!(!leases_overlap(&lease(&["src/a/**", "docs/a.md"]), &lease(&["src/b/**", "tests/**"])));
    assert!(leases_overlap(&lease(&[]), &lease(&["anything"])), "no lease is every file");
    assert!(leases_overlap(&lease(&["src/{a,b}.py"]), &lease(&["src/c.py"])), "braces err toward waiting");
    assert!(leases_overlap(&lease(&["src/a"]), &lease(&["src/a"])), "the same file overlaps itself");
    assert!(leases_overlap(&lease(&["src/a", "docs/x.md"]), &lease(&["docs/x.md"])));
    assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/ab"])), "a prefix is not a directory");
    assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/b"])), "a file is not its child path");
    assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/**"])), "a file is not a directory tree");
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b"])));
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b/c.rs"])));
    assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab"])));
    assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/a"])), "the directory name is not a file in it");
    assert!(leases_overlap(&lease(&["src/"]), &lease(&["src/a/b.rs"])));
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/"])));
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/a"])));
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab"])));
    assert!(!leases_overlap(&lease(&["src/ab*"]), &lease(&["src/a"])));
    assert!(!leases_overlap(&lease(&["src/a*"]), &lease(&["src/b*"])));
    assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab*"])));
    assert!(leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/a*"])));
    assert!(!leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/ab*"])));
    assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/ab"])));
    assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["srcx"])));
    assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["src"])));
    assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b*"])));
    assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab*"])));
    assert!(leases_overlap(&lease(&["././src/a*"]), &lease(&["src/ab"])));
    assert!(leases_overlap(&lease(&["src\\a"]), &lease(&["src/a"])));
    assert!(leases_overlap(&lease(&[""]), &lease(&["src/a"])), "an empty glob names any file");
    // Resources: equality only among themselves, never overlapping paths.
    let db = Scope::of("resource:db");
    let db2 = Scope::of("resource:db");
    let other = Scope::of("resource:cache");
    assert_eq!(db, db2);
    assert!(db.overlaps(&db2));
    assert!(!db.overlaps(&other));
    assert!(!db.overlaps(&Scope::of("src/**")));
    assert!(Scope::Any.overlaps(&db) && db.overlaps(&Scope::Any));
    // An empty path entry is the universal any-path scope and must overlap resources like
    // `Any`, while a root-level glob such as `*.py` is not any path at all.
    let empty = Scope::of("");
    assert!(empty.overlaps(&db) && db.overlaps(&empty));
    assert!(empty.is_any_path() && Scope::Any.is_any_path());
    assert!(Scope::of("   ").is_any_path() && Scope::of("./").is_any_path());
    assert!(!Scope::of("**").is_any_path(), "a wildcard pattern is not the universal scope");
    assert!(!Scope::of("*.py").is_any_path());
    assert!(Scope::Any.overlaps(&Scope::of("*.py")));
    assert!(!db.overlaps(&Scope::of("*.py")));
}

#[test]
fn write_overlap_proves_disjointness_without_missing_real_overlaps() {
    let s = Scope::of;
    // Exact paths use the same matcher as allows_path/PathRules.
    assert!(!s("src/a.rs").write_overlap(&s("src/b.rs")));
    assert!(s("src/a.rs").write_overlap(&s("src/a.rs")));
    assert!(s("src/a.rs").write_overlap(&s("src/*.rs")));
    assert!(!s("src/a.rs").write_overlap(&s("src/*.py")));
    assert!(!s("src/a/b.rs").write_overlap(&s("src/a/*.py")));
    assert!(s("src/a/b.py").write_overlap(&s("src/a/*.py")));
    assert!(s("src/a/b.rs").write_overlap(&s("src/a/**")));
    assert!(!s("src/a").write_overlap(&s("src/a/**")), "foo/** does not match foo itself");
    assert!(!s("src/ab/c.rs").write_overlap(&s("src/a/")));
    // Globset's default `*` crosses `/` (the finish check and PathRules use the same
    // semantics), so `tests/*.py` really does allow `tests/sub/a.py`: never prove these
    // disjoint, even though a single-segment reading of `*` would.
    assert!(s("tests/*.py").write_overlap(&s("tests/sub/**")));
    assert!(s("tests/*.py").allows_path("tests/sub/a.py"));
    // Incompatible literal prefixes and incompatible fixed suffixes are safe to separate.
    assert!(!s("tests/**").write_overlap(&s("site/**")));
    assert!(s("tests/**").write_overlap(&s("tests/unit/**")));
    assert!(!s("src/a*").write_overlap(&s("src/b*")));
    assert!(s("src/a*").write_overlap(&s("src/ab*")));
    assert!(!s("src/*.py").write_overlap(&s("src/*.rs")));
    assert!(!s("src/*/c").write_overlap(&s("src/*/d")));
    assert!(s("src/*a.py").write_overlap(&s("src/*.py")));
    assert!(!s("src/a/").write_overlap(&s("src/ab/**")));
    assert!(s("src/a/").write_overlap(&s("src/a/b*")));
    // Hard overlap stays conservative for braces; the soft check may prove disjointness.
    assert!(s("src/{a,b}.py").overlaps(&s("src/c.py")));
    assert!(!s("src/{a,b}.py").write_overlap(&s("src/c.py")));
    // Universal/anyscope and resource consistency.
    assert!(s("").write_overlap(&s("src/a.rs")));
    assert!(s("**").write_overlap(&s("src/a.rs")));
    assert!(s("").write_overlap(&s("resource:db")));
    assert!(!s("*.py").write_overlap(&s("resource:db")));
    assert!(s("resource:db").write_overlap(&s("resource:db")));
    assert!(!s("resource:db").write_overlap(&s("resource:cache")));
    assert!(!s("resource:db").write_overlap(&s("src/**")));
}

/// The literal parts alone settle most pairs; they never say anything else than the close look does.
#[test]
fn the_quick_look_at_two_paths_answers_as_the_close_one() {
    let all = [
        "src/a.rs",
        "./src/a.rs",
        "src\\a.rs",
        " src/a.rs ",
        "src/a.rs.bak",
        "src",
        "src/",
        "src/**",
        "src/*.rs",
        "src/*",
        "s*",
        "**",
        "*.rs",
        "**/*.rs",
        "?rc/a.rs",
        "src/{a,b}.rs",
        "src/[ab].rs",
        "app/[id]/page.tsx",
        "app/[id]/**",
        "app/[id]",
        "app/**",
        "app/i/page.tsx",
        "products/x/**",
        "products/xy/**",
        "products/x/fixed.tsv",
        "docs/*.md",
        "docs/a.md",
        "/etc/passwd",
        "/etc/**",
        "~/x",
        "../src/a.rs",
        "src/../src/a.rs",
        "src/../**",
        "C:/x",
        "C:/**",
        "Src/a.rs",
    ];
    let scopes = all.map(Scope::of);
    let mut settled = 0;
    for a in &scopes {
        for b in &scopes {
            assert_eq!(a.write_overlap(b), a.may_share(b), "{} and {}", a.raw(), b.raw());
            settled += usize::from(!a.write_overlap(b));
        }
    }
    assert!(settled > 500, "{settled} pairs have nothing in common");
    for any in ["", "  ", "./", "././"] {
        assert!(Scope::of(any).is_any_path() && Scope::of(any).write_overlap(&Scope::of("src/a.rs")), "{any:?}");
    }
    assert!(scopes.iter().all(|s| !s.is_any_path()));
}

#[test]
fn merge_risk_uses_refined_write_overlap_and_research_files_are_advisory_under_optimistic() {
    let opt = LeasePolicy::Optimistic;
    let legacy = LeasePolicy::Legacy;
    let py = Lease::of_data(&data(&["src/*.py"], &[], LeaseMode::Optimistic), "build", opt);
    let rs = Lease::of_data(&data(&["src/*.rs"], &[], LeaseMode::Optimistic), "build", opt);
    let broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", opt);
    assert!(!merge_risk(&py, &rs), "provably disjoint suffixes are not merge risk");
    assert!(!py.write_overlap(&rs));
    assert!(!hard_conflict(&py, &rs));
    assert!(merge_risk(&py, &broad));
    assert_eq!(py.overlapping_writes(&rs), Vec::<String>::new());
    assert_eq!(broad.overlapping_writes(&py), vec!["src/**".to_owned()]);

    // Research files: legacy stays a serial hard lease; under optimistic they are advisory
    // (research never commits), while explicit `exclusive` scopes stay hard.
    let legacy_research = Lease::of_data(&data(&["docs/**"], &[], LeaseMode::Serial), "research", legacy);
    assert!(!legacy_research.read_only);
    assert!(!legacy_research.hard.is_empty() && !legacy_research.writes.is_empty());
    let opt_research = Lease::of_data(&data(&["docs/**"], &[], LeaseMode::Optimistic), "research", opt);
    assert!(opt_research.read_only && !opt_research.declares());
    assert!(opt_research.hard.is_empty() && opt_research.writes.is_empty());
    assert!(!hard_conflict(&opt_research, &broad));
    assert!(!merge_risk(&opt_research, &broad));
    assert!(!merge_risk(&broad, &opt_research));
    let opt_research_ex = Lease::of_data(&data(&["docs/**"], &["resource:db"], LeaseMode::Serial), "research", opt);
    assert!(!opt_research_ex.read_only);
    assert_eq!(opt_research_ex.writes.len(), 1, "files stay advisory; only exclusive remains");
    assert_eq!(opt_research_ex.hard.len(), 1);
    let db = Lease::of_data(&data(&["src/a.rs"], &["resource:db"], LeaseMode::Optimistic), "build", opt);
    assert!(hard_conflict(&opt_research_ex, &db));
    assert!(!merge_risk(&opt_research_ex, &db));
}

/// The machine's own tasks name no files: their builder looks for the cause first.
#[test]
fn a_task_without_files_stands_for_what_it_changed_once_it_finished() {
    let mut open = data(&[], &[], LeaseMode::Optimistic);
    let of = |data: &TaskData, policy| Lease::of_data(data, "build", policy);
    assert!(of(&open, LeasePolicy::Optimistic).hard.is_empty(), "it holds nothing back");
    open.actual_files = vec!["src/a.rs".into()];
    let done = of(&open, LeasePolicy::Optimistic);
    assert!(!done.is_any_write() && done.allows_file("src/a.rs") && !done.allows_file("src/b.rs"));
    assert!(of(&open, LeasePolicy::Legacy).is_any_write(), "a serial task holds what it may write");
    let declares = |file: &str| Lease::declares_file(&open, "build", LeasePolicy::Optimistic, file);
    assert!(declares("src/b.rs"), "whatever it changes after it was sent back is as it should be");
}

#[test]
fn any_write_is_distinct_from_read_only_and_root_globs() {
    let legacy = LeasePolicy::Legacy;
    let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
    assert!(any.is_any_write());
    let blank = Lease::of_data(&data(&["  "], &[], LeaseMode::Serial), "build", legacy);
    assert!(blank.is_any_write(), "legacy blank entries still mean any path");
    let root_glob = Lease::of_data(&data(&["*.py"], &[], LeaseMode::Serial), "build", legacy);
    assert!(!root_glob.is_any_write(), "an empty literal prefix does not make a glob universal");
    let research = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", legacy);
    assert!(!research.is_any_write(), "read-only is not any-write");
    let exclusive = Lease::of_data(&data(&[], &["resource:db"], LeaseMode::Serial), "research", legacy);
    assert!(!exclusive.is_any_write());
    let opt_any = Lease::of_data(&data(&[], &[], LeaseMode::Optimistic), "build", LeasePolicy::Optimistic);
    assert!(opt_any.is_any_write());
}

#[test]
fn hard_conflict_is_symmetric_and_mode_aware() {
    let legacy = LeasePolicy::Legacy;
    let opt = LeasePolicy::Optimistic;
    let serial_broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Serial), "build", legacy);
    let serial_narrow = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
    let serial_empty = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
    let opt_broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", opt);
    let opt_narrow = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Optimistic), "build", opt);
    let opt_res = Lease::of_data(&data(&["src/a.rs"], &["resource:db"], LeaseMode::Optimistic), "build", opt);
    let opt_res2 = Lease::of_data(&data(&["src/b.rs"], &["resource:db"], LeaseMode::Optimistic), "build", opt);
    let read_only = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", legacy);

    assert!(hard_conflict(&serial_broad, &serial_narrow));
    assert!(hard_conflict(&serial_narrow, &serial_broad));
    assert!(hard_conflict(&serial_empty, &opt_narrow), "a serial universal lease blocks writers");
    assert!(hard_conflict(&opt_narrow, &serial_empty));
    assert!(hard_conflict(&serial_broad, &opt_narrow), "serial holder vs optimistic writes");
    assert!(hard_conflict(&opt_narrow, &serial_broad), "optimistic holder vs serial waiter");
    assert!(!hard_conflict(&opt_broad, &opt_narrow));
    assert!(!hard_conflict(&opt_narrow, &opt_broad));
    assert!(merge_risk(&opt_broad, &opt_narrow));
    assert!(merge_risk(&opt_narrow, &opt_broad));
    assert!(!merge_risk(&serial_broad, &serial_narrow));
    assert!(!merge_risk(&serial_broad, &opt_narrow));
    let excl_file = Lease::of_data(&data(&["src/a.rs"], &["migrations/**"], LeaseMode::Optimistic), "build", opt);
    let migrations = Lease::of_data(&data(&["migrations/001.sql"], &[], LeaseMode::Optimistic), "build", opt);
    assert!(hard_conflict(&excl_file, &migrations), "an exclusive path is hard in optimistic mode");
    assert!(hard_conflict(&migrations, &excl_file));
    assert!(hard_conflict(&opt_res, &opt_res2), "the same resource name is hard even with disjoint files");
    assert!(!hard_conflict(&opt_res, &opt_narrow), "a resource does not conflict with path-only files");
    assert!(!hard_conflict(&read_only, &serial_empty));
    assert!(!hard_conflict(&serial_empty, &read_only));
    assert!(!merge_risk(&read_only, &opt_broad));
    assert!(!hard_conflict(
        &opt_broad,
        &Lease::of_data(&data(&["docs/a.md"], &[], LeaseMode::Optimistic), "build", opt)
    ));
}
