//! Documentation pages fetched as markdown.

use serde::Serialize;
use url::Url;

use crate::{Components, DocPath};

/// A documentation page, as printed by `base docs <path> --format json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Page {
    /// The page title, from its first top-level heading.
    pub title: String,
    /// The normalized page path, for example `/get-started/base`.
    pub path: String,
    /// The page's web URL.
    pub url: String,
    /// The page body as markdown, with Mintlify components flattened.
    pub markdown: String,
}

impl Page {
    /// Builds a page from the markdown served for `path`, dropping the site preamble and
    /// flattening components.
    pub fn new(path: &DocPath, url: &Url, raw: &str) -> Self {
        let markdown = Components::flatten(&Self::strip_preamble(raw));
        let title = markdown
            .lines()
            .find_map(|line| line.strip_prefix("# "))
            .map_or_else(|| path.to_string(), |title| title.trim().to_owned());
        Self { title, path: path.to_string(), url: url.to_string(), markdown }
    }

    /// Removes the YAML front matter and the site-wide notices that precede a page's title.
    ///
    /// Every markdown page on the docs site starts with agent instructions and pointers to
    /// `llms.txt`. They repeat on every page and say nothing about the page itself.
    pub fn strip_preamble(raw: &str) -> String {
        let mut body = raw;
        if let Some(rest) = body.strip_prefix("---\n")
            && let Some(end) = rest.find("\n---\n")
        {
            body = &rest[end + "\n---\n".len()..];
        }
        let lines: Vec<&str> = body.lines().collect();
        let mut markdown = match lines.iter().position(|line| line.starts_with("# ")) {
            Some(title)
                if lines[..title]
                    .iter()
                    .all(|line| line.trim().is_empty() || line.starts_with('>')) =>
            {
                lines[title..].join("\n")
            }
            _ => body.trim().to_owned(),
        };
        markdown.truncate(markdown.trim_end().len());
        markdown.push('\n');
        markdown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &str = "---\nagent:\n  method: GET\n---\n\n> ## Documentation Index\n> Fetch the index.\n\n> ## Agent Instructions\n> Read llms.txt.\n\n# Base\n\n> The blockchain for global finance.\n\nBody text.\n";

    #[test]
    fn strips_front_matter_and_site_notices() {
        let base = Url::parse("https://docs.base.org/").unwrap();
        let path = DocPath::parse("/get-started/base", &base).unwrap();
        let page = Page::new(&path, &path.page_url(&base), RAW);

        assert_eq!(page.title, "Base");
        assert_eq!(page.path, "/get-started/base");
        assert_eq!(page.url, "https://docs.base.org/get-started/base");
        assert_eq!(page.markdown, "# Base\n\n> The blockchain for global finance.\n\nBody text.\n");
    }

    #[test]
    fn keeps_content_that_is_not_a_notice() {
        assert_eq!(Page::strip_preamble("Intro.\n\n# Title\n"), "Intro.\n\n# Title\n");
        assert_eq!(Page::strip_preamble("No title here.\n\n"), "No title here.\n");
    }
}
