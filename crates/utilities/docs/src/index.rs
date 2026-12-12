//! The docs site outline, parsed from `llms.txt`.

use std::collections::HashMap;

use serde::Serialize;
use url::Url;

use crate::DocPath;

/// The docs site outline, as printed by `base docs --format json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DocsIndex {
    /// Top-level sections in site order.
    pub sections: Vec<IndexSection>,
}

/// A section of the docs site and the number of pages it links.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IndexSection {
    /// The section title.
    pub title: String,
    /// Pages in this section, including its subsections.
    pub pages: usize,
    /// Subsections in site order; empty for subsections themselves.
    pub subsections: Vec<Self>,
}

impl IndexSection {
    fn new(title: &str) -> Self {
        Self { title: title.trim().to_owned(), pages: 0, subsections: Vec::new() }
    }
}

impl DocsIndex {
    /// Parses `llms.txt`: `##` lines open sections, `###` lines open subsections, and
    /// `- [Title](url)` lines are pages. Deeper headings count toward their subsection.
    pub fn parse(llms_txt: &str) -> Self {
        let mut index = Self::default();
        for line in llms_txt.lines() {
            if let Some(title) = line.strip_prefix("## ") {
                index.sections.push(IndexSection::new(title));
            } else if let Some(title) = line.strip_prefix("### ") {
                if let Some(section) = index.sections.last_mut() {
                    section.subsections.push(IndexSection::new(title));
                }
            } else if line.starts_with("- [")
                && let Some(section) = index.sections.last_mut()
            {
                section.pages += 1;
                if let Some(subsection) = section.subsections.last_mut() {
                    subsection.pages += 1;
                }
            }
        }
        index.sections.retain(|section| section.pages > 0);
        index
    }

    /// Formats the outline as a markdown list of sections and their subsections.
    pub fn to_markdown(&self) -> String {
        let mut markdown = String::from("## Sections\n\n");
        for section in &self.sections {
            let unit = if section.pages == 1 { "page" } else { "pages" };
            markdown.push_str(&format!("- **{}** ({} {unit})", section.title, section.pages));
            let subsections: Vec<&str> =
                section.subsections.iter().map(|subsection| subsection.title.as_str()).collect();
            if !subsections.is_empty() {
                markdown.push_str(&format!(": {}", subsections.join(", ")));
            }
            markdown.push('\n');
        }
        markdown
    }
}

/// Page titles by path, parsed from the page links in `llms.txt`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageTitles(HashMap<String, String>);

impl PageTitles {
    /// Parses `- [Title](url)` lines, keyed by the normalized page path. Links that are
    /// not on `base`'s site are skipped.
    pub fn parse(llms_txt: &str, base: &Url) -> Self {
        let titles = llms_txt
            .lines()
            .filter_map(|line| {
                let (title, rest) = line.strip_prefix("- [")?.split_once("](")?;
                let (url, _) = rest.split_once(')')?;
                let path = DocPath::parse(url, base).ok()?;
                Some((path.to_string(), title.trim().to_owned()))
            })
            .filter(|(_, title)| !title.is_empty())
            .collect();
        Self(titles)
    }

    /// Returns the title of the page at `path`, such as `/get-started/base`.
    pub fn get(&self, path: &str) -> Option<&str> {
        self.0.get(path).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LLMS_TXT: &str = "# Base Documentation\n\n> Summary.\n\n## Home\n\n- [Base](https://docs.base.org/index): Start.\n\n## Get Started\n\n### Quickstart\n\n- [Base](https://docs.base.org/get-started/base): Intro.\n- [Connect](https://docs.base.org/get-started/connect-to-base): RPC.\n\n### Solutions\n\n#### Payments\n\n- [Accept Payments](https://docs.base.org/get-started/accept-payments): Pay.\n\n## Empty\n";

    #[test]
    fn counts_pages_per_section() {
        let index = DocsIndex::parse(LLMS_TXT);

        assert_eq!(
            index.sections,
            vec![
                IndexSection { title: "Home".to_owned(), pages: 1, subsections: Vec::new() },
                IndexSection {
                    title: "Get Started".to_owned(),
                    pages: 3,
                    subsections: vec![
                        IndexSection {
                            title: "Quickstart".to_owned(),
                            pages: 2,
                            subsections: Vec::new()
                        },
                        IndexSection {
                            title: "Solutions".to_owned(),
                            pages: 1,
                            subsections: Vec::new()
                        },
                    ],
                },
            ]
        );
        assert_eq!(
            index.to_markdown(),
            "## Sections\n\n- **Home** (1 page)\n- **Get Started** (3 pages): Quickstart, Solutions\n"
        );
    }

    #[test]
    fn maps_page_paths_to_titles() {
        let base = Url::parse("https://docs.base.org/").unwrap();
        let titles = PageTitles::parse(LLMS_TXT, &base);

        assert_eq!(titles.get("/"), Some("Base"));
        assert_eq!(titles.get("/get-started/connect-to-base"), Some("Connect"));
        assert_eq!(titles.get("/get-started/accept-payments"), Some("Accept Payments"));
        assert_eq!(titles.get("/missing"), None);
        assert_eq!(
            PageTitles::parse("- [Off site](https://example.com/x)\n", &base).get("/x"),
            None
        );
    }
}
