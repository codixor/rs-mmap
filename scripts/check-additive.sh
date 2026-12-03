#!/usr/bin/env bash
# Compare full public signatures, including trait implementations and re-exports.
set -euo pipefail
export LC_ALL=C CARGO_TERM_COLOR=never
base=04ca495c1655b93413e90b8a5253c1bcf3fea8d0 # v0.4.0
tmp=$(mktemp -d)
mkdir "$tmp/base"
git archive "$base" | tar -x -C "$tmp/base"
python=python3
if [[ "${RUNNER_OS:-}" == Windows ]]; then python=python; fi
"$python" - "$tmp/base/Cargo.toml" <<'PY'
import json, subprocess, sys
def features(path):
    data = subprocess.check_output(["cargo", "+nightly", "metadata", "--no-deps", "--format-version", "1", "--manifest-path", path])
    return json.loads(data)["packages"][0]["features"]
old, new = features(sys.argv[1]), features("Cargo.toml")
for key, value in old.items():
    if new.get(key) != value:
        raise SystemExit(f"changed existing feature {key}")
PY
for mode in default all; do
  args=()
  if [[ "$mode" == all ]]; then args+=(--all-features); fi
  (cd "$tmp/base" && cargo +nightly public-api "${args[@]}") | sort > "$tmp/before"
  cargo +nightly public-api "${args[@]}" | sort > "$tmp/after"
  test -s "$tmp/before"
  test -s "$tmp/after"
  comm -23 "$tmp/before" "$tmp/after" > "$tmp/missing"
  if [[ -s "$tmp/missing" ]]; then
    echo "Removed or changed $mode public signatures"
    cat "$tmp/missing"
    exit 1
  fi
  echo "Preserved $(wc -l < "$tmp/before") public lines ($mode)"
done
