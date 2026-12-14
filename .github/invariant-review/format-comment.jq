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
  | if length <= n then .
    else
      .[0:(n + 1)]
      | (if test("[[:space:]][^[:space:]]*$") then sub("[[:space:]][^[:space:]]*$"; "") else .[0:n] end)
      | sub("[[:space:]]+$"; "") + "…"
    end;

def uri_path:
  tostring | gsub("^\\./+"; "") | split("/") | map(@uri) | join("/");

def finding_key:
  if (.comment_key // "") != "" then .comment_key
  else [(.invariant | clean(64)), (.file | gsub("^\\./+"; "") | clean(200))] | tojson | @base64
  end;

def decode_key_file($key):
  (($key | try (@base64d | fromjson) catch null)
    | if (type == "array" and length == 2 and (.[1] | type == "string")) then
        (.[1] | gsub("^\\./+"; ""))
      else null
      end);

def body_start: "<!-- INVARIANT_REVIEW_BODY_START -->";
def body_end: "<!-- INVARIANT_REVIEW_BODY_END -->";

def render_invariant_ref($repo; $inv_sha):
  (.invariant | clean(64)) as $id
  | if ((.invariant_file // "") != "" and ($inv_sha // "") != "") then
      (if ((.invariant_line | type) == "number" and .invariant_line >= 1) then "#L" + (.invariant_line | tostring) else "" end) as $lsuf
      | "[`" + $id + "`](https://github.com/" + $repo + "/blob/" + $inv_sha + "/" + (.invariant_file | uri_path) + $lsuf + ")"
    else
      "`" + $id + "`"
    end;

def render_item($repo; $sha; $inv_sha):
  ((.open_question // "") | gsub("^\\s+|\\s+$"; "")) as $oq
  | "**" + (if .verdict == "violation" then "Violation" else "Doubt" end)
    + " · " + render_invariant_ref($repo; $inv_sha) + "** — " + (.title | gsub("[[:space:]]+"; " ") | gsub("^ | $"; "") | clean(200))
    + " ([`" + (.file | gsub("^\\./+"; "") | clean(200)) + ":" + (.line | tostring) + "`]"
    + "(https://github.com/" + $repo + "/blob/" + $sha + "/" + (.file | uri_path) + "#L" + (.line | tostring) + "))\n\n"
    + (.summary | clean(4000))
    + (if (.verdict == "doubt" and ($oq | length) > 0) then "\n\n**Open question:** " + ($oq | clean(1000)) else "" end);

def render_open_comment($repo; $sha; $inv_sha; $first; $last; $key; $items):
  (
    if $first == $last then
      "<sub>Invariant review (advisory) · `" + $last + "`</sub>"
    else
      "<sub>Invariant review (advisory) · first flagged `" + $first + "`, still present `" + $last + "`</sub>"
    end
  ) as $meta
  | ($items[0].file // "" | gsub("^\\./+"; "") | clean(200)) as $cur_file
  | (decode_key_file($key)) as $key_file
  | (if ($cur_file != "" and $key_file != null and $cur_file != $key_file) then " file=" + ($cur_file | @base64) else "" end) as $file_attr
  | "<!-- INVARIANT_REVIEW_SUMMARY -->\n"
  + "<!-- INVARIANT_REVIEW_FINDING status=open key=" + $key + " first_sha=" + $first + " last_sha=" + $last + $file_attr + " -->\n"
  + body_start + "\n"
  + ($items | map(render_item($repo; $sha; $inv_sha)) | join("\n\n---\n\n")) + "\n"
  + body_end + "\n\n"
  + $meta;

def render_summary($repo; $sha; $inv_sha; $short; $items):
  ($items | map(render_item($repo; $sha; $inv_sha)) | join("\n\n---\n\n"))
  + "\n\n<sub>Invariant review (advisory) · `" + $short + "`</sub>";

def parse_finding_marker($body):
  (
    $body
    | capture("<!-- INVARIANT_REVIEW_FINDING status=(?<status>open|resolved) key=(?<key>[A-Za-z0-9+/=]+)(?: first_sha=(?<first_sha>[0-9a-fA-F]+))?(?: last_sha=(?<last_sha>[0-9a-fA-F]+))?(?: resolved_sha=(?<resolved_sha>[0-9a-fA-F]+))?(?: file=(?<file>[A-Za-z0-9+/=]+))? -->")
  ) // null;

def extract_body($body):
  if (($body | contains(body_start + "\n")) and ($body | contains("\n" + body_end))) then
    ($body | split(body_start + "\n")[1] | split("\n" + body_end)[0])
  elif ($body | contains("\n#### ")) then
    ($body | split("\n#### ")[1:] | join("\n#### ") | "#### " + . | split("\n\n---\n")[0] | split("\n\n<sub>")[0])
  else
    ($body | sub("^<!-- INVARIANT_REVIEW_SUMMARY -->\\n*"; "") | split("\n\n---\n")[0] | split("\n\n<sub>")[0])
  end;

def render_closed_comment($comment; $short; $heading; $reason):
  ($comment.key // "legacy") as $key
  | ($comment.first_sha) as $first
  | ($comment.last_sha // $comment.first_sha) as $last
  | (
      if ($first != null and $last != null) then
        if $first == $last then
          "**" + $heading + " (`" + $short + "`)** — " + $reason + " (first flagged `" + $first + "`)."
        else
          "**" + $heading + " (`" + $short + "`)** — " + $reason + " (first flagged `" + $first + "`, last seen `" + $last + "`)."
        end
      else
        "**" + $heading + " (`" + $short + "`)** — " + $reason + "."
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
  + $note + "\n\n"
  + body_start + "\n"
  + extract_body($comment.body) + "\n"
  + body_end + "\n\n"
  + "<sub>Invariant review (advisory)</sub>";

($sha[0:12]) as $short
| (.inv_rev_sha // "") as $inv_sha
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
        summary: (if $has_findings then render_summary($repo; $sha; $inv_sha; $short; $findings) else "" end),
        create: [
          $groups[]
          | select($open_by_key[.key] == null)
          | render_open_comment($repo; $sha; $inv_sha; $short; $short; .key; .items)
        ],
        patch: (
          [
            $groups[]
            | ($open_by_key[.key]) as $og
            | select($og != null)
            | ($og.first_sha // $short) as $first
            | (render_open_comment($repo; $sha; $inv_sha; $first; $short; .key; .items)) as $updated
            | (
                (if $updated != $og.canonical.body then [{ id: $og.canonical.id, body: $updated }] else [] end)
                + ($og.duplicates | map({ id: .id, body: render_closed_comment(.; $short; "Superseded"; "superseded by newer review comment") }))
              )
            | .[]
          ]
          + [
            $open_groups[]
            | select((.key as $k | $current_keys | index($k)) == null)
            | .all[]
            | { id: .id, body: render_closed_comment(.; $short; "Resolved"; "no longer triggered") }
          ]
          + [
            $legacy_open[]
            | if $has_findings then
                { id: .id, body: render_closed_comment(.; $short; "Superseded"; "superseded by per-finding review comments") }
              else
                { id: .id, body: render_closed_comment(.; $short; "Resolved"; "no longer triggered") }
              end
          ]
        )
      }
  end
