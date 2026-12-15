# Shared marker parsing, body extraction, and canonical open-comment grouping
# used by both review.sh and format-comment.jq.

def body_start: "<!-- INVARIANT_REVIEW_BODY_START -->";
def body_end: "<!-- INVARIANT_REVIEW_BODY_END -->";

def decode_key_file($key):
  (($key | try (@base64d | fromjson) catch null)
    | if (type == "array" and length == 2 and (.[1] | type == "string")) then
        (.[1] | gsub("^\\./+"; ""))
      else null
      end);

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

def canonical_open_groups:
  map(
    . as $c
    | ($c.body // "" | gsub("\r"; "")) as $body
    | (parse_finding_marker($body)) as $m
    | select($m != null and $m.status == "open")
    | {
        id: ($c.id // 0),
        body: $body,
        key: $m.key,
        file_b64: ($m.file // null),
        first_sha: $m.first_sha,
        last_sha: $m.last_sha
      }
  )
  | sort_by(.id)
  | group_by(.key)
  | map({
      key: .[0].key,
      canonical: .[-1],
      duplicates: .[:-1],
      first_sha: (map(.first_sha) | map(select(. != null)) | first // null),
      all: .
    });
