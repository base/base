//! Search results from the docs MCP server.

use pulldown_cmark::{CowStr, Event, Options, Parser};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::DocPath;

/// One search result, as printed by `base docs search --format json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    /// The matching section or page title.
    pub title: String,
    /// The page path to pass to `base docs <path>`.
    pub path: String,
    /// The web URL of the matching section, including its anchor.
    pub url: String,
    /// The first sentence of matching prose, or empty when the match has none.
    pub snippet: String,
}

impl SearchHit {
    /// Maximum snippet length in characters before it is cut at a word boundary.
    pub const SNIPPET_CHARS: usize = 180;
    /// Fewest words a line needs to be used as a snippet.
    pub const SNIPPET_MIN_WORDS: usize = 4;

    /// Parses one MCP search result: `Title:`, `Link:`, and `Page:` lines then `Content:`.
    pub fn from_mcp_text(text: &str, base: &Url) -> Option<Self> {
        let (mut title, mut link, mut page) = (None, None, None);
        let mut content = String::new();
        let mut lines = text.lines();
        for line in lines.by_ref() {
            if let Some(value) = line.strip_prefix("Title: ") {
                title = Some(value.trim());
            } else if let Some(value) = line.strip_prefix("Link: ") {
                link = Some(value.trim());
            } else if let Some(value) = line.strip_prefix("Page: ") {
                page = Some(value.trim());
            } else if let Some(value) = line.strip_prefix("Content: ") {
                content.push_str(value);
                content.push('\n');
                break;
            }
        }
        for line in lines {
            content.push_str(line);
            content.push('\n');
        }
        let url = link?;
        let path = DocPath::parse(page.unwrap_or(url), base).ok()?;
        Some(Self {
            title: title.filter(|title| !title.is_empty())?.to_owned(),
            path: path.to_string(),
            url: url.to_owned(),
            snippet: Self::snippet(&content),
        })
    }

    /// Returns the first prose paragraph of `content` as plain text, truncated.
    pub fn snippet(content: &str) -> String {
        let mut in_code = false;
        for line in content.lines() {
            let line = line.trim();
            if line.starts_with("```") {
                in_code = !in_code;
                continue;
            }
            let skipped = ['#', '|', '<', '!', '>'].iter().any(|prefix| line.starts_with(*prefix));
            if in_code || line.is_empty() || skipped {
                continue;
            }
            // The content is a fragment, so reference links have no definitions; keep their text.
            let keep_text = |_| Some((CowStr::Borrowed(""), CowStr::Borrowed("")));
            let text: String =
                Parser::new_with_broken_link_callback(line, Options::empty(), Some(keep_text))
                    .filter_map(|event| match event {
                        Event::Text(text) | Event::Code(text) => Some(text.into_string()),
                        _ => None,
                    })
                    .collect();
            let words: Vec<&str> = text.split_whitespace().collect();
            // Shorter lines are tag rows (`EIP · Execution`) or math delimiters, and a backslash
            // left after markdown unescaping starts a LaTeX command; neither is prose.
            let latex = text
                .split('\\')
                .skip(1)
                .any(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()));
            if words.len() >= Self::SNIPPET_MIN_WORDS && !latex {
                let text = words.join(" ");
                return Self::truncate(&text);
            }
        }
        String::new()
    }

    fn truncate(text: &str) -> String {
        if text.chars().count() <= Self::SNIPPET_CHARS {
            return text.to_owned();
        }
        let cut: String = text.chars().take(Self::SNIPPET_CHARS).collect();
        let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
        format!("{}…", cut.trim_end_matches([',', ';', ':', '.']))
    }
}

/// Search results for a query, as printed by `base docs search --format json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchResults {
    /// The query as searched.
    pub query: String,
    /// Results in ranked order, best match first.
    pub results: Vec<SearchHit>,
}

impl SearchResults {
    /// Parses a JSON-RPC `tools/call` response, sent either as JSON or as server-sent events.
    pub fn from_mcp_body(query: &str, body: &str, base: &Url) -> Result<Self, String> {
        let payload = if body.trim_start().starts_with('{') {
            body.to_owned()
        } else {
            let mut data = String::new();
            for line in body.lines() {
                if let Some(chunk) = line.strip_prefix("data:") {
                    data.push_str(chunk.trim_start());
                    data.push('\n');
                } else if line.is_empty() && !data.is_empty() {
                    break;
                }
            }
            data
        };
        let response: Value = serde_json::from_str(&payload)
            .map_err(|error| format!("invalid JSON-RPC body: {error}"))?;
        if let Some(error) = response.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
            return Err(format!("search failed: {message}"));
        }
        let result = response.get("result").ok_or("JSON-RPC response has no result")?;
        let texts = result
            .get("content")
            .and_then(Value::as_array)
            .ok_or("search result has no content")?
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str));
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(format!("search failed: {}", texts.collect::<Vec<_>>().join(" ")));
        }
        let mut results: Vec<SearchHit> = Vec::new();
        for hit in texts.filter_map(|text| SearchHit::from_mcp_text(text, base)) {
            if !results.iter().any(|seen| seen.url == hit.url) {
                results.push(hit);
            }
        }
        Ok(Self { query: query.to_owned(), results })
    }

    /// Formats the results as markdown, with the command that reads each page.
    pub fn to_markdown(&self) -> String {
        let mut markdown = format!("# Search results for \"{}\"\n\n", Self::escape(&self.query));
        if self.results.is_empty() {
            markdown.push_str("No results. Try fewer or different words.\n");
            return markdown;
        }
        for (rank, hit) in self.results.iter().enumerate() {
            markdown.push_str(&format!(
                "{}. **{}**  \n   `base docs {}`",
                rank + 1,
                Self::escape(&hit.title),
                hit.path
            ));
            if !hit.snippet.is_empty() {
                markdown.push_str(&format!("  \n   {}", Self::escape(&hit.snippet)));
            }
            markdown.push_str("\n\n");
        }
        markdown.truncate(markdown.trim_end().len());
        markdown.push('\n');
        markdown
    }

    fn escape(text: &str) -> String {
        let mut escaped = String::with_capacity(text.len());
        for character in text.chars() {
            if matches!(character, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>') {
                escaped.push('\\');
            }
            escaped.push(character);
        }
        escaped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSE_BODY: &str = r#"event: message
data: {"result":{"content":[{"type":"text","text":"Title: Migrate From Flashblocks\nLink: https://docs.base.org/upgrades/denim/migrate-from-flashblocks\nPage: upgrades/denim/migrate-from-flashblocks\nContent: ## Summary\n\nUse this guide if your application consumed **Flashblocks**. See [200ms blocks](/upgrades/denim/200ms-blocks)."},{"type":"text","text":"Title: Base Mainnet\nLink: https://docs.base.org/base-chain/network-information/configuration-changelog#base-mainnet\nPage: base-chain/network-information/configuration-changelog\nContent: ## Base Mainnet\n\n| Date | Change |\n| --- | --- |"}]},"jsonrpc":"2.0","id":1}

"#;

    fn base() -> Url {
        Url::parse("https://docs.base.org/").unwrap()
    }

    #[test]
    fn parses_event_stream_results() {
        let results = SearchResults::from_mcp_body("flashblocks", SSE_BODY, &base()).unwrap();

        assert_eq!(
            results.results,
            vec![
                SearchHit {
                    title: "Migrate From Flashblocks".to_owned(),
                    path: "/upgrades/denim/migrate-from-flashblocks".to_owned(),
                    url: "https://docs.base.org/upgrades/denim/migrate-from-flashblocks".to_owned(),
                    snippet: "Use this guide if your application consumed Flashblocks. See 200ms blocks."
                        .to_owned(),
                },
                SearchHit {
                    title: "Base Mainnet".to_owned(),
                    path: "/base-chain/network-information/configuration-changelog".to_owned(),
                    url: "https://docs.base.org/base-chain/network-information/configuration-changelog#base-mainnet".to_owned(),
                    snippet: String::new(),
                },
            ]
        );
    }

    #[test]
    fn parses_plain_json_and_reports_errors() {
        let empty = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[]}}"#;
        assert!(SearchResults::from_mcp_body("q", empty, &base()).unwrap().results.is_empty());

        let failed = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad query"}}"#;
        assert_eq!(
            SearchResults::from_mcp_body("q", failed, &base()).unwrap_err(),
            "search failed: bad query"
        );

        let tool_error = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"index offline"}]}}"#;
        assert_eq!(
            SearchResults::from_mcp_body("q", tool_error, &base()).unwrap_err(),
            "search failed: index offline"
        );
        assert!(SearchResults::from_mcp_body("q", "<html>", &base()).is_err());
    }

    #[test]
    fn skips_math_and_tag_rows_in_snippets() {
        assert_eq!(
            SearchHit::snippet(
                "$$\nBase · RPC\n\\text{fee} = \\text{gas} \\times p\n\nThe [fee][g-fee] is charged per `eth\\_gas` unit."
            ),
            "The fee is charged per eth\\_gas unit."
        );
    }

    #[test]
    fn truncates_long_snippets_at_a_word() {
        let snippet = SearchHit::snippet(&"word ".repeat(100));
        assert!(snippet.ends_with("word…"));
        assert!(snippet.chars().count() <= SearchHit::SNIPPET_CHARS + 1);
    }

    #[test]
    fn formats_markdown_with_read_commands() {
        let results = SearchResults::from_mcp_body("flash*blocks", SSE_BODY, &base()).unwrap();
        let markdown = results.to_markdown();

        assert!(markdown.starts_with("# Search results for \"flash\\*blocks\"\n\n1. **Migrate From Flashblocks**  \n   `base docs /upgrades/denim/migrate-from-flashblocks`  \n   Use this guide"));
        assert!(markdown.contains("2. **Base Mainnet**  \n   `base docs /base-chain/network-information/configuration-changelog`\n"));

        let none = SearchResults { query: "nothing".to_owned(), results: Vec::new() };
        assert!(none.to_markdown().contains("No results."));
    }
}
