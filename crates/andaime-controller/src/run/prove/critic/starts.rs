//! What becomes of a product that does not come up where nothing gets out: who uses it can not begin, so
//! somebody mends that first.

use super::Critic;
use super::lens::TYPES;
use super::memory::{FAILS, Memory};
use super::of::Of;
use andaime_store::{Level, StoreError, TaskRow};

/// The title of the task, one for all who use the product.
pub(super) const TITLE: &str = "The product starts where there is no network";

impl Critic {
    /// `of` tried `fails` times to begin and `why` it could not: the owner hears about it once, and one task
    /// has the product start closed off, whoever was the first to need it.
    pub(super) async fn down(&self, of: &Of, (fails, why): (u32, &str), memory: &mut Memory) -> Result<(), StoreError> {
        let Of::Part(part) = of else { return Ok(()) };
        if fails == FAILS {
            let title = format!("The {} cannot try the product", part.who());
            let detail = format!(
                "It gets a copy that is closed off from every network, and the product does not run there. {why}"
            );
            self.say(Level::Note, (title, detail)).await;
        }
        if fails >= FAILS && memory.starts.is_empty() {
            memory.starts = self.add(TITLE.to_owned(), "normal", Vec::new(), told(why)).await?.unwrap_or_default();
        }
        Ok(())
    }

    /// Whether those who use the product wait for the task that has it start closed off. When nobody works on
    /// it any more, all who had given up may try again, once.
    pub(super) async fn waits_to_start(&self, memory: &mut Memory, open: &[TaskRow]) -> Result<bool, StoreError> {
        if memory.starts.is_empty() || memory.started {
            return Ok(false);
        }
        if open.iter().any(|t| t.id == memory.starts || t.data.lineage_root.as_ref() == Some(&memory.starts)) {
            return Ok(true);
        }
        memory.started = true;
        for lens in TYPES.iter().filter(|lens| lens.hands.is_some()) {
            if let Some(judged) = memory.parts.get_mut(&format!("The project {}", lens.key)) {
                judged.fails = 0;
            }
        }
        self.keep(memory).await?;
        Ok(false)
    }
}

/// What the task says.
fn told(why: &str) -> String {
    format!(
        "Whoever tries the product the way people do, such as a red team or a newcomer, gets a copy that is closed off \
         from every network: only so can nobody outside come to harm. The product does not come up there, so none of \
         them can begin.\n\n{why}\n\nWhat has to be fetched belongs into the build, which has a network. The start \
         fetches nothing. Where something is missing it goes on without it, says in one line what is not there, and \
         only what needs it fails, when somebody wants it. What checks that a thing is genuine stays as strict as it \
         is: a missing network is let through, a wrong key or a wrong sum never. With a network all stays as it was.\n\n\
         Write a test that starts it, built, where no host is found, and see it fail first. If the product is nothing \
         at all without a network, change nothing and say so when you finish."
    )
}
