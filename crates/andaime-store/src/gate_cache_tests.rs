use super::*;
use crate::testing::store;

fn env() -> EnvIdentity {
    EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: "boot-a".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: "fedcba9876543210".into(),
    }
}

fn key() -> CheckKey {
    CheckKey {
        schema: GATE_CACHE_SCHEMA,
        run_id: 1,
        project: "demo".into(),
        slot: "check:unit".into(),
        tree_oid: "t".repeat(40),
        base_oid: "b".repeat(40),
        command: "cargo test".into(),
        timeout_secs: 600,
        env: env(),
    }
}

fn entry(project: &str, key: &str, created_at: i64, expires_at: i64) -> CheckCacheEntry {
    CheckCacheEntry {
        key: key.to_owned(),
        project: project.to_owned(),
        run_id: 1,
        slot: "check:unit".into(),
        tree_oid: "t".repeat(40),
        base_oid: "b".repeat(40),
        command: "cargo test".into(),
        timeout_secs: 600,
        worker_id: "w-01".into(),
        boot_id: "boot-a".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: "fedcba9876543210".into(),
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: "5 passed, 0 failed".into(),
        created_at,
        expires_at,
    }
}

#[test]
fn env_tag_is_empty_without_boot_id() {
    let mut e = env();
    assert_eq!(e.tag().len(), 12);
    assert_eq!(e.digest().len(), 64);
    e.boot_id.clear();
    assert_eq!(e.tag(), "", "no boot id -> legacy exec ids");
    assert!(!e.digest().is_empty(), "the digest still exists");
    assert!(!e.complete(), "no boot id -> cache is off");
}

#[test]
fn env_digest_changes_with_boot_os_arch_shell_env_or_toolchain() {
    let base = env();
    let tag = base.tag();
    for mutate in [
        (|e: &mut EnvIdentity| e.project.push('x')) as fn(&mut EnvIdentity),
        |e: &mut EnvIdentity| e.worker_id.push('x'),
        |e: &mut EnvIdentity| e.boot_id.push('x'),
        |e: &mut EnvIdentity| e.os.push('x'),
        |e: &mut EnvIdentity| e.arch.push('x'),
        |e: &mut EnvIdentity| e.shell_env_digest.push('x'),
        |e: &mut EnvIdentity| e.toolchain_digest.push('x'),
    ] {
        let mut changed = base.clone();
        mutate(&mut changed);
        assert_ne!(changed.digest(), base.digest());
        assert_ne!(changed.tag(), tag);
    }
}

#[test]
fn env_is_complete_only_with_a_probe_and_boot_id() {
    let e = env();
    assert!(e.complete());
    let mut partial = e.clone();
    partial.toolchain_digest.clear();
    assert!(!partial.complete(), "a missing probe disables the cache");
    let mut empty = e.clone();
    empty.shell_env_digest.clear();
    assert!(!empty.complete());
}

#[test]
fn cache_key_changes_with_every_component() {
    let base = key();
    let k = base.key();
    assert_eq!(k.len(), 64);
    assert_eq!(k, base.key(), "stable");
    for mutate in [
        (|c: &mut CheckKey| c.schema += 1) as fn(&mut CheckKey),
        |c: &mut CheckKey| c.run_id += 1,
        |c: &mut CheckKey| c.project.push('x'),
        |c: &mut CheckKey| c.slot.push('x'),
        |c: &mut CheckKey| c.tree_oid.push('x'),
        |c: &mut CheckKey| c.base_oid.push('x'),
        |c: &mut CheckKey| c.command.push('x'),
        |c: &mut CheckKey| c.timeout_secs += 1,
        |c: &mut CheckKey| c.env.project.push('x'),
        |c: &mut CheckKey| c.env.worker_id.push('x'),
        |c: &mut CheckKey| c.env.boot_id.push('x'),
        |c: &mut CheckKey| c.env.os.push('x'),
        |c: &mut CheckKey| c.env.arch.push('x'),
        |c: &mut CheckKey| c.env.shell_env_digest.push('x'),
        |c: &mut CheckKey| c.env.toolchain_digest.push('x'),
    ] {
        let mut changed = base.clone();
        mutate(&mut changed);
        assert_ne!(changed.key(), k, "a changed component must change the key");
    }
}

#[tokio::test]
async fn cache_entries_round_trip_with_tests_and_expiry() {
    let (_d, s) = store().await;
    let future = now_ms() + 60_000;
    let mut e = entry("demo", "k1", now_ms(), future);
    s.gate_cache_put(&e).await.unwrap();
    assert_eq!(s.gate_cache_get("k1").await.unwrap(), Some(e.clone()));

    let mut no_tests = entry("demo", "k2", now_ms(), future);
    no_tests.tests = None;
    no_tests.detail = "passed".into();
    s.gate_cache_put(&no_tests).await.unwrap();
    let got = s.gate_cache_get("k2").await.unwrap().unwrap();
    assert_eq!((got.tests, got.detail.as_str()), (None, "passed"));

    // A newer entry refreshes the row; an older one does not overwrite it.
    let mut newer = e.clone();
    newer.detail = "newer".into();
    newer.created_at += 10;
    newer.expires_at += 10;
    s.gate_cache_put(&newer).await.unwrap();
    assert_eq!(s.gate_cache_get("k1").await.unwrap().unwrap().detail, "newer");
    e.detail = "older".into();
    s.gate_cache_put(&e).await.unwrap();
    assert_eq!(s.gate_cache_get("k1").await.unwrap().unwrap().detail, "newer");

    // An expired row is never returned, even before the pruner runs.
    let mut expired = entry("demo", "k3", now_ms() - 10_000, now_ms() - 1);
    expired.tests = None;
    s.gate_cache_put(&expired).await.unwrap();
    assert_eq!(s.gate_cache_get("k3").await.unwrap(), None);
    assert!(s.gate_cache_get("missing").await.unwrap().is_none());
}

#[tokio::test]
async fn baseline_entries_round_trip_but_never_read_as_check_passes() {
    let (_d, s) = store().await;
    let future = now_ms() + 60_000;
    let e = entry("demo", "bk1", now_ms(), future);
    s.gate_baseline_put(
        "bk1",
        &e.project,
        e.run_id,
        "baseline:check:build",
        &e.tree_oid,
        &e.command,
        e.timeout_secs,
        &env(),
        false,
        "error: red main",
        e.created_at,
        future,
    )
    .await
    .unwrap();
    assert_eq!(s.gate_baseline_get("bk1").await.unwrap(), Some((false, "error: red main".into())));
    let passed = async |run, tree: &str, command: &str| s.passed_somewhere(run, tree, command).await.unwrap();
    assert!(!passed(e.run_id, &e.tree_oid, &e.command).await, "a failure is no pass");
    assert_eq!(s.gate_cache_get("bk1").await.unwrap(), None, "a baseline row is never served as a check pass");
    s.gate_baseline_put(
        "bk1",
        &e.project,
        e.run_id,
        "baseline:check:build",
        &e.tree_oid,
        &e.command,
        e.timeout_secs,
        &env(),
        true,
        "",
        e.created_at + 5,
        future + 5,
    )
    .await
    .unwrap();
    assert_eq!(s.gate_baseline_get("bk1").await.unwrap(), Some((true, String::new())));
    assert!(passed(e.run_id, &e.tree_oid, &e.command).await);
    for (run, tree, command) in [
        (e.run_id + 1, e.tree_oid.as_str(), e.command.as_str()),
        (e.run_id, "another", e.command.as_str()),
        (e.run_id, e.tree_oid.as_str(), "another"),
    ] {
        assert!(!passed(run, tree, command).await, "{run} {tree} {command}");
    }
    assert_eq!(s.gate_baseline_get("missing").await.unwrap(), None);

    // Expired baseline verdicts are not returned.
    let past = now_ms() - 10_000;
    s.gate_baseline_put("bk2", "demo", 1, "baseline:check:build", "t", "cmd", 60, &env(), false, "old", past, past + 1)
        .await
        .unwrap();
    assert_eq!(s.gate_baseline_get("bk2").await.unwrap(), None);
}

#[tokio::test]
async fn cache_prune_drops_expired_and_caps_a_project_to_the_newest_entries() {
    let (_d, s) = store().await;
    let future = now_ms() + 60_000;
    for (key, created) in [("a1", 1), ("a2", 2), ("a3", 3), ("a4", 4)] {
        let mut e = entry("alpha", key, created, future);
        e.tests = None;
        s.gate_cache_put(&e).await.unwrap();
    }
    let mut b = entry("beta", "b1", 1, future);
    b.tests = None;
    s.gate_cache_put(&b).await.unwrap();
    assert_eq!(s.gate_cache_prune(50, 2).await.unwrap(), 2, "two oldest alpha entries are capped");
    assert!(s.gate_cache_get("a1").await.unwrap().is_none());
    assert!(s.gate_cache_get("a2").await.unwrap().is_none());
    assert!(s.gate_cache_get("a3").await.unwrap().is_some());
    assert!(s.gate_cache_get("a4").await.unwrap().is_some());
    assert!(s.gate_cache_get("b1").await.unwrap().is_some(), "another project is not touched");
    assert_eq!(s.gate_cache_prune(future + 1, 2).await.unwrap(), 3, "all expired rows are dropped");
    assert!(s.gate_cache_get("a3").await.unwrap().is_none());
    assert!(s.gate_cache_get("b1").await.unwrap().is_none());
}
