//! A sample of the Fleet page.

use crate::golden::NOW;
use andaime_controller::hub::{LiveWorker, Rollout, RolloutState, RolloutWorker, WorkerUpdate};
use andaime_controller::pages::fleet::{FleetData, Release, Updates, Workers as FleetWorkers};
use andaime_proto::{BuildInfo, Capabilities, EgressTotals, Isolation, Load, SandboxCaps};
use andaime_store::{TokenRow, WorkerRow, WorkerState};

pub(super) fn token(id: &str) -> TokenRow {
    TokenRow {
        id: id.into(),
        label: "builder".into(),
        created_at: NOW - 86_400_000,
        expires_at: NOW + 86_400_000,
        max_uses: 5,
        uses: 2,
        revoked: false,
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        os: "linux".into(),
        arch: "x86_64".into(),
        hostname: "worker-01".into(),
        cpus: 8,
        memory_mb: 16_384,
        disk_free_mb: 120_000,
        isolation: Isolation::Container,
        tools: vec!["shell".into(), "repo".into(), "web_fetch".into()],
        labels: vec!["heavy".into()],
        slots: 4,
        sandbox: SandboxCaps {
            ready: true,
            image: "andaime-sandbox:0.1.0".into(),
            docker: "27.1.1".into(),
            problem: None,
            egress: true,
            gate: true,
            sealed: true,
            preparing: false,
        },
        cert_renewal: true,
        boot_id: "b-01".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        task_cleanup: true,
        task_cleanup_draining: true,
        gate_listing: true,
        forgets_projects: true,
        build: BuildInfo {
            version: "0.1.0".into(),
            commit: "7ca4855".into(),
            build: 1_766_300_000,
            target: "x86_64-unknown-linux-gnu".into(),
            updates: true,
        },
        services: true,
    }
}

fn load() -> Load {
    Load {
        running: 2,
        load_avg_1m: 0.5,
        memory_used_mb: 2_048,
        egress: EgressTotals { allowed: 12, blocked: 1 },
        disk_free_mb: 120_000,
        disk_total_mb: 200_000,
        disk_free_files: 9_000_000,
        disk_total_files: 13_000_000,
    }
}

pub(super) fn fleet() -> FleetData {
    let (caps, load) = (capabilities(), load());
    let enrolled = WorkerRow {
        id: "w-01".into(),
        name: "worker-01".into(),
        cert_fingerprint: "sha256:0123456789abcdef".into(),
        token_id: "tok-01".into(),
        enrolled_at: NOW - 86_400_000,
        last_seen_at: Some(NOW - 1_000),
        state: WorkerState::Online,
        address: Some("10.0.0.2:9443".into()),
        capabilities: serde_json::to_value(&caps).unwrap(),
        load: serde_json::to_value(load).unwrap(),
        revoked: false,
        draining: false,
        renewed_at: None,
    };
    let live = LiveWorker {
        id: "w-01".into(),
        name: "worker-01".into(),
        address: "10.0.0.2:9443".into(),
        connected_secs: 600,
        last_heartbeat_secs: 2,
        draining: false,
        capabilities: caps,
        load,
        disk_low: false,
        short_secs: 0,
    };
    let (sha256, build) = ("ab".repeat(32), 1_766_390_000);
    let release = Release {
        version: "0.1.0".into(),
        commit: "68313bb".into(),
        build,
        target: "x86_64-unknown-linux-gnu".into(),
        sha256: sha256.clone(),
        size: 98_000_000,
    };
    let rollout = Rollout {
        id: "000001".into(),
        state: RolloutState::Running,
        version: "0.1.0".into(),
        commit: "68313bb".into(),
        build,
        sha256,
        started_at: NOW - 60_000,
        ended_at: None,
        workers: vec![RolloutWorker {
            id: "w-01".into(),
            state: WorkerUpdate::Updating,
            text: "Downloading: 12 of 98 MB".into(),
        }],
    };
    FleetData {
        workers: FleetWorkers { enrolled: vec![enrolled], live: vec![live] },
        tokens: vec![token("tok-01")],
        updates: Updates { key: true, releases: vec![release], rollout: Some(rollout) },
    }
}
