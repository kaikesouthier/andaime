//! The widths between a phone and a desktop: what the bars at the top lose there.

use super::View;
use super::report::{Kind, Problem};
use crate::browse::{BrowseError, Driver};
use crate::cdp::Transport;
use serde::Deserialize;

/// What the bars at the top offer at the width of now.
const BETWEEN_JS: &str = include_str!("between.js");
/// The widths a page is also tried at, between a phone and a desktop: a small laptop or a tablet on
/// its side, and a tablet held upright. Most pages change their header somewhere there, and nobody looks.
const BETWEEN: [u32; 2] = [1024, 800];
/// The views that are tried so: those wider than every width between.
pub(super) const WIDE_FROM: u32 = 1200;

/// What [`BETWEEN_JS`] tells.
#[derive(Default, Deserialize)]
struct Bars {
    /// How far the page scrolls sideways, in pixels.
    #[serde(default)]
    past: u32,
    /// The names of the links and buttons in the bars at the top.
    #[serde(default)]
    shown: Vec<String>,
    /// Those of them that lie over one another, by two.
    #[serde(default)]
    crossed: Vec<(String, String)>,
}

impl<T: Transport> Driver<'_, T> {
    /// Makes the window of a wide view narrower, and names what is lost there.
    pub(super) async fn between(&mut self, view: &View, problems: &mut Vec<Problem>) -> Result<(), BrowseError> {
        let bars = self.script(BETWEEN_JS, &[]).await;
        let Ok(bars) = self.lost(bars)? else { return Ok(()) };
        let whole: Bars = serde_json::from_value(bars).unwrap_or_default();
        let mut lost: Vec<(Vec<String>, Vec<u32>)> = Vec::new();
        let mut crossed: Option<(String, u32)> = None;
        for width in BETWEEN {
            self.pretend(&View { width, ..view.clone() }, 0).await?;
            let bars = self.script(BETWEEN_JS, &[]).await;
            let Ok(bars) = self.lost(bars)? else { break };
            let now: Bars = serde_json::from_value(bars).unwrap_or_default();
            if now.past > 1 && whole.past == 0 {
                let text =
                    format!("in a window {width} px wide the page scrolls sideways, {} px past its edge", now.past);
                problems.push(Problem::new(Kind::SidewaysScroll, text, 1));
            }
            if let Some((one, other)) = now.crossed.first().filter(|_| whole.crossed.is_empty() && crossed.is_none()) {
                crossed = Some((format!("\"{one}\" and \"{other}\""), width));
            }
            // A button that came instead opens a menu with the rest.
            let gone: Vec<String> = whole.shown.iter().filter(|name| !now.shown.contains(name)).cloned().collect();
            if gone.is_empty() || now.shown.iter().any(|name| !whole.shown.contains(name)) {
                continue;
            }
            match lost.iter_mut().find(|(names, _)| *names == gone) {
                Some((_, widths)) => widths.push(width),
                None => lost.push((gone, vec![width])),
            }
        }
        self.pretend(view, 0).await?;
        if let Some((names, width)) = crossed {
            let text = format!(
                "in a window {width} px wide {names} in the bar at the top lie over one another: it has more in one row \
                 than fits. Make room there: fewer entries, or the short menu up to a wider screen"
            );
            problems.push(Problem::new(Kind::Overlap, text, 1));
        }
        for (names, widths) in lost {
            let widths: Vec<String> = widths.iter().map(ToString::to_string).collect();
            let few: Vec<String> = names.iter().take(4).map(|name| format!("\"{name}\"")).collect();
            let more = if names.len() > 4 { format!(" and {} more", names.len() - 4) } else { String::new() };
            let text = format!(
                "in a window {} px wide the bar at the top no longer offers {}{more}, which it does at {} px, and no menu \
                 button comes instead: nobody with such a screen finds them there",
                widths.join(" or "),
                few.join(", "),
                view.width
            );
            problems.push(Problem::new(Kind::LostActions, text, names.len()));
        }
        Ok(())
    }
}
