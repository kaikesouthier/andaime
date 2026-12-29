//! The same tasks landed one by one, side by side and in batches, with the time each way takes.

use crate::world::bench_world;
use andaime_controller::run::gate::{Gate, GateControl, GateExec, GateMetrics, GateScheduler};
use andaime_store::{AttemptState, BatchState, GateAttemptRow, GateBatchRow, TaskState};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

struct BenchRun {
    label: &'static str,
    wall_ms: u128,
    merged: usize,
    cas_wins: u64,
    cas_losses_sibling: u64,
    cas_losses_external: u64,
    stale_rounds: u64,
    superseded: u64,
    send_backs: Vec<(String, u64)>,
    audit_requests: u64,
    audit_tokens: u64,
    batches_total: usize,
    batches_landed: usize,
    batches_failed: usize,
    batches_superseded: usize,
    queue_p50: u64,
    queue_p95: u64,
}

async fn run_config(
    label: &'static str,
    k: usize,
    delay_ms: u64,
    parallelism: u32,
    batch_size: u32,
    verbose: bool,
) -> BenchRun {
    let w = bench_world(k, parallelism, batch_size, delay_ms).await;
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let gate =
        Gate::with_control(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>, control.clone(), metrics.clone());
    let scheduler = GateScheduler::new(gate);
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(900), Box::pin(scheduler.run())).await.expect("bench run finished");
    let wall_ms = started.elapsed().as_millis();
    let tasks = w.ctx.store.tasks(w.run_id).await.unwrap();
    let merged = tasks.iter().filter(|t| t.state == TaskState::Merged).count();
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    let stats = andaime_controller::run::gate::attempt_stats(&w.ctx.store, w.run_id).await.unwrap();
    let attempts: Vec<GateAttemptRow> = w.ctx.store.gate_attempts_for_run(w.run_id).await.unwrap();
    let superseded = attempts.iter().filter(|a| a.state == AttemptState::Superseded).count();
    let batches: Vec<GateBatchRow> = w.ctx.store.gate_batches_for_run(w.run_id).await.unwrap();
    let batches_landed = batches.iter().filter(|b| b.state == BatchState::Merged).count();
    let batches_failed = batches.iter().filter(|b| b.state == BatchState::Failed).count();
    let batches_superseded = batches.iter().filter(|b| b.state == BatchState::Superseded).count();
    let audit_requests = w.provider.requests.load(Ordering::SeqCst);
    let audit_tokens = w.provider.tokens.load(Ordering::SeqCst);
    let run = BenchRun {
        label,
        wall_ms,
        merged,
        cas_wins: snapshot.cas_wins,
        cas_losses_sibling: snapshot.cas_losses_sibling,
        cas_losses_external: snapshot.cas_losses_external,
        stale_rounds: stats.stale_rounds,
        superseded: u64::try_from(superseded).unwrap_or(u64::MAX),
        send_backs: stats.send_backs_by_cause.clone(),
        audit_requests,
        audit_tokens,
        batches_total: batches.len(),
        batches_landed,
        batches_failed,
        batches_superseded,
        queue_p50: stats.queue_wait_ms.p50,
        queue_p95: stats.queue_wait_ms.p95,
    };
    if verbose {
        let cleaned = w.fake.cleaned.lock().unwrap().len();
        let abandoned = w.fake.abandoned.lock().unwrap().len();
        let _ = (cleaned, abandoned, &w.bare);
    }
    run
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default)
}

#[tokio::test]
#[ignore = "wall-clock benchmark; run with --ignored --nocapture"]
async fn benchmark_serial_vs_parallel_vs_batch() {
    let k = usize::try_from(env_u64("GATE_BENCH_K", 8).max(2)).unwrap_or(8);
    let delay_ms = env_u64("GATE_BENCH_DELAY_MS", 150);
    let assert = std::env::var("GATE_BENCH_ASSERT").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    println!("gate batch benchmark: K={k}, delay_ms={delay_ms}, assert={assert}");
    let configs: [(&'static str, u32, u32); 5] = [
        ("serial p=1 b=1", 1, 1),
        ("parallel p=2 b=1", 2, 1),
        ("parallel p=4 b=1", 4, 1),
        ("batch p=2 b=2", 2, 2),
        ("batch p=4 b=4", 4, 4),
    ];
    let mut runs = Vec::new();
    for (label, parallelism, batch_size) in configs {
        let run = run_config(label, k, delay_ms, parallelism, batch_size, false).await;
        runs.push(run);
    }
    let serial_ms = runs[0].wall_ms.max(1) as f64;
    println!(
        "{:<18} {:>9} {:>8} {:>6} {:>18} {:>6} {:>10} {:>10} {:>11} {:>8} {:>24} {:>14}",
        "config",
        "wall_ms",
        "speedup",
        "merged",
        "cas_win/sib/ext",
        "stale",
        "superseded",
        "send_backs",
        "audit_req",
        "tokens",
        "batches(tot/mer/f/s)",
        "queue_p50/p95"
    );
    for run in &runs {
        let speedup = serial_ms / run.wall_ms.max(1) as f64;
        let send_backs: u64 = run.send_backs.iter().map(|(_, n)| *n).sum();
        let send_back_detail = if run.send_backs.is_empty() {
            "0".to_owned()
        } else {
            run.send_backs.iter().map(|(c, n)| format!("{c}:{n}")).collect::<Vec<_>>().join(",")
        };
        let batches =
            format!("{}/{}/{}/{}", run.batches_total, run.batches_landed, run.batches_failed, run.batches_superseded);
        println!(
            "{:<18} {:>9} {:>7.2}x {:>6} {:>7}/{:<4}/{:<4} {:>6} {:>10} {:>6}({:<3}) {:>8} {:>8} {:>13} {:>6}/{:<6}",
            run.label,
            run.wall_ms,
            speedup,
            run.merged,
            run.cas_wins,
            run.cas_losses_sibling,
            run.cas_losses_external,
            run.stale_rounds,
            run.superseded,
            send_backs,
            send_back_detail,
            run.audit_requests,
            run.audit_tokens,
            batches,
            run.queue_p50,
            run.queue_p95,
        );
    }
    if assert {
        for run in &runs {
            assert_eq!(run.merged, k, "{}: every task must merge", run.label);
        }
        for run in &runs {
            assert_eq!(
                run.batches_failed, 0,
                "{}: {} batch(es) failed in the benchmark fixture",
                run.label, run.batches_failed
            );
        }
        let serial = runs[0].wall_ms.max(1) as f64;
        for run in &runs[3..] {
            let speedup = serial / run.wall_ms.max(1) as f64;
            if k >= 8 {
                assert!(speedup >= 1.5, "{}: batch speedup {speedup:.2}x is below the 1.5x threshold", run.label);
            } else {
                assert!(speedup >= 1.1, "{}: batch speedup {speedup:.2}x is too small", run.label);
            }
        }
        for run in &runs[1..3] {
            let ratio = run.wall_ms as f64 / serial;
            assert!(ratio <= 1.5, "{}: parallel without batches exceeded serial by {:.2}x", run.label, ratio);
        }
    }
}
