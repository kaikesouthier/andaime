//! A session with a job of its own: a card, a few tools, and a limit in turns and in time.
//!
//! The audit model does it, for these jobs judge the work of others. Nothing of a session is kept: what a restart
//! cuts short begins anew.

use crate::run::gate::audit::{AuditJournal, Time, bounded};
use crate::run::plan::control_priority;
use crate::run::{ModelRole, RunCtx};
use andaime_agent::{CHARTER, Ended, PathRules, Role, Saved, Session, Spec, Ticket, ToolHost};
use andaime_core::ToolSpec;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// What one session is for, and what it may take.
pub(super) struct Job<'a> {
    /// What it is about, for the models' queue.
    pub what: String,
    /// Who it is, in place of a role's card.
    pub card: &'static str,
    /// Its whole first message.
    pub asked: String,
    pub tools: Vec<ToolSpec>,
    /// Those of its tools that only look, so several calls of one answer may run at once.
    pub parallel: &'static [&'static str],
    /// Where they may look.
    pub rules: PathRules,
    pub turns: u32,
    pub budget: Duration,
    /// What it is told when the last third of its time begins.
    pub last: &'static str,
    /// The agent whose call waits for it.
    pub asker: Option<&'a str>,
}

impl Job<'_> {
    /// Has it done. What comes of it is with `host`. `None`: its time was over, or it was stopped by `cancel` or
    /// because its worker was `gone`.
    ///
    /// # Errors
    /// No model can do it now, and why.
    pub(super) async fn hold(
        self,
        ctx: &RunCtx,
        host: Arc<dyn ToolHost>,
        cancel: &CancellationToken,
        gone: &CancellationToken,
    ) -> Result<Option<Ended>, String> {
        let routes = ctx.models.routes(ModelRole::Audit).map_err(|why| why.to_string())?;
        let agent = ctx.names.auditor();
        let spec = Spec {
            agent: agent.clone(),
            session: 1,
            role: Role::Auditor,
            system: format!("{}\n\n{}\n", CHARTER.trim_end(), self.card.trim_end()),
            tools: self.tools,
            parallel: self.parallel.iter().map(|tool| (*tool).to_owned()).collect::<HashSet<_>>(),
            rules: self.rules,
            ladder: ctx.settings.ladder,
            compact_at_pct: ctx.settings.compact_at_pct,
            max_turns: self.turns,
            ticket: Ticket { agent, what: self.what, priority: control_priority(ctx.models.as_ref()), unblocks: 0 },
        };
        let asker = self.asker.map(|agent| (ctx.clone(), agent.to_owned()));
        let journal = AuditJournal { models: Arc::clone(&ctx.models), asker };
        let time = Time::new(self.budget, self.budget / 3, self.last);
        let session = Session::new(spec, routes, host, time.over(Arc::new(journal)), Saved::new(self.asked));
        Ok(Box::pin(bounded(ctx, session, &time, cancel, gone)).await)
    }
}
