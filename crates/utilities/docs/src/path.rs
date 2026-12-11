//! Normalized docs page paths.

use std::fmt;

use url::Url;

use crate::DocsError;

/// A docs page path such as `/get-started/base`, normalized from a path or docs URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocPath(String);

impl DocPath {
    /// Parses a page path, a `.md` path, or a full docs URL on `base`'s host.
    ///
    /// Fragments and query strings are dropped, and `/` or `/index` select the home page.
    pub fn parse(input: &str, base: &Url) -> Result<Self, DocsError> {
        let invalid = |reason| DocsError::InvalidPath { input: input.to_owned(), reason };
        let trimmed = input.trim();
        let host = base.host_str().unwrap_or_default();
        let raw = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let url = Url::parse(trimmed).map_err(|_| invalid("not a valid URL"))?;
            if url.host_str() != Some(host) {
                return Err(invalid("URL is not on the docs site"));
            }
            url.path().to_owned()
        } else {
            trimmed.strip_prefix(host).unwrap_or(trimmed).to_owned()
        };
        let raw = raw.split(['#', '?']).next().unwrap_or_default();
        let raw = raw.strip_suffix(".mdx").or_else(|| raw.strip_suffix(".md")).unwrap_or(raw);
        let segments: Vec<&str> = raw.split('/').filter(|segment| !segment.is_empty()).collect();
        if segments.iter().any(|segment| matches!(*segment, "." | "..")) {
            return Err(invalid("relative path segments are not allowed"));
        }
        if segments.is_empty() || segments == ["index"] {
            return Ok(Self("/".to_owned()));
        }
        Ok(Self(format!("/{}", segments.join("/"))))
    }

    /// Returns the normalized path, always starting with `/`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the page's web URL.
    pub fn page_url(&self, base: &Url) -> Url {
        base.join(self.0.trim_start_matches('/')).unwrap_or_else(|_| base.clone())
    }

    /// Returns the URL that serves the page as markdown.
    pub fn markdown_url(&self, base: &Url) -> Url {
        let file = if self.0 == "/" {
            "index.md".to_owned()
        } else {
            format!("{}.md", self.0.trim_start_matches('/'))
        };
        base.join(&file).unwrap_or_else(|_| base.clone())
    }
}

impl fmt::Display for DocPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn base() -> Url {
        Url::parse("https://docs.base.org/").unwrap()
    }

    #[rstest]
    #[case("/get-started/base", "/get-started/base")]
    #[case("get-started/base", "/get-started/base")]
    #[case("get-started/base/", "/get-started/base")]
    #[case("/get-started/base.md", "/get-started/base")]
    #[case("/get-started/base.mdx", "/get-started/base")]
    #[case("https://docs.base.org/get-started/base#fees", "/get-started/base")]
    #[case("https://docs.base.org/get-started/base.md", "/get-started/base")]
    #[case("docs.base.org/get-started/base", "/get-started/base")]
    #[case("/", "/")]
    #[case("/index", "/")]
    #[case("", "/")]
    fn normalizes_paths(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(DocPath::parse(input, &base()).unwrap().as_str(), expected);
    }

    #[rstest]
    #[case("https://example.com/get-started/base")]
    #[case("/get-started/../secrets")]
    fn rejects_non_docs_paths(#[case] input: &str) {
        assert!(matches!(DocPath::parse(input, &base()), Err(DocsError::InvalidPath { .. })));
    }

    #[test]
    fn builds_page_and_markdown_urls() {
        let path = DocPath::parse("/get-started/base", &base()).unwrap();
        assert_eq!(path.page_url(&base()).as_str(), "https://docs.base.org/get-started/base");
        assert_eq!(
            path.markdown_url(&base()).as_str(),
            "https://docs.base.org/get-started/base.md"
        );

        let home = DocPath::parse("/", &base()).unwrap();
        assert_eq!(home.markdown_url(&base()).as_str(), "https://docs.base.org/index.md");
    }
}
