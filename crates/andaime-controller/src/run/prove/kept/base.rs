//! The main a batch is built on, which is asked about what fails on the batch.

use super::book::{Book, NOTHING, Said};
use super::runner::Runner;
use super::works::Kept;
use crate::run::gate::GateError;
use crate::run::prove::round::Site;
use crate::run::prove::script::Seen;
use crate::run::prove::{Recipe, shaky};
use andaime_store::{ProofResult, StoreError, now_ms};

/// So much of what main said is kept.
const SAID: usize = 100;
/// By then a round looked at it.
const DOUBTED_MS: i64 = 24 * 3_600_000;

/// The main a batch is built on, for what fails on the batch.
pub(super) struct Main<'a> {
    pub(super) runner: &'a Runner,
    pub(super) site: Site<'a>,
    pub(super) recipe: &'a Recipe,
    pub(super) version: u32,
    /// The last round tried this very commit. What worked there and fails here is this worker's fault.
    pub(super) tried: bool,
    /// Whether it could be built in the checkout, once that was made.
    pub(super) builds: Option<bool>,
    /// One that worked with the recipe before does not with this one.
    pub(super) stops: bool,
}

impl Main<'_> {
    /// Whether the product can be built there, on this worker.
    pub(super) async fn builds(&mut self) -> Result<bool, GateError> {
        if let Some(builds) = self.builds {
            return Ok(builds);
        }
        if Book::of(&self.runner.ctx).await?.said(&self.runner.base, self.version, NOTHING) == Some(false) {
            return Ok(false);
        }
        self.site.checkout(&self.runner.ctx.settings.project, &self.runner.base).await?;
        let built = self.site.build(self.recipe).await?;
        if let Some(seen) = built.as_ref().filter(|seen| seen.result == ProofResult::TimedOut) {
            return Err(GateError::Worker(format!("the product was not built in time on main: {}", seen.detail)));
        }
        let builds = built.is_none();
        self.builds = Some(builds);
        self.keep(NOTHING, builds).await?;
        Ok(builds)
    }

    /// Whether `k` works there: on this worker, if a single change would go back for it.
    pub(super) async fn passes(&mut self, k: &Kept) -> Result<bool, GateError> {
        let what = (k.row.id.as_str(), k.version);
        if self.runner.tasks.len() > 1 {
            if k.last.run.commit == self.runner.base && k.last.run.recipe == self.version {
                return Ok(true);
            }
            if let Some(said) = Book::of(&self.runner.ctx).await?.said(&self.runner.base, self.version, what) {
                return Ok(said);
            }
        }
        let seen = match self.builds().await? {
            true => Some(self.site.prove(self.recipe, (k.row.id.as_str(), &k.proof, k.row.steps()), 1).await?),
            false => None,
        };
        let works = seen.as_ref().is_some_and(|seen| seen.result == ProofResult::Green);
        if !works {
            self.doubt(k, seen.as_ref()).await?;
        }
        self.stops |= !works && k.last.run.recipe != self.version;
        self.keep(what, works).await?;
        Ok(works)
    }

    /// `k` worked on main, and does not now. The next look at main begins with it, at once and on another worker. If the
    /// last round tried these very files, it works only sometimes.
    ///
    /// Seen live: a round comes to each outcome after all the others, so one that a batch had shown broken was given to
    /// a builder 75 minutes later.
    async fn doubt(&self, k: &Kept, seen: Option<&Seen>) -> Result<(), StoreError> {
        let (ctx, id) = (&self.runner.ctx, k.row.id.as_str());
        let same = k.last.run.commit == self.runner.base && k.last.run.recipe == self.version;
        if let Some(seen) = seen.filter(|_| same) {
            shaky::note(ctx, id, seen).await?;
        }
        let now = now_ms();
        Book::change(ctx, |book| {
            book.doubted.retain(|_, at| now.saturating_sub(*at) < DOUBTED_MS);
            book.doubted.insert(id.to_owned(), now);
        })
        .await
    }

    pub(super) async fn keep(&self, (outcome, proof): (&str, u32), works: bool) -> Result<(), StoreError> {
        if self.tried && !works {
            return Ok(()); // the next batch may be tried on a better worker
        }
        let (commit, outcome) = (self.runner.base.clone(), outcome.to_owned());
        let said = Said { commit, recipe: self.version, outcome, proof, works };
        Book::change(&self.runner.ctx, |book| {
            book.said.push(said);
            let old = book.said.len().saturating_sub(SAID);
            book.said.drain(..old);
        })
        .await
    }
}
