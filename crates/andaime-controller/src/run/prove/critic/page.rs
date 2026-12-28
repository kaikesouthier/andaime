//! A finished page, judged by how it looks.

use super::{CANNOT_SEE, NAMED, numbered};
use crate::run::shots;
use crate::run::shown::Tour;
use serde_json::json;
use std::fmt::Write as _;

const WIDTHS: [u32; 2] = [375, 1440];
/// What a reason begins with that is not about this page alone.
const EVERYWHERE: &str = "Everywhere:";

/// Whether both addresses open the same page, each with a thing of its own: `/orders/7` and
/// `/orders/a-first-test-order`. What such a place holds has a number in it or is several words long; one
/// of the two has the number, or they may be two texts of the site.
pub(super) fn same_page(a: &str, b: &str) -> bool {
    let number = |s: &str| s.bytes().any(|b| b.is_ascii_digit());
    let thing = |s: &str| number(s) || s.matches(['-', '_']).count() >= 2;
    let mut both = (a.split('/'), b.split('/'));
    loop {
        match (both.0.next(), both.1.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b || (thing(a) && thing(b) && (number(a) || number(b))) => {}
            _ => return false,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Page {
    pub name: String,
    /// The address it is opened at.
    pub path: String,
    /// The page it is compared with.
    pub beside: Option<String>,
    /// It is judged together with what all pages share.
    pub shared: bool,
    tour: Tour,
}

impl Page {
    /// The `n`th page of `tour`. The first of each tour stands for what all of its pages share, and the
    /// others are laid beside it.
    pub(super) fn of(tour: &Tour, n: usize) -> Option<Self> {
        let path = tour.pages.get(n)?.clone();
        let beside = tour.pages.get(usize::from(n == 0)).cloned();
        Some(Self { name: shots::page(&path), path, beside, shared: n == 0, tour: tour.clone() })
    }

    /// The same page under the name it has in `known` already, if one of those is it.
    pub(super) fn known_as<'a>(mut self, mut known: impl Iterator<Item = &'a String>) -> Self {
        if let Some(name) = known.find(|name| same_page(name, &self.name)) {
            self.name.clone_from(name);
        }
        self
    }

    pub(super) fn title(&self) -> String {
        format!("Make the page {} look finished", self.name)
    }

    pub(super) fn good(&self) -> (String, String) {
        let detail = "The critic opened it on a phone and on a desktop and would show it to a customer.";
        (format!("The page {} looks finished", self.name), detail.into())
    }

    /// The call that shows it.
    fn call(&self) -> String {
        let mut input = self.tour.how.clone();
        input.insert("pages".into(), json!([self.path]));
        input.insert("widths".into(), json!(WIDTHS));
        serde_json::Value::Object(input).to_string()
    }

    /// What the critic is asked. `skill`: what experience says about pages.
    pub(super) fn asked(&self, skill: Option<&str>) -> String {
        let (name, call) = (&self.name, self.call());
        let mut s = format!(
            "# Would you show this page to a customer?\n\nThis is no change to merge. The page `{name}` of the finished \
             product does what it has to do. You are the designer who decides whether it may be shown, and you never saw \
             it before. Your workspace is the project as it is now.\n\nCall `look` with `{call}`. Go through each picture \
             from the top to the bottom. If the page has a dark theme, look at that too, with `themes`. Read the source \
             only to find out whether something is meant.\n"
        );
        if let Some(beside) = self.beside.as_deref().filter(|b| *b != self.path) {
            let _ = write!(
                s,
                "\nThen open `{beside}` the same way, without building again, and lay the two beside each other: they are \
                 to look like one product, and what both say about the same thing has to agree.\n"
            );
        }
        let _ = write!(
            s,
            "\n## Send it back for\n\n- what has no air: boxes, fields or buttons that touch, words at an edge, a label or \
             a heading nearer to what is above it than to its own, equal things with unequal gaps\n- what looks \
             forgotten: a box that is almost empty or only a stub among full ones, a last row left half empty, a line of \
             text that explains the drawing to its maker, a part of the page that says nothing\n- what does not belong \
             together but stands together, and the other way round: a tick far from its text, an empty band between a \
             form and its result, sections with a different distance each time\n- what stands crooked: centred beside \
             left-aligned, cards or buttons of one group on different lines or in different sizes, the name of a group in \
             a menu louder than its entries or out of line with them\n- what does not read: too small, too pale, too long \
             a line, a sentence torn apart, words of another language or of the makers (\"milestone\"), numbers written \
             another way than its readers do, the same fact twice in one card, a value that does not say of what \
             (\"40 GB\")\n- what is not true or does not agree: two sizes for the same plan, an offer that another place \
             calls not available, a list that leaves out a thing the menu has\n- what is missing for somebody who has to \
             decide or to act here: a button that looks like plain text, \"create your first one\" with nothing beside it \
             that does, an error where data should be\n\nCall `verdict` with `send_back` and at most {NAMED} reasons, the \
             worst first. Each names one thing: where it is (the section and the width), what is wrong with it, and how it \
             is to be instead. Begin a reason with \"{EVERYWHERE}\" if it comes from a part that other pages have too, such \
             as the card, the field or the space between blocks: then it is mended there, once. Name only what you would \
             defend before the owner, no matter of taste. Call it with `approve` when you would show the page as it is.\n\n"
        );
        s.push_str(if self.shared {
            "This page stands for all others in what they share: judge the header, the menu, on the phone too, and the \
             footer with it.\n"
        } else {
            "Header, menu and footer are judged with another page: say nothing about them.\n"
        });
        let _ = write!(
            s,
            "\nOnly a part of the product runs here. If you do not get to see the page itself but an error, a sign-in or \
             a frame without content, send back one reason that begins with \"{CANNOT_SEE}\".\n"
        );
        if let Some(skill) = skill {
            let _ = write!(s, "\n## What experience says about pages\n\n{skill}\n");
        }
        s
    }

    /// What the builder is told.
    pub(super) fn told(&self, says: &[String]) -> String {
        let mut s = format!(
            "The page `{}` works. A designer opened it as every visitor sees it now and would not show it yet:\n",
            self.name
        );
        s.push_str(&numbered(says));
        let _ = write!(
            s,
            "\nSee it for yourself first, with `look`: `{}`. Repair each point at every width, and in the dark theme if \
             there is one, where it comes from: a box that sits too close or a field that looks wrong is mostly the \
             fault of the shared part or of the layout around it. The page itself gets no colour, distance, card or button \
             of its own. ",
            self.call()
        );
        if says.iter().any(|s| s.trim_start().starts_with(EVERYWHERE)) {
            let _ = write!(
                s,
                "What begins with \"{EVERYWHERE}\" you mend in the shared part, once, and then look at three other pages \
                 that use it. If the product has no such part yet, make it, and let these pages use it. "
            );
        }
        s.push_str(if self.shared {
            "What the pages share, such as the header, the menu and the footer, belongs to this task. "
        } else {
            "Somebody else works on what all pages share, such as the header, the menu and the footer: leave these alone. "
        });
        s.push_str(
            "Where two places contradict each other, find out in the brief and in what the product does which one is \
             true, and correct the other. Invent nothing.\n\nThen open the page again and look at the whole of it: it has \
             to be better as a whole, not only at these points. If a point is right as it is, leave it and say why in \
             your report.",
        );
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seen live: one page got three tasks at once, for it had been opened with three cases.
    #[test]
    fn one_page_with_several_things_is_one_page() {
        for (a, b) in [
            ("/cases/notice-1", "/cases/10b26b24-c5f6-481b"),
            ("/cases/notice-1", "/cases/a-case-to-look-at"),
            ("/sites/site-6cc2/deploys", "/sites/test-site-id/deploys"),
            ("/", "/"),
        ] {
            assert!(same_page(a, b) && same_page(b, a), "{a} {b}");
        }
        for (a, b) in [
            ("/servers/new", "/servers/7"),
            ("/servers/7", "/servers/7/console"),
            ("/acceptable-use", "/security-research"),
            ("/terms-of-service", "/how-to-start"),
            ("/", "/cart"),
        ] {
            assert!(!same_page(a, b) && !same_page(b, a), "{a} {b}");
        }
    }

    #[test]
    fn a_fault_of_a_shared_part_is_mended_there() {
        let page = Page::of(&Tour { how: serde_json::Map::new(), pages: vec!["/cart".into()] }, 0).unwrap();
        assert!(page.asked(None).contains("Begin a reason with \"Everywhere:\""));
        let told = |says: &[&str]| page.told(&says.iter().map(|&s| s.to_owned()).collect::<Vec<_>>());
        let one = told(&["The total stands left of its column"]);
        assert!(!one.contains("in the shared part, once"), "{one}");
        let all = told(&["The total stands left of its column", " Everywhere: the alert touches the table below it"]);
        assert!(all.contains("in the shared part, once"), "{all}");
    }
}
