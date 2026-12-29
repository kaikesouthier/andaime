//! How an outcome stands, and how far all of them are.

use super::look;
use super::outcome::needed;
use andaime_store::{OutcomeRow, OutcomeState, ProofResult, ProofRunRow};
use serde::Serialize;
use std::fmt;

/// How an outcome stands now, from its last run on main.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Works,
    /// It worked before and does not now.
    Broke,
    ToDo,
    Stuck,
    Waits,
    /// It was not tried yet.
    Untested,
}

/// How `row` stands after `last`, its last run on main. One that only the owner can judge works once
/// they said yes, and waits for them until then.
#[must_use]
pub fn standing(row: &OutcomeRow, last: Option<&ProofRunRow>) -> Standing {
    if row.data.is_approval() {
        return if row.data.look.yes.is_some() { Standing::Works } else { Standing::Waits };
    }
    match (row.state, last.map(|l| l.run.result)) {
        (_, Some(ProofResult::Green)) => Standing::Works,
        (OutcomeState::Stuck, _) => Standing::Stuck,
        (OutcomeState::Waits, _) => Standing::Waits,
        (_, None) => Standing::Untested,
        _ if row.best >= row.steps() => Standing::Broke,
        _ => Standing::ToDo,
    }
}

/// Whether an outcome that stands so waits for something the owner can say now. One the owner is to
/// look at has a card of its own, and one that waits for their yes to the list is asked about with the
/// list.
#[must_use]
pub(crate) fn asks(row: &OutcomeRow, state: Standing) -> bool {
    state == Standing::Waits && !row.data.is_approval() && row.why != look::WAITS_FOR_YES
}

/// How far the outcomes are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub works: usize,
    /// Those that are there and only wait for the owner's look.
    pub looks: usize,
    pub total: usize,
}

impl Tally {
    pub(crate) fn of(all: &[(OutcomeRow, Option<ProofRunRow>)]) -> Self {
        let works = all.iter().filter(|(row, last)| standing(row, last.as_ref()) == Standing::Works).count();
        Self { works, looks: all.iter().filter(|(row, _)| row.data.look.is_open()).count(), total: all.len() }
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { works, looks, total } = self;
        if works == total {
            return write!(f, "all {total} outcomes work");
        }
        write!(f, "{works} of {total} outcomes work")?;
        match looks {
            0 => Ok(()),
            1 => f.write_str(", 1 waits for your look"),
            _ => write!(f, ", {looks} wait for your look"),
        }
    }
}

/// Whether what `need` names works: an outcome, or as many of its steps as it says. One that is not
/// wanted any more holds nothing up.
pub(crate) fn is_there(need: &str, all: &[(OutcomeRow, Option<ProofRunRow>)]) -> bool {
    let (id, steps) = needed(need);
    all.iter().find(|(row, _)| row.id == id).is_none_or(|(row, last)| {
        let green = last.as_ref().map_or(0, |last| last.run.green);
        standing(row, last.as_ref()) == Standing::Works || steps.is_some_and(|steps| green >= steps)
    })
}
