//! Settings that are right, for tests that make one thing wrong.

use super::Config;

pub(super) fn err(text: &str) -> String {
    Config::parse(text).unwrap_err().to_string()
}

/// Two providers, prices on the paid one, and every role: what the new sections build on.
pub(super) const RUN: &str = r#"
        [project]
        name = "linkshort"
        goal = "a link shortener"
        done_test = "pytest -q"
        exclude_workers = ["w-01"]
        [[project.checks]]
        name = "lint"
        command = "ruff check ."
        [[project.checks]]
        name = "unit"
        command = "pytest -q tests/unit"
        timeout_secs = 900

        [[clusters]]
        id = "build"
        agents = 6
        [[clusters]]
        id = "research"
        master = "research"
        agents = 2
        [[clusters]]
        id = "audit"
        role = "auditor"
        playbook = "playbooks/audit.md"

        [providers.deepseek]
        base_url = "https://ds.example"
        model = "deepseek-v4-pro"
        lane = "control"
        [providers.deepseek.prices]
        input_cache_hit = 0.07
        input_cache_miss = 0.27
        output = 1.1
        [providers.bulk]
        base_url = "https://bulk.example/v1"
        model = "qwen"
        streams = 24
        context_window = 50000
        max_tokens = 8000

        [budget.deepseek]
        target_dollars_per_day = 2.0
        cap_dollars_per_day = 5.0
        balance_url = "/user/balance"
        balance_floor = 20.0

        [roles]
        overseer = { provider = "deepseek", model = "deepseek-v4-pro" }
        master = { provider = "deepseek", model = "deepseek-flash" }
        watchdog = { provider = "deepseek", model = "deepseek-flash" }
        worker = { provider = "bulk", model = "qwen", rescue = { provider = "bulk", model = "kimi" } }
    "#;

/// A second provider entry on the paid account: the same budget covers it.
pub(super) const SECOND_KEY: &str = r#"
        [providers.deepseek-fast]
        base_url = "https://ds.example"
        model = "deepseek-flash"
        account = "deepseek"
        lane = "control"
        [providers.deepseek-fast.prices]
        input_cache_hit = 0.07
        input_cache_miss = 0.27
        output = 1.1
    "#;

/// Sandboxes on, an allowlist and a direct profile, and clusters naming them.
pub(super) const SANDBOXED: &str = r#"
        [project]
        goal = "a link shortener"

        [sandbox]
        enabled = true
        cpus = 1.5
        memory_mb = 2048
        pids = 256

        [network.profiles.builders]
        kind = "allowlist"
        hosts = ["pypi.org", " *.pythonhosted.org:443 ", "192.0.2.7:8080"]
        [network.profiles.research]
        kind = "direct"

        [[clusters]]
        id = "build"
        agents = 2
        network_profile = "builders"
        [[clusters]]
        id = "audit"
        role = "auditor"
        network_profile = "offline"
    "#;

pub(super) const POOL: &str = r#"
        [providers.driftwood]
        base_url_env = "DRIFTWOOD_BASE_URL"
        api_key_env = "DRIFTWOOD_API_KEY"
        model = "qwen-3.8-max"
        account = "driftwood"
        streams = 24
        [providers.driftwood.limits]
        max_rps = 3
        max_concurrency = 64
        reserve_for_control = 4

        [[providers.driftwood.keys]]
        id = "k1"
        api_key_env = "DRIFTWOOD_API_KEY"
        limits = { max_concurrency = 48 }

        [[providers.driftwood.keys]]
        id = "k2"
        api_key_env = "DRIFTWOOD_API_KEY_2"
        base_url = "https://second.example/v1"
        streams = 16
        weight = 2
        billing_account = "driftwood-b"

        [providers.bulk]
        base_url = "https://bulk.example/v1"
        model = "qwen"
        [providers.bulk.prices]
        input_cache_hit = 0.0
        input_cache_miss = 1.0
        output = 2.0

        [budget.bulk]
        target_dollars_per_day = 2.0
        cap_dollars_per_day = 5.0

        [roles]
        worker = { provider = "driftwood", model = "qwen-3.8-max" }
    "#;

/// A worker pool with an unbudgeted bulk provider and a budgeted paid provider (`yuca`).
pub(super) const WORKER_POOL: &str = r#"
        [project]
        name = "demo"
        goal = "Build it."
        [providers.bulk]
        base_url = "https://bulk.example/v1"
        model = "qwen"
        accepts_images = true
        [providers.yuca]
        base_url = "https://platform.yuca.example/v1"
        model = "deepseek-v4.1-flash"
        accepts_images = false
        context_window = 128000
        max_tokens = 8000
        streams = 32
        [providers.yuca.prices]
        input_cache_hit = 0.05
        input_cache_miss = 0.5
        output = 1.5
        [budget.yuca]
        target_dollars_per_day = 5.0
        cap_dollars_per_day = 10.0
        [roles.worker]
        provider = "bulk"
        model = "qwen"
        pool = [{ provider = "yuca", model = "deepseek-v4.1-flash" }]
    "#;
