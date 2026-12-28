//! What all projects together use, for the numbers over the mesh. How fast they read and write is known in memory
//! ([`Speed`]); what was used in all is in the store. Only who may see the providers is told.

use crate::panel::PanelState;
use crate::run::budget::utc_day;
use crate::run::meter::Speed;
use andaime_store::{StoreError, now_ms};
use serde::Serialize;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// So often the numbers move while somebody sees them. No event announces an answer of a model.
pub(super) const PULSE: Duration = Duration::from_secs(2);

/// Tokens, those that were read and those that were written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Numbers {
    #[serde(flatten)]
    pub speed: Speed,
    /// Since the first day.
    pub total: u64,
    /// Since midnight UTC, as the budgets count a day.
    pub today: u64,
}

/// The numbers as they were read last, for every socket on the page.
#[derive(Default)]
pub(super) struct Counted(Mutex<Option<(Instant, Numbers)>>);

impl Counted {
    pub(super) async fn now(&self, st: &PanelState) -> Result<Numbers, StoreError> {
        let mut last = self.0.lock().await;
        // A little less than the pulse, so that the pulse itself always finds them old.
        if let Some((at, numbers)) = *last
            && at.elapsed() < PULSE / 2
        {
            return Ok(numbers);
        }
        let at = Instant::now();
        let (total, today) = st.store.tokens_used(&utc_day(now_ms())).await?;
        let numbers = Numbers { speed: st.projects.model_hub().budget().speed(), total, today };
        *last = Some((at, numbers));
        Ok(numbers)
    }
}
