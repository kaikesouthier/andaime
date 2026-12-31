//! The conversation is made shorter: a model sums up the older part of it.

mod summary;

use super::attempt::{plain, takes};
use super::outside::JournalError;
use super::request::{messages_have_images, request_needs_images};
use super::{Ctl, Session};
use crate::{compact, pictures, reach, shorten};
use andaime_core::ChatMessage;
use andaime_provider::{estimate_text_tokens, estimate_tokens_for};
use summary::{SUMMARY_TOKENS, Summary};

/// A prompt has to be taken for this many tokens before what it came to says anything about the next.
pub(super) const COUNTED_FROM: u64 = 2_000;

impl Session {
    pub(super) fn needs_compaction(&self) -> bool {
        let base = self.base_request(&plain());
        let route = self.compaction_route(request_needs_images(&base));
        let replays_reasoning = route.replays_reasoning(&base.tools);
        // With everything shortened as far as it goes, the agent's turns leave too little room for
        // the results it works with.
        if let Some(limit) = route.breaker.reach().limit() {
            let messages = pictures::lay_out(&base.messages, route.accepts_images);
            // The first message is the task with its checkpoint, which no compaction drops.
            let turns = messages.get(1..).unwrap_or_default();
            let all = reach::fixed_bytes(&base) + reach::bytes_of(&messages, replays_reasoning);
            if all > limit {
                if shorten::in_circles(turns) {
                    return true;
                }
                let own = reach::bytes_of(&shorten::shortest(turns, replays_reasoning), replays_reasoning);
                return reach::crowded(own, all - reach::bytes_of(turns, replays_reasoning), limit);
            }
        }
        let Some(req) = Self::request_with(&base, route, Self::output_tokens(route, &plain())) else { return true };
        let limit = u64::from(route.context_window) * u64::from(self.spec.compact_at_pct.min(95)) / 100;
        // `estimate_tokens_for` already includes the route's answer limit (as set on the request)
        // and counts replayed reasoning only when the route sends it.
        estimate_tokens_for(&req, route.provider.sends_reasoning()) > limit
    }

    /// Replaces the older live turns with a checkpoint. A summarizer that fails leaves a plainer
    /// checkpoint; an abort while the summary is written leaves the turns as they are. Nothing
    /// here fails but the journal. After a request that was `too_long`, the next one must be shorter
    /// even if there seemed to be room for all of it: then only the last turn stays.
    pub(super) async fn compact(&mut self, too_long: bool, ctl: &Ctl) -> Result<Compacted, JournalError> {
        // Each compaction of one task keeps fewer turns, so a stuck agent ends up close to a
        // fresh start with its notes. Size the kept turns by the largest capable pool route.
        let keep_pct: u64 = match self.compactions {
            0 => 20,
            1 => 10,
            _ => 0,
        };
        let only: Vec<ChatMessage> = self.live.iter().map(|(_, m)| m.clone()).collect();
        let has_images = messages_have_images(&only);
        let route = self.compaction_route(has_images);
        let replays_reasoning = route.replays_reasoning(&self.spec.tools);
        let at = if let Some(limit) = route.breaker.reach().limit() {
            // Requests on this route hold little and shorten the older turns themselves: the turns
            // that stay are counted as short as they get, a tenth of what the rules, the tools, the
            // task and the new checkpoint leave. The two files the agent read last stay as well when
            // that takes little more, since it would read them again straight away. It comes here
            // often, which does not mean that it is stuck.
            let fixed = reach::fixed_bytes(&self.base_request(&plain())) + self.packet.len();
            let room = limit.saturating_sub(fixed + compact::CHECKPOINT_CHARS);
            let mut short = shorten::shortest(&only, replays_reasoning);
            for message in &mut short {
                // The limit is on text: the pictures of one look are no reason to drop the turns
                // before it.
                if let ChatMessage::Tool { pictures, .. } = message {
                    pictures.clear();
                }
            }
            let files = shorten::newest_files(&only)
                .into_iter()
                .filter(|from| reach::bytes_of(short.get(*from..).unwrap_or_default(), replays_reasoning) <= room / 6);
            files.fold(compact::split(&short, estimate_text_tokens(room / 10), replays_reasoning), usize::min)
        } else {
            compact::split(&only, takes(route) * keep_pct / 100, replays_reasoning)
        };
        let at = if at == 0 && too_long { compact::split(&only, 0, replays_reasoning) } else { at };
        if at == 0 {
            return Ok(Compacted::Done);
        }
        let Some(first_kept) = self.live.get(at).map(|(seq, _)| *seq) else { return Ok(Compacted::Done) };
        let dropped = only.get(..at).unwrap_or_default();
        let mut again = true;
        let text = loop {
            let previous = self.checkpoint.as_deref();
            let limit = self.summary_candidates().iter().filter_map(|r| r.breaker.reach().limit()).min();
            let most = compact::transcript_room(limit.unwrap_or(usize::MAX), &self.packet, previous);
            // The transcript keeps only text: a summary never sends images to a text-only route.
            let req = compact::request("", &self.packet, previous, dropped, most, *SUMMARY_TOKENS.end());
            match self.summarize(req, ctl).await {
                Summary::Text(text) => break text,
                // How much the route takes is known now: once more, with a shorter transcript.
                Summary::Cut if again => again = false,
                Summary::Cut | Summary::Failed => break compact::fallback(self.checkpoint.as_deref(), dropped),
                // The stop is not the summarizer's failure: the turns stay for the next life.
                Summary::Aborted => return Ok(Compacted::Aborted),
            }
        };
        let text = compact::within_limit(&text);
        self.journal.checkpoint(first_kept, &text).await?;
        tracing::info!(agent = %self.spec.agent, dropped = at, "compacted the live turns");
        self.checkpoint = Some(text);
        self.live.drain(..at);
        self.compactions += 1;
        Ok(Compacted::Done)
    }
}

/// How a compaction ended.
pub(super) enum Compacted {
    /// The live turns fit (again), with a new checkpoint if any were dropped.
    Done,
    /// The session was aborted while the summary was written: nothing changed.
    Aborted,
}
