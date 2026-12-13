#!/usr/bin/env bash
set -euo pipefail

# Run the invariant review pipeline against base..head in the current checkout.
# Usage: .github/invariant-review/review.sh <base_ref> <head_ref> <out_dir>
#
# Env overrides:
#   INVARIANT_REVIEW_MODEL   (default: claude-opus-5-5)
#   INVARIANTS_REV           (default: <base_ref>; set HEAD to test new docs)
#   CLAUDE_BIN               (default: claude)

base="${1:?usage: review.sh <base_ref> <head_ref> <out_dir>}"
head="${2:?usage: review.sh <base_ref> <head_ref> <out_dir>}"
out="${3:?usage: review.sh <base_ref> <head_ref> <out_dir>}"

here="$(cd "$(dirname "$0")" && pwd)"
model="${INVARIANT_REVIEW_MODEL:-claude-opus-5-5}"
inv_rev="${INVARIANTS_REV:-$base}"
claude="${CLAUDE_BIN:-claude}"
timeout_bin="$(command -v timeout || command -v gtimeout || true)"

mkdir -p "$out/invariants"
rm -f "$out/findings.json" "$out/hunter.json" "$out/skeptic.json" "$out/candidates.json"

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

# 2. Hunter: inspect diff + ALL invariant docs + full post-PR repository read-only.
{
  cat "$here/hunter.md"
  printf '\n# Inputs\n'
  printf -- '- Diff: %s/pr.diff\n' "$out"
  printf -- '- Invariant documents in %s/invariants/: %s\n' "$out" "${all_docs[*]}"
  printf -- '- Post-PR repository: current working directory\n'
} > "$out/hunter.prompt.txt"

run_agent hunter high "Read,Grep,Glob" 60 20 "$out/hunter.prompt.txt"

cand_count="$(jq '.candidates | length' "$out/hunter.json")"
if [ "$cand_count" -eq 0 ]; then
  finish "clean"
fi

# 3. Skeptic: independent fresh session tries to disprove every candidate.
jq '[.candidates | to_entries[] | {index: .key, invariant: .value.invariant, file: .value.file, line: .value.line, title: .value.title, scenario: .value.scenario, path: .value.path, why_new: .value.why_new} + (if .value.open_fact then {open_fact: .value.open_fact} else {} end)]' \
  "$out/hunter.json" > "$out/candidates.json"

{
  cat "$here/skeptic.md"
  printf '\n# Inputs\n'
  printf -- '- Candidates: %s/candidates.json\n' "$out"
  printf -- '- Diff: %s/pr.diff\n' "$out"
  printf -- '- Invariant documents in %s/invariants/: %s\n' "$out" "${all_docs[*]}"
  printf -- '- Post-PR repository: current working directory\n'
} > "$out/skeptic.prompt.txt"

run_agent skeptic high "Read,Grep,Glob" 45 15 "$out/skeptic.prompt.txt"

# Fail closed if Skeptic did not cover every candidate index 0..N-1 exactly once.
jq -e --slurpfile c "$out/candidates.json" \
  '([.verdicts[].index] | sort) == [range($c[0] | length)]' "$out/skeptic.json" > /dev/null \
  || { echo "::error::Invariant review: skeptic verdicts do not cover each candidate exactly once." >&2; exit 1; }

# Merge surviving verdicts with original invariant IDs.
jq --slurpfile c "$out/candidates.json" '
  [
    .verdicts[]
    | select(.verdict == "violation" or .verdict == "doubt")
    | . as $v
    | ($c[0][$v.index]) as $cand
    | {
        invariant: $cand.invariant,
        verdict: $v.verdict,
        title: $v.title,
        file: $v.file,
        line: $v.line,
        summary: $v.summary,
        resolve: $v.resolve
      }
  ]
  | {
      status: (if length > 0 then "findings" else "clean" end),
      findings: .
    }
' "$out/skeptic.json" > "$out/findings.json"

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  final_status="$(jq -r '.status' "$out/findings.json")"
  final_count="$(jq '.findings | length' "$out/findings.json")"
  echo "Invariant review: **$final_status** ($final_count surviving of $cand_count candidates)" >> "$GITHUB_STEP_SUMMARY"
fi
