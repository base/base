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
                Self::format(mode, &results, results.to_markdown(), renderer)?
            }
            (Some(DocsAction::Read { path }), _) | (None, Some(path)) => {
                let page = client.page(&DocPath::parse(&path, client.base_url())?).await?;
                let mut text = Self::format(mode, &page, page.markdown.clone(), renderer)?;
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
        value: &impl Serialize,
        markdown: String,
        renderer: impl FnOnce() -> MarkdownRenderer,
    ) -> Result<String, DocsError> {
        Ok(match mode {
            DisplayMode::Json => serde_json::to_string_pretty(value)? + "\n",
            DisplayMode::Markdown => markdown,
            DisplayMode::Pretty => format!("\n{}", renderer().render(&markdown)),
        })
    }
}
