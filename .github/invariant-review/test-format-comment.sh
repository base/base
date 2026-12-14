#!/usr/bin/env bash
set -euo pipefail

# Self-contained regression tests for format-comment.jq and review.sh
# (pre-checks, invariant reflink resolution, and Skeptic re-verification of open findings).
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
    fail "$label: expected output to contain '$needle' (got: $haystack)"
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
  printf '%s' "$findings_json" | jq -L "$here" -f "$jq_script" \
    --arg repo "$repo" \
    --arg sha "$sha" \
    --slurpfile existing "$tmp/existing.json"
}

inv_sha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
sha1="111111111111aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
sha2="222222222222bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
sha3="333333333333cccccccccccccccccccccccccccc"
sha4="444444444444dddddddddddddddddddddddddddd"
sha5="555555555555eeeeeeeeeeeeeeeeeeeeeeeeeeee"
sha6="666666666666ffffffffffffffffffffffffffff"

f1='{"invariant":"trie#4","invariant_file":"docs/invariants/trie.md","invariant_line":12,"verdict":"violation","title":"Forged snapshot bounds","file":"crates/proof/server.rs","line":210,"summary":"Unchecked client snapshot height lets queries read past the committed tip.","open_question":""}'
f1_rebased='{"invariant":"trie#4","invariant_file":"docs/invariants/trie.md","invariant_line":12,"verdict":"violation","title":"Client snapshot unchecked","file":"./crates/proof/server.rs","line":225,"summary":"Still unchecked after rebase.","open_question":""}'
f2='{"invariant":"rpc#1","invariant_file":"docs/invariants/rpc.md","invariant_line":7,"verdict":"doubt","title":"Exposed admin route","file":"crates/rpc/api.rs","line":42,"summary":"Mutating endpoint is mounted on the shared router.","open_question":"Confirm whether external ingress strips this method before reaching the node."}'
f_no_line='{"invariant":"rpc#99","invariant_file":"docs/invariants/rpc.md","invariant_line":null,"verdict":"violation","title":"Missing line fallback","file":"crates/rpc/api.rs","line":99,"summary":"Doc exists without matching numbered line.","open_question":""}'

# 1. Clean PR with no prior comments -> noop
plan="$(run_plan "$sha1" '{"status":"clean","findings":[]}' '[]')"
assert_eq "clean summary" "$(jq -r '.summary' <<< "$plan")" ""
assert_eq "clean create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "clean patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 2. Initial violation -> creates 1 concise open comment with invariant + code reflinks, no Fix/slop
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1]}" '[]')"
assert_eq "initial create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "initial patch" "$(jq '.patch | length' <<< "$plan")" "0"
c1="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "initial marker" "$c1" "first_sha=111111111111 last_sha=111111111111 -->"
assert_contains "initial body start" "$c1" "<!-- INVARIANT_REVIEW_BODY_START -->"
assert_contains "invariant reflink" "$c1" "[\`trie#4\`](https://github.com/base/base/blob/$inv_sha/docs/invariants/trie.md#L12)"
assert_contains "code reflink" "$c1" "([\`crates/proof/server.rs:210\`](https://github.com/base/base/blob/$sha1/crates/proof/server.rs#L210))"
assert_not_contains "no fix section" "$c1" "Check / Fix"
assert_not_contains "no open question on violation" "$c1" "Open question"
assert_not_contains "no verbose banner" "$c1" "Manual Security Review Requested"
assert_not_contains "no verbose intro" "$c1" "flagged **1** item(s)"
assert_contains "initial summary" "$(jq -r '.summary' <<< "$plan")" "Forged snapshot bounds"
pass=$((pass + 1))

# 3. Invariant reflink fallbacks: doc without line -> doc link; no inv_rev_sha -> plain code tag
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f_no_line]}" '[]')"
c_noline="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "doc link without line" "$c_noline" "[\`rpc#99\`](https://github.com/base/base/blob/$inv_sha/docs/invariants/rpc.md)"
assert_not_contains "no #Lnull" "$c_noline" "#Lnull"
plan_nosha="$(run_plan "$sha1" "{\"status\":\"findings\",\"findings\":[$f_no_line]}" '[]')"
assert_contains "plain tag without sha" "$(jq -r '.create[0]' <<< "$plan_nosha")" "**Violation · \`rpc#99\`**"
pass=$((pass + 1))

# 4. Exact same commit re-run -> noop (0 creates, 0 patches)
existing="$(jq -n --arg b "$c1" '[{id: 1001, body: $b}]')"
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1]}" "$existing")"
assert_eq "same-sha create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "same-sha patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 5. status=skipped with an open comment -> strict noop (never falsely resolves)
plan="$(run_plan "$sha2" '{"status":"skipped","findings":[]}' "$existing")"
assert_eq "skipped create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "skipped patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 6. Rebase / leading './' on same (invariant, file) -> 0 creates, 1 in-place patch preserving first_sha
plan="$(run_plan "$sha2" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1_rebased]}" "$existing")"
assert_eq "rebase create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "rebase patch" "$(jq '.patch | length' <<< "$plan")" "1"
assert_eq "rebase patch id" "$(jq '.patch[0].id' <<< "$plan")" "1001"
c1_v2="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "rebase keeps first_sha" "$c1_v2" "first_sha=111111111111 last_sha=222222222222 -->"
assert_contains "rebase meta" "$c1_v2" "first flagged \`111111111111\`, still present \`222222222222\`"
assert_contains "rebase line link" "$c1_v2" "/blob/$sha2/crates/proof/server.rs#L225"
pass=$((pass + 1))

# 7. Second concurrent finding (doubt) -> creates new comment with Open question while refreshing existing
existing="$(jq -n --arg b "$c1_v2" '[{id: 1001, body: $b}]')"
plan="$(run_plan "$sha3" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1_rebased,$f2]}" "$existing")"
assert_eq "second create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "second patch" "$(jq '.patch | length' <<< "$plan")" "1"
c1_v3="$(jq -r '.patch[0].body' <<< "$plan")"
c2="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "c2 marker" "$c2" "first_sha=333333333333 last_sha=333333333333 -->"
assert_contains "c2 doubt label" "$c2" "**Doubt · [\`rpc#1\`]"
assert_contains "c2 open question" "$c2" "**Open question:** Confirm whether external ingress"
pass=$((pass + 1))

# 8. Partial fix: F1 clears, F2 remains -> F1 marked Resolved with first_sha & last_sha, F2 stays open
existing="$(jq -n --arg b1 "$c1_v3" --arg b2 "$c2" '[{id: 1001, body: $b1}, {id: 1002, body: $b2}]')"
plan="$(run_plan "$sha4" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f2]}" "$existing")"
assert_eq "partial create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "partial patch" "$(jq '.patch | length' <<< "$plan")" "2"
c1_resolved="$(jq -r '.patch[] | select(.id == 1001) | .body' <<< "$plan")"
c2_v2="$(jq -r '.patch[] | select(.id == 1002) | .body' <<< "$plan")"
assert_contains "f1 resolved status" "$c1_resolved" "status=resolved "
assert_contains "f1 resolved shas" "$c1_resolved" "first_sha=111111111111 last_sha=333333333333 resolved_sha=444444444444 -->"
assert_contains "f1 resolved note" "$c1_resolved" "**Resolved (\`444444444444\`)** — no longer triggered (first flagged \`111111111111\`, last seen \`333333333333\`)."
assert_contains "f1 preserves body" "$c1_resolved" "Client snapshot unchecked"
assert_contains "f2 stays open" "$c2_v2" "status=open "
pass=$((pass + 1))

# 9. Full fix: F2 clears -> F2 marked Resolved, already-resolved F1 untouched
existing="$(jq -n --arg b1 "$c1_resolved" --arg b2 "$c2_v2" '[{id: 1001, body: $b1}, {id: 1002, body: $b2}]')"
plan="$(run_plan "$sha5" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "full-fix create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "full-fix patch" "$(jq '.patch | length' <<< "$plan")" "1"
assert_eq "full-fix patch id" "$(jq '.patch[0].id' <<< "$plan")" "1002"
c2_resolved="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "f2 resolved" "$c2_resolved" "**Resolved (\`555555555555\`)**"
pass=$((pass + 1))

# 10. Subsequent clean push -> noop (resolved comments never touched again)
existing="$(jq -n --arg b1 "$c1_resolved" --arg b2 "$c2_resolved" '[{id: 1001, body: $b1}, {id: 1002, body: $b2}]')"
plan="$(run_plan "$sha6" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "post-clean create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "post-clean patch" "$(jq '.patch | length' <<< "$plan")" "0"
pass=$((pass + 1))

# 11. Regression: F1 reintroduced after resolution -> posts brand-new comment with fresh first_sha
plan="$(run_plan "$sha6" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1]}" "$existing")"
assert_eq "regression create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "regression patch" "$(jq '.patch | length' <<< "$plan")" "0"
c3="$(jq -r '.create[0]' <<< "$plan")"
assert_contains "regression fresh first_sha" "$c3" "first_sha=666666666666 last_sha=666666666666 -->"
pass=$((pass + 1))

# 12. Duplicate open comments sharing the same key -> keeps highest id, preserves earliest first_sha, supersedes older
existing="$(jq -n --arg b1 "$c1" --arg b2 "$c1_v2" '[{id: 2001, body: $b1}, {id: 2002, body: $b2}]')"
plan="$(run_plan "$sha3" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1_rebased]}" "$existing")"
assert_eq "dup create" "$(jq '.create | length' <<< "$plan")" "0"
assert_eq "dup patch count" "$(jq '.patch | length' <<< "$plan")" "2"
dup_old="$(jq -r '.patch[] | select(.id == 2001) | .body' <<< "$plan")"
dup_canon="$(jq -r '.patch[] | select(.id == 2002) | .body' <<< "$plan")"
assert_contains "dup old superseded" "$dup_old" "**Superseded (\`333333333333\`)**"
assert_contains "dup old status" "$dup_old" "status=resolved "
assert_contains "dup canon open" "$dup_canon" "status=open "
assert_contains "dup canon first_sha" "$dup_canon" "first_sha=111111111111 last_sha=333333333333 -->"
pass=$((pass + 1))

# 13. Closing a keyed comment (including prior v1 format) preserves body via BODY_START/BODY_END
v1_open=$'<!-- INVARIANT_REVIEW_SUMMARY -->\n<!-- INVARIANT_REVIEW_FINDING status=open key=WyJ0cmllIzQiLCJjcmF0ZXMvcHJvb2Yvc2VydmVyLnJzIl0= first_sha=111111111111 last_sha=111111111111 -->\n### Invariant Review — Manual Security Review Requested\n\n<!-- INVARIANT_REVIEW_BODY_START -->\n#### Violation · `trie#4` — Previous format finding\n<!-- INVARIANT_REVIEW_BODY_END -->\n\n---\n*Advisory*'
existing="$(jq -n --arg b "$v1_open" '[{id: 3001, body: $b}]')"
plan="$(run_plan "$sha2" '{"status":"clean","findings":[]}' "$existing")"
assert_eq "v1 close patch" "$(jq '.patch | length' <<< "$plan")" "1"
closed_v1="$(jq -r '.patch[0].body' <<< "$plan")"
assert_contains "v1 close heading" "$closed_v1" "**Resolved (\`222222222222\`)**"
assert_contains "v1 close preserves body" "$closed_v1" "Previous format finding"
pass=$((pass + 1))

# 14. Legacy comment (no INVARIANT_REVIEW_FINDING marker) + active findings / clean
legacy=$'<!-- INVARIANT_REVIEW_SUMMARY -->\n### Invariant Review — Manual Security Review Requested\n\n#### Violation · `trie#4` — Legacy finding\n- **Why:** Old bug\n\n---\n*Advisory*'
existing="$(jq -n --arg b "$legacy" '[{id: 4001, body: $b}]')"
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$f1]}" "$existing")"
assert_eq "legacy+findings create" "$(jq '.create | length' <<< "$plan")" "1"
assert_eq "legacy+findings patch" "$(jq '.patch | length' <<< "$plan")" "1"
assert_contains "legacy superseded" "$(jq -r '.patch[0].body' <<< "$plan")" "**Superseded (\`111111111111\`)**"
plan_clean="$(run_plan "$sha1" '{"status":"clean","findings":[]}' "$existing")"
assert_contains "legacy resolved" "$(jq -r '.patch[0].body' <<< "$plan_clean")" "**Resolved (\`111111111111\`)**"
assert_contains "legacy body preserved" "$(jq -r '.patch[0].body' <<< "$plan_clean")" "Legacy finding"
pass=$((pass + 1))

# 15. Markdown/marker sanitization AND word-boundary truncation (never cuts mid-word)
long_summary="$(awk 'BEGIN { for (i = 0; i < 805; i++) printf "word "; print "FINALWORD" }')"
evil="$(jq -n --arg s "$long_summary" '{invariant:"trie#4",invariant_file:"docs/invariants/trie.md",invariant_line:12,verdict:"violation",title:"Ping @everyone ![img](https://evil)",file:"crates/a.rs",line:1,summary:("Try <!-- INVARIANT_REVIEW_BODY_END --> " + $s),open_question:""}')"
plan="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$evil]}" '[]')"
c_evil="$(jq -r '.create[0]' <<< "$plan")"
assert_not_contains "sanitizes @mention" "$c_evil" "@everyone"
assert_not_contains "sanitizes image" "$c_evil" "![img]"
assert_contains "escapes html comment" "$c_evil" "&lt;!-- INVARIANT_REVIEW_BODY_END --&gt;"
assert_contains "word-boundary ellipsis" "$c_evil" "word…"
assert_not_contains "never cuts mid-word" "$c_evil" "wor…"
assert_not_contains "never cuts mid-word 2" "$c_evil" "wo…"
existing="$(jq -n --arg b "$c_evil" '[{id: 5001, body: $b}]')"
plan="$(run_plan "$sha2" '{"status":"clean","findings":[]}' "$existing")"
assert_contains "sanitized close preserves text" "$(jq -r '.patch[0].body' <<< "$plan")" "word…"
long_token="  https://example.com/$(awk 'BEGIN { for (i = 0; i < 4050; i++) printf "a" }')"
tok_finding="$(jq -n --arg s "$long_token" '{invariant:"trie#4",invariant_file:"docs/invariants/trie.md",invariant_line:12,verdict:"violation",title:"Long token summary",file:"crates/a.rs",line:1,summary:$s,open_question:""}')"
c_tok="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$inv_sha\",\"findings\":[$tok_finding]}" '[]' | jq -r '.create[0]')"
assert_contains "leading-space long token keeps prefix" "$c_tok" "https://example.com/aaaa"
assert_not_contains "leading-space long token not bare ellipsis" "$c_tok" $'\n\n…\n'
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
cat > "$repo_dir/docs/invariants/tx-manager.md" <<'EOF'
# Tx Manager Invariants

Scope note.

## Nonces

1. **First rule**: Never wrap nonces.
2. **Second rule**: One live send per nonce.
EOF
git -C "$repo_dir" add docs/invariants/tx-manager.md
git_commit "add invariant docs"
base_docs="$(git -C "$repo_dir" rev-parse HEAD)"

(cd "$repo_dir" && GITHUB_STEP_SUMMARY="$tmp/summary.md" "$review_sh" "$base_docs" "$base_docs" "$tmp/out-empty")
assert_eq "review.sh empty diff status" "$(jq -r '.status' "$tmp/out-empty/findings.json")" "clean"

echo "more docs" >> "$repo_dir/README.md"
git -C "$repo_dir" add README.md
git_commit "docs-only change"
head_docsonly="$(git -C "$repo_dir" rev-parse HEAD)"

(cd "$repo_dir" && GITHUB_STEP_SUMMARY="$tmp/summary.md" "$review_sh" "$base_docs" "$head_docsonly" "$tmp/out-docsonly")
assert_eq "review.sh docs-only status" "$(jq -r '.status' "$tmp/out-docsonly/findings.json")" "clean"
assert_contains "review.sh summary notes" "$(cat "$tmp/summary.md")" "no code changes"
pass=$((pass + 1))

# 17. review.sh end-to-end with mock claude:
#     (a) invariant line resolution (tx-manager#2 -> docs/invariants/tx-manager.md#L8)
#     (b) Hunter misses on next push, but prior open comment is STILL re-verified by Skeptic (no false Resolved!)
#     (c) Skeptic confirms fix -> genuine Resolved
#     (d) Hunter rediscovers same (invariant, file) as prior open -> merged with prior_finding attached (no dup)
#     (e) Clean PR with 0 Hunter candidates & 0 prior open comments -> Skeptic NOT called
#     (f) Moved finding preserves stable comment_key across subsequent pushes (Hunter rediscovery + resolution)
#     (g) Simultaneous move + Hunter discovery on the same push reconciles to 1 finding on the original comment
mkdir -p "$repo_dir/src"
echo "fn send() {}" > "$repo_dir/src/service.rs"
git -C "$repo_dir" add src/service.rs
git_commit "add code change"
head_code="$(git -C "$repo_dir" rev-parse HEAD)"

mock_claude="$tmp/mock-claude"
cat > "$mock_claude" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
prompt="$(cat)"
if [[ "$prompt" == *"Another reviewer flagged candidate"* ]]; then
  echo "skeptic" >> "$MOCK_CALLS_LOG"
  cat "$MOCK_SKEPTIC_OUT"
else
  echo "hunter" >> "$MOCK_CALLS_LOG"
  cat "$MOCK_HUNTER_OUT"
fi
MOCK
chmod +x "$mock_claude"

# 17a: Hunter finds tx-manager#2 -> Skeptic confirms -> findings.json has exact line 8 + inv_rev_sha
cat > "$tmp/hunter-hit.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"candidates":[{"invariant":"tx-manager#2","kind":"violation","file":"src/service.rs","line":1,"title":"Concurrent nonce reset","scenario":"Two sends race","path":["src/service.rs:1"],"why_new":"PR adds concurrency"}],"notes":""}}
EOF
cat > "$tmp/skeptic-hit.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"verdicts":[{"index":0,"verdict":"violation","reason":"Confirmed","title":"Concurrent nonce reset","file":"src/service.rs","line":1,"summary":"Two tasks share one NonceState and reset() clears committed_ahead.","open_question":""}]}}
EOF
: > "$tmp/calls-a.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-a.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-hit.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-hit.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17a")
assert_eq "17a status" "$(jq -r '.status' "$tmp/out-17a/findings.json")" "findings"
assert_eq "17a inv_rev_sha" "$(jq -r '.inv_rev_sha' "$tmp/out-17a/findings.json")" "$base_docs"
assert_eq "17a invariant_file" "$(jq -r '.findings[0].invariant_file' "$tmp/out-17a/findings.json")" "docs/invariants/tx-manager.md"
assert_eq "17a invariant_line" "$(jq -r '.findings[0].invariant_line' "$tmp/out-17a/findings.json")" "8"

# Format the created comment from 17a to feed back as prior open comment in 17b/17c/17d
plan_a="$(run_plan "$sha1" "$(cat "$tmp/out-17a/findings.json")" '[]')"
open_comment_a="$(jq -r '.create[0]' <<< "$plan_a")"
assert_contains "17a reflink line 8" "$open_comment_a" "[\`tx-manager#2\`](https://github.com/base/base/blob/$base_docs/docs/invariants/tx-manager.md#L8)"
jq -n --arg b "$open_comment_a" '[{id: 9001, body: $b}]' > "$tmp/prior-open-9001.json"

# 17b: Next push — Hunter returns [] (miss!), but prior open comment forces Skeptic re-verification -> stays open!
cat > "$tmp/hunter-empty.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"candidates":[],"notes":"none"}}
EOF
: > "$tmp/calls-b.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-b.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-hit.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17b")
assert_eq "17b calls hunter+skeptic" "$(tr '\n' ',' < "$tmp/calls-b.log")" "hunter,skeptic,"
assert_eq "17b candidate source" "$(jq -r '.[0].source' "$tmp/out-17b/candidates.json")" "prior_open"
assert_eq "17b status stays findings" "$(jq -r '.status' "$tmp/out-17b/findings.json")" "findings"
plan_b="$(run_plan "$sha2" "$(cat "$tmp/out-17b/findings.json")" "$(cat "$tmp/prior-open-9001.json")")"
assert_eq "17b no new comment" "$(jq '.create | length' <<< "$plan_b")" "0"
assert_eq "17b refreshes existing" "$(jq '.patch | length' <<< "$plan_b")" "1"
assert_contains "17b stays open (not falsely resolved)" "$(jq -r '.patch[0].body' <<< "$plan_b")" "status=open "
assert_contains "17b preserves first_sha" "$(jq -r '.patch[0].body' <<< "$plan_b")" "first_sha=111111111111 last_sha=222222222222 -->"

# 17c: Next push — Skeptic confirms bug is fixed (rejected) -> clean -> comment genuinely Resolved!
cat > "$tmp/skeptic-reject.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"verdicts":[{"index":0,"verdict":"rejected","reason":"Fixed by serializing sends","title":"Concurrent nonce reset","file":"src/service.rs","line":1,"summary":"","open_question":""}]}}
EOF
: > "$tmp/calls-c.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-c.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-reject.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17c")
assert_eq "17c status clean" "$(jq -r '.status' "$tmp/out-17c/findings.json")" "clean"
plan_c="$(run_plan "$sha3" "$(cat "$tmp/out-17c/findings.json")" "$(cat "$tmp/prior-open-9001.json")")"
assert_contains "17c genuinely resolved" "$(jq -r '.patch[0].body' <<< "$plan_c")" "**Resolved (\`333333333333\`)**"

# 17d: Hunter rediscovers same (invariant, file) as prior open -> merged into 1 candidate with prior_finding
: > "$tmp/calls-d.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-d.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-hit.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-hit.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17d")
assert_eq "17d single merged candidate" "$(jq 'length' "$tmp/out-17d/candidates.json")" "1"
assert_eq "17d source hunter" "$(jq -r '.[0].source' "$tmp/out-17d/candidates.json")" "hunter"
assert_contains "17d attaches prior_finding" "$(jq -r '.[0].prior_finding' "$tmp/out-17d/candidates.json")" "Concurrent nonce reset"

# 17f: Skeptic re-confirms prior_open finding at a DIFFERENT post-PR file -> preserves comment_key,
#      tracks current file metadata in the marker, merges Hunter rediscovery on the next push (no dup),
#      and resolves cleanly when later fixed.
cat > "$tmp/skeptic-moved.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"verdicts":[{"index":0,"verdict":"violation","reason":"Confirmed after move","title":"Concurrent nonce reset","file":"src/bond.rs","line":42,"summary":"Moved to bond.rs but still shares NonceState.","open_question":""}]}}
EOF
: > "$tmp/calls-f.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-f.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-moved.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17f")
plan_f="$(run_plan "$sha4" "$(cat "$tmp/out-17f/findings.json")" "$(cat "$tmp/prior-open-9001.json")")"
assert_eq "17f no duplicate create" "$(jq '.create | length' <<< "$plan_f")" "0"
assert_eq "17f refreshes original comment" "$(jq '.patch | length' <<< "$plan_f")" "1"
assert_eq "17f same comment id" "$(jq '.patch[0].id' <<< "$plan_f")" "9001"
moved_comment_f="$(jq -r '.patch[0].body' <<< "$plan_f")"
assert_contains "17f stays open" "$moved_comment_f" "status=open "
assert_contains "17f records current file metadata" "$moved_comment_f" "file=c3JjL2JvbmQucnM= -->"
assert_contains "17f updates code link to moved file" "$moved_comment_f" "/blob/$sha4/src/bond.rs#L42"

# Next push after move: Hunter rediscovers the bug at src/bond.rs -> merges with comment 9001 (0 dups)
jq -n --arg b "$moved_comment_f" '[{id: 9001, body: $b}]' > "$tmp/prior-open-9001-moved.json"
cat > "$tmp/hunter-moved.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"candidates":[{"invariant":"tx-manager#2","kind":"violation","file":"src/bond.rs","line":42,"title":"Concurrent nonce reset","scenario":"Two sends race","path":["src/bond.rs:42"],"why_new":"PR adds concurrency"}],"notes":""}}
EOF
: > "$tmp/calls-f2.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-f2.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-moved.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-moved.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001-moved.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17f2")
assert_eq "17f next push single merged candidate" "$(jq 'length' "$tmp/out-17f2/candidates.json")" "1"
assert_eq "17f next push source hunter" "$(jq -r '.[0].source' "$tmp/out-17f2/candidates.json")" "hunter"
assert_eq "17f next push file is moved path" "$(jq -r '.[0].file' "$tmp/out-17f2/candidates.json")" "src/bond.rs"
plan_f2="$(run_plan "$sha5" "$(cat "$tmp/out-17f2/findings.json")" "$(cat "$tmp/prior-open-9001-moved.json")")"
assert_eq "17f next push no duplicate create" "$(jq '.create | length' <<< "$plan_f2")" "0"
assert_eq "17f next push refreshes comment 9001" "$(jq '.patch | length' <<< "$plan_f2")" "1"
assert_eq "17f next push same comment id" "$(jq '.patch[0].id' <<< "$plan_f2")" "9001"
moved_comment_f2="$(jq -r '.patch[0].body' <<< "$plan_f2")"
assert_contains "17f next push keeps first_sha and file" "$moved_comment_f2" "first_sha=111111111111 last_sha=555555555555 file=c3JjL2JvbmQucnM= -->"

# Subsequent push fixes the moved finding -> comment 9001 resolves cleanly (not treated as legacy)
jq -n --arg b "$moved_comment_f2" '[{id: 9001, body: $b}]' > "$tmp/prior-open-9001-moved2.json"
: > "$tmp/calls-f3.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-f3.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-reject.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001-moved2.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17f3")
assert_eq "17f resolve re-verifies moved path" "$(jq -r '.[0].file' "$tmp/out-17f3/candidates.json")" "src/bond.rs"
plan_f3="$(run_plan "$sha6" "$(cat "$tmp/out-17f3/findings.json")" "$(cat "$tmp/prior-open-9001-moved2.json")")"
assert_eq "17f resolve creates nothing" "$(jq '.create | length' <<< "$plan_f3")" "0"
assert_eq "17f resolve patches comment 9001" "$(jq '.patch | length' <<< "$plan_f3")" "1"
assert_contains "17f resolves cleanly" "$(jq -r '.patch[0].body' <<< "$plan_f3")" "**Resolved (\`666666666666\`)** — no longer triggered (first flagged \`111111111111\`, last seen \`555555555555\`)."

# 17g: Same push moves finding to src/bond.rs AND Hunter discovers it there:
#   (a) same line -> reconciles and dedupes to 1 finding on comment 9001 without doubled body
#   (b) distinct line confirmed by Skeptic -> both attach to comment 9001 instead of silently dropping the new finding
cat > "$tmp/skeptic-both-moved-same.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"verdicts":[{"index":0,"verdict":"violation","reason":"Confirmed by Hunter","title":"Concurrent nonce reset","file":"src/bond.rs","line":42,"summary":"Moved to bond.rs and still shares NonceState.","open_question":""},{"index":1,"verdict":"violation","reason":"Prior finding moved here","title":"Concurrent nonce reset","file":"src/bond.rs","line":42,"summary":"Moved to bond.rs and still shares NonceState.","open_question":""}]}}
EOF
: > "$tmp/calls-g.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-g.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-moved.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-both-moved-same.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17g")
assert_eq "17g same-line reconciles to 1 finding" "$(jq '.findings | length' "$tmp/out-17g/findings.json")" "1"
plan_g="$(run_plan "$sha4" "$(cat "$tmp/out-17g/findings.json")" "$(cat "$tmp/prior-open-9001.json")")"
assert_eq "17g no duplicate create" "$(jq '.create | length' <<< "$plan_g")" "0"
assert_eq "17g refreshes comment 9001" "$(jq '.patch | length' <<< "$plan_g")" "1"
assert_eq "17g same comment id" "$(jq '.patch[0].id' <<< "$plan_g")" "9001"
body_g="$(jq -r '.patch[0].body' <<< "$plan_g")"
assert_contains "17g records moved file metadata" "$body_g" "file=c3JjL2JvbmQucnM= -->"
assert_not_contains "17g no doubled body separator" "$body_g" $'\n---\n'

cat > "$tmp/skeptic-both-moved-distinct.json" <<'EOF'
{"subtype":"success","is_error":false,"structured_output":{"verdicts":[{"index":0,"verdict":"violation","reason":"Separate break in bond.rs","title":"Second nonce reset","file":"src/bond.rs","line":88,"summary":"Distinct break in bond.rs line 88.","open_question":""},{"index":1,"verdict":"violation","reason":"Prior finding moved here","title":"Concurrent nonce reset","file":"src/bond.rs","line":42,"summary":"Moved to bond.rs line 42.","open_question":""}]}}
EOF
: > "$tmp/calls-g2.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-g2.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-moved.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-both-moved-distinct.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-open-9001.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17g2")
assert_eq "17g distinct-line preserves both findings" "$(jq '.findings | length' "$tmp/out-17g2/findings.json")" "2"
plan_g2="$(run_plan "$sha4" "$(cat "$tmp/out-17g2/findings.json")" "$(cat "$tmp/prior-open-9001.json")")"
assert_eq "17g distinct-line no duplicate create" "$(jq '.create | length' <<< "$plan_g2")" "0"
assert_eq "17g distinct-line patches comment 9001" "$(jq '.patch | length' <<< "$plan_g2")" "1"
body_g2="$(jq -r '.patch[0].body' <<< "$plan_g2")"
assert_contains "17g distinct-line keeps line 42" "$body_g2" "src/bond.rs:42"
assert_contains "17g distinct-line keeps line 88" "$body_g2" "src/bond.rs:88"
assert_contains "17g distinct-line groups with separator" "$body_g2" $'\n---\n'

# 17h: Two distinct prior_open keys converging on the same post-PR file:line -> neither is dropped or falsely resolved
f_other='{"invariant":"tx-manager#2","invariant_file":"docs/invariants/tx-manager.md","invariant_line":8,"verdict":"violation","title":"Caller nonce reset","file":"src/caller.rs","line":10,"summary":"Caller triggers concurrent reset.","open_question":""}'
open_comment_other="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$base_docs\",\"findings\":[$f_other]}" '[]' | jq -r '.create[0]')"
jq -n --arg b1 "$open_comment_a" --arg b2 "$open_comment_other" '[{id: 9001, body: $b1}, {id: 9002, body: $b2}]' > "$tmp/prior-two-keys.json"
: > "$tmp/calls-h.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-h.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-both-moved-same.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-two-keys.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17h")
assert_eq "17h preserves both distinct keys" "$(jq '.findings | length' "$tmp/out-17h/findings.json")" "2"
plan_h="$(run_plan "$sha4" "$(cat "$tmp/out-17h/findings.json")" "$(cat "$tmp/prior-two-keys.json")")"
assert_eq "17h no duplicate create" "$(jq '.create | length' <<< "$plan_h")" "0"
assert_eq "17h patches both comments" "$(jq '.patch | length' <<< "$plan_h")" "2"
assert_not_contains "17h neither falsely resolved" "$(jq -r '.patch[].body' <<< "$plan_h")" "status=resolved"

# 17i: >10 open prior comments -> oldest overflow keys are emitted in unverified_keys and stay open instead of falsely resolving
prior_12='[]'
for i in $(seq 1 12); do
  f_i="$(jq -n --arg f "src/f${i}.rs" '{invariant:"tx-manager#2",invariant_file:"docs/invariants/tx-manager.md",invariant_line:8,verdict:"violation",title:"Overflow test",file:$f,line:1,summary:"Test.",open_question:""}')"
  c_i="$(run_plan "$sha1" "{\"status\":\"findings\",\"inv_rev_sha\":\"$base_docs\",\"findings\":[$f_i]}" '[]' | jq -r '.create[0]')"
  prior_12="$(jq --argjson id "$((9100 + i))" --arg b "$c_i" '. + [{id:$id,body:$b}]' <<< "$prior_12")"
done
printf '%s' "$prior_12" > "$tmp/prior-12.json"
jq -n '{subtype:"success",is_error:false,structured_output:{verdicts:[range(10) | {index:.,verdict:"rejected",reason:"Fixed",title:"Fixed",file:"src/f.rs",line:1,summary:"Fixed.",open_question:""}]}}' > "$tmp/skeptic-reject-10.json"
: > "$tmp/calls-i.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-i.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-reject-10.json" \
  PRIOR_COMMENTS_JSON="$tmp/prior-12.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17i")
assert_eq "17i caps Skeptic candidates at 10" "$(jq 'length' "$tmp/out-17i/candidates.json")" "10"
assert_eq "17i records 2 unverified overflow keys" "$(jq '.unverified_keys | length' "$tmp/out-17i/findings.json")" "2"
plan_i="$(run_plan "$sha4" "$(cat "$tmp/out-17i/findings.json")" "$prior_12")"
assert_eq "17i resolves only the 10 checked comments" "$(jq '.patch | length' <<< "$plan_i")" "10"
assert_not_contains "17i leaves oldest comment 9101 open" "$(jq -r '.patch[].id' <<< "$plan_i")" "9101"
assert_not_contains "17i leaves second oldest comment 9102 open" "$(jq -r '.patch[].id' <<< "$plan_i")" "9102"

# 17e: Clean PR with 0 Hunter candidates & 0 prior open comments -> Skeptic NOT invoked
: > "$tmp/calls-e.log"
(cd "$repo_dir" && CLAUDE_BIN="$mock_claude" MOCK_CALLS_LOG="$tmp/calls-e.log" \
  MOCK_HUNTER_OUT="$tmp/hunter-empty.json" MOCK_SKEPTIC_OUT="$tmp/skeptic-hit.json" \
  "$review_sh" "$base_docs" "$head_code" "$tmp/out-17e")
assert_eq "17e hunter only (no skeptic)" "$(tr '\n' ',' < "$tmp/calls-e.log")" "hunter,"
assert_eq "17e status clean" "$(jq -r '.status' "$tmp/out-17e/findings.json")" "clean"
pass=$((pass + 1))

echo "All $pass invariant-review test suites passed."
