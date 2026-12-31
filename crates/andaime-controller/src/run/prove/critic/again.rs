//! What comes of trying again what was found and mended.

use super::super::trial::{Probe, Still};
use super::lens::TYPES;
use super::look::Look;
use super::memory::{Judged, came_of, changed_nothing};
use super::of::Of;
use super::part::Last;
use super::{Critic, GateError, remembered};
use crate::run::RunCtx;
use crate::run::prove::mend;
use andaime_store::{Level, StoreError, TaskRow, TaskState};
use std::fmt::Write as _;

/// So often does the same fault come back to the builders. After that the owner hears of it.
const BACK: u32 = 2;

/// What the machine saw happen and a task is to mend.
pub(in crate::run::prove) struct Faults {
    pub probes: Vec<Probe>,
    /// How long each script may take.
    pub secs: u32,
}

/// The faults that `task` is to mend, if somebody found them by using the product.
pub(in crate::run::prove) async fn faults_of(ctx: &RunCtx, task: &TaskRow) -> Result<Option<Faults>, StoreError> {
    if !task.suggested() {
        return Ok(None);
    }
    let parts = remembered(ctx).await?.parts;
    let found = parts.into_iter().find(|(_, judged)| judged.task == task.id && !judged.probes.is_empty());
    let Some((name, Judged { probes, .. })) = found else { return Ok(None) };
    let lens = TYPES.iter().find(|lens| name.rsplit(' ').next() == Some(lens.key));
    Ok(lens.and_then(|lens| lens.hands).map(|hands| Faults { probes, secs: hands.secs }))
}

/// Whether the work of `task` is on main.
fn is_in(task: &TaskRow) -> bool {
    task.state == TaskState::Merged
}

impl Critic {
    /// Whether whoever had `last` landed it and knew that something of it still happens.
    async fn stands(&self, last: Option<&TaskRow>) -> Result<bool, StoreError> {
        match last.filter(|last| is_in(last)) {
            Some(last) => mend::stands_by_it(&self.ctx, last).await,
            None => Ok(false),
        }
    }

    /// Notes what is gone of what was found, and has what still happens mended once more. When nothing is
    /// left of it, main stays the one that was judged, so that the next one looks for more.
    pub(super) async fn tried_again(
        &self,
        look: &Look,
        judged: &mut Judged,
        seen: Vec<(Probe, Still)>,
    ) -> Result<(), GateError> {
        let Of::Part(part) = &look.of else { return Ok(()) };
        let gone = judged.gone;
        let there = judged.tried_again(seen);
        if there.is_empty() {
            judged.back = 0;
            if judged.gone > gone {
                self.say(Level::Info, part.gone()).await;
            }
            return Ok(());
        }
        let last = self.ctx.store.task(&judged.task).await?;
        if let Some(last) = last.as_ref().filter(|last| changed_nothing(last)) {
            // The brief wants it so, says who had it. The owner can tell.
            let why = came_of(last).unwrap_or_default();
            self.say(Level::Warn, part.stays(&there, &format!("Whoever had it leaves it as it is: {why}"))).await;
            judged.back = 0;
        } else if judged.back >= if self.stands(last.as_ref()).await? { 1 } else { BACK } {
            let mut why = format!("{} tasks were to mend it, the last of them {}.", judged.back + 1, judged.task);
            let said = last.as_ref().and_then(came_of);
            if let Some(said) = &said {
                let _ = write!(why, " Whoever had that one says: {said}");
            }
            self.say(Level::Warn, part.stays(&there, &why)).await;
            // The old script convinced nobody. Whoever comes next sees for themselves, with one of their own.
            judged.doubts(&there, said.as_deref().unwrap_or("nobody could mend it"));
            judged.back = 0;
        } else {
            let last = Last {
                id: &judged.task,
                landed: last.as_ref().is_none_or(is_in),
                says: last.as_ref().and_then(came_of),
            };
            match self.ask(look, part.shown(&there, Some(&last))).await? {
                Some(task) => {
                    judged.back += 1;
                    judged.task = task;
                    judged.main.clone_from(&look.main);
                }
                None => judged.fails += 1,
            }
            judged.probes = there;
        }
        Ok(())
    }
}
