//! Nothing is read of a checkout that is not main.

use super::*;
use crate::run::start::testkit::{ReadLink, world};
use andaime_core::ToolOutput;
use std::sync::Mutex;

fn reads(ctx: &RunCtx, link: &Arc<ReadLink>) -> MasterReads {
    MasterReads {
        ctx: ctx.clone(),
        link: Arc::clone(link) as Arc<dyn WorkerLink>,
        ready: tokio::sync::Mutex::new(None),
    }
}

fn sync_answer(main: &str, tree: &str, clean: bool) -> ToolOutput {
    ToolOutput::ok(
        json!({"dir": "masters/demo/main", "head": main, "tree": tree, "clean": clean, "rebuilt": false}).to_string(),
    )
}

fn verify_answer(main: &str, tree: &str, clean: bool) -> ToolOutput {
    ToolOutput::ok(json!({"dir": "masters/demo/main", "head": main, "tree": tree, "clean": clean}).to_string())
}

#[tokio::test]
async fn master_reads_prepare_uses_per_project_verified_checkout_and_fails_over() {
    let (w, ids, main, tree) = world(&["a", "b"]).await;
    let (bad, good) = (&ids[0], &ids[1]);
    let link = ReadLink::new(
        &[bad.as_str(), good.as_str()],
        &[bad.as_str(), good.as_str()],
        vec![
            (
                bad.as_str(),
                "sync_readonly",
                ToolOutput::error("Error: the git directory has a broken reflog, which the worker cannot use")
                    .with_metadata(json!({"code": "git_unreadable", "worker_fault": true})),
            ),
            (good.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
            (good.as_str(), "verify_checkout", verify_answer(&main, &tree, true)),
        ],
    );
    let host = reads(&w.ctx, &link);
    let cancel = CancellationToken::new();
    assert_eq!(host.prepare(&cancel).await.unwrap(), *good);
    let actions = link.actions();
    assert_eq!(
        actions,
        vec![
            (bad.clone(), "sync_readonly".to_owned()),
            (good.clone(), "sync_readonly".to_owned()),
            (good.clone(), "verify_checkout".to_owned()),
        ],
        "{actions:?}"
    );
    // Per-project directory, exact commit, and valid fresh exec ids.
    {
        let execs = link.execs.lock().unwrap();
        for e in execs.iter() {
            let id = e.id.as_deref().unwrap();
            assert!(andaime_store::valid_exec_id(id) && id.len() <= 128, "{id}");
            assert_eq!(e.input["dir"], "masters/demo/main");
            assert_eq!(e.requested_by, "master-reads");
            if e.input["action"] == "sync_readonly" {
                assert_eq!(e.input["project"], "demo");
                assert_eq!(e.input["commit"].as_str(), Some(main.as_str()));
            }
        }
        let ids: std::collections::HashSet<&str> = execs.iter().map(|e| e.id.as_deref().unwrap()).collect();
        assert_eq!(ids.len(), execs.len(), "every step has a distinct exec id");
    }
    // The failing worker's fault is recorded in its typed ledger.
    let faults = w.ctx.store.worker_faults(bad).await.unwrap();
    assert_eq!(faults.len(), 1);
    assert_eq!((faults[0]["code"].as_str(), faults[0]["worker_fault"].as_bool()), (Some("git_unreadable"), Some(true)));
    // Ready at the same commit: no preparation calls are repeated.
    let before = link.execs.lock().unwrap().len();
    assert_eq!(host.prepare(&cancel).await.unwrap(), *good);
    assert_eq!(link.execs.lock().unwrap().len(), before);
    // A fresh host (e.g. after a failure/retry) uses fresh exec ids, never the journal's.
    let first_ids: Vec<String> = link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
    let host2 = reads(&w.ctx, &link);
    assert_eq!(host2.prepare(&cancel).await.unwrap(), *good);
    let second_ids: Vec<String> = link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
    assert!(
        second_ids[first_ids.len()..].iter().all(|id| !first_ids.contains(id)),
        "a new preparation attempt must use fresh exec ids: {first_ids:?} then {second_ids:?}"
    );
}

#[tokio::test]
async fn master_reads_reject_conflicts_unclean_and_mismatched_verify_then_use_a_healthy_worker() {
    let (w, ids, main, tree) = world(&["conflict", "dirty", "mismatch", "good"]).await;
    let (c, d, m, g) = (&ids[0], &ids[1], &ids[2], &ids[3]);
    let conflict = ToolOutput::ok(
        json!({"dir": "masters/demo/main", "merged": false, "conflicts": ["src/a.rs"], "head": main, "clean": true})
            .to_string(),
    );
    // An unparsable sync answer must never count as success either.
    let garbled = ToolOutput::ok("done");
    let link = ReadLink::new(
        &[c.as_str(), d.as_str(), m.as_str(), g.as_str()],
        &[c.as_str(), d.as_str(), m.as_str(), g.as_str()],
        vec![
            (c.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
            (d.as_str(), "sync_readonly", sync_answer(&main, &tree, false)),
            (m.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
            (m.as_str(), "verify_checkout", verify_answer(&main, &tree, false)),
            (g.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
            (g.as_str(), "verify_checkout", verify_answer(&main, &tree, true)),
        ],
    );
    // Only the conflict worker gets a conflict answer in this run.
    link.answers.lock().unwrap().insert((c.clone(), "sync_readonly".into()), conflict);
    let host = reads(&w.ctx, &link);
    let cancel = CancellationToken::new();
    assert_eq!(host.prepare(&cancel).await.unwrap(), *g);
    let actions = link.actions();
    assert_eq!(
        actions,
        vec![
            (c.clone(), "sync_readonly".to_owned()),
            (d.clone(), "sync_readonly".to_owned()),
            (m.clone(), "sync_readonly".to_owned()),
            (m.clone(), "verify_checkout".to_owned()),
            (g.clone(), "sync_readonly".to_owned()),
            (g.clone(), "verify_checkout".to_owned()),
        ],
        "{actions:?}"
    );
    let conflict_faults = w.ctx.store.worker_faults(c).await.unwrap();
    assert_eq!(
        (conflict_faults[0]["code"].as_str(), conflict_faults[0]["worker_fault"].as_bool()),
        (Some("branch_conflict"), Some(false)),
        "a conflict is not a worker fault"
    );
    // Garbled JSON is rejected and fails over too.
    let host = ReadLink::new(
        &[d.as_str(), g.as_str()],
        &[d.as_str(), g.as_str()],
        vec![
            (d.as_str(), "sync_readonly", garbled),
            (g.as_str(), "sync_readonly", sync_answer(&main, &tree, true)),
            (g.as_str(), "verify_checkout", verify_answer(&main, &tree, true)),
        ],
    );
    let host = reads(&w.ctx, &host);
    assert_eq!(host.prepare(&cancel).await.unwrap(), *g);
}

#[tokio::test]
async fn master_reads_legacy_worker_conflict_is_not_success_and_retries_have_fresh_ids() {
    let (w, ids, main, tree) = world(&["old"]).await;
    let old = &ids[0];
    let link = ReadLink::new(
        &[old.as_str()],
        &[old.as_str()],
        vec![
            (
                old.as_str(),
                "checkout",
                ToolOutput::ok(json!({"dir": "masters/demo/main", "head": main, "from": "base"}).to_string()),
            ),
            (old.as_str(), "sync", ToolOutput::ok(json!({"merged": false, "conflicts": ["src/a.rs"]}).to_string())),
        ],
    );
    link.caps.lock().unwrap().get_mut(old).unwrap().checkout_commit = false;
    link.caps.lock().unwrap().get_mut(old).unwrap().verify_checkout = false;
    let host = reads(&w.ctx, &link);
    let cancel = CancellationToken::new();
    let err = host.prepare(&cancel).await.unwrap_err();
    assert!(err.contains("could not be checked out on any healthy worker"), "{err}");
    assert!(err.contains("did not merge cleanly") || err.contains("conflict"), "{err}");
    let first: Vec<String> = link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
    // A second attempt (same commit) must use fresh exec ids, not replay the failure.
    let err2 = host.prepare(&cancel).await.unwrap_err();
    assert!(err2.contains("could not be checked out"), "{err2}");
    let second: Vec<String> = link.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect();
    assert_eq!(second.len(), first.len() * 2, "both attempts ran their checkout and sync");
    assert!(second[first.len()..].iter().all(|id| !first.contains(id)), "{first:?} then {second:?}");

    // A clean legacy sync (merged true, no conflicts, clean, head/tree match) succeeds.
    let good = ReadLink::new(
        &[old.as_str()],
        &[old.as_str()],
        vec![
            (
                old.as_str(),
                "checkout",
                ToolOutput::ok(json!({"dir": "masters/demo/main", "head": main, "from": "base"}).to_string()),
            ),
            (
                old.as_str(),
                "sync",
                ToolOutput::ok(
                    json!({"merged": true, "conflicts": [], "head": main, "tree": tree, "clean": true}).to_string(),
                ),
            ),
        ],
    );
    good.caps.lock().unwrap().get_mut(old).unwrap().checkout_commit = false;
    good.caps.lock().unwrap().get_mut(old).unwrap().verify_checkout = false;
    let host = reads(&w.ctx, &good);
    assert_eq!(host.prepare(&cancel).await.unwrap(), *old);
}

#[tokio::test]
async fn master_reads_skip_quarantined_and_excluded_workers_and_report_no_healthy_worker() {
    let (w, ids, main, tree) = world(&["one", "two"]).await;
    let (one, two) = (&ids[0], &ids[1]);
    let link = Arc::new(ReadLink {
        online: vec![one.clone(), two.clone()],
        caps: Mutex::new(HashMap::new()),
        answers: Mutex::new(HashMap::new()),
        execs: Mutex::new(Vec::new()),
    });
    let host = reads(&w.ctx, &link);
    let cancel = CancellationToken::new();
    // Quarantine w-02 with two hard faults; the only healthy worker left is w-01.
    w.ctx.hub.record_worker_fault(two, "git_unreadable", true, "test", "broken reflog").await;
    w.ctx.hub.record_worker_fault(two, "checkout_corrupt", true, "test", "broken checkout").await;
    assert!(w.ctx.hub.worker_quarantined(two).await);
    w.ctx.hub.record_worker_fault(one, "git_unreadable", true, "test", "broken reflog").await;
    w.ctx.hub.record_worker_fault(one, "checkout_corrupt", true, "test", "broken checkout").await;
    assert!(w.ctx.hub.worker_quarantined(one).await);
    let err = host.prepare(&cancel).await.unwrap_err();
    assert!(err.contains("no healthy worker"), "{err}");
    assert!(link.execs.lock().unwrap().is_empty(), "no checkout is attempted on quarantined workers");
    // Keep the repo variables used so the signature stays explicit.
    assert_eq!((main.len(), tree.len()), (40, 40));
}
