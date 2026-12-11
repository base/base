//! Mintlify components in docs pages served as markdown.

/// Flattens the Mintlify components that docs pages serve as tagged block quotes.
///
/// The site renders each component into a block quote whose first line is a tag:
/// `[!NOTE]`, `[!TIP]`, or `[!WARNING]` for callouts, `[card] [Title](url)` for cards,
/// and `[tab] Name` or `[accordion] Title` for tabs and accordions. This rewrites them as
/// plain markdown with the tags dropped and the content kept: a callout stays a quote with
/// a bold label, consecutive cards become one list, and tabs and accordions become a bold
/// label above their unquoted content. Code fence info strings lose Mintlify display
/// options, keeping the language and title. Steps, code groups, and field lists already
/// arrive as plain markdown.
#[derive(Clone, Copy, Debug)]
pub struct Components;

/// A component tag at the start of a block quote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentTag<'a> {
    /// `[!NOTE]` and other callouts, with their label.
    Callout(String),
    /// `[card] [Title](url)`, with the title markdown.
    Card(&'a str),
    /// `[tab] Name`, `[accordion] Title`, and other titled containers.
    Titled(&'a str),
}

impl Components {
    /// Code fence options that only affect how the site displays a block.
    pub const FENCE_FLAGS: &[&str] = &["lines", "expandable", "wrap", "twoslash"];

    /// Rewrites component quotes in `markdown` as plain markdown.
    pub fn flatten(markdown: &str) -> String {
        let lines: Vec<&str> = markdown.lines().collect();
        let mut flattened = Self::flatten_lines(&lines).join("\n");
        flattened.push('\n');
        flattened
    }

    fn flatten_lines(lines: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut fence: Option<String> = None;
        // Where the last card ended, so the next card joins its list.
        let mut card_end: Option<usize> = None;
        let mut index = 0;
        while index < lines.len() {
            let line = lines[index];
            let trimmed = line.trim_start();
            if let Some(marker) = &fence {
                if trimmed.starts_with(marker.as_str())
                    && trimmed.trim_end().chars().all(|c| marker.starts_with(c))
                {
                    fence = None;
                }
                out.push(line.to_owned());
                index += 1;
                continue;
            }
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                let marker: String =
                    trimmed.chars().take_while(|c| *c == '`' || *c == '~').collect();
                out.push(Self::fence_line(line, &marker));
                fence = Some(marker);
                index += 1;
                continue;
            }
            if !line.starts_with('>') {
                out.push(line.to_owned());
                index += 1;
                continue;
            }
            let end = lines[index..]
                .iter()
                .position(|line| !line.starts_with('>'))
                .map_or(lines.len(), |offset| index + offset);
            let inner: Vec<&str> = lines[index..end]
                .iter()
                .map(|line| {
                    let rest = &line[1..];
                    rest.strip_prefix(' ').unwrap_or(rest)
                })
                .collect();
            index = end;
            let Some(first) = inner.iter().position(|line| !line.trim().is_empty()) else {
                continue;
            };
            let body = Self::flatten_lines(Self::trim_blank(&inner[first + 1..]));
            match Self::tag(inner[first].trim()) {
                Some(ComponentTag::Callout(label)) => {
                    let mut content = body;
                    match content.first_mut() {
                        Some(line) if Self::is_prose(line) => {
                            *line = format!("**{label}:** {line}");
                        }
                        _ => {
                            content.splice(0..0, [format!("**{label}:**"), String::new()]);
                        }
                    }
                    out.extend(Self::quote(&content));
                }
                Some(ComponentTag::Card(title)) => {
                    if let Some(end) =
                        card_end.filter(|end| out[*end..].iter().all(|line| line.trim().is_empty()))
                    {
                        out.truncate(end);
                    }
                    if body.is_empty() {
                        out.push(format!("- **{title}**"));
                    } else {
                        // Two trailing spaces put the description on its own line.
                        out.push(format!("- **{title}**  "));
                        out.extend(body.iter().map(|line| {
                            if line.is_empty() { String::new() } else { format!("  {line}") }
                        }));
                    }
                    card_end = Some(out.len());
                }
                Some(ComponentTag::Titled(title)) => {
                    out.push(format!("**{title}**"));
                    out.push(String::new());
                    out.extend(body);
                }
                None => out.extend(Self::quote(&Self::flatten_lines(&inner))),
            }
        }
        out
    }

    /// Parses a component tag line such as `[!NOTE]` or `[tab] Name`.
    pub fn tag(line: &str) -> Option<ComponentTag<'_>> {
        let (tag, rest) = line.strip_prefix('[')?.split_once(']')?;
        if let Some(kind) = tag.strip_prefix('!') {
            if !rest.trim().is_empty()
                || kind.is_empty()
                || !kind.chars().all(|c| c.is_ascii_alphabetic())
            {
                return None;
            }
            let mut label = kind.to_ascii_lowercase();
            label[..1].make_ascii_uppercase();
            return Some(ComponentTag::Callout(label));
        }
        let title = rest.strip_prefix(' ')?.trim();
        let is_tag = !tag.is_empty() && tag.chars().all(|c| c.is_ascii_lowercase() || c == '-');
        if !is_tag || title.is_empty() {
            return None;
        }
        Some(if tag == "card" { ComponentTag::Card(title) } else { ComponentTag::Titled(title) })
    }

    /// Whether `line` starts a plain paragraph that a label can lead.
    fn is_prose(line: &str) -> bool {
        let starts_block = ["#", ">", "|", "- ", "* ", "+ ", "```", "~~~", "<"]
            .iter()
            .any(|prefix| line.starts_with(prefix));
        let ordered = line.split_once(". ").is_some_and(|(number, _)| {
            !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
        });
        !line.trim().is_empty() && !line.starts_with(' ') && !starts_block && !ordered
    }

    fn quote(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|line| if line.is_empty() { ">".to_owned() } else { format!("> {line}") })
            .collect()
    }

    fn trim_blank<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
        let start = lines.iter().position(|line| !line.trim().is_empty()).unwrap_or(lines.len());
        let end =
            lines.iter().rposition(|line| !line.trim().is_empty()).map_or(start, |end| end + 1);
        &lines[start..end]
    }

    /// Drops display options such as `theme={null}` and `lines` from a fence's info string.
    fn fence_line(line: &str, marker: &str) -> String {
        let indent = &line[..line.len() - line.trim_start().len()];
        let info = line.trim_start()[marker.len()..].trim();
        let mut kept: Vec<&str> = Vec::new();
        let mut depth = 0_usize;
        for word in info.split_whitespace() {
            if depth > 0 || word.contains('=') {
                for character in word.chars() {
                    match character {
                        '{' => depth += 1,
                        '}' => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                }
                continue;
            }
            if !Self::FENCE_FLAGS.contains(&word) {
                kept.push(word);
            }
        }
        if kept.is_empty() {
            format!("{indent}{marker}")
        } else {
            format!("{indent}{marker}{}", kept.join(" "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_cards_into_one_list() {
        let markdown = "Intro.\n\n> [card] [Get Funds](https://docs.base.org/get-started/get-funds.md)\n>\n> Fund an address.\n\n> [card] [Make a Transaction](https://docs.base.org/get-started/make-a-transaction.md)\n>\n> Send your first transaction.\n\n> [card] [Bare](https://docs.base.org/bare.md)\n\nAfter.\n";

        assert_eq!(
            Components::flatten(markdown),
            "Intro.\n\n- **[Get Funds](https://docs.base.org/get-started/get-funds.md)**  \n  Fund an address.\n- **[Make a Transaction](https://docs.base.org/get-started/make-a-transaction.md)**  \n  Send your first transaction.\n- **[Bare](https://docs.base.org/bare.md)**\n\nAfter.\n"
        );
    }

    #[test]
    fn labels_callouts_and_keeps_them_quoted() {
        let markdown = "> [!WARNING]\n>\n> Rate limited.\n>\n> Use a provider.\n\n> [!NOTE]\n>\n> * a list first\n\n> A plain quote.\n";

        assert_eq!(
            Components::flatten(markdown),
            "> **Warning:** Rate limited.\n>\n> Use a provider.\n\n> **Note:**\n>\n> * a list first\n\n> A plain quote.\n"
        );
    }

    #[test]
    fn unquotes_tabs_and_accordions_with_nested_components() {
        let markdown = "> [tab] useSendTransaction\n>\n> ```tsx SendButton.tsx lines expandable wrap theme={null}\n> const x = 1;\n>\n>   indented();\n> ```\n\n> [accordion] Is it final?\n>\n> * Yes.\n>\n> > [!TIP]\n> >\n> > Wait for L1.\n";

        assert_eq!(
            Components::flatten(markdown),
            "**useSendTransaction**\n\n```tsx SendButton.tsx\nconst x = 1;\n\n  indented();\n```\n\n**Is it final?**\n\n* Yes.\n\n> **Tip:** Wait for L1.\n"
        );
    }

    #[test]
    fn cleans_fence_options_and_leaves_code_alone() {
        let markdown = "```sh Claude Code theme={null} highlight={1, 3}\n> [!NOTE] inside code\n```\n\n``` theme={null}\nx\n```\n";

        assert_eq!(
            Components::flatten(markdown),
            "```sh Claude Code\n> [!NOTE] inside code\n```\n\n```\nx\n```\n"
        );
    }

    #[test]
    fn leaves_links_and_ordinary_quotes_untouched() {
        let markdown = "> [Read more](https://docs.base.org/x) about it.\n> [Not a tag]\n";

        assert_eq!(Components::flatten(markdown), markdown);
    }
}
