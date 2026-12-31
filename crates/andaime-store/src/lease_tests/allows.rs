//! What a lease lets its holder write, and which entries one may have.

use super::*;
use globset::Glob;

#[test]
fn subset_is_conservative_and_monotonic() {
    let s = Scope::of;
    assert!(s("docs/research/topic.md").subset_of(&s("docs/research/*.md")));
    assert!(!s("docs/research/topic.txt").subset_of(&s("docs/research/*.md")), "suffix-bearing old glob");
    assert!(!s("docs/other.md").subset_of(&s("docs/research/*.md")));
    assert!(!s("docs/**").subset_of(&s("docs/research/*.md")));
    assert!(s("src/a.rs").subset_of(&s("src/*.rs")));
    assert!(!s("src/a.py").subset_of(&s("src/*.rs")));
    assert!(!s("src/sub/**").subset_of(&s("src/*.rs")), "a wildcard old scope does not contain a subtree");
    assert!(s("src/a/**").subset_of(&s("src/**")));
    assert!(s("src/a/b.rs").subset_of(&s("src/**")));
    assert!(s("src/a/b.rs").subset_of(&s("src/a/")));
    assert!(s("src/a/").subset_of(&s("src/a/")));
    assert!(s("src/a/*.rs").subset_of(&s("src/")), "new glob under a bare directory prefix");
    assert!(!s("src/b/**").subset_of(&s("src/a/")));
    assert!(s("src/a.rs").subset_of(&s("src/a.rs")));
    assert!(!s("src/a.rs").subset_of(&s("src/ab.rs")));
    assert!(!s("src/a.rs").subset_of(&s("src/a/")), "a file exact scope only matches itself");
    assert!(s("resource:db").subset_of(&s("resource:db")));
    assert!(!s("resource:db").subset_of(&s("resource:cache")));
    assert!(!s("resource:db").subset_of(&s("src/**")));
    assert!(!s("src/**").subset_of(&s("resource:db")));
    assert!(s("anything").subset_of(&Scope::Any));
    assert!(Scope::Any.subset_of(&Scope::Any));
    assert!(!Scope::Any.subset_of(&s("src/**")));
    assert!(s("src/a/").subset_of(&Scope::Any));
    // The empty-path universal scope behaves like Any in the subset relation too.
    assert!(s("").subset_of(&s("")));
    assert!(s("src/a.rs").subset_of(&s("")));
    assert!(!s("").subset_of(&s("src/**")));
    assert!(s("").subset_of(&Scope::Any), "the empty-path universal scope is a subset of Any");
    // Identical non-exact patterns are subsets of themselves, even with suffix globs.
    assert!(s("docs/research/*.md").subset_of(&s("docs/research/*.md")));
    assert!(!s("docs/research/*.md").subset_of(&s("docs/research/*.txt")));
}

#[test]
fn allows_file_and_path_globs_cover_files_and_exclusive_paths() {
    let legacy = LeasePolicy::Legacy;
    let opt = LeasePolicy::Optimistic;
    let serial =
        Lease::of_data(&data(&["src/**"], &["migrations/**", "resource:db"], LeaseMode::Serial), "build", legacy);
    assert!(serial.allows_file("src/a.rs"));
    assert!(serial.allows_file("migrations/001.sql"));
    assert!(!serial.allows_file("docs/a.md"));
    assert!(!serial.allows_file("resource:db"), "resources name no path");
    assert_eq!(serial.path_globs(), vec!["src/**".to_owned(), "migrations/**".to_owned()]);
    assert_eq!(serial.enforced_globs(), serial.path_globs());
    let forecast = Lease::of_data(&data(&["src/**"], &["migrations/**"], LeaseMode::Optimistic), "build", opt);
    assert!(!forecast.path_globs().is_empty() && forecast.enforced_globs().is_empty());
    let narrow = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
    assert_eq!(serial.blocking_entries(&narrow), vec!["src/**".to_owned()]);
    assert_eq!(narrow.blocking_entries(&serial), vec!["src/a.rs".to_owned()]);

    let star = Lease::of_data(&data(&["src/*.rs"], &[], LeaseMode::Serial), "build", legacy);
    assert!(star.allows_file("src/a.rs"));
    assert!(!star.allows_file("src/a.py"));
    assert!(!star.allows_file("src/a.txt"));
    assert!(!star.allows_file("src/a/b"), "globset semantics for the finish check");
    let dir = Lease::of_data(&data(&["src/a/"], &[], LeaseMode::Serial), "build", legacy);
    assert!(dir.allows_file("src/a/b.rs"));

    let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
    assert!(any.allows_file("anything"));
    assert!(any.path_globs().is_empty());

    let read_only = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", legacy);
    assert!(read_only.read_only && !read_only.declares());
    assert!(!read_only.allows_file("anything"));
    assert!(read_only.path_globs().is_empty());

    // Optimistic: files are write intent, not hard claims; exclusive stays hard.
    let optimistic = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", opt);
    assert!(optimistic.hard.is_empty());
    assert!(optimistic.allows_file("src/a.rs"));
    assert!(!optimistic.allows_file("docs/a.md"));
    // Legacy policy serializes a stored optimistic row (kill switch).
    let forced = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", legacy);
    assert_eq!(forced.mode, LeaseMode::Serial);
    assert!(!forced.hard.is_empty());
    // PathRules gets files plus exclusive paths, skipping resources.
    let mixed =
        Lease::of_data(&data(&["docs/**"], &["migrations/**", "resource:db"], LeaseMode::Serial), "research", legacy);
    assert_eq!(mixed.path_globs(), vec!["docs/**".to_owned(), "migrations/**".to_owned()]);
    assert!(!mixed.read_only, "exclusive scopes keep a research task from being read-only");
}

#[test]
fn claim_round_trips_the_effective_lease_and_rebuilds_it() {
    let serial = Lease::of_data(&data(&["src/**"], &["resource:db"], LeaseMode::Serial), "build", LeasePolicy::Legacy);
    let claim = serial.claim(3);
    assert_eq!((claim.generation, claim.mode), (3, LeaseMode::Serial));
    assert_eq!(Lease::from_claim(&claim), serial);
    let read_only = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", LeasePolicy::Legacy);
    let rebuilt = Lease::from_claim(&read_only.claim(0));
    assert!(rebuilt.read_only && !rebuilt.declares());
    let optimistic = Lease::of_data(&data(&["docs/**"], &[], LeaseMode::Optimistic), "build", LeasePolicy::Optimistic);
    let rebuilt = Lease::from_claim(&optimistic.claim(1));
    assert_eq!(rebuilt.mode, LeaseMode::Optimistic);
    assert!(rebuilt.hard.is_empty() && !rebuilt.writes.is_empty());
    assert_eq!(rebuilt, optimistic);
}

#[test]
fn blocking_entries_are_holder_only_and_any_is_empty() {
    let legacy = LeasePolicy::Legacy;
    let holder = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Serial), "build", legacy);
    let waiter = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
    assert_eq!(holder.blocking_entries(&waiter), vec!["src/**".to_owned()], "holder entry, never waiter entry");
    let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
    assert!(any.blocking_entries(&waiter).is_empty(), "Any is represented as empty");
    assert_eq!(
        holder.blocking_entries(&any),
        vec!["src/**".to_owned()],
        "a universal waiter overlaps every holder entry, which stays holder-only"
    );
    let opt_holder = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", LeasePolicy::Optimistic);
    let serial_waiter = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
    assert_eq!(
        opt_holder.blocking_entries(&serial_waiter),
        vec!["src/**".to_owned()],
        "holder writes block a serial waiter's hard claim"
    );
}

/// Compiling the glob for each question was a third of a busy controller's CPU time. The
/// shortcuts must answer as a glob compiled for the question does.
#[test]
fn a_kept_glob_answers_as_a_freshly_compiled_one() {
    let globs = [
        "**",
        "*",
        "*.py",
        "**/b.py",
        "src/**",
        "src/*.rs",
        "src/**/a.rs",
        "src/{a,b}.rs",
        "src/[a-b].rs",
        "src/x[ab].rs",
        "s?c/a.rs",
        "docs/research/*.md",
        "src/a*",
        "[",
        "src/[",
        "{a,b",
        "\u{e9}t\u{e9}/*",
    ];
    let paths = [
        "a.py",
        "b.py",
        "src/a.rs",
        "src/b.rs",
        "src/x/a.rs",
        "src/x/y/a.rs",
        "src",
        "srcs/a.rs",
        "docs/research/x.md",
        "docs/x.md",
        "Src/a.rs",
        "\u{e9}t\u{e9}/x",
        "[",
        "{a",
    ];
    for round in ["compiled", "kept"] {
        for glob in globs {
            for path in paths {
                let fresh = Glob::new(glob).is_ok_and(|g| g.compile_matcher().is_match(path));
                assert_eq!(Scope::of(glob).allows_path(path), fresh, "{glob} on {path}, {round}");
            }
        }
    }
    // More globs than are kept: the answers stay right.
    for n in 0..=GLOBS_KEPT {
        assert!(Scope::of(&format!("d{n}/*.rs")).allows_path(&format!("d{n}/a.rs")));
    }
    assert!(GLOBS.read().unwrap().len() <= GLOBS_KEPT);
    assert!(Scope::of("src/*.rs").allows_path("src/a.rs") && !Scope::of("src/*.rs").allows_path("src/a.py"));
}

#[test]
fn a_folder_named_in_brackets_is_that_folder() {
    let start = "app/servers/[vmid]/start/route.ts";
    assert!(matches!(Scope::of(start), Scope::Path { exact: true, .. }));
    for scope in [start, "app/servers/[vmid]/", "app/servers/[vmid]/**", "app/servers/[vmid]/*/route.ts", "app/**"] {
        assert!(Scope::of(scope).allows_path(start), "{scope}");
        assert!(valid_entry("files", scope).is_ok(), "{scope}");
    }
    assert!(!Scope::of(start).allows_path("app/servers/v/start/route.ts"));
    assert!(!Scope::of("app/servers/[vmid]/**").allows_path("app/servers/route.ts"));
    assert!(valid_entry("files", "app/[server-id]/route.ts").is_ok() && valid_entry("files", "app/[").is_err());

    // A hyphen with a one-character piece is still a route name, not a character class.
    for name in ["[id-1]", "[x-id]", "[slug-2]", "[user-id-2]", "[x-1]", "[a-b-1]"] {
        let start = format!("app/{name}/route.ts");
        let inner = name.strip_prefix('[').and_then(|inner| inner.strip_suffix(']')).unwrap_or(name);
        assert!(matches!(Scope::of(&start), Scope::Path { exact: true, .. }), "{name}");
        assert!(Scope::of(&start).allows_path(&start), "{name}");
        assert!(Scope::of(&format!("app/{name}/**")).allows_path(&start), "{name}");
        assert!(!Scope::of(&format!("app/{name}/**")).allows_path(&format!("app/{inner}/route.ts")), "{name}");
        assert!(valid_entry("files", &start).is_ok(), "{name}");
        assert!(valid_entry("files", &format!("app/{name}/**")).is_ok(), "{name}");
    }
    // Real character classes still match one character.
    assert!(Scope::of("app/[a-z]/route.ts").allows_path("app/v/route.ts"));
    assert!(!Scope::of("app/[a-z]/route.ts").allows_path("app/[a-z]/route.ts"));

    // Two routes of one server are two files; the whole folder holds both.
    let (start, stop) = (Scope::of(start), Scope::of("app/servers/[vmid]/stop/route.ts"));
    assert!(!start.overlaps(&stop) && !start.write_overlap(&stop));
    let all = Scope::of("app/servers/[vmid]/**");
    assert!(all.overlaps(&stop) && all.write_overlap(&stop) && stop.subset_of(&all));

    // A claim kept from before, when this was taken for a pattern.
    let kept = Scope::Path { raw: start.raw().to_owned(), prefix: "app/servers/".to_owned(), exact: false };
    assert!(kept.allows_path(start.raw()) && kept.overlaps(&start));
}

#[test]
fn path_globs_matches_allows_path_for_directory_empty_and_windows_scopes() {
    let legacy = LeasePolicy::Legacy;
    let dir = Lease::of_data(&data(&["src/a/"], &[], LeaseMode::Serial), "build", legacy);
    assert_eq!(dir.path_globs(), vec!["src/a/**".to_owned()]);
    assert!(dir.allows_file("src/a/b.rs") && dir.allows_file("src/a/b/c.rs"));
    assert!(!dir.allows_file("src/ab/b.rs"));

    // An empty or whitespace entry means any path; mixed with globs it still means any file.
    for files in [vec![""], vec!["   "], vec!["", "src/**"], vec!["./"]] {
        let any = Lease::of_data(&data(&files, &[], LeaseMode::Serial), "build", legacy);
        assert!(any.path_globs().is_empty(), "{files:?} becomes unrestricted");
        assert!(any.allows_file("anything/at/all.rs"), "{files:?}");
    }

    // Raw entries are normalized before they reach PathRules: whitespace, `\` and `./`.
    let windows = Lease::of_data(&data(&["  .\\src\\a\\  "], &[], LeaseMode::Serial), "build", legacy);
    assert_eq!(windows.path_globs(), vec!["src/a/**".to_owned()]);
    assert!(windows.allows_file("src/a/b.rs"));
    let glob = Lease::of_data(&data(&[" ./src\\*.rs "], &[], LeaseMode::Serial), "build", legacy);
    assert_eq!(glob.path_globs(), vec!["src/*.rs".to_owned()]);
    assert!(glob.allows_file("src/a.rs"));

    // Exclusive paths get the same normalization as `files`.
    let mixed = Lease::of_data(&data(&["docs/"], &["migrations\\001\\"], LeaseMode::Serial), "build", legacy);
    assert_eq!(mixed.path_globs(), vec!["docs/**".to_owned(), "migrations/001/**".to_owned()]);
}

#[test]
fn subset_and_valid_entry_reject_parent_segments_and_absolute_paths() {
    let s = Scope::of;
    assert!(!s("src/../etc/**").subset_of(&s("src/**")));
    assert!(!s("src/../etc/x").subset_of(&s("src/**")));
    assert!(!s("src/./../etc/**").subset_of(&s("src/")));
    assert!(!s("src/**").subset_of(&s("src/../etc/**")));
    assert!(!s("src/../etc/**").subset_of(&s("src/../etc/**")), "unsafe scopes never prove a subset");
    assert!(s("src/a.rs").subset_of(&s("src/**")));

    for raw in ["/etc/**", "\\etc\\**", "../src/**", "src/../etc/**", "src\\..\\etc\\x", "C:/src/**", "~/src/**"] {
        let err = valid_entry("files", raw).unwrap_err();
        assert!(err.contains("relative path"), "{raw}: {err}");
        assert!(valid_entry("exclusive", raw).is_err(), "{raw}");
        assert!(valid_entry("reads", raw).is_err(), "{raw}");
    }
    assert!(valid_entry("files", "src/a.rs").is_ok());
    assert!(valid_entry("exclusive", "resource:db").is_ok());

    // A concrete changed path with `..` never matches, even a broad scope.
    let broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Serial), "build", LeasePolicy::Legacy);
    assert!(!broad.allows_file("src/../etc/passwd"));
    assert!(!broad.allows_file("../etc/passwd"));
    assert!(!broad.allows_file("/etc/passwd"));
    let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", LeasePolicy::Legacy);
    assert!(!any.allows_file("../etc/passwd"));
}

#[test]
fn valid_entry_checks_each_field() {
    assert!(valid_entry("files", "src/**").is_ok());
    assert!(valid_entry("files", "src/[").unwrap_err().contains("is not a valid glob"));
    assert!(valid_entry("files", "resource:db").unwrap_err().contains("put shared resources in `exclusive`"));
    assert!(valid_entry("reads", "docs/**").is_ok());
    assert!(valid_entry("reads", "resource:db").unwrap_err().contains("reads name paths, not resources"));
    assert!(valid_entry("exclusive", "migrations/**").is_ok());
    assert!(valid_entry("exclusive", "resource:db").is_ok());
    assert!(valid_entry("exclusive", "resource:").is_err());
    assert!(valid_entry("exclusive", "resource:two words").is_err());
    assert!(valid_entry("exclusive", "src/[").unwrap_err().contains("is not a valid glob"));
    assert!(matches!(valid_entry("exclusive", "resource:db"), Ok(Scope::Resource { name, .. }) if name == "db"));
    // Blank entries are refused instead of silently becoming the universal any-path scope.
    for field in ["files", "reads", "exclusive"] {
        for raw in ["", "   ", "\t"] {
            let err = valid_entry(field, raw).unwrap_err();
            assert!(err.contains(field) && err.contains("empty"), "{field} {raw:?}: {err}");
        }
    }
    assert!(valid_entry("nope", "src/**").unwrap_err().contains("unknown lease field"));
}
