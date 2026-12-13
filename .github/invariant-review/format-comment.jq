# Plan PR comment creates and in-place updates/resolutions without ever deleting comments.
#
# Inputs:
#   stdin                 findings.json ({status, findings: [...]})
#   --arg repo            owner/repo
#   --arg sha             full commit SHA for blob links
#   --slurpfile existing  array of existing bot comments [{id, body}, ...]
#
# Output JSON:
#   {
#     summary: string,
#     create:  [string, ...],
#     patch:   [{id: number, body: string}, ...]
#   }

def clean(n):
  tostring
  | gsub("\r"; "")
  | gsub("@"; "@\u200b")
  | gsub("!\\["; "!\u200b[")
  | gsub("<!--"; "&lt;!--")
  | gsub("-->"; "--&gt;")
  | .[0:n];

def finding_key:
  [(.invariant | clean(64)), (.file | gsub("^\\./+"; "") | clean(200))] | tojson | @base64;

def body_start: "<!-- INVARIANT_REVIEW_BODY_START -->";
def body_end: "<!-- INVARIANT_REVIEW_BODY_END -->";

def render_item($repo; $sha):
  "#### " + (if .verdict == "violation" then "Violation" else "Doubt" end)
  + " · `" + (.invariant | clean(64)) + "` — " + (.title | clean(140)) + "\n"
  + "- **Location:** [`" + (.file | clean(200)) + ":" + (.line | tostring) + "`]"
  + "(https://github.com/" + $repo + "/blob/" + $sha + "/" + (.file | @uri) + "#L" + (.line | tostring) + ")\n"
  + "- **Why:** " + (.summary | clean(900)) + "\n"
  + "- **Check / Fix:** " + (.resolve | clean(400));

def footer:
  "---\n*Advisory check against `docs/invariants/*.md` on the base branch. Does not block merge.*";

def render_open_comment($repo; $sha; $first; $last; $key; $items):
  ($items | length) as $n
  | (
      if $first == $last then
        "Automated invariant review (`" + $last + "`) flagged **" + ($n | tostring) + "** item(s) requiring manual review:"
      else
        "Automated invariant review (first flagged on `" + $first + "`, still active on `" + $last + "`) flagged **" + ($n | tostring) + "** item(s) requiring manual review:"
      end
    ) as $intro
  | "<!-- INVARIANT_REVIEW_SUMMARY -->\n"
  + "<!-- INVARIANT_REVIEW_FINDING status=open key=" + $key + " first_sha=" + $first + " last_sha=" + $last + " -->\n"
  + "### Invariant Review — Manual Security Review Requested\n\n"
  + $intro + "\n\n"
  + body_start + "\n"
  + ($items | map(render_item($repo; $sha)) | join("\n\n")) + "\n"
  + body_end + "\n\n"
  + footer;

def render_summary($repo; $sha; $short; $items):
  ($items | length) as $n
  | "### Invariant Review — Manual Security Review Requested\n\n"
  + "Automated invariant review (`" + $short + "`) flagged **" + ($n | tostring) + "** item(s) requiring manual review:\n\n"
  + ($items | map(render_item($repo; $sha)) | join("\n\n")) + "\n\n"
  + footer;

def parse_finding_marker($body):
  (
    $body
    | capture("<!-- INVARIANT_REVIEW_FINDING status=(?<status>open|resolved) key=(?<key>[A-Za-z0-9+/=]+)(?: first_sha=(?<first_sha>[0-9a-fA-F]+))?(?: last_sha=(?<last_sha>[0-9a-fA-F]+))?(?: resolved_sha=(?<resolved_sha>[0-9a-fA-F]+))? -->")
  ) // null;

def extract_body($body):
  if (($body | contains(body_start + "\n")) and ($body | contains("\n" + body_end))) then
    ($body | split(body_start + "\n")[1] | split("\n" + body_end)[0])
  elif ($body | contains("\n#### ")) then
    ($body | split("\n#### ")[1:] | join("\n#### ") | "#### " + . | split("\n\n---\n")[0])
  else
    ($body | sub("^<!-- INVARIANT_REVIEW_SUMMARY -->\\n*"; "") | split("\n\n---\n")[0])
  end;

def render_closed_comment($comment; $short; $heading; $reason):
  ($comment.key // "legacy") as $key
  | ($comment.first_sha) as $first
  | ($comment.last_sha // $comment.first_sha) as $last
  | (
      if ($first != null and $last != null) then
        if $first == $last then
          "*(First flagged on `" + $first + "` — " + $reason + " `" + $short + "`.)*"
        else
          "*(First flagged on `" + $first + "`, last seen on `" + $last + "` — " + $reason + " `" + $short + "`.)*"
        end
      else
        "*(" + ($reason[0:1] | ascii_upcase) + $reason[1:] + " `" + $short + "`.)*"
      end
    ) as $note
  | (
      "<!-- INVARIANT_REVIEW_FINDING status=resolved key=" + $key
      + (if $first != null then " first_sha=" + $first else "" end)
      + (if $last != null then " last_sha=" + $last else "" end)
      + " resolved_sha=" + $short + " -->"
    ) as $marker
  | "<!-- INVARIANT_REVIEW_SUMMARY -->\n"
  + $marker + "\n"
  + "### Invariant Review — " + $heading + " (`" + $short + "`)\n\n"
  + $note + "\n\n"
  + body_start + "\n"
  + extract_body($comment.body) + "\n"
  + body_end + "\n\n"
  + footer;

($sha[0:12]) as $short
| (.status == "clean" or .status == "findings") as $evaluated
| if ($evaluated | not) then
    { summary: "", create: [], patch: [] }
  else
    ((.status == "findings") and ((.findings | length) > 0)) as $has_findings
    | (if $has_findings then .findings else [] end) as $findings
    | ($existing[0] // []) as $prior
    | (
        $prior
        | map(
            . as $c
            | ($c.body // "" | gsub("\r"; "")) as $body
            | (parse_finding_marker($body)) as $m
            | if $m != null then
                if $m.status == "open" then
                  {
                    id: $c.id,
                    body: $body,
                    key: $m.key,
                    first_sha: $m.first_sha,
                    last_sha: $m.last_sha,
                    legacy: false
                  }
                else
                  empty
                end
              else
                {
                  id: $c.id,
                  body: $body,
                  key: null,
                  first_sha: null,
                  last_sha: null,
                  legacy: true
                }
              end
          )
        | sort_by(.id)
      ) as $open_comments
    | ($open_comments | map(select(.legacy))) as $legacy_open
    | (
        $open_comments
        | map(select(.legacy | not))
        | group_by(.key)
        | map({
            key: .[0].key,
            canonical: .[-1],
            duplicates: .[:-1],
            first_sha: (map(.first_sha) | map(select(. != null)) | first // null),
            all: .
          })
      ) as $open_groups
    | ($open_groups | map({ (.key): . }) | add // {}) as $open_by_key
    | (
        $findings
        | map(. + { _key: finding_key })
        | group_by(._key)
        | map({ key: .[0]._key, items: map(del(._key)) })
      ) as $groups
    | ($groups | map(.key)) as $current_keys
    | {
        summary: (if $has_findings then render_summary($repo; $sha; $short; $findings) else "" end),
        create: [
          $groups[]
          | select($open_by_key[.key] == null)
          | render_open_comment($repo; $sha; $short; $short; .key; .items)
        ],
        patch: (
          [
            $groups[]
            | ($open_by_key[.key]) as $og
            | select($og != null)
            | ($og.first_sha // $short) as $first
            | (render_open_comment($repo; $sha; $first; $short; .key; .items)) as $updated
            | (
                (if $updated != $og.canonical.body then [{ id: $og.canonical.id, body: $updated }] else [] end)
                + ($og.duplicates | map({ id: .id, body: render_closed_comment(.; $short; "Superseded"; "superseded by newer review comment on") }))
              )
            | .[]
          ]
          + [
            $open_groups[]
            | select((.key as $k | $current_keys | index($k)) == null)
            | .all[]
            | { id: .id, body: render_closed_comment(.; $short; "Resolved"; "no longer triggered on") }
          ]
          + [
            $legacy_open[]
            | if $has_findings then
                { id: .id, body: render_closed_comment(.; $short; "Superseded"; "superseded by per-finding review comments on") }
              else
                { id: .id, body: render_closed_comment(.; $short; "Resolved"; "no longer triggered on") }
              end
          ]
        )
      }
  end
