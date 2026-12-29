//! Whether a provider gave its model less of a talk than it had one answer earlier.
//!
//! A talk only grows. A request that sends more than the one before it comes to more tokens as
//! well, and one that comes to clearly fewer lost a part on the way: 159,000 tokens of 215,000
//! arrived once, and the answer looked like any other. [`Reach`](crate::Reach) cannot see that. It
//! judges a request alone and has to allow for loose text, with 5.5 bytes a token; code and tables
//! have 2 to 3, so half of them may be gone before it says so.
//!
//! Providers also count the same text differently from one answer to the next. Asked four times for
//! the words hidden all over one prompt, a model named every one of them, for 12,591 tokens as for
//! 7,720. Such a count is still one that the whole text can have; only one that is too low for that
//! as well is a doubt. The first costs the answer: it is asked for once more. The same again is taken
//! for a way of counting, unless a quarter or more is missing: then the talk has to become shorter.

use std::collections::HashMap;

/// Text never has more bytes per token than this, so what a talk grew by is at least that much.
const MOST_BYTES_PER_TOKEN: usize = 6;
/// Fewer missing tokens than this are no reason to doubt.
const FEW: u64 = 2_000;
/// A count with fewer bytes in ten tokens than this can be one of the whole text: what agents read, code, tables
/// and the names of tools, came to at most 3.4 bytes a token wherever it was counted low.
const FEWEST_BYTES_PER_TEN_TOKENS: u64 = 35;
/// A provider that reports fewer than this did not count the prompt.
const COUNTED_FROM: u64 = 1_000;

/// What the tokens of one answer say about its prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prompt {
    /// As much as was to be expected, or nothing to compare it with.
    Whole,
    /// Fewer tokens than `expected`, for the first time: the answer is worth nothing.
    Doubtful { expected: u64 },
    /// The same once more, and far too few.
    Short { expected: u64 },
}

/// The last answer of each model in one talk: the bytes it was sent and the tokens that came to.
#[derive(Debug, Default)]
pub(crate) struct Talk {
    last: HashMap<String, (usize, u64)>,
    /// Whether the last answer was thrown away for its count.
    doubted: bool,
}

impl Talk {
    /// Takes in one answer of `model`: the bytes of text it was sent and the prompt tokens the
    /// provider counted.
    pub(crate) fn saw(&mut self, model: &str, sent: usize, tokens: u64) -> Prompt {
        let doubted = std::mem::take(&mut self.doubted);
        if tokens < COUNTED_FROM {
            return Prompt::Whole;
        }
        let bytes = u64::try_from(sent).unwrap_or(u64::MAX);
        if let Some(expected) = self.expected(model, sent)
            && bytes.saturating_mul(10) >= tokens.saturating_mul(FEWEST_BYTES_PER_TEN_TOKENS)
            && expected.saturating_sub(tokens) >= FEW
            && tokens.saturating_mul(10) < expected.saturating_mul(9)
        {
            if !doubted {
                self.doubted = true;
                return Prompt::Doubtful { expected };
            }
            if tokens.saturating_mul(4) < expected.saturating_mul(3) {
                self.last.remove(model);
                return Prompt::Short { expected };
            }
        }
        self.last.insert(model.to_owned(), (sent, tokens));
        Prompt::Whole
    }

    /// Forgets what `model` was sent: its next request is no continuation of the last one.
    pub(crate) fn forget(&mut self, model: &str) {
        self.last.remove(model);
        self.doubted = false;
    }

    /// The fewest tokens a request of `sent` bytes to `model` can have. `None` when there was none
    /// before, or a longer one: then the talk was made shorter in between.
    fn expected(&self, model: &str, sent: usize) -> Option<u64> {
        let &(before, tokens) = self.last.get(model)?;
        let grown = sent.checked_sub(before)? / MOST_BYTES_PER_TOKEN;
        Some(tokens.saturating_add(u64::try_from(grown).unwrap_or(u64::MAX)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_with_fewer_tokens_than_the_one_before_is_asked_for_again() {
        // Measured: a talk of tables, at 2.7 bytes a token, of which a quarter was gone once.
        let mut talk = Talk::default();
        assert_eq!(talk.saw("qwen", 568_000, 212_055), Prompt::Whole);
        assert_eq!(talk.saw("qwen", 582_000, 159_073), Prompt::Doubtful { expected: 214_388 });
        assert_eq!(talk.saw("qwen", 582_000, 217_900), Prompt::Whole, "the second time all of it came");
        assert_eq!(talk.saw("qwen", 598_000, 226_981), Prompt::Whole);
    }

    #[test]
    fn far_too_few_tokens_twice_mean_that_the_talk_is_too_long() {
        let mut talk = Talk::default();
        talk.saw("qwen", 568_000, 212_055);
        assert!(matches!(talk.saw("qwen", 582_000, 157_600), Prompt::Doubtful { .. }));
        assert_eq!(talk.saw("qwen", 582_000, 157_682), Prompt::Short { expected: 214_388 });
        assert_eq!(talk.saw("qwen", 90_000, 34_000), Prompt::Whole, "it was made shorter");
        assert!(matches!(talk.saw("qwen", 96_000, 20_000), Prompt::Doubtful { .. }));
    }

    #[test]
    fn a_way_of_counting_costs_no_answer() {
        // Measured: the same talk, counted a fifth lower by every other answer.
        let mut talk = Talk::default();
        assert_eq!(talk.saw("qwen", 171_000, 98_789), Prompt::Whole);
        assert_eq!(talk.saw("qwen", 173_000, 76_583), Prompt::Whole);
        assert_eq!(talk.saw("qwen", 174_000, 100_325), Prompt::Whole);
        // Measured: one prompt, of which every hidden word was found both times.
        assert_eq!(talk.saw("mimo", 15_664, 12_591), Prompt::Whole);
        assert_eq!(talk.saw("mimo", 15_664, 7_720), Prompt::Whole);
    }

    #[test]
    fn a_low_count_of_loose_text_costs_one_answer_and_no_more() {
        let mut talk = Talk::default();
        assert_eq!(talk.saw("qwen", 171_000, 57_000), Prompt::Whole);
        assert!(matches!(talk.saw("qwen", 173_000, 45_000), Prompt::Doubtful { .. }));
        assert_eq!(talk.saw("qwen", 173_000, 45_000), Prompt::Whole);
        assert_eq!(talk.saw("qwen", 174_000, 57_600), Prompt::Whole);
    }

    #[test]
    fn only_the_same_model_in_a_talk_that_grew_is_compared() {
        let mut talk = Talk::default();
        assert_eq!(talk.saw("qwen", 100_000, 40_000), Prompt::Whole);
        assert_eq!(talk.saw("deepseek", 101_000, 30_000), Prompt::Whole, "each model counts its own way");
        assert_eq!(talk.saw("qwen", 60_000, 24_000), Prompt::Whole, "the talk was made shorter");
        assert_eq!(talk.saw("qwen", 61_000, 22_500), Prompt::Whole, "a few less are nothing");
        assert_eq!(talk.saw("qwen", 62_000, 0), Prompt::Whole, "nobody counted");
        assert_eq!(talk.saw("qwen", 62_000, 9_000), Prompt::Doubtful { expected: 22_666 });
        talk.forget("qwen");
        assert_eq!(talk.saw("qwen", 62_000, 9_000), Prompt::Whole);
    }
}
