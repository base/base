//! Terminal rendering of markdown with ANSI styles.

use anstyle::{AnsiColor, Color, Effects, Style};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use unicode_width::UnicodeWidthStr;
use url::Url;

use crate::Terminal;

/// Styles used for terminal output. With `color` off, text is laid out the same way but
/// printed without escape codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Whether to emit ANSI escape codes.
    pub color: bool,
}

impl Theme {
    /// List markers and other accents.
    pub const ACCENT: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::BrightBlue)));
    /// Top-level headings: a blue banner.
    pub const H1: Style = Style::new()
        .fg_color(Some(Color::Ansi(AnsiColor::BrightWhite)))
        .bg_color(Some(Color::Ansi(AnsiColor::Blue)))
        .bold();
    /// Second-level headings.
    pub const H2: Style = Self::ACCENT.bold();
    /// Third-level and deeper headings, and table headers.
    pub const STRONG: Style = Style::new().bold();
    /// Inline code.
    pub const CODE: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow)));
    /// Link text.
    pub const LINK: Style = Self::ACCENT.underline();
    /// Secondary text: link targets, code gutters, table borders.
    pub const MUTED: Style = Style::new().dimmed();

    /// Strips terminal controls from `text`, then wraps it in `style`'s escape codes if enabled.
    pub fn paint(&self, style: Style, text: &str) -> String {
        let text = Terminal::strip_controls(text);
        if !self.color || text.is_empty() || style == Style::new() {
            return text.into_owned();
        }
        format!("{}{text}{}", style.render(), style.render_reset())
    }
}

/// Inline text as styled runs, in order.
pub type StyledText = Vec<(String, Style)>;

/// Renders markdown into wrapped, styled terminal text.
///
/// Headings, lists, block quotes, code blocks, tables, and links are laid out to fit
/// `width` columns. Links to the docs site show the page path that `base docs` reads.
#[derive(Debug)]
pub struct MarkdownRenderer {
    width: usize,
    theme: Theme,
    site: String,
    lines: Vec<String>,
    /// Pending inline text: styled runs without whitespace, plus `" "` word separators and
    /// `"\n"` hard breaks.
    pieces: StyledText,
    prefixes: Vec<(String, usize)>,
    marker: Option<(usize, String)>,
    lists: Vec<(Option<u64>, bool)>,
    links: Vec<String>,
    strong: usize,
    emphasis: usize,
    strike: usize,
    heading: Option<HeadingLevel>,
    code: Option<(String, String)>,
    /// The raw HTML block being read, rendered as its text when the block ends.
    html: Option<String>,
    table: Option<Vec<Vec<StyledText>>>,
    table_head: bool,
    item_start: bool,
    at_gap: bool,
}

impl MarkdownRenderer {
    /// Columns of left margin before all content.
    pub const MARGIN: usize = 2;
    /// Narrowest text column used, however small the terminal.
    pub const MIN_TEXT_WIDTH: usize = 20;
    /// HTML elements whose tags sit inside words rather than separating them.
    pub const INLINE_HTML: &[&str] = &[
        "a", "abbr", "b", "code", "em", "i", "kbd", "mark", "s", "small", "span", "strong", "sub",
        "sup", "u",
    ];

    /// Creates a renderer for `width` columns that shortens links into `site` to page paths.
    pub fn new(width: usize, theme: Theme, site: &Url) -> Self {
        Self {
            width,
            theme,
            site: site.as_str().trim_end_matches('/').to_owned(),
            lines: Vec::new(),
            pieces: Vec::new(),
            prefixes: vec![(" ".repeat(Self::MARGIN), Self::MARGIN)],
            marker: None,
            lists: Vec::new(),
            links: Vec::new(),
            strong: 0,
            emphasis: 0,
            strike: 0,
            heading: None,
            code: None,
            html: None,
            table: None,
            table_head: false,
            item_start: false,
            at_gap: true,
        }
    }

    /// Renders `markdown` into terminal text ending in a newline.
    pub fn render(mut self, markdown: &str) -> String {
        let options =
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        for event in Parser::new_ext(markdown, options) {
            self.event(event);
        }
        self.flush();
        while self.lines.last().is_some_and(|line| line.trim().is_empty()) {
            self.lines.pop();
        }
        let mut text = self.lines.join("\n");
        text.push('\n');
        text
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => match &mut self.code {
                Some((_, body)) => body.push_str(&text),
                None => self.push_text(&text, self.inline_style()),
            },
            Event::Code(text) => {
                let style = self.inline_style().fg_color(Theme::CODE.get_fg_color());
                self.push_text(&text, style);
            }
            Event::SoftBreak => self.push_space(),
            Event::HardBreak => self.pieces.push(("\n".to_owned(), Style::new())),
            Event::Rule => {
                self.block_gap();
                let rule = self.theme.paint(Theme::MUTED, &"─".repeat(self.available()));
                self.emit(&rule);
            }
            Event::TaskListMarker(done) => {
                self.push_text(if done { "[x]" } else { "[ ]" }, Theme::MUTED);
                self.push_space();
            }
            Event::Html(html) => {
                if let Some(block) = &mut self.html {
                    block.push_str(&html);
                }
            }
            Event::InlineHtml(html) => self.push_text(&Self::html_text(&html), self.inline_style()),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.item_start
                    && let Some((_, loose)) = self.lists.last_mut()
                {
                    *loose = true;
                }
                self.block_gap();
            }
            Tag::Heading { level, .. } => {
                self.block_gap();
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.block_gap();
                self.prefixes.push((self.theme.paint(Theme::MUTED, "│ "), 2));
            }
            Tag::CodeBlock(kind) => {
                self.block_gap();
                // The label is the language, then the block's title, as in `sh · Claude Code`.
                let label = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let mut words = info.split_whitespace();
                        let language = words.next().unwrap_or_default();
                        let title = words.collect::<Vec<_>>().join(" ");
                        match (language.is_empty(), title.is_empty()) {
                            (_, true) => language.to_owned(),
                            (true, false) => title,
                            (false, false) => format!("{language} · {title}"),
                        }
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((label, String::new()));
            }
            Tag::HtmlBlock => {
                self.block_gap();
                self.html = Some(String::new());
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.block_gap();
                } else {
                    self.flush();
                }
                self.lists.push((start, false));
            }
            Tag::Item => {
                self.flush();
                let (marker, loose) = match self.lists.last_mut() {
                    Some((Some(number), loose)) => {
                        *number += 1;
                        (format!("{}.", *number - 1), *loose)
                    }
                    Some((None, loose)) => ("•".to_owned(), *loose),
                    None => ("•".to_owned(), false),
                };
                if loose {
                    self.block_gap();
                }
                let width = marker.width() + 1;
                self.marker = Some((
                    self.prefixes.len(),
                    format!("{} ", self.theme.paint(Theme::ACCENT, &marker)),
                ));
                self.prefixes.push((" ".repeat(width), width));
                self.item_start = true;
            }
            Tag::Table(_) => {
                self.block_gap();
                self.table = Some(Vec::new());
            }
            Tag::TableHead | Tag::TableRow => {
                self.table_head = matches!(tag, Tag::TableHead);
                if let Some(rows) = &mut self.table {
                    rows.push(Vec::new());
                }
            }
            Tag::Emphasis => self.emphasis += 1,
            Tag::Strong => self.strong += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => self.links.push(dest_url.to_string()),
            Tag::Image { dest_url, .. } => {
                self.push_text("[image]", Theme::MUTED);
                self.push_space();
                self.links.push(dest_url.to_string());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(level) => {
                if level == HeadingLevel::H1 && self.theme.color && !self.pieces.is_empty() {
                    // Non-breaking spaces pad the banner without becoming wrap points.
                    self.pieces.insert(0, ("\u{a0}".to_owned(), Theme::H1));
                    self.pieces.push(("\u{a0}".to_owned(), Theme::H1));
                }
                self.flush();
                self.heading = None;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.prefixes.pop();
            }
            TagEnd::CodeBlock => {
                if let Some((label, body)) = self.code.take() {
                    self.emit_code(&label, &body);
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(html) = self.html.take() {
                    self.push_text(&Self::html_text(&html), Style::new());
                    self.flush();
                }
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush();
                self.prefixes.pop();
                self.marker = None;
                self.item_start = false;
            }
            TagEnd::TableHead => self.table_head = false,
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.pieces);
                if let Some(row) = self.table.as_mut().and_then(|rows| rows.last_mut()) {
                    row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(rows) = self.table.take() {
                    self.emit_table(rows);
                }
            }
            TagEnd::Emphasis => self.emphasis = self.emphasis.saturating_sub(1),
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                if let Some(destination) = self.links.pop()
                    && self.table.is_none()
                    && let Some(target) = self.link_target(&destination)
                    && self
                        .pieces
                        .last()
                        .is_none_or(|(text, _)| *text != target && *text != destination)
                {
                    self.push_space();
                    self.pieces.push((format!("({target})"), Theme::MUTED));
                }
            }
            _ => {}
        }
    }

    /// Returns the text shown after a link: the page path for docs links, the URL otherwise.
    fn link_target(&self, destination: &str) -> Option<String> {
        if destination.is_empty() || destination.starts_with('#') {
            return None;
        }
        let local = destination.strip_prefix(&self.site).unwrap_or(destination);
        if !local.starts_with('/') {
            return Some(destination.to_owned());
        }
        let (path, fragment) =
            local.split_once('#').map_or((local, None), |(path, fragment)| (path, Some(fragment)));
        let path = path.strip_suffix(".md").unwrap_or(path);
        Some(fragment.map_or_else(|| path.to_owned(), |fragment| format!("{path}#{fragment}")))
    }

    /// Returns the text of an HTML fragment with tags and comments removed. Tags other than
    /// [`Self::INLINE_HTML`] become spaces, so `<summary>Q</summary>A` reads as `Q A`.
    fn html_text(html: &str) -> String {
        let mut text = String::new();
        let mut rest = html;
        while let Some(start) = rest.find('<') {
            text.push_str(&rest[..start]);
            rest = &rest[start..];
            if let Some(comment) = rest.strip_prefix("<!--") {
                rest = comment.split_once("-->").map_or("", |(_, after)| after);
                continue;
            }
            let is_tag =
                rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!');
            let Some(end) = rest.find('>').filter(|_| is_tag) else {
                text.push('<');
                rest = &rest[1..];
                continue;
            };
            let name = rest[1..end]
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or_default();
            if !Self::INLINE_HTML.iter().any(|inline| name.eq_ignore_ascii_case(inline)) {
                text.push(' ');
            }
            rest = &rest[end + 1..];
        }
        text.push_str(rest);
        text
    }

    fn inline_style(&self) -> Style {
        let mut style = match self.heading {
            Some(HeadingLevel::H1) => Theme::H1,
            Some(HeadingLevel::H2) => Theme::H2,
            Some(_) => Theme::STRONG,
            None if !self.links.is_empty() => Theme::LINK,
            None => Style::new(),
        };
        let mut effects = style.get_effects();
        if self.strong > 0 || self.table_head {
            effects |= Effects::BOLD;
        }
        if self.emphasis > 0 {
            effects |= Effects::ITALIC;
        }
        if self.strike > 0 {
            effects |= Effects::STRIKETHROUGH;
        }
        style = style.effects(effects);
        style
    }

    fn push_text(&mut self, text: &str, style: Style) {
        for (index, word) in text.split(char::is_whitespace).enumerate() {
            if index > 0 {
                self.push_space();
            }
            if !word.is_empty() {
                self.pieces.push((word.to_owned(), style));
            }
        }
    }

    fn push_space(&mut self) {
        if self.pieces.last().is_some_and(|(text, _)| text != " " && text != "\n") {
            self.pieces.push((" ".to_owned(), Style::new()));
        }
    }

    /// Groups pieces into painted words with their display widths and the styles they start
    /// and end with; `None` is a line break.
    fn words(&self, pieces: &[(String, Style)]) -> Vec<Option<(String, usize, Style, Style)>> {
        let mut words = Vec::new();
        let mut word: Option<(String, usize, Style, Style)> = None;
        for (text, style) in pieces {
            match text.as_str() {
                " " | "\n" => {
                    words.extend(word.take().map(Some));
                    if text == "\n" {
                        words.push(None);
                    }
                }
                _ => {
                    let (painted, width, _, last) =
                        word.get_or_insert_with(|| (String::new(), 0, *style, *style));
                    painted.push_str(&self.theme.paint(*style, text));
                    *width += text.width();
                    *last = *style;
                }
            }
        }
        words.extend(word.map(Some));
        words
    }

    /// The space between two words, styled when both sides share a style so headings and
    /// links read as one run.
    fn separator(&self, before: Style, after: Style) -> String {
        if before == after { self.theme.paint(before, " ") } else { " ".to_owned() }
    }

    /// Joins pieces into one unwrapped line and returns it with its display width.
    fn single_line(&self, pieces: &[(String, Style)]) -> (String, usize) {
        let (mut line, mut width) = (String::new(), 0);
        let mut previous: Option<Style> = None;
        for (word, word_width, first, last) in self.words(pieces).into_iter().flatten() {
            if let Some(before) = previous {
                line.push_str(&self.separator(before, first));
                width += 1;
            }
            line.push_str(&word);
            width += word_width;
            previous = Some(last);
        }
        (line, width)
    }

    /// Wraps the pending inline text to the available width and emits it.
    fn flush(&mut self) {
        if self.pieces.is_empty() {
            return;
        }
        let pieces = std::mem::take(&mut self.pieces);
        let available = self.available();
        let (mut line, mut width) = (String::new(), 0);
        let mut previous = Style::new();
        let mut lines = Vec::new();
        for word in self.words(&pieces) {
            match word {
                None => lines.push((std::mem::take(&mut line), std::mem::replace(&mut width, 0))),
                Some((word, word_width, first, last)) => {
                    if width > 0 && width + 1 + word_width > available {
                        lines.push((std::mem::take(&mut line), std::mem::replace(&mut width, 0)));
                    }
                    if width > 0 {
                        line.push_str(&self.separator(previous, first));
                        width += 1;
                    }
                    line.push_str(&word);
                    width += word_width;
                    previous = last;
                }
            }
        }
        if width > 0 {
            lines.push((line, width));
        }
        for (line, _) in lines {
            self.emit(&line);
        }
    }

    fn available(&self) -> usize {
        let used: usize = self.prefixes.iter().map(|(_, width)| width).sum();
        self.width.saturating_sub(used).max(Self::MIN_TEXT_WIDTH)
    }

    /// Emits one line behind the current margin, quote bars, and list indents.
    fn emit(&mut self, content: &str) {
        let mut line = String::new();
        for (index, (prefix, _)) in self.prefixes.iter().enumerate() {
            match &self.marker {
                Some((marker_index, marker)) if *marker_index == index => line.push_str(marker),
                _ => line.push_str(prefix),
            }
        }
        self.marker = None;
        self.item_start = false;
        self.at_gap = false;
        line.push_str(content);
        self.lines.push(line.trim_end().to_owned());
    }

    /// Separates blocks with one blank line, except at the start of a list item.
    fn block_gap(&mut self) {
        self.flush();
        if self.at_gap || self.item_start {
            return;
        }
        let prefix: String = self.prefixes.iter().map(|(prefix, _)| prefix.as_str()).collect();
        self.lines.push(prefix.trim_end().to_owned());
        self.at_gap = true;
    }

    fn emit_code(&mut self, label: &str, body: &str) {
        if !label.is_empty() {
            let label = self.theme.paint(Theme::MUTED, label);
            self.emit(&label);
        }
        let gutter = self.theme.paint(Theme::MUTED, "│ ");
        let body = Terminal::strip_controls(body);
        for line in body.trim_end_matches('\n').lines() {
            self.emit(&format!("{gutter}{}", line.replace('\t', "    ")));
        }
    }

    /// Emits a table as aligned columns, or as one `header: value` block per row when the
    /// columns do not fit the available width.
    fn emit_table(&mut self, rows: Vec<Vec<StyledText>>) {
        let cells: Vec<Vec<(String, usize)>> = rows
            .iter()
            .map(|row| row.iter().map(|cell| self.single_line(cell)).collect())
            .collect();
        let columns = cells.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; columns];
        for row in &cells {
            for (column, (_, width)) in row.iter().enumerate() {
                widths[column] = widths[column].max(*width);
            }
        }
        let separator_width = 3;
        let total = widths.iter().sum::<usize>() + separator_width * columns.saturating_sub(1);
        if total <= self.available() {
            let separator = self.theme.paint(Theme::MUTED, " │ ");
            for (index, row) in cells.iter().enumerate() {
                let mut line = String::new();
                for (column, width) in widths.iter().enumerate() {
                    if column > 0 {
                        line.push_str(&separator);
                    }
                    let (text, text_width) =
                        row.get(column).map_or(("", 0), |(text, width)| (text.as_str(), *width));
                    line.push_str(text);
                    line.push_str(&" ".repeat(width - text_width));
                }
                self.emit(&line);
                if index == 0 {
                    let rule: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
                    let rule = self.theme.paint(Theme::MUTED, &rule.join("─┼─"));
                    self.emit(&rule);
                }
            }
            return;
        }
        let Some((header, body)) = rows.split_first() else { return };
        for (index, row) in body.iter().enumerate() {
            if index > 0 {
                self.block_gap();
            }
            for (column, cell) in row.iter().enumerate() {
                if let Some(label) = header.get(column).filter(|label| !label.is_empty()) {
                    self.pieces.extend(label.iter().cloned());
                    self.pieces.push((":".to_owned(), Theme::STRONG));
                    self.push_space();
                }
                self.pieces.extend(cell.iter().cloned());
                self.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Components;

    fn render(markdown: &str, width: usize, color: bool) -> String {
        let site = Url::parse("https://docs.base.org/").unwrap();
        MarkdownRenderer::new(width, Theme { color }, &site).render(markdown)
    }

    #[test]
    fn lays_out_blocks_without_color() {
        let markdown = "# Base\n\nRead [Network Fees](https://docs.base.org/specifications/transactions/network-fees.md#minimum-base-fee) and [viem](https://viem.sh) at <https://docs.base.org/llms.txt>.\n\n## Install\n\n- one\n- two\n  1. nested\n\n> quoted\n\n```bash Install viem\nnpm install viem\n```\n";

        assert_eq!(
            render(markdown, 80, false),
            "  Base\n\n  Read Network Fees (/specifications/transactions/network-fees#minimum-base-fee)\n  and viem (https://viem.sh) at https://docs.base.org/llms.txt.\n\n  Install\n\n  • one\n  • two\n    1. nested\n\n  │ quoted\n\n  bash · Install viem\n  │ npm install viem\n"
        );
    }

    #[test]
    fn wraps_to_width() {
        let rendered = render(&"word ".repeat(60), 40, false);

        assert!(rendered.lines().count() > 1);
        assert!(rendered.lines().all(|line| line.width() <= 40));
    }

    #[test]
    fn renders_tables_as_columns_or_rows() {
        let table = "| Name | Chain ID |\n| --- | --- |\n| Base Mainnet | 8453 |\n| Base Sepolia | 84532 |\n";

        assert_eq!(
            render(table, 80, false),
            "  Name         │ Chain ID\n  ─────────────┼─────────\n  Base Mainnet │ 8453\n  Base Sepolia │ 84532\n"
        );
        assert_eq!(
            render(table, 24, false),
            "  Name: Base Mainnet\n  Chain ID: 8453\n\n  Name: Base Sepolia\n  Chain ID: 84532\n"
        );
    }

    #[test]
    fn separates_loose_list_items() {
        assert_eq!(render("1. **a**  \n   b\n\n2. c\n", 80, false), "  1. a\n     b\n\n  2. c\n");
    }

    #[test]
    fn renders_text_inside_html() {
        assert_eq!(
            render(
                "<details><summary>Q</summary>An\u{7}swer <!-- hidden --></details>\n\nA <b>bo</b>ld<br>word, 1 < 2.\n",
                80,
                false
            ),
            "  Q Answer\n\n  A bold word, 1 < 2.\n"
        );
    }

    #[test]
    fn renders_flattened_components_cleanly() {
        let markdown = Components::flatten(
            "> [card] [Get Funds](https://docs.base.org/get-started/get-funds.md)\n>\n> Fund an address.\n\n> [card] [Make a Transaction](https://docs.base.org/get-started/make-a-transaction.md)\n>\n> Send your first transaction.\n\n> [!TIP]\n>\n> Blocks land every 200ms.\n\n> [tab] viem\n>\n> ```ts send.ts theme={null}\n> send();\n> ```\n",
        );

        assert_eq!(
            render(&markdown, 80, false),
            "  • Get Funds (/get-started/get-funds)\n    Fund an address.\n  • Make a Transaction (/get-started/make-a-transaction)\n    Send your first transaction.\n\n  │ Tip: Blocks land every 200ms.\n\n  viem\n\n  ts · send.ts\n  │ send();\n"
        );
    }

    #[test]
    fn styles_only_when_color_is_on() {
        let markdown = "# Two words\n\nUse `base docs`.\n";

        assert!(!render(markdown, 80, false).contains('\u{1b}'));
        let colored = render(markdown, 80, true);
        assert!(colored.contains(&Theme::H1.render().to_string()));
        assert!(colored.contains(&format!("{}base", Theme::CODE.render())));
        // The banner and code span stay one run across their spaces.
        assert!(colored.contains(&Theme { color: true }.paint(Theme::H1, " ")));
        assert!(colored.contains(&Theme { color: true }.paint(Theme::CODE, " ")));
    }
}
