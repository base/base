#!/usr/bin/env bash
set -euo pipefail

# Run the invariant review pipeline against base..head in the current checkout.
# Usage: .github/invariant-review/review.sh <base_ref> <head_ref> <out_dir>
#
# Env overrides:
#   INVARIANT_REVIEW_MODEL   (default: claude-opus-5-5)
#   INVARIANTS_REV           (default: <base_ref>; set HEAD to test new docs)
#   CLAUDE_BIN               (default: claude)
#   PRIOR_COMMENTS_JSON      (optional path to JSON array of existing bot comments)

base="${1:?usage: review.sh <base_ref> <head_ref> <out_dir>}"
head="${2:?usage: review.sh <base_ref> <head_ref> <out_dir>}"
out="${3:?usage: review.sh <base_ref> <head_ref> <out_dir>}"

here="$(cd "$(dirname "$0")" && pwd)"
model="${INVARIANT_REVIEW_MODEL:-claude-opus-5-5}"
inv_rev="${INVARIANTS_REV:-$base}"
claude="${CLAUDE_BIN:-claude}"
timeout_bin="$(command -v timeout || command -v gtimeout || true)"
prior_comments="${PRIOR_COMMENTS_JSON:-}"

mkdir -p "$out/invariants"
rm -f "$out/findings.json" "$out/hunter.json" "$out/skeptic.json" "$out/candidates.json" \
  "$out/prior-open.json" "$out/invariant-lines.json" "$out/invariant-docs.json"

finish() {
  local status="$1"
  local note="${2:-}"
  jq -n --arg s "$status" '{status: $s, findings: []}' > "$out/findings.json"
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    if [ -n "$note" ]; then
      echo "Invariant review: **$status** ($note)" >> "$GITHUB_STEP_SUMMARY"
    else
      echo "Invariant review: **$status**" >> "$GITHUB_STEP_SUMMARY"
    fi
  fi
  exit 0
}

run_agent() {
  local name="$1" effort="$2" tools="$3" max_turns="$4" minutes="$5" prompt_file="$6"
  local rc=0
  local -a cmd=("$claude" -p
    --model "$model"
    --effort "$effort"
    --output-format json
    --json-schema "$(cat "$here/$name.schema.json")"
    --restricted
    --tools "$tools"
    --permission-mode dontAsk
    --strict-mcp-config
    --add-dir "$out"
    --max-turns "$max_turns")

  if [ -n "$timeout_bin" ]; then
    "$timeout_bin" "${minutes}m" "${cmd[@]}" < "$prompt_file" > "$out/$name.raw.json" || rc=$?
  else
    "${cmd[@]}" < "$prompt_file" > "$out/$name.raw.json" || rc=$?
  fi

  if [ "$rc" -ne 0 ] || [ ! -s "$out/$name.raw.json" ] || ! jq -e '.subtype == "success" and (.is_error | not) and (.structured_output != null)' "$out/$name.raw.json" > /dev/null 2>&1; then
    echo "::error::Invariant review step '$name' failed (rc=$rc)." >&2
    jq -c '{subtype, is_error, num_turns, result}' "$out/$name.raw.json" 2>&1 || true
    exit 1
  fi
  jq '.structured_output' "$out/$name.raw.json" > "$out/$name.json"
}

# 1. Materialize diff and base-branch invariant docs.
git diff --no-renames "$base" "$head" > "$out/pr.diff"
git diff --no-renames --name-only "$base" "$head" > "$out/files.txt"

rm -f "$out/invariants/"*.md
if git rev-parse -q --verify "$inv_rev:docs/invariants" > /dev/null 2>&1; then
  inv_files="$(git ls-tree --name-only "$inv_rev:docs/invariants" | grep '\.md$' || true)"
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    git show "$inv_rev:docs/invariants/$f" > "$out/invariants/$f"
  done <<< "$inv_files"
fi

all_docs=()
for f in "$out/invariants/"*.md; do
  [ -f "$f" ] && all_docs+=("$(basename "$f")")
done
(( ${#all_docs[@]} > 0 )) || finish "skipped" "no invariant docs"
[ -s "$out/files.txt" ] || finish "clean" "empty diff"

# Deterministic fast-path for docs-only / markdown-only / .github-only PRs.
grep -qvE '^(docs/|\.github/)|\.md$' "$out/files.txt" || finish "clean" "no code changes"

inv_sha="$(git rev-parse "$inv_rev")"

# Map "<doc>#<num>" -> {file, line} and "<doc>" -> file for deterministic invariant reflinks.
for f in "$out/invariants/"*.md; do
  [ -f "$f" ] || continue
  doc="$(basename "$f" .md)"
  awk -v doc="$doc" '
    /^[0-9]+\.[[:space:]]/ {
      n = $1
      sub(/\..*/, "", n)
      k = doc "#" n
      if (!seen[k]++) printf "%s\tdocs/invariants/%s.md\t%d\n", k, doc, NR
    }
  ' "$f"
done | jq -R -s '
  split("\n")
  | map(select(length > 0) | split("\t") | { key: .[0], value: { file: .[1], line: (.[2] | tonumber) } })
  | from_entries
' > "$out/invariant-lines.json"

for f in "$out/invariants/"*.md; do
  [ -f "$f" ] || continue
  doc="$(basename "$f" .md)"
  printf '%s\tdocs/invariants/%s.md\n' "$doc" "$doc"
done | jq -R -s '
  split("\n")
  | map(select(length > 0) | split("\t") | { key: .[0], value: .[1] })
  | from_entries
' > "$out/invariant-docs.json"

# Extract canonical currently-open keyed findings from prior PR comments so Skeptic re-verifies
# them even if Hunter does not rediscover them on a later push.
if [ -n "$prior_comments" ] && [ -s "$prior_comments" ]; then
  jq '
    def body_start: "<!-- INVARIANT_REVIEW_BODY_START -->";
    def body_end: "<!-- INVARIANT_REVIEW_BODY_END -->";
    def extract_body($b):
      if (($b | contains(body_start + "\n")) and ($b | contains("\n" + body_end))) then
        ($b | split(body_start + "\n")[1] | split("\n" + body_end)[0])
      else
        ($b | sub("^<!-- INVARIANT_REVIEW_SUMMARY -->\\n*"; "") | split("\n\n---\n")[0] | split("\n\n<sub>")[0])
      end;
    [
      .[]
      | (.body // "" | gsub("\r"; "")) as $body
      | ($body | capture("<!-- INVARIANT_REVIEW_FINDING status=(?<status>open|resolved) key=(?<key>[A-Za-z0-9+/=]+)(?: first_sha=[0-9a-fA-F]+)?(?: last_sha=[0-9a-fA-F]+)?(?: resolved_sha=[0-9a-fA-F]+)?(?: file=(?<file>[A-Za-z0-9+/=]+))? -->") // null) as $m
      | select($m != null and $m.status == "open")
      | (($m.key | try (@base64d | fromjson) catch null)) as $pair
      | select(
          ($pair | type == "array" and length == 2)
          and ($pair[0] | type == "string" and test("^[a-z0-9-]+#[0-9]+$"))
          and ($pair[1] | type == "string" and test("^[A-Za-z0-9_./-]+$"))
        )
      | (if ($m.file // "") != "" then ($m.file | try @base64d catch null) else null end) as $cur_raw
      | (
          if ($cur_raw | type == "string" and test("^[A-Za-z0-9_./-]+$") and (gsub("^\\./+"; "") | length > 0)) then
            ($cur_raw | gsub("^\\./+"; ""))
          else
            ($pair[1] | gsub("^\\./+"; ""))
          end
        ) as $cur_file
      | {
          id: (.id // 0),
          key: $m.key,
          invariant: $pair[0],
          file: $cur_file,
          body: extract_body($body)
        }
    ]
    | sort_by(.id)
    | group_by(.key)
    | map(.[-1])
    | sort_by(.id)
    | .[-10:]
  ' "$prior_comments" > "$out/prior-open.json"
else
  echo '[]' > "$out/prior-open.json"
fi

# 2. Hunter: inspect diff + ALL invariant docs + full post-PR repository read-only.
{
  cat "$here/hunter.md"
  printf '\n# Inputs\n'
  printf -- '- Changed files: %s/files.txt\n' "$out"
  printf -- '- Diff: %s/pr.diff\n' "$out"
  printf -- '- Invariant documents in %s/invariants/: %s\n' "$out" "${all_docs[*]}"
  printf -- '- Post-PR repository: current working directory\n'
} > "$out/hunter.prompt.txt"

run_agent hunter high "Read,Grep,Glob" 60 20 "$out/hunter.prompt.txt"

hunter_count="$(jq '.candidates | length' "$out/hunter.json")"

# 3. Build unified candidate list: Hunter findings + any un-rediscovered prior open findings.
jq --slurpfile prior "$out/prior-open.json" '
  def norm_file: gsub("^\\./+"; "");
  def pair_key($inv; $file): ($inv + "\u0000" + ($file | norm_file));
  ($prior[0] | map({ (pair_key(.invariant; .file)): { key: .key, body: .body } }) | add // {}) as $prior_by_pair
  | (
      [
        .candidates[]
        | (pair_key(.invariant; .file)) as $pk
        | {
            source: "hunter",
            invariant: .invariant,
            file: (.file | norm_file),
            line: .line,
            title: .title,
            scenario: .scenario,
            path: .path,
            why_new: .why_new
          }
          + (if .open_fact then {open_fact: .open_fact} else {} end)
          + (if $prior_by_pair[$pk] != null then {prior_key: $prior_by_pair[$pk].key, prior_finding: $prior_by_pair[$pk].body} else {} end)
      ]
    ) as $from_hunter
  | ($from_hunter | map(.prior_key // empty)) as $matched_prior_keys
  | (
      [
        $prior[0][]
        | .key as $k
        | select(($matched_prior_keys | index($k)) == null)
        | {
            source: "prior_open",
            prior_key: .key,
            invariant: .invariant,
            file: (.file | norm_file),
            prior_finding: .body
          }
      ]
    ) as $from_prior
  | ($from_hunter + $from_prior)
  | to_entries
  | map(.value + { index: .key })
' "$out/hunter.json" > "$out/candidates.json"

cand_count="$(jq 'length' "$out/candidates.json")"
reverify_count="$(jq '[.[] | select(.source == "prior_open")] | length' "$out/candidates.json")"
if [ "$cand_count" -eq 0 ]; then
  finish "clean"
fi

# 4. Skeptic: independent fresh session verifies Hunter candidates and re-verifies prior open findings.
{
  cat "$here/skeptic.md"
  printf '\n# Inputs\n'
  printf -- '- Candidates: %s/candidates.json\n' "$out"
  printf -- '- Changed files: %s/files.txt\n' "$out"
  printf -- '- Diff: %s/pr.diff\n' "$out"
  printf -- '- Invariant documents in %s/invariants/: %s\n' "$out" "${all_docs[*]}"
  printf -- '- Post-PR repository: current working directory\n'
} > "$out/skeptic.prompt.txt"

skeptic_turns=45
skeptic_minutes=15
if [ "$cand_count" -gt 5 ]; then
  skeptic_turns=$((45 + (cand_count - 5) * 6))
  if [ "$skeptic_turns" -gt 90 ]; then skeptic_turns=90; fi
  skeptic_minutes=20
fi
run_agent skeptic high "Read,Grep,Glob" "$skeptic_turns" "$skeptic_minutes" "$out/skeptic.prompt.txt"

# Fail closed if Skeptic did not cover every candidate index 0..N-1 exactly once.
jq -e --slurpfile c "$out/candidates.json" \
  '([.verdicts[].index] | sort) == [range($c[0] | length)]' "$out/skeptic.json" > /dev/null \
  || { echo "::error::Invariant review: skeptic verdicts do not cover each candidate exactly once." >&2; exit 1; }

# Merge surviving verdicts with original invariant IDs and deterministic invariant doc line links.
jq \
  --arg inv_sha "$inv_sha" \
  --slurpfile c "$out/candidates.json" \
  --slurpfile inv_lines "$out/invariant-lines.json" \
  --slurpfile inv_docs "$out/invariant-docs.json" '
  def norm_file: gsub("^\\./+"; "");
  def pair_key($inv; $file): ($inv + "\u0000" + ($file | norm_file));
  [
    .verdicts[]
    | select(.verdict == "violation" or .verdict == "doubt")
    | . as $v
    | ($c[0][$v.index]) as $cand
    | ($inv_lines[0][$cand.invariant]) as $loc
    | ($inv_docs[0][($cand.invariant | split("#")[0])]) as $fallback_file
    | {
        invariant: $cand.invariant,
        invariant_file: ($loc.file // $fallback_file // null),
        invariant_line: ($loc.line // null),
        comment_key: ($cand.prior_key // null),
        verdict: $v.verdict,
        title: $v.title,
        file: ($v.file | norm_file),
        line: $v.line,
        summary: $v.summary,
        open_question: (if $v.verdict == "doubt" then ($v.open_question // "") else "" end)
      }
  ]
  | (map(select(.comment_key != null) | { (pair_key(.invariant; .file)): .comment_key }) | add // {}) as $key_by_pair
  | map(
      if .comment_key == null and $key_by_pair[pair_key(.invariant; .file)] != null then
        .comment_key = $key_by_pair[pair_key(.invariant; .file)]
      else .
      end
    )
  | reduce .[] as $item (
      { seen: {}, items: [] };
      (($item.comment_key // "") + "\u0000" + $item.invariant + "\u0000" + $item.file + "\u0000" + ($item.line | tostring)) as $dk
      | if .seen[$dk] then .
        else { seen: (.seen + { ($dk): true }), items: (.items + [$item]) }
        end
    )
  | .items
  | {
      status: (if length > 0 then "findings" else "clean" end),
      inv_rev_sha: $inv_sha,
      findings: .
    }
' "$out/skeptic.json" > "$out/findings.json"

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  final_status="$(jq -r '.status' "$out/findings.json")"
  final_count="$(jq '.findings | length' "$out/findings.json")"
  if [ "$reverify_count" -gt 0 ]; then
    echo "Invariant review: **$final_status** ($final_count surviving of $cand_count candidates: $hunter_count hunter, $reverify_count re-verified)" >> "$GITHUB_STEP_SUMMARY"
  else
    echo "Invariant review: **$final_status** ($final_count surviving of $cand_count candidates)" >> "$GITHUB_STEP_SUMMARY"
  fi
fi
