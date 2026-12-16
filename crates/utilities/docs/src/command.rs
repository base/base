//! The `base docs` command.

use clap::{Args, Subcommand};
use serde::Serialize;
use url::Url;

use crate::{
    DisplayMode, DocPath, DocsClient, DocsError, MarkdownRenderer, OutputArgs, Pager, Terminal,
    Theme,
};

/// Search and read docs.base.org.
///
/// Output is styled in a terminal and plain markdown when piped or run by a coding agent.
/// Pass `--format json` for stable fields.
#[derive(Args, Clone, Debug)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "Examples:\n  base docs search \"flashblocks\"\n  base docs /get-started/base\n  base docs search \"gas fees\" --format json"
)]
pub struct DocsCommand {
    /// Page path or docs.base.org URL to read, for example `/get-started/base`.
    #[arg(value_name = "PATH")]
    pub path: Option<String>,

    /// Search or read the docs.
    #[command(subcommand)]
    pub action: Option<DocsAction>,

    /// Output flags.
    #[command(flatten)]
    pub output: OutputArgs,

    /// Docs site to read from.
    #[arg(long, env = "BASE_DOCS_URL", default_value = DocsClient::DEFAULT_URL, hide = true, global = true)]
    pub docs_url: Url,
}

/// `base docs` subcommands.
#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub enum DocsAction {
    /// Search the docs and list matching pages.
    Search {
        /// Words to search for.
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
    },
    /// Read a page by path or URL.
    Read {
        /// Page path or docs.base.org URL, for example `/get-started/base`.
        path: String,
    },
}

impl DocsCommand {
    /// Shown above the section list when `base docs` runs without arguments.
    pub const OVERVIEW: &str = "# Base documentation\n\nSearch and read docs.base.org from the terminal.\n\n- `base docs search <query>`: find pages\n- `base docs <path>`: read a page, for example `base docs /get-started/base`\n- `--format md` or `--format json`: plain output for scripts and agents\n\n";

    /// Runs the command on a single-threaded runtime. Nothing touches the network before this.
    pub fn run(self) -> Result<(), DocsError> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(self.execute())
    }

    async fn execute(self) -> Result<(), DocsError> {
        let terminal = Terminal::detect();
        let mode = terminal.display_mode(self.output.format);
        let client = DocsClient::new(self.docs_url)?;
        let renderer = || {
            MarkdownRenderer::new(
                terminal.render_width(),
                Theme { color: terminal.color },
                client.base_url(),
            )
        };
        let text = match (self.action, self.path) {
            (Some(DocsAction::Search { query }), _) => {
                let results = client.search(&query.join(" ")).await?;
                Self::format(mode, terminal.is_tty, &results, results.to_markdown(), renderer)?
            }
            (Some(DocsAction::Read { path }), _) | (None, Some(path)) => {
                let page = client.page(&DocPath::parse(&path, client.base_url())?).await?;
                let mut text =
                    Self::format(mode, terminal.is_tty, &page, page.markdown.clone(), renderer)?;
                if mode == DisplayMode::Pretty {
                    let source = format!("Source: {}", page.url);
                    text.push_str(&format!(
                        "\n  {}\n",
                        Theme { color: terminal.color }.paint(Theme::MUTED, &source)
                    ));
                }
                text
            }
            (None, None) => {
                let index = client.index().await?;
                Self::format(
                    mode,
                    terminal.is_tty,
                    &index,
                    format!("{}{}", Self::OVERVIEW, index.to_markdown()),
                    renderer,
                )?
            }
        };
        Pager::write(&text, &terminal, mode == DisplayMode::Pretty && !self.output.no_pager)?;
        Ok(())
    }

    fn format(
        mode: DisplayMode,
        is_tty: bool,
        value: &impl Serialize,
        markdown: String,
        renderer: impl FnOnce() -> MarkdownRenderer,
    ) -> Result<String, DocsError> {
        Ok(match mode {
            DisplayMode::Json => serde_json::to_string_pretty(value)? + "\n",
            DisplayMode::Markdown if is_tty => Terminal::strip_controls(&markdown).into_owned(),
            DisplayMode::Markdown => markdown,
            DisplayMode::Pretty => format!("\n{}", renderer().render(&markdown)),
        })
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{Page, SearchHit, SearchResults};

    const OSC: &str = "\x1b]52;c;Zm9v\x07";

    #[rstest]
    #[case(DisplayMode::Pretty, true)]
    #[case(DisplayMode::Pretty, false)]
    #[case(DisplayMode::Markdown, true)]
    #[case(DisplayMode::Markdown, false)]
    fn sanitizes_page_output(#[case] mode: DisplayMode, #[case] is_tty: bool) {
        let base = Url::parse(DocsClient::DEFAULT_URL).unwrap();
        let path = DocPath::parse("/start", &base).unwrap();
        let page = Page::new(
            &path,
            &path.page_url(&base),
            &format!(
                "# Title{OSC}\n\nBody &#27;]52;c;YmFy&#7;\x08\x7f\n\n```sh {OSC}\n\techo hello\x1b[2J\u{009d}52;c;YmF6\u{009c}\n```\n"
            ),
        );
        let rendered = DocsCommand::format(mode, is_tty, &page, page.markdown.clone(), || {
            MarkdownRenderer::new(80, Theme { color: is_tty }, &base)
        })
        .unwrap();

        assert!(rendered.contains("Title") && rendered.contains("Body"));
        assert!(rendered.contains(if mode == DisplayMode::Pretty {
            "    echo hello"
        } else {
            "\techo hello"
        }));
        if mode == DisplayMode::Markdown && !is_tty {
            assert_eq!(rendered, page.markdown);
        } else {
            assert!(!rendered.contains(['\x07', '\x08', '\x7f', '\u{009d}', '\u{009c}']));
            assert!(!rendered.contains("\x1b]") && !rendered.contains("\x1b[2J"));
            assert_eq!(rendered.contains("\x1b["), mode == DisplayMode::Pretty && is_tty);
        }
    }

    #[rstest]
    #[case(DisplayMode::Pretty)]
    #[case(DisplayMode::Markdown)]
    fn sanitizes_search_titles_and_snippets(#[case] mode: DisplayMode) {
        let base = Url::parse(DocsClient::DEFAULT_URL).unwrap();
        let results = SearchResults {
            query: "hello".to_owned(),
            results: vec![SearchHit {
                title: format!("Title {OSC}"),
                section: Some(format!("Section {OSC}")),
                path: "/start".to_owned(),
                url: base.join("start").unwrap().to_string(),
                snippet: format!("Snippet {OSC}"),
            }],
        };
        let rendered = DocsCommand::format(mode, true, &results, results.to_markdown(), || {
            MarkdownRenderer::new(80, Theme { color: false }, &base)
        })
        .unwrap();

        for text in ["Title", "Section", "Snippet"] {
            assert!(rendered.contains(text));
        }
        assert!(!rendered.contains(['\x1b', '\x07']));
    }
}
