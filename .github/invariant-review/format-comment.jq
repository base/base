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

def render_item($repo; $sha):
  "#### " + (if .verdict == "violation" then "Violation" else "Doubt" end)
  + " · `" + (.invariant | clean(64)) + "` — " + (.title | clean(140)) + "\n"
  + "- **Location:** [`" + (.file | clean(200)) + ":" + (.line | tostring) + "`]"
  + "(https://github.com/" + $repo + "/blob/" + $sha + "/" + (.file | @uri) + "#L" + (.line | tostring) + ")\n"
  + "- **Why:** " + (.summary | clean(900)) + "\n"
  + "- **Check / Fix:** " + (.resolve | clean(400));

def footer:
  "---\n*Advisory check against `docs/invariants/*.md` on the base branch. Does not block merge.*";

def render_comment($repo; $sha; $short; $key; $items):
  ($items | length) as $n
  | "<!-- INVARIANT_REVIEW_SUMMARY -->\n"
  + "<!-- INVARIANT_REVIEW_FINDING status=open key=" + $key + " -->\n"
  + "### Invariant Review — Manual Security Review Requested\n\n"
  + "Automated invariant review (`" + $short + "`) flagged **" + ($n | tostring) + "** item(s) requiring manual review:\n\n"
  + ($items | map(render_item($repo; $sha)) | join("\n\n")) + "\n\n"
  + footer;

def render_summary($repo; $sha; $short; $items):
  ($items | length) as $n
  | "### Invariant Review — Manual Security Review Requested\n\n"
  + "Automated invariant review (`" + $short + "`) flagged **" + ($n | tostring) + "** item(s) requiring manual review:\n\n"
  + ($items | map(render_item($repo; $sha)) | join("\n\n")) + "\n\n"
  + footer;

def parse_finding_marker($body):
  ($body | capture("<!-- INVARIANT_REVIEW_FINDING status=(?<status>open|resolved) key=(?<key>[A-Za-z0-9+/=]+) -->") // null);

def mark_closed($raw_body; $short; $heading; $note_prefix):
  ($raw_body | gsub("\r"; "")) as $body
  | (($body | capture("Automated invariant review \\(`(?<orig>[0-9a-fA-F]+)`\\)") // {orig: "earlier commit"}).orig) as $orig
  | (
      if ($body | contains("<!-- INVARIANT_REVIEW_FINDING status=open ")) then
        ($body | sub("<!-- INVARIANT_REVIEW_FINDING status=open "; "<!-- INVARIANT_REVIEW_FINDING status=resolved "))
      else
        ($body | sub("<!-- INVARIANT_REVIEW_SUMMARY -->"; "<!-- INVARIANT_REVIEW_SUMMARY -->\n<!-- INVARIANT_REVIEW_FINDING status=resolved key=legacy -->"))
      end
    )
  | sub("### Invariant Review — Manual Security Review Requested"; "### Invariant Review — " + $heading + " (`" + $short + "`)")
  | sub("Automated invariant review \\(`[0-9a-fA-F]+`\\) flagged [^\\n]+"; "*(Original finding from `" + $orig + "` — " + $note_prefix + " `" + $short + "`.)*");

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
                if $m.status == "open" then {id: $c.id, body: $body, key: $m.key, legacy: false} else empty end
              else
                {id: $c.id, body: $body, key: null, legacy: true}
              end
          )
      ) as $open_comments
    | (
        $findings
        | map(. + { _key: finding_key })
        | group_by(._key)
        | map({ key: .[0]._key, items: map(del(._key)) })
      ) as $groups
    | ($groups | map(.key)) as $current_keys
    | ($open_comments | map(select(.key != null) | {(.key): .}) | add // {}) as $open_by_key
    | {
        summary: (if $has_findings then render_summary($repo; $sha; $short; $findings) else "" end),
        create: [
          $groups[]
          | select($open_by_key[.key] == null)
          | render_comment($repo; $sha; $short; .key; .items)
        ],
        patch: (
          [
            $groups[]
            | ($open_by_key[.key]) as $open
            | select($open != null)
            | (render_comment($repo; $sha; $short; .key; .items)) as $updated
            | select($updated != $open.body)
            | { id: $open.id, body: $updated }
          ]
          + [
            $open_comments[]
            | if .legacy then
                if $has_findings then
                  { id: .id, body: mark_closed(.body; $short; "Superseded"; "superseded by per-finding review comments on") }
                else
                  { id: .id, body: mark_closed(.body; $short; "Resolved"; "no longer triggered on") }
                end
              elif ((.key as $k | $current_keys | index($k)) == null) then
                { id: .id, body: mark_closed(.body; $short; "Resolved"; "no longer triggered on") }
              else
                empty
              end
          ]
        )
      }
  end
