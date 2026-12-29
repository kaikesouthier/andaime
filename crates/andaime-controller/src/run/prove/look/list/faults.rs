//! What is wrong with a list as a whole: what it leaves out, asks or drops.

use super::{Choice, FOLDER, Gone, Item, List, MAX_QUESTIONS, Now, OUTCOMES, REST, is_reason, quotes, words};
use crate::run::prove::look::passages::{Passages, plain, spans};
use crate::run::prove::{MAX_OUTCOMES, unfit};
use andaime_store::OutcomeData;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The most outcomes that are asked back at once, each with its file.
const TOLD: usize = 6;

impl List {
    /// Everything that is wrong with the list for a brief with `passages`. `now`: the list that
    /// holds, where there is one.
    pub(in crate::run::prove::look) fn faults(&self, passages: &Passages, now: Option<&Now>) -> Vec<String> {
        let mut wrong = Vec::new();
        if self.items.len() > MAX_OUTCOMES {
            wrong.push(format!(
                "{} outcomes; at most {MAX_OUTCOMES}: put together what one person does in one go",
                self.items.len()
            ));
        }
        let all: BTreeMap<&str, &OutcomeData> = self.items.iter().map(|i| (i.id.as_str(), &i.data)).collect();
        let by_id: HashMap<&str, &Item> = self.items.iter().map(|i| (i.id.as_str(), i)).collect();
        for (n, item) in self.items.iter().enumerate() {
            let earlier = self.items.get(..n).unwrap_or_default();
            let say = |why: String| format!("`{}`: {why}", item.id);
            let held = now.and_then(|now| now.outcomes.get(&item.id));
            let same = held.is_some_and(|held| words(held) == words(&item.data));
            wrong.extend(unfit(&item.id, &item.data, &all).into_iter().map(say));
            wrong.extend(item.beside(earlier, &by_id).into_iter().map(say));
            if !same {
                wrong.extend(item.alone(passages).into_iter().map(say));
            }
            if let (Some(now), false) = (now, same)
                && held.is_some()
                && !now.touched.contains(&item.id)
                && item.from.is_disjoint(&now.fresh)
            {
                wrong.push(say(
                    "nothing it rests on has changed, so its words stay as they are. If a new line changes it, name that \
                     line in `from`"
                        .into(),
                ));
            }
        }
        // One that is on the list already was begun as it is: to make it thinner now would only undo it.
        let begun = |item: &Item| now.is_some_and(|now| now.outcomes.contains_key(&item.id));
        if let Some(first) = self.items.first().filter(|first| !begun(first)) {
            wrong.extend(first.first().into_iter().map(|why| format!("`{}` comes first: {why}", first.id)));
        }
        wrong.extend(self.uncovered(passages, now));
        wrong.extend(self.unasked(&by_id, now));
        wrong.extend(self.dropped(passages, now));
        wrong
    }

    /// What is wrong with what was on the list and is no more. An outcome goes by itself only with the words it
    /// comes from: while they stand in the brief, its writer has to say why.
    fn dropped(&self, passages: &Passages, now: Option<&Now>) -> Vec<String> {
        let none = Now::default();
        let now = now.unwrap_or(&none);
        let mut wrong = Vec::new();
        let there = |id: &str| self.items.iter().any(|item| item.id == id);
        for Gone { id, why } in &self.gone {
            if there(id) {
                wrong.push(format!("`gone` names `{id}`, which is on the list"));
            } else if !now.outcomes.contains_key(id) {
                wrong.push(format!("`gone` names `{id}`, which was not on the list"));
            } else if !is_reason(why) {
                wrong.push(format!("`gone`: `{id}` needs a `why` in 2 words to 300 characters"));
            }
        }
        let brief = passages.words(&(1..=passages.list.len()).collect());
        let asked = |id: &String, data: &OutcomeData| {
            !now.touched.contains(id) || quotes(data).all(|quote| brief.contains(&plain(quote)))
        };
        let gone =
            now.outcomes.iter().filter(|(id, data)| !there(id) && self.why_gone(id).is_none() && asked(id, data));
        for (id, data) in gone.take(TOLD) {
            let name = format!("{OUTCOMES}{id}.json");
            let from = quotes(data).next().map(|q| format!(": \"{q}\"")).unwrap_or_default();
            wrong.push(format!(
                "`{id}` is gone, but the owner still asks for it{from}. Put `{FOLDER}/{name}` back. Only if they take \
                 it back elsewhere, or another outcome has all of its steps, name it in `gone` of `{REST}`: \
                 {{\"id\": \"{id}\", \"why\": \"…\"}}. The file was:\n```json\n{}\n```",
                now.files.get(&name).map_or("", |body| body.trim_end())
            ));
        }
        wrong
    }

    /// What is wrong with how the passages are accounted for.
    fn uncovered(&self, passages: &Passages, now: Option<&Now>) -> Vec<String> {
        let mut wrong = Vec::new();
        let last = passages.list.len();
        let mut named: BTreeSet<usize> = now.map(|now| now.settled.clone()).unwrap_or_default();
        named.extend(self.items.iter().flat_map(|i| &i.from));
        named.extend(self.aside.iter().flat_map(|a| &a.lines));
        named.extend(self.questions.iter().flat_map(|q| &q.lines));
        let beyond: BTreeSet<usize> = named.iter().copied().filter(|n| *n > last).collect();
        if !beyond.is_empty() {
            wrong.push(format!("the brief has the lines 1 to {last}, not {}", spans(&beyond).join(", ")));
        }
        let missing: BTreeSet<usize> = (1..=last).filter(|n| !named.contains(n)).collect();
        if let Some(first) = missing.first() {
            let words: String = passages.get(*first).unwrap_or_default().chars().take(80).collect();
            wrong.push(format!(
                "nothing comes of the lines {} of the brief (the first says \"{words}\"): name each in `from` of an \
                 outcome that covers it, or in `aside` with the reason why nothing has to be proven",
                spans(&missing).join(", ")
            ));
        }
        for aside in &self.aside {
            let at = spans(&aside.lines).join(", ");
            if aside.lines.is_empty() || !is_reason(&aside.why) {
                wrong.push(format!("`aside` {at}: it needs `lines` and `why` in 2 words to 300 characters"));
            }
        }
        wrong
    }

    /// What is wrong with the questions for the owner.
    fn unasked(&self, by_id: &HashMap<&str, &Item>, now: Option<&Now>) -> Vec<String> {
        let mut wrong = Vec::new();
        if self.questions.len() > MAX_QUESTIONS {
            wrong.push(format!(
                "{} questions; at most {MAX_QUESTIONS}: ask what would be expensive to change later, and decide the rest",
                self.questions.len()
            ));
        }
        let mut asked: BTreeSet<String> = BTreeSet::new();
        for q in &self.questions {
            let mut say = |why: &str| wrong.push(format!("the question \"{}\": {why}", q.asks));
            let chars = q.asks.chars().count();
            if !q.asks.ends_with('?') || chars > 120 || q.asks.chars().any(char::is_control) {
                say("`asks` is one line of at most 120 characters and ends with `?`");
            }
            if !asked.insert(plain(&q.asks).to_lowercase()) {
                say("it is asked twice");
            }
            if now.is_some_and(|now| now.decided.contains(&q.asks)) {
                say("the owner has answered it");
            }
            if q.lines.is_empty() {
                say("`lines` names no line of the brief that leaves it open");
            }
            if q.outcomes.is_empty() || q.outcomes.iter().any(|id| !by_id.contains_key(id.as_str())) {
                say("`outcomes` names the outcomes that change with the answer, by their ids");
            }
            let labels: BTreeSet<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
            let sized = |o: &Choice| {
                (1..=32).contains(&o.label.chars().count()) && (1..=120).contains(&o.means.chars().count())
            };
            if !(2..=3).contains(&q.options.len()) || labels.len() != q.options.len() || !q.options.iter().all(sized) {
                say(
                    "`options` has 2 or 3 different answers, the one that holds until then first: `label` of at most 32 \
                     characters, and `means`, what follows from it, of at most 120",
                );
            }
        }
        wrong
    }
}
