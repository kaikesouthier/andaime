//! What a look tells of the pages: what it saw, and what is wrong with it.

use super::View;
use super::picture::Shot;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What can be wrong with a page, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Blank,
    /// The page asked for sent the browser to a sign-in page.
    SignIn,
    StillLoading,
    /// It says that something failed, so nobody has seen how it looks when it works.
    ErrorShown,
    FailedRequest,
    ConsoleError,
    NoViewport,
    SidewaysScroll,
    Overlap,
    CutText,
    HiddenColumns,
    NamelessCells,
    BrokenWord,
    GluedText,
    /// Two boxes, or a box and the words beside it, with no room between them.
    StuckTogether,
    BrokenImage,
    BrokenLink,
    PlaceholderText,
    WrongLanguage,
    Unstyled,
    MissingFont,
    PlainHeading,
    NoMargin,
    NoPadding,
    UnevenCards,
    UnevenSections,
    /// What stands in one row, or below each other, is a few pixels off: a logo's sign and its word.
    OutOfLine,
    /// A button as wide as the page, for one word.
    Stretched,
    /// Two fields of one form with so much air between them that they look like two forms.
    FarApart,
    /// It can be pressed, and nothing about it says so.
    PlainAction,
    /// "Create your first one", and nothing on the page that does it.
    DeadEnd,
    TwinActions,
    /// Two neighbours name the same things, such as a drawing and the list below it.
    ShownTwice,
    TallHeader,
    /// The bar at the top offers less on a narrower screen, and no menu has the rest.
    LostActions,
    /// Something scrolls by a pixel or two, and has a scroll bar for it.
    StrayScroll,
    /// An hour costs nothing beside a month that costs money: too few decimals.
    ZeroPrice,
    LowContrast,
    NoName,
    DefaultLink,
    DeadLink,
    SmallTarget,
    NoFocusStyle,
    LayoutShift,
    MissingAlt,
    Headings,
    SmallText,
    UnevenLines,
    LongLines,
    MissingIcon,
}

/// One finding: what is wrong, where, and how many elements it is about.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Problem {
    pub kind: Kind,
    pub text: String,
    #[serde(default = "one")]
    pub count: u32,
    /// The page of the same site that a dead link leads to.
    #[serde(default)]
    pub to: Option<String>,
}

fn one() -> u32 {
    1
}

impl Problem {
    pub(super) fn new(kind: Kind, text: impl Into<String>, count: usize) -> Self {
        Self { kind, text: text.into(), count: u32::try_from(count).unwrap_or(u32::MAX), to: None }
    }
}

/// One view, as it was seen.
#[derive(Clone, Debug)]
pub struct Seen {
    pub view: View,
    /// Where the browser ended, when it is not where it was sent (path and query).
    pub at: Option<String>,
    pub status: Option<u16>,
    pub title: String,
    /// The page's height in CSS pixels.
    pub height: u32,
    /// Why there is nothing to see. The other fields are then empty.
    pub failed: Option<String>,
    /// Worst first.
    pub problems: Vec<Problem>,
    /// What the actions did, dialogs, slow loads.
    pub notes: Vec<String>,
    pub shot: Option<Shot>,
}

impl Seen {
    pub(super) fn failed(view: &View, why: String, notes: Vec<String>) -> Self {
        Self {
            view: view.clone(),
            at: None,
            status: None,
            title: String::new(),
            height: 0,
            failed: Some(why),
            problems: Vec::new(),
            notes,
            shot: None,
        }
    }

    /// Whether the page asked for was there and shown: an error page is not.
    #[must_use]
    pub fn shown(&self) -> bool {
        self.failed.is_none() && self.shot.is_some() && self.status.is_none_or(|s| s < 400)
    }
}

/// What one call saw.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// The browser's product and version.
    pub browser: String,
    pub seen: Vec<Seen>,
    /// Views there was no time left for.
    pub left_out: usize,
    /// Other hosts the pages load from, and whether something from there failed to load.
    pub hosts: BTreeMap<String, bool>,
    /// Links of the pages that were not followed: too many, or too slow.
    pub links_left: usize,
}
