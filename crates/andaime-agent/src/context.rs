//! An agent's context, in five layers, most shared first so the provider's prompt cache hits:
//!
//! 1. the machine charter, the same for every agent and every run;
//! 2. the role card;
//! 3. the cluster's playbook;
//! 4. the task packet;
//! 5. the live turns.
//!
//! Layers 1 to 3 are the system prompt and carry nothing volatile: no time, no agent id, no
//! counter. The task packet is the first user message.

use andaime_core::UsageRole;
use serde::{Deserialize, Serialize};

/// The machine charter: layer 1.
pub const CHARTER: &str = include_str!("prompts/charter.md");
/// The compaction summarizer's system prompt.
pub(crate) const COMPACT_PROMPT: &str = include_str!("prompts/compact.md");

/// What an agent does, which decides its role card and its tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Builder,
    Researcher,
    Planner,
    Auditor,
    /// Judges finished work that already works: reads it or looks at its pages, never a change.
    Critic,
    /// Judges a test before the machine trusts it to say that an outcome works.
    TestReviewer,
    /// Decides whether a test or the product is wrong when a step does not work.
    Doubt,
    Overseer,
    /// The owner's desk: turns what needs the owner into short cards.
    Desk,
    /// Uses a finished product to find one kind of fault in it.
    Specialist,
}

impl Role {
    /// The role card: layer 2.
    #[must_use]
    pub fn card(self) -> &'static str {
        match self {
            Self::Builder => include_str!("prompts/builder.md"),
            Self::Researcher => include_str!("prompts/researcher.md"),
            Self::Planner => include_str!("prompts/planner.md"),
            Self::Auditor => include_str!("prompts/auditor.md"),
            Self::Critic => include_str!("prompts/critic.md"),
            Self::TestReviewer => include_str!("prompts/test_reviewer.md"),
            Self::Doubt => include_str!("prompts/doubt.md"),
            Self::Overseer => include_str!("prompts/overseer.md"),
            Self::Desk => include_str!("prompts/desk.md"),
            Self::Specialist => include_str!("prompts/specialist.md"),
        }
    }

    /// The name agents of this role get, before their number: `builder-07`.
    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Builder => "builder",
            Self::Researcher => "research",
            Self::Planner => "master-plan",
            Self::Auditor => "master-audit",
            Self::Critic => "critic",
            Self::TestReviewer => "test-reviewer",
            Self::Doubt => "doubt",
            Self::Overseer => "overseer",
            Self::Desk => "desk",
            Self::Specialist => "specialist",
        }
    }

    /// Words for the panel.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Builder => "Builder",
            Self::Researcher => "Researcher",
            Self::Planner => "Plan master",
            Self::Auditor => "Audit master",
            Self::Critic => "Critic",
            Self::TestReviewer => "Test reviewer",
            Self::Doubt => "Doubt judge",
            Self::Overseer => "Overseer",
            Self::Desk => "Desk",
            Self::Specialist => "Specialist",
        }
    }

    /// Whom its sessions' turns are booked to. An auditor serves the audit master, as the merge
    /// gate's audit does, and so do the critic, the test reviewer, the doubt judge and a specialist,
    /// who judge what is built or what worked; a builder is a worker. Compaction summaries book
    /// apart, as [`UsageRole::Summary`].
    #[must_use]
    pub fn usage_role(self) -> UsageRole {
        match self {
            Self::Builder => UsageRole::Worker,
            Self::Researcher => UsageRole::Research,
            Self::Planner => UsageRole::Plan,
            Self::Auditor | Self::Critic | Self::TestReviewer | Self::Doubt | Self::Specialist => UsageRole::Audit,
            Self::Overseer => UsageRole::Overseer,
            Self::Desk => UsageRole::Desk,
        }
    }
}

/// A playbook: layer 3, versioned by its content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playbook {
    pub name: String,
    pub text: String,
}

impl Playbook {
    /// A short, stable version: the first 8 hex digits of the text's FNV-1a hash.
    #[must_use]
    pub fn version(&self) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.text.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{:08x}", h >> 32)
    }
}

/// The system prompt: layers 1 to 3.
#[must_use]
pub fn system_prompt(role: Role, playbook: Option<&Playbook>) -> String {
    let mut s = String::with_capacity(CHARTER.len() + 4096);
    s.push_str(CHARTER.trim_end());
    s.push_str("\n\n");
    s.push_str(role.card().trim_end());
    if let Some(pb) = playbook.filter(|p| !p.text.trim().is_empty()) {
        s.push_str("\n\n# Playbook: ");
        s.push_str(&pb.name);
        s.push_str("\n\n");
        s.push_str(pb.text.trim_end());
    }
    s.push('\n');
    s
}

/// Rough tokens of a text: what the panel's context bars show. About four bytes a token.
#[must_use]
pub fn tokens(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(4)).unwrap_or(u32::MAX)
}

/// The size of each layer, in rough tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerSizes {
    pub charter: u32,
    pub role: u32,
    pub playbook: u32,
    pub packet: u32,
    pub live: u32,
}

impl LayerSizes {
    /// The sizes of the fixed layers of `role` with `playbook`.
    #[must_use]
    pub fn fixed(role: Role, playbook: Option<&Playbook>) -> Self {
        Self {
            charter: tokens(CHARTER),
            role: tokens(role.card()),
            playbook: playbook.map_or(0, |p| tokens(&p.text)),
            packet: 0,
            live: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLES: [Role; 10] = [
        Role::Builder,
        Role::Researcher,
        Role::Planner,
        Role::Auditor,
        Role::Critic,
        Role::TestReviewer,
        Role::Doubt,
        Role::Overseer,
        Role::Desk,
        Role::Specialist,
    ];

    #[test]
    fn the_system_prompt_is_stable_and_layered() {
        let pb = Playbook { name: "build".into(), text: "Use the standard library.".into() };
        let a = system_prompt(Role::Builder, Some(&pb));
        assert_eq!(a, system_prompt(Role::Builder, Some(&pb)), "byte-identical for the cache");
        let charter = a.find("# Machine charter").unwrap();
        let role = a.find("# Role: builder").unwrap();
        let book = a.find("# Playbook: build").unwrap();
        assert!(charter < role && role < book);
        assert!(!system_prompt(Role::Builder, None).contains("Playbook"));
    }

    #[test]
    fn every_role_has_its_own_card() {
        for r in ROLES {
            assert!(r.card().starts_with("# Role:"), "{r:?}");
        }
        let cards: std::collections::HashSet<_> = ROLES.iter().map(|r| r.card()).collect();
        assert_eq!(cards.len(), ROLES.len());
    }

    /// These texts are in every request of every agent, and a provider may show its model only the end
    /// of a long one: a rule that is added has to take the place of another.
    #[test]
    fn the_fixed_layers_stay_small() {
        let size = |role: Role| CHARTER.chars().count() + role.card().chars().count();
        let most = [
            (Role::Builder, 4_500),
            (Role::Researcher, 3_500),
            (Role::Auditor, 4_000),
            (Role::Critic, 3_500),
            (Role::TestReviewer, 3_500),
            (Role::Doubt, 3_500),
            (Role::Specialist, 4_000),
        ];
        for (role, most) in most {
            assert!(size(role) < most, "{role:?}: {} characters, at most {most}", size(role));
        }
    }

    /// The gate's auditor card misstates the task for critics, test reviewers and the judge of who
    /// is wrong, so only the merge gate's audit reads it.
    #[test]
    fn only_the_gate_audit_gets_the_gate_auditors_card() {
        assert!(Role::Auditor.card().contains("You review one task's change before it merges"));
        for role in [Role::Critic, Role::TestReviewer, Role::Doubt] {
            let prompt = system_prompt(role, None);
            assert!(prompt.contains(role.card().trim_end()), "{role:?}");
            assert!(!prompt.contains("You review one task's change before it merges"), "{role:?}");
            assert!(!prompt.contains("audit lens of the merge gate"), "{role:?}");
            assert_eq!(role.usage_role(), UsageRole::Audit, "{role:?} is booked to the audit master");
        }
    }

    #[test]
    fn nothing_volatile_is_in_the_fixed_layers() {
        // A time or a date would change between requests and defeat the prompt cache.
        for text in std::iter::once(CHARTER).chain(ROLES.iter().map(|r| r.card())) {
            let b = text.as_bytes();
            let clock = b.windows(3).any(|w| w[0].is_ascii_digit() && w[1] == b':' && w[2].is_ascii_digit());
            assert!(!clock, "a time in a fixed layer");
            assert!(!text.contains("202"), "a year in a fixed layer");
            assert!(!text.contains("{{") && !text.contains("{agent"), "a template slot in a fixed layer");
        }
    }

    #[test]
    fn a_playbook_version_follows_its_text() {
        let a = Playbook { name: "b".into(), text: "one".into() };
        let b = Playbook { name: "b".into(), text: "two".into() };
        assert_eq!(a.version().len(), 8);
        assert_ne!(a.version(), b.version());
        assert_eq!(a.version(), a.clone().version());
    }
}
