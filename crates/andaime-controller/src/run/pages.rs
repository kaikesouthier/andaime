//! Which changes show on a page. Someone has to look at such a change before it is finished and
//! again before it merges: a page that nobody has seen is not done, whatever its tests say.
//!
//! What counts is decided by file name: style sheets, templates and components of the usual web
//! stacks, and whatever else `[project.pages]` names (a project whose pages come out of plain
//! source files says so there). Tests and fixtures never count.

use andaime_core::glob::escape_names;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// The files that show on a page in most projects.
const USUAL: [&str; 4] = [
    "**/*.{css,scss,sass,less,styl,pcss}",
    "**/*.{html,htm,xhtml,tsx,jsx,vue,svelte,astro,mdx}",
    "**/*.{j2,jinja,jinja2,njk,hbs,handlebars,mustache,ejs,erb,haml,slim,pug,twig,liquid,tera,heex,templ,cshtml,razor}",
    "**/*.blade.php",
];
/// Files with those names that show on no page of the product.
const NEVER: [&str; 3] = [
    "**/{test,tests,__tests__,spec,specs,fixtures,testdata,__snapshots__,node_modules,vendor,third_party}/**",
    "**/*.{test,tests,spec,stories}.*",
    "**/{test_*,*_test}.*",
];
/// The most page files a message names.
const NAMED: usize = 6;

/// The project's page files, from `[project.pages]`.
#[derive(Clone, Debug)]
pub struct Pages {
    look: bool,
    patterns: Vec<String>,
    shown: GlobSet,
    never: GlobSet,
}

impl Default for Pages {
    fn default() -> Self {
        let none = Self { look: false, patterns: Vec::new(), shown: GlobSet::empty(), never: GlobSet::empty() };
        Self::new(true, &[], &[]).unwrap_or(none)
    }
}

impl Pages {
    /// `also` are more files that show on a page, `ignore` files that do not after all. With
    /// `look` off nobody has to look at anything.
    ///
    /// # Errors
    /// A pattern is not a glob: names it.
    pub fn new(look: bool, also: &[String], ignore: &[String]) -> Result<Self, String> {
        Ok(Self {
            look,
            patterns: USUAL.into_iter().chain(also.iter().map(String::as_str)).map(str::to_owned).collect(),
            shown: globs(USUAL.into_iter().chain(also.iter().map(String::as_str)))?,
            never: globs(NEVER.into_iter().chain(ignore.iter().map(String::as_str)))?,
        })
    }

    /// Whether somebody has to look at the project's pages at all.
    #[must_use]
    pub fn watched(&self) -> bool {
        self.look
    }

    /// The patterns of the files that show on a page.
    #[must_use]
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Whether the file `path`, relative to the repository, shows on a page someone has to see.
    #[must_use]
    pub fn shows(&self, path: &str) -> bool {
        self.look && self.shown.is_match(path) && !self.never.is_match(path)
    }

    /// The files of `changed` that show on a page.
    #[must_use]
    pub fn of<'a>(&self, changed: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        changed.into_iter().filter(|p| self.shows(p)).map(str::to_owned).collect()
    }
}

/// The set of file patterns `patterns`.
///
/// # Errors
/// A pattern is not a glob: names it.
pub(crate) fn globs<'a>(patterns: impl Iterator<Item = &'a str>) -> Result<GlobSet, String> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(&escape_names(pattern.trim()))
            .literal_separator(true)
            .build()
            .map_err(|e| format!("`{pattern}` is not a file pattern: {e}"))?;
        set.add(glob);
    }
    set.build().map_err(|e| e.to_string())
}

/// `files` for a sentence: the first few and how many more there are.
#[must_use]
pub fn named(files: &[String]) -> String {
    let shown = files.iter().take(NAMED).map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ");
    match files.len().saturating_sub(NAMED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_templates_and_components_show_on_a_page_and_their_tests_do_not() {
        let pages = Pages::default();
        for shown in [
            "site/app/static/chrome.css",
            "index.html",
            "panel/app/servers/[id]/page.tsx",
            "src/App.vue",
            "templates/home.html.j2",
            "resources/views/home.blade.php",
        ] {
            assert!(pages.shows(shown), "{shown}");
        }
        for not in [
            "src/main.rs",
            "docs/pricing.md",
            "panel/src/button.test.tsx",
            "tests/fixtures/page.html",
            "node_modules/x/a.css",
            "e2e/test_home.html",
        ] {
            assert!(!pages.shows(not), "{not}");
        }
    }

    #[test]
    fn a_project_names_more_page_files_or_fewer_or_turns_it_off() {
        let also = ["site/content/**".to_owned(), "site/app/*.py".to_owned()];
        let pages = Pages::new(true, &also, &["emails/**".to_owned()]).unwrap();
        assert!(pages.shows("site/content/en/home.md") && pages.shows("site/app/render.py"));
        assert!(!pages.shows("site/app/deep/render.py") && !pages.shows("emails/welcome.html"));
        let changed = ["a.css", "b.rs", "site/content/x.json"];
        assert_eq!(pages.of(changed), ["a.css", "site/content/x.json"]);
        assert!(Pages::new(false, &also, &[]).unwrap().of(changed).is_empty());
        assert!(Pages::new(true, &["a[".to_owned()], &[]).unwrap_err().contains("`a[`"));
    }

    #[test]
    fn a_long_list_of_files_is_cut_in_a_sentence() {
        let files: Vec<String> = (0..8).map(|i| format!("{i}.css")).collect();
        assert_eq!(named(&files[..2]), "`0.css`, `1.css`");
        assert!(named(&files).ends_with("`5.css` and 2 more"));
    }
}
