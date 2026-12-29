//! What the run spends, and what that means for the overseer itself.

use crate::run::{ModelRole, RoleModel, RunCtx, SpendState};
use std::fmt::Write as _;

pub(super) fn spend(ctx: &RunCtx) -> String {
    let mut d = "\n## Spend today\n\n".to_owned();
    let spend = ctx.models.spend();
    if spend.is_empty() {
        d.push_str("No paid provider.\n");
    }
    for p in spend {
        let _ = writeln!(
            d,
            "- {}: ${:.2} of ${:.2} (target ${:.2}), {:?}",
            p.provider, p.dollars, p.cap, p.target, p.state
        );
    }
    d
}

/// Whether a budget stops the overseer; empty when its model is not known.
pub(super) fn own_model(ctx: &RunCtx) -> String {
    let Some(role) = ctx.models.role_model(ModelRole::Overseer) else { return String::new() };
    format!(
        "\n## Your model and the budget\n\nYou run on provider `{}` with model `{}`. {}",
        role.provider,
        role.model,
        limit(&role)
    )
}

fn limit(role: &RoleModel) -> &'static str {
    if !role.budgeted {
        return "That provider has no daily budget, so the caps above do not limit your reviews or the other control \
                roles on unbudgeted providers: keep reviewing and acting normally. Another provider's cap is not \
                your stop; do not stop, wait for tomorrow, or hold work because of it.\n";
    }
    match role.state {
        SpendState::Normal => {
            "Its daily budget is under its target: keep reviewing and acting; only a cap on this provider \
             stops you.\n"
        }
        SpendState::Warn => {
            "Its daily budget is past its target but under its cap: keep reviewing and acting; only the cap \
             stops you.\n"
        }
        SpendState::Capped if role.pool_available => {
            "Its daily cap is reached, but other routes in your pool are still usable: keep reviewing and \
             acting. Your requests use the pool automatically; do not stop, wait for tomorrow, or hold work \
             while a pool route remains.\n"
        }
        SpendState::Capped => {
            "Its daily cap is reached and no pool route is left: your reviews stop until 00:00 UTC, so record \
             this review and take no other action today.\n"
        }
    }
}
