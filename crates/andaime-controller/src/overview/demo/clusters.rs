//! The clusters of the mockup's sample run.

use crate::config::Master;
use crate::overview::shape::Cluster;

/// One cluster as the design shows it.
struct Sample {
    id: &'static str,
    name: &'static str,
    master: Master,
    /// In all, then thinking, on tools, queued and paused.
    agents: [u32; 5],
    profile: &'static str,
    workers: &'static str,
    playbook: &'static str,
    tasks: &'static [&'static str],
}

const SAMPLES: [Sample; 9] = [
    Sample {
        id: "research",
        name: "Research",
        master: Master::Research,
        agents: [18, 6, 7, 4, 1],
        profile: "research-pool",
        workers: "w-03, w-04",
        playbook: "research v9",
        tasks: &[
            "Survey VPS plans on 12 hosting sites",
            "Collect DNS provider API docs",
            "Summarize card-payment rules",
        ],
    },
    Sample {
        id: "store",
        name: "Storefront",
        master: Master::Build,
        agents: [26, 9, 12, 5, 0],
        profile: "builders-allowlist",
        workers: "w-01, w-02, w-05",
        playbook: "build-web v14",
        tasks: &[
            "Plan picker and checkout page",
            "Domain search with live availability",
            "End-to-end tests for the pricing page",
        ],
    },
    Sample {
        id: "panel",
        name: "Control panel",
        master: Master::Build,
        agents: [24, 8, 11, 5, 0],
        profile: "builders-allowlist",
        workers: "w-02, w-06",
        playbook: "build-web v14",
        tasks: &["File manager uploads", "DNS zone editor", "SSL certificate status card"],
    },
    Sample {
        id: "prov",
        name: "Provisioning",
        master: Master::Build,
        agents: [22, 7, 10, 4, 1],
        profile: "wg-staging",
        workers: "w-06, w-07",
        playbook: "build-ops v6",
        tasks: &["Create a VPS from a template", "Disk quota enforcement", "Suspend and resume accounts"],
    },
    Sample {
        id: "bill",
        name: "Billing",
        master: Master::Build,
        agents: [16, 6, 6, 3, 1],
        profile: "builders-allowlist",
        workers: "w-05",
        playbook: "build-web v14",
        tasks: &["Invoices with tax lines", "Proration on plan change", "Dunning e-mails, mocked"],
    },
    Sample {
        id: "audit",
        name: "Audit",
        master: Master::Audit,
        agents: [18, 7, 8, 3, 0],
        profile: "offline",
        workers: "w-08",
        playbook: "audit v11",
        tasks: &[
            "Auth flows through the security lens",
            "Contract tests for billing v3",
            "Accessibility pass on checkout",
        ],
    },
    Sample {
        id: "ops",
        name: "Ops",
        master: Master::Dispatch,
        agents: [12, 5, 4, 3, 0],
        profile: "wg-staging",
        workers: "w-07",
        playbook: "ops v5",
        tasks: &["Deploy the staging stack", "Backup and restore drill", "Load test: 500 sign-ups a minute"],
    },
    Sample {
        id: "improve",
        name: "Improve",
        master: Master::Plan,
        agents: [10, 4, 3, 1, 2],
        profile: "research-pool",
        workers: "w-04",
        playbook: "improve v3",
        tasks: &["Benchmark playbook build-web v15 against v14", "Mine sent-back merges for new rules"],
    },
    Sample {
        id: "arch",
        name: "Architecture",
        master: Master::Plan,
        agents: [8, 3, 3, 2, 0],
        profile: "builders-allowlist",
        workers: "w-01",
        playbook: "architect v7",
        tasks: &["Billing API contract v3", "Review the provisioning data model"],
    },
];

pub(super) fn demo_clusters() -> Vec<Cluster> {
    SAMPLES.iter().map(Sample::cluster).collect()
}

impl Sample {
    fn cluster(&self) -> Cluster {
        let [n, t, w, q, p] = self.agents;
        Cluster {
            id: self.id.into(),
            name: self.name.into(),
            master: self.master.index(),
            master_label: self.master.label(),
            n,
            t,
            w,
            q,
            p,
            profile: self.profile.into(),
            workers: self.workers.into(),
            playbook: self.playbook.into(),
            tasks: self.tasks.iter().map(|t| (*t).to_owned()).collect(),
        }
    }
}
