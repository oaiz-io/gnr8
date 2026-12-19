#!/usr/bin/env bash
set -euo pipefail

# `! grep` alone is exempt from errexit, so negative assertions must fail explicitly.
assert_absent() {
  local status=0
  grep "$@" || status=$?
  if [[ "$status" -ne 1 ]]; then
    echo "expected no matching output (grep status $status)" >&2
    exit 1
  fi
}
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
python3 - "$tmp/report.json" <<'PY'
import json, sys
changes = []
for kind, gating in [('breaking', True), ('breaking', False), ('additive', False), ('doc_only', False)]:
    changes.append(dict(kind=kind, gating=gating, code='request.property.required.added',
                        message='hostile\n%::,\rmessage', file='main.go', line=25, span=dict(end_line=25)))
changes.append(dict(kind='breaking', gating=True, code='operation.removed', message='removed'))
changes.extend([changes[0].copy() for _ in range(60)])
with open(sys.argv[1], 'w') as out:
    json.dump(dict(schema_version=1, changes=changes), out)
PY
python3 "$repo_root/scripts/emit-action-annotations.py" "$tmp/report.json" examples/bookstore test-artifact > "$tmp/commands"
grep -Fx '::error file=examples/bookstore/main.go,line=25,endLine=25,title=gnr8%3A request.property.required.added::hostile%0A%25::,%0Dmessage' "$tmp/commands" >/dev/null
grep -F '::warning file=examples/bookstore/main.go' "$tmp/commands" >/dev/null
grep -F '::notice file=examples/bookstore/main.go' "$tmp/commands" >/dev/null
test "$(grep -c '^::.* file=' "$tmp/commands")" -eq 50
grep -Fx '::notice::gnr8: 14 further findings not annotated (1 unanchorable); see the job summary and the "test-artifact" artifact.' "$tmp/commands" >/dev/null
test "$(wc -l < "$tmp/commands")" -eq 51
assert_absent -F 'operation.removed' "$tmp/commands"
python3 "$repo_root/scripts/emit-action-annotations.py" --advisory \
  "$tmp/report.json" examples/bookstore test-artifact > "$tmp/advisory-commands"
test "$(grep -c '^::warning file=' "$tmp/advisory-commands")" -eq 49
test "$(grep -c '^::notice file=' "$tmp/advisory-commands")" -eq 1
assert_absent -F '::error file=' "$tmp/advisory-commands"
printf '{"schema_version":2,"changes":[]}' > "$tmp/report.json"
if python3 "$repo_root/scripts/emit-action-annotations.py" "$tmp/report.json" . report > "$tmp/commands" 2> "$tmp/error"; then exit 1; fi
grep -F 'gnr8 action: cannot emit API change annotations' "$tmp/error" >/dev/null
test ! -s "$tmp/commands"
# Execute the action's real input validation with both accepted boolean spellings and a bad one.
python3 - "$repo_root/action.yml" "$tmp/validate-step" <<'PYTHON'
from pathlib import Path
import sys, textwrap
step = Path(sys.argv[1]).read_text().split('    - name: Validate gnr8 action inputs\n')[1].split('\n    - name: ')[0]
Path(sys.argv[2]).write_text(textwrap.dedent(step.split('      run: |\n')[1]))
PYTHON
export CACHE_ENABLED=false INPUT_BINARY=gnr8 INSTALL_METHOD=path REQUESTED_VERSION=lock
export REPORT_API_CHANGES=false SKIP_CHECK=false BASE_REF=HEAD SETUP_GO=false SETUP_NODE=false SETUP_PYTHON=false SETUP_RUST=false
export WORKING_DIRECTORIES="$repo_root/examples/bookstore"
export FAIL_ON_BREAKING=true
ANNOTATE_API_CHANGES=false bash "$tmp/validate-step"
ANNOTATE_API_CHANGES=true bash "$tmp/validate-step"
SKIP_CHECK=true REPORT_API_CHANGES=true ANNOTATE_API_CHANGES=false bash "$tmp/validate-step"
if SKIP_CHECK=true REPORT_API_CHANGES=false ANNOTATE_API_CHANGES=false bash "$tmp/validate-step" 2> "$tmp/error"; then exit 1; fi
grep -F 'skip-check cannot be true when report-api-changes is false' "$tmp/error" >/dev/null
if SKIP_CHECK=yes ANNOTATE_API_CHANGES=false bash "$tmp/validate-step" 2> "$tmp/error"; then exit 1; fi
grep -F 'skip-check must be "true" or "false"' "$tmp/error" >/dev/null
if ANNOTATE_API_CHANGES=yes bash "$tmp/validate-step" 2> "$tmp/error"; then exit 1; fi
grep -F 'annotate-api-changes must be "true" or "false"' "$tmp/error" >/dev/null
if FAIL_ON_BREAKING=yes ANNOTATE_API_CHANGES=true bash "$tmp/validate-step" 2> "$tmp/error"; then exit 1; fi
grep -F 'fail-on-breaking must be "true" or "false"' "$tmp/error" >/dev/null

# Older CLI binaries without `--markdown-output` still produce JSON reports and workflow annotations.
older_cli="$tmp/gnr8-no-md-out"
cat > "$older_cli" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "changes" && "${2:-}" == "--help" ]]; then
  printf 'Usage: gnr8 changes [OPTIONS] --base <REF>\n  --markdown\n'
  exit 0
fi
for arg in "$@"; do
  if [[ "$arg" == "--markdown-output" ]]; then
    echo "error: unexpected argument '--markdown-output'" >&2
    exit 2
  fi
done
if [[ "$1" == --json ]]; then
  cat <<'JSON'
{
  "schema_version": 1,
  "base": {"ref": "HEAD", "resolved": "0123456789012345678901234567890123456789"},
  "summary": {
    "breaking": 1,
    "additive": 0,
    "doc_only": 0,
    "gating": 1
  },
  "changes": [{
    "kind": "breaking",
    "code": "operation.removed",
    "operation": "DELETE /books/{id}",
    "gating": true,
    "message": "operation removed",
    "file": "main.go",
    "line": 12
  }]
}
JSON
else
  printf 'Summary: 1 breaking changes detected.\n'
fi
exit 1
SH
chmod +x "$older_cli"
: > "$tmp/older-output"
: > "$tmp/older-summary"
GNR8_BIN="$older_cli" BASE_REF=HEAD \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$tmp/older-output" GITHUB_STEP_SUMMARY="$tmp/older-summary" \
  GITHUB_JOB=test "$repo_root/scripts/run-action-changes.sh" > "$tmp/older-annotations"
grep -F '::error file=' "$tmp/older-annotations" >/dev/null
grep -F 'operation.removed' "$tmp/older-annotations" >/dev/null
grep -Fx 'gating=true' "$tmp/older-output" >/dev/null

# Resolve gnr8 binary resolves relative paths to absolute paths (even with CDPATH set), and
# Run gnr8 check propagates non-zero check exit codes explicitly across Bash versions.
python3 - "$repo_root/action.yml" "$tmp/resolve-bin-step" "$tmp/check-step" <<'PYTHON'
from pathlib import Path
import sys, textwrap
text = Path(sys.argv[1]).read_text()
for name, dest in [
    ('    - name: Resolve gnr8 binary\n', sys.argv[2]),
    ('    - name: Run gnr8 check\n', sys.argv[3]),
]:
    step = text.split(name)[1].split('\n    - name: ')[0]
    Path(dest).write_text(textwrap.dedent(step.split('      run: |\n')[1]))
PYTHON

mkdir -p "$tmp/bin-dir" "$tmp/decoy-cdpath/bin-dir" "$tmp/proj-dir"
cat > "$tmp/bin-dir/fake-gnr8" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" ]]; then
  echo "gnr8 0.26.0"
  exit 0
fi
if [[ "${1:-}" == "check" ]]; then
  exit "${FAKE_CHECK_EXIT:-0}"
fi
exit 2
SH
chmod +x "$tmp/bin-dir/fake-gnr8"
# Relative path without leading `./` must ignore a decoy CDPATH entry.
: > "$tmp/bin-out"
(
  cd "$tmp"
  CDPATH="$tmp/decoy-cdpath" INPUT_BINARY="bin-dir/fake-gnr8" INSTALL_METHOD=release \
    RELEASE_BIN="$tmp/unused" GITHUB_OUTPUT="$tmp/bin-out" bash "$tmp/resolve-bin-step" >/dev/null
)
resolved_bin="$(sed -n 's/^path=//p' "$tmp/bin-out")"
[[ "$resolved_bin" == "$tmp/bin-dir/fake-gnr8" && -x "$resolved_bin" ]]

# Bare binary name resolved through a relative PATH entry must also normalize to an absolute path.
: > "$tmp/bin-out-bare"
(
  cd "$tmp"
  CDPATH="$tmp/decoy-cdpath" PATH="bin-dir:$PATH" INPUT_BINARY="fake-gnr8" INSTALL_METHOD=release \
    RELEASE_BIN="$tmp/unused" GITHUB_OUTPUT="$tmp/bin-out-bare" bash "$tmp/resolve-bin-step" >/dev/null
)
resolved_bare="$(sed -n 's/^path=//p' "$tmp/bin-out-bare")"
[[ "$resolved_bare" == "$tmp/bin-dir/fake-gnr8" && -x "$resolved_bare" ]]

# Physical directory resolution matches kernel lookup when PATH contains `symlink/../bin`.
mkdir -p "$tmp/actual/inner" "$tmp/actual/bin" "$tmp/bin"
ln -s "$tmp/actual/inner" "$tmp/shim"
cp "$tmp/bin-dir/fake-gnr8" "$tmp/actual/bin/fake-gnr8"
cat > "$tmp/bin/fake-gnr8" <<'SH'
#!/usr/bin/env bash
echo "wrong decoy binary" >&2
exit 99
SH
chmod +x "$tmp/bin/fake-gnr8"
: > "$tmp/bin-out-phys"
(
  cd "$tmp"
  PATH="shim/../bin:$PATH" INPUT_BINARY="fake-gnr8" INSTALL_METHOD=release \
    RELEASE_BIN="$tmp/unused" GITHUB_OUTPUT="$tmp/bin-out-phys" bash "$tmp/resolve-bin-step" >/dev/null
)
resolved_phys="$(sed -n 's/^path=//p' "$tmp/bin-out-phys")"
[[ "$resolved_phys" == "$(cd -P -- "$tmp/actual/bin" && pwd -P)/fake-gnr8" ]]

# Directories are rejected as binaries, and missing-binary errors retain the requested name.
if INPUT_BINARY="$tmp/bin-dir" INSTALL_METHOD=release RELEASE_BIN="$tmp/unused" \
  GITHUB_OUTPUT="$tmp/bin-out-dir" bash "$tmp/resolve-bin-step" 2>"$tmp/bin-err-dir"; then
  exit 1
fi
grep -F 'binary is not executable:' "$tmp/bin-err-dir" >/dev/null
if INPUT_BINARY="definitely-missing-gnr8-bin" INSTALL_METHOD=release RELEASE_BIN="$tmp/unused" \
  GITHUB_OUTPUT="$tmp/bin-out-miss" bash "$tmp/resolve-bin-step" 2>"$tmp/bin-err-miss"; then
  exit 1
fi
grep -F 'binary not found on PATH: definitely-missing-gnr8-bin' "$tmp/bin-err-miss" >/dev/null

GNR8_BIN="$resolved_bare" WORKING_DIRECTORIES="$tmp/proj-dir" EXTRA_ARGS="" \
  INPUT_BINARY="fake-gnr8" INSTALL_METHOD=release FAKE_CHECK_EXIT=0 \
  bash "$tmp/check-step" >/dev/null
check_drift_status=0
GNR8_BIN="$resolved_bare" WORKING_DIRECTORIES="$tmp/proj-dir" EXTRA_ARGS="" \
  INPUT_BINARY="fake-gnr8" INSTALL_METHOD=release FAKE_CHECK_EXIT=1 \
  bash "$tmp/check-step" >/dev/null || check_drift_status=$?
test "$check_drift_status" -eq 1

# Run gnr8 check uses physical directory traversal (`cd -P`) for `symlink/../proj`.
mkdir -p "$tmp/actual/proj" "$tmp/proj"
cat > "$tmp/bin-dir/check-pwd-gnr8" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "check" ]]; then
  pwd -P > "$CHECK_PWD_OUT"
  exit 0
fi
exit 2
SH
chmod +x "$tmp/bin-dir/check-pwd-gnr8"
(
  cd "$tmp"
  CHECK_PWD_OUT="$tmp/check-pwd.txt" GNR8_BIN="$tmp/bin-dir/check-pwd-gnr8" \
    WORKING_DIRECTORIES="shim/../proj" EXTRA_ARGS="" \
    INPUT_BINARY="$tmp/bin-dir/check-pwd-gnr8" INSTALL_METHOD=release \
    bash "$tmp/check-step" >/dev/null
)
[[ "$(cat "$tmp/check-pwd.txt")" == "$(cd -P -- "$tmp/actual/proj" && pwd -P)" ]]

# Multiline binary path (e.g. via symlink targeting `bin\n`) encodes cleanly into GITHUB_OUTPUT,
# and bare lookup preserves trailing newlines and leading-dash executable names on PATH.
nl_bin_dir="$tmp/bin-nl"$'\n'
mkdir -p "$nl_bin_dir" "$tmp/bin-nl" "$tmp/nl-path-dir"
ln -s "$nl_bin_dir" "$tmp/bin-nl-link"
cp "$tmp/bin-dir/fake-gnr8" "$nl_bin_dir/fake-gnr8"
cat > "$tmp/nl-path-dir/fake-nl" <<'SH'
#!/usr/bin/env bash
echo "wrong stripped-newline decoy" >&2
exit 99
SH
chmod +x "$tmp/nl-path-dir/fake-nl"
cp "$tmp/bin-dir/fake-gnr8" "$tmp/nl-path-dir/fake-nl"$'\n'
cp "$tmp/bin-dir/fake-gnr8" "$tmp/nl-path-dir/-fake-dash"
: > "$tmp/bin-out-nl"
(
  cd "$tmp"
  INPUT_BINARY="bin-nl-link/fake-gnr8" INSTALL_METHOD=release RELEASE_BIN="$tmp/unused" \
    GITHUB_OUTPUT="$tmp/bin-out-nl" bash "$tmp/resolve-bin-step" >/dev/null
)
python3 - "$tmp/bin-out-nl" "$nl_bin_dir/fake-gnr8" <<'PYTHON'
from pathlib import Path
import os, sys
raw = Path(sys.argv[1]).read_text()
first, rest = raw.split('\n', 1)
assert first.startswith('path<<gnr8_'), repr(raw)
delim = first.split('<<', 1)[1]
body, tail = rest.rsplit(f'\n{delim}\n', 1)
assert tail == '', repr(tail)
assert body == os.path.realpath(os.path.dirname(sys.argv[2])) + '/fake-gnr8', (repr(body), repr(sys.argv[2]))
PYTHON

: > "$tmp/bin-out-nl-bare"
(
  cd "$tmp"
  PATH="$tmp/nl-path-dir:$PATH" INPUT_BINARY=$'fake-nl\n' INSTALL_METHOD=release \
    RELEASE_BIN="$tmp/unused" GITHUB_OUTPUT="$tmp/bin-out-nl-bare" bash "$tmp/resolve-bin-step" >/dev/null
)
python3 - "$tmp/bin-out-nl-bare" <<'PYTHON'
from pathlib import Path
import sys
raw = Path(sys.argv[1]).read_text()
first, rest = raw.split('\n', 1)
assert first.startswith('path<<gnr8_'), repr(raw)
delim = first.split('<<', 1)[1]
body, tail = rest.rsplit(f'\n{delim}\n', 1)
assert tail == '' and body.endswith('/fake-nl\n'), repr(body)
PYTHON

: > "$tmp/bin-out-dash-bare"
(
  cd "$tmp"
  PATH="$tmp/nl-path-dir:$PATH" INPUT_BINARY="-fake-dash" INSTALL_METHOD=release \
    RELEASE_BIN="$tmp/unused" GITHUB_OUTPUT="$tmp/bin-out-dash-bare" bash "$tmp/resolve-bin-step" >/dev/null
)
resolved_dash="$(sed -n 's/^path=//p' "$tmp/bin-out-dash-bare")"
[[ "$resolved_dash" == "$tmp/nl-path-dir/-fake-dash" ]]

# Literal `-` directory names resolve `./-` instead of `$OLDPWD`, and Bash `type -P` option
# rewriting (`-type` -> `-t`) fails closed rather than executing `-t`.
mkdir -p "$tmp/-" "$tmp/oldpwd-decoy"
cp "$tmp/bin-dir/fake-gnr8" "$tmp/-/fake-gnr8"
cat > "$tmp/nl-path-dir/-t" <<'SH'
#!/usr/bin/env bash
echo "wrong -t binary" >&2
exit 99
SH
chmod +x "$tmp/nl-path-dir/-t"
: > "$tmp/bin-out-literal-dash"
(
  cd "$tmp/oldpwd-decoy"
  cd "$tmp"
  INPUT_BINARY="-/fake-gnr8" INSTALL_METHOD=release RELEASE_BIN="$tmp/unused" \
    GITHUB_OUTPUT="$tmp/bin-out-literal-dash" bash "$tmp/resolve-bin-step" >/dev/null
)
resolved_lit_dash="$(sed -n 's/^path=//p' "$tmp/bin-out-literal-dash")"
[[ "$resolved_lit_dash" == "$(cd -P -- "$tmp/-" && pwd -P)/fake-gnr8" ]]

(
  cd "$tmp/oldpwd-decoy"
  cd "$tmp"
  CHECK_PWD_OUT="$tmp/check-lit-dash-pwd.txt" GNR8_BIN="$tmp/bin-dir/check-pwd-gnr8" \
    WORKING_DIRECTORIES="-" EXTRA_ARGS="" \
    INPUT_BINARY="$tmp/bin-dir/check-pwd-gnr8" INSTALL_METHOD=release \
    bash "$tmp/check-step" >/dev/null
)
[[ "$(cat "$tmp/check-lit-dash-pwd.txt")" == "$(cd -P -- "$tmp/-" && pwd -P)" ]]

if PATH="$tmp/nl-path-dir:$PATH" INPUT_BINARY="-type" INSTALL_METHOD=release \
  RELEASE_BIN="$tmp/unused" GITHUB_OUTPUT="$tmp/bin-out-type-miss" \
  bash "$tmp/resolve-bin-step" 2>"$tmp/bin-err-type-miss"; then
  exit 1
fi
grep -F 'binary not found on PATH: -type' "$tmp/bin-err-type-miss" >/dev/null

echo 'action annotation tests: OK (20 cases)'
