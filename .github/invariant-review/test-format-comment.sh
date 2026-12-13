#!/usr/bin/env bash
set -euo pipefail

# Self-contained regression tests for format-comment.jq and review.sh pre-checks.
here="$(cd "$(dirname "$0")" && pwd)"
jq_script="$here/format-comment.jq"
review_sh="$here/review.sh"
repo="base/base"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

pass=0
fail() {
  echo "FAIL: $*" >&2
  exit 1
}

assert_eq() {
  local label="$1" actual="$2" expected="$3"
  if [ "$actual" != "$expected" ]; then
    fail "$label: expected '$expected', got '$actual'"
  fi
}

assert_contains() {
  local label="$1" haystack="$2" needle="$3"
  if [[ "$haystack" != *"$needle"* ]]; then
    fail "$label: expected output to contain '$needle'"
  fi
}

assert_not_contains() {
  local label="$1" haystack="$2" needle="$3"
  if [[ "$haystack" == *"$needle"* ]]; then
    fail "$label: expected output NOT to contain '$needle'"
  fi
}

run_plan() {
  local sha="$1" findings_json="$2" existing_json="$3"
  printf '%s' "$existing_json" > "$tmp/existing.json"
  printf '%s' "$findings_json" | jq -f "$jq_script" \
    --arg repo "$repo" \
    --arg sha "$sha" \
    --slurpfile existing "$tmp/existing.json"
}

sha1="111111111111aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
sha2="222222222222bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
sha3="333333333333cccccccccccccccccccccccccccc"
sha4="444444444444dddddddddddddddddddddddddddd"
sha5="555555555555eeeeeeeeeeeeeeeeeeeeeeeeeeee"
sha6="666666666666ffffffffffffffffffffffffffff"

f1='{"invariant":"trie#4","verdict":"violation","title":"Forged snapshot bounds","file":"crates/proof/server.rs","line":210,"summary":"Unchecked client snapshot height","resolve":"Validate snapshot against tip"}'
f1_rebased='{"invariant":"trie#4","verdict":"violation","title":"Client snapshot unchecked","file":"./crates/proof/server.rs","line":225,"summary":"Still unchecked after rebase","resolve":"Validate snapshot height"}'
f2='{"invariant":"rpc#1","verdict":"doubt","title":"Exposed admin route","file":"crates/rpc/api.rs","line":42,"summary":"Mutating endpoint mounted on public transport","resolve":"Gate behind admin flag"}'

# 1. Clean PR with no prior comments -> noop
plan="$(run_plan "$sha1" '{"status":"clean","findings":[]}' '[]')"
assert_eq "clean summary" "$(jq -r '.summary' <<< "$plan")" ""
assert_eq "clean create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "clean patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 2. Initial finding -> creates 1 open comment with structured markers and populates summary
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"findings\":[$f1]}" '[]')"
assert_eq "initial create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "initial patch" "$(jq '.patch | length' <<< "$plan")" "0"
c1="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "initial marker" "$c1" "first_sha=111111111111 last_sha=111111111111 -->"
assert_contains "initial body start" "$c1" "<!-- INVARIANT_REVIEW_BODY_START -->"
assert_contains "initial summary" "$(jq -r '.summary' <<< "$plan")" "Forged snapshot bounds"
pass=$((pass + 1))

# 3. Exact same commit re-run -> noop (0 creates, 0 patches)
existing="$(jq -n --arg b "$c1" '[{id: 1001, body: $b}]')"
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"findings\":[$f1]}" "$existing")"
assert_eq "same-sha create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "same-sha patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 4. status=skipped with an open comment -> strict noop (never falsely resolves)
plan="$(run_plan "$sha2" '{"status":"skipped","findings":[]}' "$existing")"
assert_eq "skipped create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "skipped patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 5. Rebase / leading './' on same (invariant, file) -> 0 creates, 1 in-place patch preserving first_sha
plan="$(run_plan "$sha2" "{\"status\":\"findings\",\"findings\":[$f1_rebased]}" "$existing")"
assert_eq "rebase create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "rebase patch" "$(jq '.patch | length' <<< "$plan")" "1"
assert_eq "rebase patch id" "$(jq '.patch[0].id' <<< "$plan")" "1001"
c1_v2="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "rebase keeps first_sha" "$c1_v2" "first_sha=111111111111 last_sha=222222222222 -->"
assert_contains "rebase intro" "$c1_v2" "first flagged on \`111111111111\`, still active on \`222222222222\`"
assert_contains "rebase line link" "$c1_v2" "/blob/$sha2/"
pass=$((pass + 1))

# 6. Second concurrent finding -> creates 1 new comment while refreshing existing comment
existing="$(jq -n --arg b "$c1_v2" '[{id: 1001, body: $b}]')"
plan="$(run_plan "$sha3" "{\"status\":\"findings\",\"findings\":[$f1_rebased,$f2]}" "$existing")"
assert_eq "second create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "second patch" "$(jq '.patch | length' <<< "$plan")" "1"
c1_v3="$(jq -r '.patch[0].body' <<< "$plan")"
c2="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "c2 marker" "$c2" "first_sha=333333333333 last_sha=333333333333 -->"
assert_contains "c2 content" "$c2" "Exposed admin route"
pass=$((pass + 1))

# 7. Partial fix: F1 clears, F2 remains -> F1 marked Resolved with first_sha & last_sha, F2 stays open
existing="$(jq -n --arg b1 "$c1_v3" --arg b2 "$c2" '[{id: 1001, body: $b1}, {id: 1002, body: $b2}]')"
plan="$(run_plan "$sha4" "{\"status\":\"findings\",\"findings\":[$f2]}" "$existing")"
assert_eq "partial create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "partial patch" "$(jq '.patch | length' <<< "$plan")" "2"
c1_resolved="$(jq -r '.patch[] | select(.id == 1001) | .body' <<< "$plan")"
c2_v2="$(jq -r '.patch[] | select(.id == 1002) | .body' <<< "$plan")"
assert_contains "f1 resolved status" "$c1_resolved" "status=resolved "
assert_contains "f1 resolved shas" "$c1_resolved" "first_sha=111111111111 last_sha=333333333333 resolved_sha=444444444444 -->"
assert_contains "f1 resolved note" "$c1_resolved" "First flagged on \`111111111111\`, last seen on \`333333333333\` — no longer triggered on \`444444444444\`"
assert_contains "f1 preserves body" "$c1_resolved" "Client snapshot unchecked"
assert_contains "f2 stays open" "$c2_v2" "status=open "
pass=$((pass + 1))

# 8. Full fix: F2 clears -> F2 marked Resolved, already-resolved F1 untouched
existing="$(jq -n --arg b1 "$c1_resolved" --arg b2 "$c2_v2" '[{id: 1001, body: $b1}, {id: 1002, body: $b2}]')"
plan="$(run_plan "$sha5" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "full-fix create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "full-fix patch" "$(jq '.patch | length' <<< "$plan")" "1"
assert_eq "full-fix patch id" "$(jq '.patch[0].id' <<< "$plan")" "1002"
c2_resolved="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "f2 resolved" "$c2_resolved" "### Invariant Review — Resolved (\`555555555555\`)"
pass=$((pass + 1))

# 9. Subsequent clean push -> noop (resolved comments never touched again)
existing="$(jq -n --arg b1 "$c1_resolved" --arg b2 "$c2_resolved" '[{id: 1001, body: $b1}, {id: 1002, body: $b2}]')"
plan="$(run_plan "$sha6" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "post-clean create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "post-clean patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 10. Regression: F1 reintroduced after resolution -> posts brand-new comment with fresh first_sha
plan="$(run_plan "$sha6" "{\"status\":\"findings\",\"findings\":[$f1]}" "$existing")"
assert_eq "regression create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "regression patch" "$(jq '.patch | length' <<< "$plan")" "0"
c3="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "regression fresh first_sha" "$c3" "first_sha=666666666666 last_sha=666666666666 -->"
pass=$((pass + 1))

# 11. Duplicate open comments sharing the same key -> keeps highest id, preserves earliest first_sha, supersedes older duplicate
existing="$(jq -n --arg b1 "$c1" --arg b2 "$c1_v2" '[{id: 2001, body: $b1}, {id: 2002, body: $b2}]')"
plan="$(run_plan "$sha3" "{\"status\":\"findings\",\"findings\":[$f1_rebased]}" "$existing")"
assert_eq "dup create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "dup patch count" "$(jq '.patch | length' <<< "$plan")" "2"
dup_old="$(jq -r '.patch[] | select(.id == 2001) | .body' <<< "$plan")"
dup_canon="$(jq -r '.patch[] | select(.id == 2002) | .body' <<< "$plan")"
assert_contains "dup old superseded" "$dup_old" "### Invariant Review — Superseded (\`333333333333\`)"
assert_contains "dup old status" "$dup_old" "status=resolved "
assert_contains "dup canon open" "$dup_canon" "status=open "
assert_contains "dup canon first_sha" "$dup_canon" "first_sha=111111111111 last_sha=333333333333 -->"
pass=$((pass + 1))

# 12. Closing a keyed comment does not depend on exact heading/intro wording
custom_open="${c1/Manual Security Review Requested/Custom Heading}"
custom_open="${custom_open/Automated invariant review/Some future intro prose}"
existing="$(jq -n --arg b "$custom_open" '[{id: 3001, body: $b}]')"
plan="$(run_plan "$sha2" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "wording-indep patch" "$(jq '.patch | length' <<< "$plan")" "1"
closed_custom="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "wording-indep heading" "$closed_custom" "### Invariant Review — Resolved (\`222222222222\`)"
assert_contains "wording-indep sha" "$closed_custom" "First flagged on \`111111111111\` — no longer triggered on \`222222222222\`"
assert_contains "wording-indep body" "$closed_custom" "Forged snapshot bounds"
pass=$((pass + 1))

# 13. Legacy comment (no INVARIANT_REVIEW_FINDING marker) + active findings -> creates new keyed comment & supersedes legacy
legacy=$'<!-- INVARIANT_REVIEW_SUMMARY -->\n### Invariant Review — Manual Security Review Requested\n\nAutomated invariant review (`000000000000`) flagged **1** item(s) requiring manual review:\n\n#### Violation · `trie#4` — Legacy finding\n- **Location:** [`a.rs:1`](https://github.com/base/base/blob/000000000000/a.rs#L1)\n- **Why:** Old bug\n- **Check / Fix:** Fix it\n\n---\n*Advisory check against `docs/invariants/*.md` on the base branch. Does not block merge.*'
existing="$(jq -n --arg b "$legacy" '[{id: 4001, body: $b}]')"
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"findings\":[$f1]}" "$existing")"
assert_eq "legacy+findings create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "legacy+findings patch" "$(jq '.patch | length' <<< "$plan")" "1"
legacy_superseded="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "legacy superseded heading" "$legacy_superseded" "### Invariant Review — Superseded (\`111111111111\`)"
assert_contains "legacy key" "$legacy_superseded" "status=resolved key=legacy "
assert_contains "legacy preserves body" "$legacy_superseded" "Legacy finding"
pass=$((pass + 1))

# 14. Legacy comment + clean run -> marks Resolved and preserves body
plan="$(run_plan "$sha1" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "legacy+clean create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "legacy+clean patch" "$(jq '.patch | length' <<< "$plan")" "1"
legacy_resolved="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "legacy resolved heading" "$legacy_resolved" "### Invariant Review — Resolved (\`111111111111\`)"
assert_contains "legacy resolved body" "$legacy_resolved" "Legacy finding"
pass=$((pass + 1))

# 15. Markdown and marker injection sanitization in untrusted finding text
evil='{"invariant":"trie#4","verdict":"violation","title":"Ping @everyone ![img](https://evil)","file":"crates/a.rs","line":1,"summary":"Try <!-- INVARIANT_REVIEW_BODY_END --> spoof","resolve":"Safe fix"}'
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"findings\":[$evil]}" '[]')"
c_evil="$(jq -r '.create[0]' <<< "$plan")"
assert_not_contains "sanitizes @mention" "$c_evil" "@everyone"
assert_not_contains "sanitizes image" "$c_evil" "![img]"
assert_contains "escapes html comment" "$c_evil" "&lt;!-- INVARIANT_REVIEW_BODY_END --&gt;"
# Ensure closing still extracts the full sanitized body cleanly
existing="$(jq -n --arg b "$c_evil" '[{id: 5001, body: $b}]')"
plan="$(run_plan "$sha2" '{"status":"clean","findings":[]}' "$existing")"
assert_contains "sanitized close preserves text" "$(jq -r '.patch[0].body' <<< "$plan")" "Safe fix"
pass=$((pass + 1))

# 16. review.sh pre-checks: missing docs -> skipped; empty diff & docs-only diff -> clean
repo_dir="$tmp/repo"
mkdir -p "$repo_dir"
git -C "$repo_dir" init -q
git_commit() {
  git -C "$repo_dir" -c user.name=test -c user.email=test@example.com -c commit.gpgsign=false commit -q -m "$1"
}

echo "init" > "$repo_dir/README.md"
git -C "$repo_dir" add README.md
git_commit "base without invariant docs"
base_nodocs="$(git -C "$repo_dir" rev-parse HEAD)"

echo "code" > "$repo_dir/main.rs"
git -C "$repo_dir" add main.rs
git_commit "add code without invariant docs"
head_nodocs="$(git -C "$repo_dir" rev-parse HEAD)"

(cd "$repo_dir" && GITHUB_STEP_SUMMARY="$tmp/summary.md" "$review_sh" "$base_nodocs" "$head_nodocs" "$tmp/out-nodocs")
assert_eq "review.sh missing docs status" "$(jq -r '.status' "$tmp/out-nodocs/findings.json")" "skipped"

mkdir -p "$repo_dir/docs/invariants"
echo "# Invariants" > "$repo_dir/docs/invariants/core.md"
git -C "$repo_dir" add docs/invariants/core.md
git_commit "add invariant docs"
base_docs="$(git -C "$repo_dir" rev-parse HEAD)"

(cd "$repo_dir" && GITHUB_STEP_SUMMARY="$tmp/summary.md" "$review_sh" "$base_docs" "$base_docs" "$tmp/out-empty")
assert_eq "review.sh empty diff status" "$(jq -r '.status' "$tmp/out-empty/findings.json")" "clean"

echo "more docs" >> "$repo_dir/README.md"
git -C "$repo_dir" add README.md
git_commit "docs-only change"
head_docs_only="$(git -C "$repo_dir" rev-parse HEAD)"

(cd "$repo_dir" && GITHUB_STEP_SUMMARY="$tmp/summary.md" "$review_sh" "$base_docs" "$head_docs_only" "$tmp/out-docsonly")
assert_eq "review.sh docs-only status" "$(jq -r '.status' "$tmp/out-docsonly/findings.json")" "clean"
assert_contains "review.sh summary notes" "$(cat "$tmp/summary.md")" "no code changes"
pass=$((pass + 1))

echo "All $pass invariant-review test suites passed."
