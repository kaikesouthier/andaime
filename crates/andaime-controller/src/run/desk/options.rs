//! The options of a decision card, and what each does when the owner picks it.

use crate::run::prove::look::Say;
use andaime_store::CardRow;
use serde::{Deserialize, Serialize};

/// What one option of a card does when the owner picks it. Nothing that spends, deploys, merges
/// or creates accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Answers the overseer's question: the answer goes back to it.
    Answer,
    /// A message to the overseer, in the owner's voice.
    MessageOverseer {
        text: String,
    },
    PauseRun,
    ResumeRun,
    PauseCluster {
        cluster: String,
    },
    RestartAgent {
        agent: String,
    },
    /// Drains a worker: `finish` lets running calls finish and takes no new work; `evacuate`
    /// also stops, checkpoints and moves its agents before draining.
    DrainWorker {
        worker: String,
        mode: String,
    },
    /// Verifies a worker with a doctor and undrains it only if healthy.
    UndrainWorker {
        worker: String,
    },
    /// Full safe worker repair: drain, evacuate agents, repair the workspace (corrupt checkouts
    /// are quarantined, never deleted), verify with doctor, clear quarantine and undrain.
    RepairWorker {
        worker: String,
    },
    /// Runs the worker's read-only workspace doctor and stores its report.
    DoctorWorker {
        worker: String,
    },
    /// Works on a stuck outcome again (`go`), or leaves it as it is.
    Outcome {
        id: String,
        go: bool,
    },
    /// Says something about what was made of the owner's brief.
    Brief {
        say: Say,
    },
    /// Says whether an outcome that only the owner can judge looks finished. If not (`good` is false), the
    /// answer comes with what they want to be different.
    Look {
        id: String,
        good: bool,
    },
}

impl Action {
    /// Whether the owner's answer comes with words of their own.
    #[must_use]
    pub fn takes_words(&self) -> bool {
        matches!(self, Self::Look { good: false, .. })
    }

    /// Whether the action still works once its run is done: the owner's look at an outcome,
    /// whose "change" opens the next run.
    #[must_use]
    pub fn works_after_done(&self) -> bool {
        matches!(self, Self::Look { .. })
    }

    /// What a click does, for the panel.
    #[must_use]
    pub fn does(&self) -> String {
        match self {
            Self::Answer => "Answers the overseer".into(),
            Self::MessageOverseer { text } => format!("Tells the overseer: {text}"),
            Self::PauseRun => "Pauses the run".into(),
            Self::ResumeRun => "Resumes the run".into(),
            Self::PauseCluster { cluster } => format!("Pauses the cluster {cluster}"),
            Self::RestartAgent { agent } => format!("Restarts {agent} from its checkpoint"),
            Self::DrainWorker { worker, mode } if mode == "evacuate" => {
                format!("Evacuates worker {worker}: stops its agents, checkpoints and moves them, then drains it")
            }
            Self::DrainWorker { worker, .. } => {
                format!("Drains worker {worker}: lets running calls finish and takes no new work")
            }
            Self::UndrainWorker { worker } => {
                format!("Runs the doctor on worker {worker} and undrains it only if healthy")
            }
            Self::RepairWorker { worker } => format!(
                "Repairs worker {worker}: drains, evacuates its agents, repairs and verifies the workspace, then undrains it if healthy"
            ),
            Self::DoctorWorker { worker } => format!("Runs the workspace doctor on worker {worker} (read-only)"),
            Self::Outcome { id, go: true } => format!("Works on the outcome {id} again"),
            Self::Outcome { id, go: false } => format!("Leaves the outcome {id} as it is"),
            Self::Brief { say } => say.does(),
            Self::Look { id, good: true } => format!("Counts {id} as done"),
            Self::Look { id, good: false } => format!("Adds tasks for {id} with your words"),
        }
    }
}

/// Strong action verbs that a `message_overseer` option must not promise: a message only tells
/// the overseer words and changes nothing on its own. `stop` is omitted on purpose (scope
/// options such as "Stop at M0" are ordinary messages).
pub(super) fn misleading_message_action(text: &str) -> Option<&'static str> {
    const VERBS: &[&str] = &[
        "drain",
        "undrain",
        "evacuate",
        "reprovision",
        "rebuild",
        "repair",
        "quarantine",
        "revoke",
        "rekey",
        "restart",
        "reboot",
        "reset",
    ];
    let lower = text.to_ascii_lowercase();
    lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).find_map(|word| {
        VERBS.iter().copied().find(|verb| {
            word == *verb || word.strip_suffix('s') == Some(*verb) || word.strip_suffix("ed") == Some(*verb)
        })
    })
}

/// One option of a decision card, as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardOption {
    /// `a`, `b` or `c`: what the owner's answer names.
    pub key: String,
    pub label: String,
    pub consequence: String,
    pub recommended: bool,
    pub action: Action,
}

/// A card's options, read back. A card whose options cannot be read has none, and the error is
/// logged: callers keep their answer (no options) instead of failing the whole page.
#[must_use]
pub fn card_options(card: &CardRow) -> Vec<CardOption> {
    match serde_json::from_value(card.options.clone()) {
        Ok(options) => options,
        Err(e) => {
            tracing::error!(card = card.id, error = %e, "a card's options cannot be read");
            Vec::new()
        }
    }
}
