//! Output format selection and paging.

use std::{
    borrow::Cow,
    env,
    io::{self, IsTerminal, Write},
    process::{Child, Command, Stdio},
};

use clap::{Args, ValueEnum};

/// The `--format` flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Styled for a terminal, or markdown when piped or run by a coding agent.
    #[default]
    Auto,
    /// Formatted terminal text; color is only used in a terminal.
    Pretty,
    /// Markdown with no escape codes.
    Md,
    /// JSON.
    Json,
}

/// Output flags shared by every `base docs` command.
#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputArgs {
    /// Output format. `auto` styles output in a terminal and prints markdown when stdout is
    /// piped or a coding agent is detected.
    #[arg(long, value_enum, default_value_t = OutputFormat::Auto, global = true)]
    pub format: OutputFormat,

    /// Print straight to stdout instead of opening a pager.
    #[arg(long, global = true)]
    pub no_pager: bool,
}

/// The resolved way to print a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayMode {
    /// Styled, wrapped terminal text.
    Pretty,
    /// Markdown as served by the docs site.
    Markdown,
    /// JSON.
    Json,
}

/// What `base docs` knows about where its output goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminal {
    /// Whether stdout is a terminal.
    pub is_tty: bool,
    /// Whether stdout is a terminal and `NO_COLOR` is unset.
    pub color: bool,
    /// The coding agent detected from the environment, if any.
    pub agent: Option<&'static str>,
    /// Terminal columns.
    pub width: usize,
    /// Terminal rows.
    pub height: usize,
}

impl Terminal {
    /// Environment variables that coding agents set in the shells they run.
    pub const AGENT_ENV_VARS: &[&str] = &[
        "AI_AGENT",
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CODEX_THREAD_ID",
        "CURSOR_AGENT",
        "GEMINI_CLI",
        "OPENCODE",
    ];
    /// Size assumed when stdout is not a terminal.
    pub const DEFAULT_SIZE: (usize, usize) = (80, 24);
    /// Widest text column, for readability on wide terminals.
    pub const MAX_WIDTH: usize = 100;

    /// Inspects stdout and the environment.
    pub fn detect() -> Self {
        let is_tty = io::stdout().is_terminal();
        let (width, height) = crossterm::terminal::size()
            .ok()
            .filter(|_| is_tty)
            .map_or(Self::DEFAULT_SIZE, |(columns, rows)| (columns.into(), rows.into()));
        let is_set = |key: &str| env::var_os(key).is_some_and(|value| !value.is_empty());
        Self {
            is_tty,
            color: Self::color_enabled(is_tty, env::var_os("NO_COLOR").is_some()),
            agent: Self::agent_from(is_set),
            width,
            height,
        }
    }

    /// Returns the first agent variable that `is_set` reports as present.
    pub fn agent_from(is_set: impl Fn(&str) -> bool) -> Option<&'static str> {
        Self::AGENT_ENV_VARS.iter().copied().find(|key| is_set(key))
    }

    const fn color_enabled(is_tty: bool, no_color: bool) -> bool {
        is_tty && !no_color
    }

    /// Resolves `--format` against where output goes.
    pub const fn display_mode(&self, format: OutputFormat) -> DisplayMode {
        match format {
            OutputFormat::Md => DisplayMode::Markdown,
            OutputFormat::Json => DisplayMode::Json,
            OutputFormat::Auto if !self.is_tty || self.agent.is_some() => DisplayMode::Markdown,
            OutputFormat::Pretty | OutputFormat::Auto => DisplayMode::Pretty,
        }
    }

    /// Removes terminal control characters, preserving line feeds and tabs.
    pub(crate) fn strip_controls(text: &str) -> Cow<'_, str> {
        let keep = |c: char| !c.is_control() || matches!(c, '\n' | '\t');
        if text.chars().all(keep) {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(text.chars().filter(|&c| keep(c)).collect())
        }
    }

    /// Columns available for rendered text.
    pub fn render_width(&self) -> usize {
        self.width.min(Self::MAX_WIDTH)
    }
}

/// Writes output, through `$PAGER` (default `less`) when it is taller than the terminal.
#[derive(Clone, Copy, Debug)]
pub struct Pager;

impl Pager {
    /// Prints `text`, paging it when `enabled`, stdout is a terminal, and it does not fit.
    ///
    /// A closed pipe (`base docs ... | head`) is not an error.
    pub fn write(text: &str, terminal: &Terminal, enabled: bool) -> io::Result<()> {
        if enabled
            && terminal.is_tty
            && text.lines().count() >= terminal.height
            && let Some(mut child) = Self::spawn()
        {
            // Leave Ctrl-C to the pager, as git does, instead of exiting under it.
            #[cfg(unix)]
            let _interrupt =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
            if let Some(mut stdin) = child.stdin.take() {
                Self::allow_closed_pipe(stdin.write_all(text.as_bytes()))?;
            }
            child.wait()?;
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        Self::allow_closed_pipe(stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush()))
    }

    fn spawn() -> Option<Child> {
        let pager = env::var("PAGER").ok().filter(|pager| !pager.trim().is_empty());
        let pager = pager.as_deref().unwrap_or("less");
        let mut parts = pager.split_whitespace();
        let mut command = Command::new(parts.next()?);
        command.args(parts).stdin(Stdio::piped());
        if env::var_os("LESS").is_none() {
            // Quit if one screen, keep colors, and leave the text on screen after quitting.
            command.env("LESS", "FRX");
        }
        command.spawn().ok()
    }

    fn allow_closed_pipe(result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn terminal(is_tty: bool, agent: Option<&'static str>) -> Terminal {
        Terminal { is_tty, color: true, agent, width: 120, height: 40 }
    }

    #[rstest]
    #[case(true, None, OutputFormat::Auto, DisplayMode::Pretty)]
    #[case(false, None, OutputFormat::Auto, DisplayMode::Markdown)]
    #[case(true, Some("CLAUDECODE"), OutputFormat::Auto, DisplayMode::Markdown)]
    #[case(false, None, OutputFormat::Pretty, DisplayMode::Pretty)]
    #[case(true, None, OutputFormat::Md, DisplayMode::Markdown)]
    #[case(true, None, OutputFormat::Json, DisplayMode::Json)]
    fn selects_display_mode(
        #[case] is_tty: bool,
        #[case] agent: Option<&'static str>,
        #[case] format: OutputFormat,
        #[case] expected: DisplayMode,
    ) {
        assert_eq!(terminal(is_tty, agent).display_mode(format), expected);
    }

    #[rstest]
    #[case(true, false, true)]
    #[case(true, true, false)]
    #[case(false, false, false)]
    #[case(false, true, false)]
    fn color_requires_terminal_and_no_override(
        #[case] is_tty: bool,
        #[case] no_color: bool,
        #[case] expected: bool,
    ) {
        assert_eq!(Terminal::color_enabled(is_tty, no_color), expected);
    }

    #[test]
    fn detects_agents_and_caps_width() {
        assert_eq!(Terminal::agent_from(|key| key == "CURSOR_AGENT"), Some("CURSOR_AGENT"));
        assert_eq!(Terminal::agent_from(|_| false), None);
        assert_eq!(terminal(true, None).render_width(), Terminal::MAX_WIDTH);
    }
}
