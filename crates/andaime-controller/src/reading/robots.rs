//! `robots.txt` (RFC 9309, with the `Crawl-delay` many sites add): what a site asks of robots.

use std::time::Duration;

/// The most of a `robots.txt` that is read, in bytes.
pub(super) const MOST: usize = 500 * 1024;
/// A site that asks for more than this between two requests gets this.
const MAX_DELAY_SECS: f64 = 3600.0;

/// What one robot is asked to keep to.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Rules {
    /// Whether it allows, and the pattern of the paths it is about.
    rules: Vec<(bool, String)>,
    pub(super) delay: Option<Duration>,
}

impl Rules {
    /// What `text` asks of `robot`: the groups that name it, or else those for all robots.
    pub(super) fn parse(text: &str, robot: &str) -> Self {
        let (mut own, mut all) = (None::<Self>, None::<Self>);
        // Whether the group that is read names the robot, and whether it is for all.
        let (mut names_it, mut for_all) = (false, false);
        // A name after a rule begins the next group.
        let mut ruled = false;
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.split('#').next().unwrap_or_default();
            let Some((field, value)) = line.split_once(':') else { continue };
            let (field, value) = (field.trim().to_ascii_lowercase(), value.trim());
            if field == "user-agent" {
                if ruled {
                    (names_it, for_all, ruled) = (false, false, false);
                }
                let named = value.split(['/', ' ']).next().unwrap_or_default();
                names_it |= named.eq_ignore_ascii_case(robot);
                for_all |= named == "*";
                if names_it {
                    own.get_or_insert_default();
                }
                if for_all {
                    all.get_or_insert_default();
                }
                continue;
            }
            let groups = [own.as_mut().filter(|_| names_it), all.as_mut().filter(|_| for_all)];
            match field.as_str() {
                "allow" | "disallow" => {
                    ruled = true;
                    if value.is_empty() {
                        continue;
                    }
                    for group in groups.into_iter().flatten() {
                        group.rules.push((field == "allow", as_sent(value)));
                    }
                }
                "crawl-delay" => {
                    ruled = true;
                    let secs = value.parse::<f64>().ok().filter(|s| s.is_finite() && *s > 0.0);
                    let Some(delay) = secs.map(|s| Duration::from_secs_f64(s.min(MAX_DELAY_SECS))) else { continue };
                    for group in groups.into_iter().flatten() {
                        group.delay = group.delay.max(Some(delay));
                    }
                }
                _ => {}
            }
        }
        own.or(all).unwrap_or_default()
    }

    /// Whether the robot may read `path`, with its query. The longest pattern that fits counts; of
    /// two as long, the one that allows.
    pub(super) fn allow(&self, path: &str) -> bool {
        let fits = self.rules.iter().filter(|(_, pattern)| fits(pattern, path));
        fits.max_by_key(|(allows, pattern)| (pattern.len(), *allows)).is_none_or(|(allows, _)| *allows)
    }
}

/// A pattern as paths are sent: what is not ASCII in it is encoded.
fn as_sent(pattern: &str) -> String {
    use std::fmt::Write as _;
    let mut sent = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        if c.is_ascii() {
            sent.push(c);
            continue;
        }
        for b in c.to_string().bytes() {
            let _ = write!(sent, "%{b:02X}");
        }
    }
    sent
}

/// Whether `path` begins as `pattern` says: `*` stands for anything, `$` at its end for the end of the path.
fn fits(pattern: &str, path: &str) -> bool {
    let (pattern, whole) = match pattern.strip_suffix('$') {
        Some(rest) => (rest, true),
        None => (pattern, false),
    };
    let mut parts = pattern.split('*');
    let Some(mut rest) = path.strip_prefix(parts.next().unwrap_or_default()) else { return false };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return !whole || rest.is_empty();
    }
    while let Some(part) = parts.next() {
        if whole && parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.split_once(part) {
            Some((_, after)) => rest = after,
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: &str = "\u{feff}# hello\nUser-agent: *\nDisallow: /private/\nAllow: /private/open\nCrawl-delay: 3\n\n\
                        User-Agent: OtherBot\nUser-agent: TableBot/2.0\nDisallow: /*/raw/ # not these\nDisallow: /*.zip$\n\
                        Disallow:\nSitemap: https://example.org/map.xml\nCrawl-delay: 0.5\n";

    #[test]
    fn its_own_group_counts_and_not_that_for_all() {
        let own = Rules::parse(SITE, "tablebot");
        assert_eq!(own.delay, Some(Duration::from_millis(500)));
        assert!(own.allow("/private/x") && own.allow("/a/b"));
        assert!(!own.allow("/a/b/raw/c") && !own.allow("/x.zip") && own.allow("/x.zip?y"));

        let all = Rules::parse(SITE, "Somebody");
        assert_eq!(all.delay, Some(Duration::from_secs(3)));
        assert!(!all.allow("/private/x") && all.allow("/private/open/x") && all.allow("/a/raw/b"));
    }

    #[test]
    fn groups_end_where_the_next_name_comes_after_a_rule() {
        let text = "User-agent: a\nCrawl-delay: 9\nUser-agent: b\nDisallow: /\nUser-agent: a\nDisallow: /x";
        let a = Rules::parse(text, "a");
        assert_eq!(a.delay, Some(Duration::from_secs(9)));
        assert!(a.allow("/") && !a.allow("/x/y"), "both of its groups count");
        assert!(!Rules::parse(text, "b").allow("/"));
        assert_eq!(Rules::parse(text, "c"), Rules::default());
    }

    #[test]
    fn a_file_that_is_none_asks_nothing() {
        for text in ["", "<!doctype html><p>Not found: sorry</p>", "Disallow: /", "User-agent: *\nDisallow:"] {
            let rules = Rules::parse(text, "a");
            assert!(rules.allow("/anything") && rules.delay.is_none(), "{text}");
        }
        let odd = Rules::parse("User-agent: *\nCrawl-delay: soon\nCrawl-delay: -4\nCrawl-delay: 1e9", "a");
        assert_eq!(odd.delay, Some(Duration::from_secs(3600)));
    }

    #[test]
    fn patterns_fit_as_the_standard_says() {
        for (pattern, path, yes) in [
            ("/", "/a", true),
            ("/fish", "/fish.html", true),
            ("/fish", "/Fish", false),
            ("/fish*", "/fishheads?x=1", true),
            ("/*.php", "/a/b.php?x", true),
            ("/*.php$", "/a/b.php?x", false),
            ("/*.php$", "/a.php/b.php", true),
            ("/a*b*c", "/a1b2c3", true),
            ("/a*b*c", "/a1c2b3", false),
            ("/a$", "/a", true),
            ("/a$", "/ab", false),
            ("/*", "/", true),
        ] {
            assert_eq!(fits(pattern, path), yes, "{pattern} on {path}");
        }
        let rules = Rules::parse("User-agent: *\nDisallow: /über\nDisallow: /p\nAllow: /p\n", "a");
        assert!(!rules.allow("/%C3%BCber/uns") && rules.allow("/page"), "of two as long the one that allows counts");
    }
}
