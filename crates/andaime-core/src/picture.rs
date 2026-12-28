//! Pictures that tools show to models: a page as a browser drew it, a chart a script made.
//!
//! A picture travels in one of two forms. A worker sends its bytes ([`Picture::data_base64`]);
//! the controller keeps the bytes in a file and from then on stores and passes only its name
//! ([`Picture::file`]). The bytes are read back just before a request goes out, so a database
//! row or a waiting request never holds them.

use serde::{Deserialize, Serialize};

/// The most bytes one picture of a tool's result may have.
pub const MAX_PICTURE_BYTES: usize = 1 << 20;
/// The most pictures one tool's result may carry.
pub const MAX_PICTURES: usize = 8;

/// One picture of a tool's result, with the line of text that says what it shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    /// What it shows, in one line: `/pricing at 375 px, light`. A model reads it next to the
    /// picture, and alone once the picture is no longer shown.
    pub label: String,
    /// `image/jpeg`, `image/png` or `image/webp`.
    pub mime: String,
    /// The bytes, base64. Empty when they are kept in a file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_base64: String,
    /// The controller's file with the bytes: `<sha256>.<jpg|png|webp>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The size of the file.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub bytes: u64,
}

// serde calls it with a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Picture {
    /// A picture with its bytes, as a tool makes it.
    #[must_use]
    pub fn new(label: impl Into<String>, mime: impl Into<String>, data_base64: impl Into<String>) -> Self {
        Self { label: label.into(), mime: mime.into(), data_base64: data_base64.into(), file: None, bytes: 0 }
    }

    /// Whether the bytes are here, so that it can be sent to a model.
    #[must_use]
    pub fn has_data(&self) -> bool {
        !self.data_base64.is_empty()
    }

    /// The line that stands for a picture whose bytes are gone.
    #[must_use]
    pub fn gone(&self) -> String {
        format!("[picture no longer kept: {}]", self.label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_kept_picture_has_a_name_and_no_bytes() {
        let sent = Picture::new("/ at 375 px", "image/jpeg", "AAAA");
        assert!(sent.has_data());
        assert_eq!(
            serde_json::to_value(&sent).unwrap(),
            json!({"label": "/ at 375 px", "mime": "image/jpeg", "data_base64": "AAAA"})
        );
        let kept = Picture { data_base64: String::new(), file: Some("ab.jpg".into()), bytes: 3, ..sent };
        assert!(!kept.has_data());
        let v = serde_json::to_value(&kept).unwrap();
        assert_eq!(v, json!({"label": "/ at 375 px", "mime": "image/jpeg", "file": "ab.jpg", "bytes": 3}));
        assert_eq!(serde_json::from_value::<Picture>(v).unwrap(), kept);
        assert_eq!(kept.gone(), "[picture no longer kept: / at 375 px]");
    }
}
