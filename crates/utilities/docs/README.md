# `base-docs`

Search and read the Base documentation (docs.base.org) from the terminal. This crate implements
the `base docs` command of the unified `base` binary: a docs CLI for people and coding agents.

```text
base docs                               # overview and site sections
base docs search "flashblocks"          # ranked pages with the command that reads each one
base docs /get-started/base             # read a page (also: base docs read <path-or-url>)
base docs search "gas fees" --format json
```

## Output

`--format auto` (the default) picks the output from where it goes:

- In a terminal, markdown is rendered with styled headings, lists, block quotes, code blocks,
  tables, and links, wrapped to the terminal width (at most 100 columns). Output taller than the
  screen opens `$PAGER` (default `less`, with `LESS=FRX` unless `LESS` is set). `NO_COLOR` turns
  color off; `--no-pager` prints straight to stdout.
- When stdout is not a terminal, or a coding agent is detected from its environment variables
  (`CLAUDECODE`, `CODEX_SANDBOX`, `CURSOR_AGENT`, `GEMINI_CLI`, `AI_AGENT`, and others), it prints
  plain markdown with no escape codes and no pager.

`--format pretty|md|json` forces a format. Pretty keeps its layout when redirected, but never
adds color outside a terminal. JSON fields are stable:

- `base docs search`: `{ "query", "results": [{ "title", "section", "path", "url", "snippet" }] }`.
  `title` is the page title, `section` the matching heading (or `null`), and each page appears
  once.
- `base docs <path>`: `{ "title", "path", "url", "markdown" }`
- `base docs`: `{ "sections": [{ "title", "pages", "subsections": [...] }] }`

Search results print the `base docs <path>` command for each page, so the next step is one
copy-paste (or one tool call) away.

## Backend

Nothing is bundled. The command reads the live site and only touches the network when it runs:

- search calls the `search_base_documentation` tool on the docs MCP server
  (`https://docs.base.org/mcp`) with one stateless JSON-RPC request, and fetches `llms.txt`
  alongside it for page titles (hits keep the search's titles if that fetch fails or exceeds
  two seconds);
- pages are read as markdown from `https://docs.base.org/<path>.md`, minus the site-wide
  preamble that repeats on every page. Mintlify components (callouts, cards, tabs, accordions)
  arrive as tagged block quotes and are rewritten as plain markdown: the tags are dropped and
  the content kept;
- the overview counts pages per section in `https://docs.base.org/llms.txt`.

Requests time out after 5 seconds to connect and 20 seconds overall. Network failures, missing
pages, and unexpected responses exit non-zero with an error on stderr.
