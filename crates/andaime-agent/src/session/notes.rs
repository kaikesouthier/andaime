//! Notes the session puts between the turns: how many are left, and that small calls go together.

use super::Session;
use super::calls::is_terminal_tool;
use andaime_core::ToolCall;

/// The session is told how many turns are left when this many are, so it hands in what it has
/// instead of losing it.
const TURNS_LEFT_NOTES: [u32; 2] = [10, 3];
/// Tools whose call alone seldom deserves a reply of its own. The model waits as long for its first word
/// as it would with several, some 15 seconds: of 9,000 replies measured, 46 % held one call, and they took
/// two fifths of all the time the providers gave.
const LIGHT_TOOLS: [&str; 10] =
    ["read", "grep", "glob", "list", "edit", "write", "shell", "todo", "read_skill", "note_search"];
/// After so many replies in a row with one such call the session is told, and again after
/// [`ALONE_AGAIN`] more.
const ALONE: u32 = 4;
const ALONE_AGAIN: u32 = 8;

impl Session {
    /// What to tell the agent when its turns run low. It is stored as the conversation's newest
    /// message, so the provider's cache of everything before it stays valid. A session with few
    /// turns is not told in its first half.
    pub(super) fn turns_left_note(&self) -> Option<String> {
        let left = self.spec.max_turns.saturating_sub(self.turns);
        if !TURNS_LEFT_NOTES.contains(&left) || self.turns < left {
            return None;
        }
        let submit =
            self.spec.tools.iter().find(|t| is_terminal_tool(&t.name) || t.name == "finish_desk").map_or_else(
                || "hand in what you have".to_owned(),
                |t| format!("submit what you have with `{}`", t.name),
            );
        Some(format!(
            "[andaime] {left} turns are left in this session. Start nothing new: complete the change you are on, \
             then {submit} and say what is still open. When the turns run out, work that was not submitted is lost."
        ))
    }

    /// Counts the replies that held one light call, and has the session told when there are many in a row,
    /// or when its checklist went alone, which moves nothing. Like [`Self::turns_left_note`] it becomes the
    /// newest message.
    pub(super) fn note_alone(&mut self, calls: &[ToolCall]) {
        let [call] = calls else {
            self.alone = 0;
            return;
        };
        if !LIGHT_TOOLS.contains(&call.name.as_str()) {
            self.alone = 0;
            return;
        }
        self.alone = self.alone.saturating_add(1);
        let many = self.alone >= ALONE && (self.alone - ALONE).is_multiple_of(ALONE_AGAIN);
        self.alone_note = if many {
            Some(format!(
                "[andaime] Your last {} replies held one call each. A reply takes as long with one call as with six, \
                 so put several into one: all the files you want to read next, or a change and the command that tries \
                 it. They run in the order you write them.",
                self.alone
            ))
        } else if call.name == "todo" {
            Some("[andaime] `todo` went alone. Send it in one reply with your next step.".to_owned())
        } else {
            None
        };
    }
}
