//! Settings with a budget and a price, for the tests of this folder.

use crate::config::Config;
use andaime_core::Usage;

/// 2026-12-18T12:00:00Z.
pub(super) const NOON: i64 = 1_797_552_000_000 + 43_200_000;

pub(super) fn config(extra: &str) -> Config {
    Config::parse(&format!(
        r#"
            [providers.deepseek]
            base_url = "http://127.0.0.1:9"
            model = "deepseek-v4-pro"
            lane = "control"
            [providers.deepseek.prices]
            input_cache_hit = 0.1
            input_cache_miss = 1.0
            output = 2.0
            [budget.deepseek]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            [providers.bulk]
            base_url = "http://127.0.0.1:9"
            model = "qwen"
            {extra}
            "#
    ))
    .unwrap()
}

/// Exactly `d` dollars at the test prices: output at $2 per million.
pub(super) fn costing(d: f64) -> Usage {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let output = (d * 500_000.0) as u64;
    Usage { output_tokens: output, ..Usage::default() }
}
