//! The image agent sandboxes run in: what it is built from, and its name.
//!
//! Controller and worker carry the same Dockerfile, so they agree on the image's name without
//! asking each other: `andaime-sandbox:<version>-<hash>`, where the hash is of the files the
//! image is built from. A changed Dockerfile is therefore a new name, which a worker sees is
//! missing and builds by itself; an image never changes under a name.

/// The image's repository: its name without the tag.
pub const IMAGE_NAME: &str = "andaime-sandbox";
/// The image sandboxes run in, unless the controller's `[sandbox] image` names another.
pub const DEFAULT_IMAGE: &str =
    concat!("andaime-sandbox:", env!("CARGO_PKG_VERSION"), "-", env!("ANDAIME_SANDBOX_HASH"));
/// What [`DEFAULT_IMAGE`] is built from: the files of its build context by name.
pub const IMAGE_FILES: [(&str, &str); 2] = [
    ("Dockerfile", include_str!("../../../deploy/sandbox/Dockerfile")),
    ("chromium-policy.json", include_str!("../../../deploy/sandbox/chromium-policy.json")),
];
/// The length of the hash at the end of an image's name.
const HASH_LEN: usize = 12;

/// The version of Andaime the sandbox image `image` belongs to: `0.1.0` for
/// `andaime-sandbox:0.1.0-0123456789ab`, and for `andaime-sandbox:0.1.0`, as workers named it
/// before the name carried a hash. `None` for an image that is not Andaime's.
#[must_use]
pub fn sandbox_image_version(image: &str) -> Option<&str> {
    let tag = image.strip_prefix(IMAGE_NAME)?.strip_prefix(':')?;
    let version = match tag.rsplit_once('-') {
        Some((version, hash)) if is_hash(hash) => version,
        _ => tag,
    };
    (!version.is_empty()).then_some(version)
}

/// What the sandbox image `image` is built from: the hash at the end of its name. Images with the same one differ only
/// in the version they were built for.
#[must_use]
pub fn sandbox_image_recipe(image: &str) -> Option<&str> {
    let (_, hash) = image.strip_prefix(IMAGE_NAME)?.strip_prefix(':')?.rsplit_once('-')?;
    is_hash(hash).then_some(hash)
}

fn is_hash(s: &str) -> bool {
    s.len() == HASH_LEN && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_is_named_by_version_and_content() {
        let tag = DEFAULT_IMAGE.strip_prefix("andaime-sandbox:").unwrap();
        let (version, hash) = tag.rsplit_once('-').unwrap();
        assert_eq!(version, env!("CARGO_PKG_VERSION"));
        assert!(is_hash(hash), "{hash}");
        assert_eq!(sandbox_image_version(DEFAULT_IMAGE), Some(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn the_version_of_an_image_is_read_from_both_kinds_of_name() {
        assert_eq!(sandbox_image_version("andaime-sandbox:0.1.0"), Some("0.1.0"));
        assert_eq!(sandbox_image_version("andaime-sandbox:0.1.0-0123456789ab"), Some("0.1.0"));
        assert_eq!(sandbox_image_version("andaime-sandbox:0.2.0-rc.1-0123456789ab"), Some("0.2.0-rc.1"));
        assert_eq!(sandbox_image_version("andaime-sandbox:0.2.0-rc.1"), Some("0.2.0-rc.1"));
        for other in ["andaime-sandbox", "andaime-sandbox:", "debian:13", "x/andaime-sandbox:1", "andaime-sandboxes:1"]
        {
            assert_eq!(sandbox_image_version(other), None, "{other}");
        }
    }

    #[test]
    fn two_versions_of_the_same_image_have_the_same_recipe() {
        let recipe = sandbox_image_recipe;
        assert_eq!(recipe("andaime-sandbox:0.1.0-0123456789ab"), recipe("andaime-sandbox:0.2.0-rc.1-0123456789ab"));
        assert_eq!(recipe("andaime-sandbox:0.1.0-0123456789ab"), Some("0123456789ab"));
        for other in ["andaime-sandbox:0.1.0", "andaime-sandbox:0.1.0-0123456789ab-unchecked", "mine:1-0123456789ab"] {
            assert_eq!(recipe(other), None, "{other}");
        }
    }

    #[test]
    fn the_embedded_files_are_the_ones_the_script_hashes() {
        let script = include_str!("../../../deploy/build-sandbox-image.sh");
        let names: Vec<&str> = IMAGE_FILES.iter().map(|(name, _)| *name).collect();
        assert!(
            script.contains(&format!("cat {}", names.join(" "))),
            "the script hashes the same files in the same order"
        );
        assert!(IMAGE_FILES[0].1.contains("FROM debian:"));
        assert!(IMAGE_FILES.iter().all(|(_, text)| !text.contains('\r')), "line endings would change the hash");
    }
}
