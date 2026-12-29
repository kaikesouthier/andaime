//! The picture of a view: as much of the page as is asked for, as one small JPEG.

use super::{STILL_JS, View, whole};
use crate::browse::{BrowseError, Driver, num, text};
use crate::cdp::Transport;
use serde_json::{Value, json};

/// The most of a page a picture shows, in CSS pixels from the top.
pub const MAX_HEIGHT: u32 = 6000;
/// The longest side of a picture, in pixels.
const SIDE: u32 = 1600;
/// The most bytes of a picture.
const MAX_BYTES: u32 = 150 * 1024;
/// A capture of the page as one small JPEG.
pub(super) const PICTURE_JS: &str = include_str!("picture.js");

/// A picture of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shot {
    /// The JPEG, in base64.
    pub jpeg: String,
    /// The columns the page is laid out in, to be read from left to right.
    pub columns: u32,
    /// The page goes on below what is shown: at most [`MAX_HEIGHT`] is.
    pub cut: bool,
}

impl<T: Transport> Driver<'_, T> {
    /// The view's picture, and the page's height. `inside` is how far a part of the page that
    /// scrolls by itself goes on: the screen is made that much higher, so the part is seen whole.
    pub(super) async fn photograph(
        &mut self,
        view: &View,
        full: bool,
        inside: f64,
    ) -> Result<(Option<Shot>, u32), BrowseError> {
        let room = MAX_HEIGHT.saturating_sub(view.height());
        if inside > 0.0 {
            self.pretend(view, whole(inside).min(room)).await?;
            let still = self.script(STILL_JS, &[]).await;
            let _: Value = self.answer(still, "the page did not come to rest")?;
        }
        let metrics = self.page("Page.getLayoutMetrics", json!({})).await;
        let metrics: Value = self.answer(metrics, "the page's size could not be read")?;
        let at = |path: &str| metrics.pointer(path).and_then(Value::as_f64).unwrap_or_default();
        let width = at("/cssLayoutViewport/clientWidth");
        let page_height = at("/cssContentSize/height");
        let shown = at("/cssVisualViewport/clientHeight");
        let (top, height) =
            if full { (0.0, page_height.min(f64::from(MAX_HEIGHT))) } else { (at("/cssVisualViewport/pageY"), shown) };
        let real_height = whole(if inside > 0.0 { f64::from(view.height()) + inside } else { page_height });
        if width < 1.0 || height < 1.0 {
            return Ok((None, real_height));
        }
        let clip = json!({"x": 0, "y": top, "width": width, "height": height, "scale": 1});
        let capture = json!({"format": "png", "optimizeForSpeed": true, "captureBeyondViewport": true, "clip": clip});
        let capture = self.page("Page.captureScreenshot", capture).await;
        let capture: Value = self.answer(capture, "the page's picture could not be taken")?;
        let limits = json!({"width": width, "side": SIDE, "bytes": MAX_BYTES});
        let made = self.script(PICTURE_JS, &[json!(text(&capture, "data")), limits]).await;
        let made: Value = self.answer(made, "the page's picture could not be made")?;
        let jpeg = text(&made, "data").to_owned();
        let shot = (!jpeg.is_empty()).then(|| Shot {
            jpeg,
            columns: whole(num(&made, "columns")).max(1),
            cut: full && real_height > whole(height),
        });
        Ok((shot, real_height))
    }
}
