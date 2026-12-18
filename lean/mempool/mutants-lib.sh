# Runs mutants of one Lean model file, sourced by each mutants-*.sh script once it sets:
#
# - `mutants`: for each mutant its kind (test, proof or both), a name, a text of the model file
#   that must occur exactly once, and its replacement,
# - `model`: the model file, under Mempool/,
# - `crate`, `test`, `filter` and `cases`: the differential tests that must tell a `test` mutant
#   apart from the Rust code (those of the test target whose name contains the filter), and how
#   many random cases each runs,
# - `work`: the scratch directory, under .lake/.
#
# The Rust test binary is built once and run directly. Each mutant gets its own copy of the
# project, with the build of the real model so that only what the mutated file reaches is
# rebuilt, and up to `MUTANT_JOBS` mutants run at once: 3 by default, which keeps a laptop or a
# CI runner within its memory. Its tests run side by side and stop at the first failure. The
# results print in the order of the list, and the run fails if any mutant survives or cannot be
# measured.

# Runs every test of `tests` against the model `MEMPOOL_LEAN_MODEL`, each in its own process, and
# succeeds if all pass. The first failure kills the others: one failing test kills the mutant
# whatever the others find. A failing case is not shrunk, and failure persistence is off: a
# mutant's failures are not saved as regression cases of the real model, and no saved case is
# replayed. The control and mutants use the same seed.
all_tests_pass() {
  local pids=() remaining name pid status failed
  for name in $tests; do
    PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 PROPTEST_MAX_SHRINK_ITERS=0 PROPTEST_RNG_SEED=6763 \
      PROPTEST_CASES=$cases "$test_binary" --ignored --exact "$name" >/dev/null 2>&1 &
    pids+=("$!")
  done
  # Each finished test is waited on once and dropped from `pids`: a shell may forget a status
  # once it has been read, so waiting on the same process again could report a failure.
  while [ "${#pids[@]}" -gt 0 ]; do
    remaining=()
    failed=0
    for pid in "${pids[@]}"; do
      if [ "$failed" -eq 0 ] && ! kill -0 "$pid" 2>/dev/null; then
        status=0
        wait "$pid" || status=$?
        if [ "$status" -ne 0 ]; then
          failed=1
        fi
      else
        remaining+=("$pid")
      fi
    done
    if [ "$failed" -ne 0 ]; then
      kill ${remaining[@]+"${remaining[@]}"} 2>/dev/null || true
      wait 2>/dev/null || true
      return "$status"
    fi
    pids=(${remaining[@]+"${remaining[@]}"})
    if [ "${#pids[@]}" -gt 0 ]; then
      sleep 0.2
    fi
  done
  return 0
}

run_mutant() {
  local i=$1
  local kind=${mutants[i * 4]} name=${mutants[i * 4 + 1]}
  local dir="$work/$i" out="$work/$i.out"
  mkdir "$dir"
  for entry in lakefile.toml lean-toolchain lake-manifest.json Main.lean Mempool.lean Mempool .lake/build; do
    mkdir -p "$dir/$(dirname "$entry")"
    $clone "$entry" "$dir/$entry"
  done
  MUTANT_TEXT=${mutants[i * 4 + 2]} MUTANT_REPLACEMENT=${mutants[i * 4 + 3]} \
    python3 - "Mempool/$model" "$dir/Mempool/$model" <<'PY'
import os, sys
src = open(sys.argv[1]).read()
text, replacement = os.environ["MUTANT_TEXT"], os.environ["MUTANT_REPLACEMENT"]
if src.count(text) != 1:
    sys.exit(f"mutant text found {src.count(text)} times: {text}")
open(sys.argv[2], "w").write(src.replace(text, replacement))
PY
  : >"$out"
  # Every mutant must still be a model: one that does not build breaks no proof that matters.
  # The model executable reads the models alone, so it builds whatever a proof makes of them.
  if ! (cd "$dir" && lake build mempool-model >/dev/null 2>&1); then
    echo "ERROR the model does not build: $name" >>"$out"
    return
  fi
  if [ "$kind" != proof ]; then
    local model_binary="$PWD/$dir/.lake/build/bin/mempool-model"
    if (cd "../../$crate_dir" && MEMPOOL_LEAN_MODEL="$model_binary" all_tests_pass); then
      echo "SURVIVED the test: $name" >>"$out"
    elif [ "$?" -eq 101 ]; then
      echo "killed by the test: $name" >>"$out"
    else
      echo "ERROR test process failed: $name" >>"$out"
    fi
  fi
  if [ "$kind" != test ]; then
    if (cd "$dir" && lake build Mempool >proof.log 2>&1); then
      echo "SURVIVED the proofs: $name" >>"$out"
    elif grep -Eq '^error: Mempool/.+\.lean:[0-9]+:' "$dir/proof.log"; then
      echo "killed by a proof: $name" >>"$out"
    else
      echo "ERROR proof build failed outside the proof sources: $name" >>"$out"
      tail -10 "$dir/proof.log" >>"$out"
    fi
  fi
  rm -rf "$dir"
}

if [ "${1:-}" = --mutant ]; then
  run_mutant "$2"
  exit 0
fi

crate_dir=$(cargo metadata --manifest-path ../../Cargo.toml --format-version 1 --no-deps |
  python3 -c 'import json, os, sys
meta = json.load(sys.stdin)
pkg = next(p for p in meta["packages"] if p["name"] == sys.argv[1])
print(os.path.relpath(os.path.dirname(pkg["manifest_path"]), meta["workspace_root"]))' "$crate")
test_binary=$(cargo test -q --locked --manifest-path ../../Cargo.toml -p "$crate" --test "$test" --no-run \
  --message-format=json | python3 -c 'import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") == "compiler-artifact" and message.get("executable") \
            and message["target"]["name"] == sys.argv[1]:
        print(message["executable"])' "$test")
if [ -z "$test_binary" ]; then
  echo "error: no test binary for $crate --test $test" >&2
  exit 1
fi
# A copy-on-write clone where the file system has one, a plain copy elsewhere.
case "$(uname)" in
  Darwin) clone="cp -cR" ;;
  *) clone="cp -R --reflink=auto" ;;
esac
# The tests the filter names, each run on its own.
tests=$("$test_binary" --list --ignored | sed -n 's/: test$//p' | grep -F "$filter" | tr '\n' ' ')
if [ -z "$tests" ]; then
  echo "error: no test of $crate --test $test matches $filter" >&2
  exit 1
fi
export crate_dir test_binary clone tests

# Run the same cases on the unmodified model before attributing failures to mutations.
control="$PWD/.lake/build/bin/mempool-model"
(cd "../../$crate_dir" && MEMPOOL_LEAN_MODEL="$control" all_tests_pass) || {
  echo "error: unmodified model failed $test" >&2
  exit 1
}

rm -rf "$work"
mkdir -p "$work"
trap 'rm -rf "$work"' EXIT
count=$((${#mutants[@]} / 4))
# The calling script has moved into its own directory, so it is run again by its base name: a
# relative `$0` would no longer resolve from there.
seq 0 $((count - 1)) | xargs -P "${MUTANT_JOBS:-3}" -I{} bash "./$(basename "$0")" --mutant {}

survivors=0
for ((i = 0; i < count; i++)); do
  cat "$work/$i.out"
  if [ ! -s "$work/$i.out" ] || grep -qE '^(SURVIVED|ERROR)' "$work/$i.out"; then
    survivors=$((survivors + 1))
  fi
done
if [ "$survivors" -ne 0 ]; then
  echo "error: $survivors mutant(s) of Mempool/$model survived or could not be measured" >&2
  exit 1
fi
