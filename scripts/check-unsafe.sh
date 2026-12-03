#!/usr/bin/env bash
# Fails unless src/trusted.rs is the only Rust file that opts out of the
# crate-wide `deny(unsafe_code)`.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
allowed="$(grep -rlE 'allow\((.*,)?\s*unsafe_code' src | sort | tr '\n' ' ')"
if [[ "$allowed" != "src/trusted.rs " ]]; then
  echo "unsafe_code may only be allowed in src/trusted.rs, found: ${allowed:-none}" >&2
  exit 1
fi
grep -q '^unsafe_code = "deny"$' Cargo.toml
grep -q '^#!\[deny(unsafe_code)\]$' src/lib.rs
# Include integration tests, benchmarks, examples, build scripts and fuzzers.
# Reject local lint overrides even if the attribute spans several lines.
python3 - <<'PY'
import pathlib, re, subprocess
files = subprocess.check_output(["git", "ls-files", "-z", "--", "*.rs"]).split(b"\0")
for name in filter(None, files):
    path = pathlib.Path(name.decode())
    if path.as_posix() == "src/trusted.rs":
        continue
    text = path.read_text(encoding="utf-8")
    if re.search(r"\b(?:allow|expect|warn)\s*\([^)]*\bunsafe_code\b", text):
        raise SystemExit(f"unsafe_code override in {path}")
    if re.search(r"(?m)^(?!\s*//).*\bunsafe\s*(?:\{|fn\b|impl\b|trait\b|extern\b)", text):
        raise SystemExit(f"unsafe outside trusted.rs in {path}")
PY
echo "unsafe is confined to src/trusted.rs"
