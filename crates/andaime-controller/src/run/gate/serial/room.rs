//! Which worker has room for the next attempt.

use super::{Stepped, Turn, wait};
use crate::run::gate::{Gate, GateError, call_width_for, reserve_for};
use andaime_store::GateAttemptRow;
use std::collections::HashSet;

/// The room an attempt needs on its worker.
struct Needs {
    /// For work of the run's agents.
    reserve: u32,
    /// For its own calls, as many as run at once.
    width: u32,
}

impl Gate {
    /// The same worker admission as selection: the first free worker with room for the
    /// reserved agent-work slot plus the attempt's call width (P1-2 parity).
    pub(super) async fn worker_with_room(&self, turn: &Turn) -> Stepped<String> {
        let online = self.eligible();
        if online.is_empty() {
            return Err(wait("no gate worker is online"));
        }
        let agents = self.ctx.store.agents(self.ctx.run_id).await?;
        let working = self.live.working_on();
        let ids: HashSet<String> = online.iter().cloned().collect();
        let needs = Needs {
            reserve: reserve_for(&turn.tasks, &agents, &working, &ids, self.ctx.settings.lease_policy),
            width: call_width_for(self.project_test(), &turn.task),
        };
        let active = self.ctx.store.active_gate_attempts(self.ctx.run_id).await?;
        // What is said is why the first of them has none.
        let mut why: Option<String> = None;
        for worker in online {
            match self.no_room(&worker, &active, &needs).await? {
                None => return Ok(worker),
                Some(reason) => why = why.or(Some(reason)),
            }
        }
        Err(wait(why.unwrap_or_else(|| "no gate worker has headroom for the attempt".into())))
    }

    /// Why `worker` takes no attempt now, if it does not.
    async fn no_room(
        &self,
        worker: &str,
        active: &[GateAttemptRow],
        &Needs { reserve, width }: &Needs,
    ) -> Result<Option<String>, GateError> {
        if !self.exec.stays(worker) {
            return Ok(Some(format!("gate worker {worker} is about to be updated")));
        }
        if active.iter().any(|a| a.worker_id.as_deref() == Some(worker)) {
            return Ok(Some(format!("gate worker {worker} already runs an attempt for this project")));
        }
        let cap = self.exec.worker_capacity(worker);
        let capacity = cap.map_or(u32::MAX, |c| c.capacity.max(1));
        let reported = cap.map_or(0, |c| c.running);
        let open = u32::try_from(self.ctx.store.open_execs(worker).await?.len()).unwrap_or(u32::MAX);
        let available = capacity.saturating_sub(reported.max(open));
        let needed = reserve.saturating_add(width);
        Ok(if available >= needed {
            None
        } else if available < width {
            Some(format!("gate worker {worker} has {available} free slot(s), less than the call width {width}"))
        } else {
            Some(format!(
                "gate worker {worker} has {available} free slot(s); {reserve} reserved for ready work and \
                 call width {width} need {needed}"
            ))
        })
    }
}
