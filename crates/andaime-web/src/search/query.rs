//! One search as it was asked for: its words, its site, its language and how many results.

use super::{DEFAULT_RESULTS, MAX_QUERY, MAX_RESULTS};
use crate::render::collapse;

/// One search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub max_results: usize,
    /// Only results from this site (`docs.example.org`).
    pub site: Option<String>,
    /// A language for the results (`en`, `pt-BR`).
    pub lang: Option<String>,
}

impl Query {
    /// A checked query.
    ///
    /// # Errors
    /// The message for the model: an empty query, a site that is not a host name, a language
    /// that is not a language tag.
    pub fn new(text: &str, max_results: Option<usize>, site: Option<&str>, lang: Option<&str>) -> Result<Self, String> {
        let text = collapse(text);
        if text.is_empty() {
            return Err("the query is empty".to_owned());
        }
        let text: String = text.chars().take(MAX_QUERY).collect();
        let max_results = max_results.unwrap_or(DEFAULT_RESULTS).clamp(1, MAX_RESULTS);
        let site = match site.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => {
                let s = s.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
                let s = s.to_ascii_lowercase();
                let ok = s.len() <= 253
                    && s.contains('.')
                    && s.split('.').all(|l| {
                        !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    });
                if !ok {
                    return Err(format!("`{s}` is not a site's host name (such as docs.example.org)"));
                }
                Some(s)
            }
        };
        let lang = match lang.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(l) => {
                let mut parts = l.split(['-', '_']);
                let base = parts.next().unwrap_or_default();
                let region = parts.next();
                let ok = (2..=3).contains(&base.len())
                    && base.bytes().all(|b| b.is_ascii_alphabetic())
                    && region
                        .is_none_or(|r| (2..=3).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphanumeric()))
                    && parts.next().is_none();
                if !ok {
                    return Err(format!("`{l}` is not a language tag (such as en or pt-BR)"));
                }
                Some(match region {
                    Some(r) => format!("{}-{}", base.to_ascii_lowercase(), r.to_ascii_uppercase()),
                    None => base.to_ascii_lowercase(),
                })
            }
        };
        Ok(Self { text, max_results, site, lang })
    }

    /// The query with `site:` added, for engines that take it in the query.
    #[must_use]
    pub fn with_site(&self) -> String {
        match &self.site {
            Some(site) => format!("{} site:{site}", self.text),
            None => self.text.clone(),
        }
    }

    /// The language's first part (`pt` of `pt-BR`).
    #[must_use]
    pub fn language(&self) -> Option<&str> {
        self.lang.as_deref().and_then(|l| l.split('-').next())
    }
}
