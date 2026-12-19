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
runner="$repo_root/scripts/run-action-changes.sh"
tmp="$(mktemp -d)"
# A working directory whose name is meaningful in Markdown, inside the checkout so the runner's base
# ref resolves from it. `target/` is ignored, so this leaves the tree clean.
weird_dir="$repo_root/target/gnr8-action-changes-test/a<b>&c"
mkdir -p "$weird_dir"
trap 'rm -rf "$tmp" "$repo_root/target/gnr8-action-changes-test"' EXIT

# The fake renders nothing: it returns what the real CLI returns for each format, so the runner is
# tested against the CLI's contract rather than against a second implementation of the report.
fake="$tmp/gnr8"
cat > "$fake" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "changes" && "${2:-}" == "--help" ]]; then
  printf 'Usage: gnr8 changes [OPTIONS] --base <REF>\n  --markdown-output <PATH>\n'
  exit 0
fi
printf '%q ' "$@" >> "$FAKE_LOG"
printf '\n' >> "$FAKE_LOG"
if [[ -n "${FAIL_PROJECT:-}" && "$PWD" == "$FAIL_PROJECT" ]]; then exit 2; fi
markdown_output=""
args=("$@")
for ((i=0; i<${#args[@]}; i++)); do
  if [[ "${args[$i]}" == "--markdown-output" && $((i + 1)) -lt ${#args[@]} ]]; then
    markdown_output="${args[$((i + 1))]}"
  fi
done
if [[ -n "$markdown_output" ]]; then
  if [[ "${OVERSIZED:-false}" == true ]]; then
    python3 -c 'print("    " + "x" * (901 * 1024))' > "$markdown_output"
  else
    cat > "$markdown_output" <<'MARKDOWN'
Base: <code>HEAD</code> → <code>0123456789012345678901234567890123456789</code>

Exempt tags: <code>internal</code>

Protected operations: <code>POST /books</code>

Summary: 1 breaking changes detected; 1 protected-surface breaking changes; 0 additive changes; 0 documentation-only changes.

Breaking — protected surface (1)

    BREAKING  DELETE /books/{id}  operation removed ## injected heading
        Code: operation.removed
        SDK operations: deleteBook (DELETE /books/{id}), listBooks (GET /books)
        Source: handlers/<books>.go:42
MARKDOWN
  fi
fi
if [[ "${INVALID_JSON:-false}" == true && "$1" == --json ]]; then
  printf '{}\n'
  exit 1
fi
cat <<'JSON'
{
  "schema_version": 1,
  "base": {"ref": "HEAD", "resolved": "0123456789012345678901234567890123456789"},
  "policy": {
    "exempt_tags": ["internal"],
    "gate_operations": ["POST /books"]
  },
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
    "affected_operations": {
      "base": [
        {"operation": "DELETE /books/{id}", "operation_id": "deleteBook"},
        {"operation": "GET /books", "operation_id": "listBooks"}
      ],
      "current": null
    },
    "tags": {"base": ["books"], "current": null},
    "exempt": {"base": false, "current": null},
    "protected": {"base": true, "current": null},
    "gating": true,
    "message": "operation removed\n## injected heading",
    "file": "handlers/<books>.go",
    "line": 42
  }]
}
JSON
exit 1
SH
chmod +x "$fake"

output="$tmp/output"
summary="$tmp/summary"
log="$tmp/args"
: > "$output"
: > "$summary"
: > "$log"

GNR8_BIN="$fake" \
BASE_REF=HEAD \
EXEMPT_TAGS=$'internal\ninternal\n#partner\n partner APIs ' \
GATE_OPERATIONS=$'POST /books\nGET /reports' \
WORKING_DIRECTORIES="$repo_root/examples/bookstore" \
RUNNER_TEMP="$tmp" \
GITHUB_OUTPUT="$output" \
GITHUB_STEP_SUMMARY="$summary" \
GITHUB_JOB=test \
FAKE_LOG="$log" \
  "$runner" > "$tmp/run-stdout"

grep -Fx 'gating=true' "$output" >/dev/null
grep -Fx 'breaking-changes=true' "$output" >/dev/null
grep -Fx 'breaking-count=1' "$output" >/dev/null
grep -Fx 'gating-count=1' "$output" >/dev/null
grep -Ex 'report-digest=[0-9a-f]+' "$output" >/dev/null
grep -F 'artifact-name=gnr8-api-changes-test-' "$output" >/dev/null
grep -F 'BREAKING  DELETE /books/{id}  operation removed ## injected heading' "$summary" >/dev/null
grep -F 'SDK operations: deleteBook (DELETE /books/{id}), listBooks (GET /books)' "$summary" >/dev/null
grep -F 'Source: handlers/<books>.go:42' "$summary" >/dev/null
artifact_name="$(sed -n 's/^artifact-name=//p' "$output")"
grep -Ex 'artifact-name=gnr8-api-changes-test-[0-9a-f]{8}' "$output" >/dev/null
grep -Fx "<!-- gnr8-api-changes:$artifact_name -->" "$summary" >/dev/null
grep -Fx "marker=<!-- gnr8-api-changes:$artifact_name -->" "$output" >/dev/null
if grep -E '^## injected heading$|^```' "$summary" >/dev/null; then
  echo "report content escaped its indented code block" >&2
  exit 1
fi
# Both reports come from ONE CLI invocation: JSON on stdout and Markdown via --markdown-output.
test "$(wc -l < "$log")" -eq 1
grep -F -- '--json changes --base HEAD' "$log" >/dev/null
grep -F -- '--markdown-output ' "$log" >/dev/null
grep -F -- '--exempt-tag internal --exempt-tag internal' "$log" >/dev/null
grep -F -- '--exempt-tag \#partner' "$log" >/dev/null
grep -F -- '--exempt-tag \ partner\ APIs\ ' "$log" >/dev/null
grep -F -- '--gate-operation POST\ /books --gate-operation GET\ /reports' "$log" >/dev/null
report_root="$(sed -n 's/^report-root=//p' "$output")"
test -s "$report_root/001/report.json"
test -s "$report_root/001/report.md"

# The default configuration exempts nothing, which leaves the tag loop appending no arguments at
# all. Expanding an empty array under `set -u` is fatal on bash 3.2 (GitHub's macOS runners), so
# the empty case must run the binary, not merely parse.
empty_output="$tmp/output-empty"
empty_summary="$tmp/summary-empty"
empty_log="$tmp/args-empty"
: > "$empty_output"
: > "$empty_summary"
: > "$empty_log"

GNR8_BIN="$fake" \
BASE_REF=HEAD \
EXEMPT_TAGS="" \
WORKING_DIRECTORIES="$weird_dir" \
RUNNER_TEMP="$tmp" \
GITHUB_OUTPUT="$empty_output" \
GITHUB_STEP_SUMMARY="$empty_summary" \
GITHUB_JOB=test \
FAKE_LOG="$empty_log" \
  "$runner" > "$tmp/run-stdout"

grep -Fx 'gating=true' "$empty_output" >/dev/null
grep -Fx 'breaking-count=1' "$empty_output" >/dev/null
grep -F -- '--base HEAD' "$empty_log" >/dev/null
if grep -F -- '--exempt-tag' "$empty_log" >/dev/null; then
  echo "empty exempt-tags must not pass --exempt-tag" >&2
  exit 1
fi
if grep -F -- '--gate-operation' "$empty_log" >/dev/null; then
  echo "empty gate-operations must not pass --gate-operation" >&2
  exit 1
fi
# The heading is the one value this script renders, so it escapes it.
grep -F 'a&lt;b&gt;&amp;c' "$empty_summary" >/dev/null
if grep -F 'a<b>&c' "$empty_summary" >/dev/null; then
  echo "working directory reached the heading unescaped" >&2
  exit 1
fi

# Separate matrix invocations own distinct markers, each derived from its artifact name.
second_name="$(sed -n 's/^artifact-name=//p' "$empty_output")"
test "$artifact_name" != "$second_name"
grep -Fx "<!-- gnr8-api-changes:$second_name -->" "$empty_summary" >/dev/null

stderr="$tmp/missing-stderr"
if GNR8_BIN="$fake" \
  BASE_REF=refs/heads/not-present \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" \
  RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" \
  GITHUB_STEP_SUMMARY="$summary" \
  FAKE_LOG="$log" \
  "$runner" > "$tmp/run-stdout" 2> "$stderr"; then
  echo "expected missing base history to fail" >&2
  exit 1
fi
grep -F 'checkout with fetch-depth: 0' "$stderr" >/dev/null

# A complete first project survives a failed second project. Only completion outputs stay absent.
: > "$output"
: > "$summary"
if GNR8_BIN="$fake" BASE_REF=HEAD FAIL_ON_BREAKING=false FAIL_PROJECT="$weird_dir" \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore"$'\n'"$weird_dir" \
  RUNNER_TEMP="$tmp" GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" \
  GITHUB_JOB=test FAKE_LOG="$log" "$runner" > "$tmp/run-stdout" 2> "$stderr"; then
  echo "expected project 2 to fail" >&2; exit 1
fi
grep -F 'report-root=' "$output" >/dev/null
grep -F 'artifact-name=' "$output" >/dev/null
grep -F 'BREAKING  DELETE /books/{id}' "$summary" >/dev/null
assert_absent -E '^(combined-report|gating)=' "$output"
report_root="$(sed -n 's/^report-root=//p' "$output")"
test -s "$report_root/001/report.md"
test -s "$report_root/001/report.json"

# Advisory mode accepts the CLI's status 1, keeps every publication output, and downgrades a
# protected breaking annotation to a warning. Status 2 above remains a hard failure in this mode.
: > "$output"
: > "$summary"
GNR8_BIN="$fake" BASE_REF=HEAD FAIL_ON_BREAKING=false \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/advisory"
grep -Fx 'gating=true' "$output" >/dev/null
grep -Fx 'gating-count=1' "$output" >/dev/null
grep -F 'Enforcement: advisory' "$summary" >/dev/null
grep -F '::warning file=' "$tmp/advisory" >/dev/null
assert_absent -F '::error file=' "$tmp/advisory"
report_root="$(sed -n 's/^report-root=//p' "$output")"
test -s "$report_root/001/report.json"
test -s "$report_root/001/report.md"
test -s "$(sed -n 's/^combined-report=//p' "$output")"

# Keep both full artifacts when the summary budget cannot accommodate a whole project block.
: > "$output"
: > "$summary"
GNR8_BIN="$fake" BASE_REF=HEAD OVERSIZED=true \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore"$'\n'"$weird_dir" \
  RUNNER_TEMP="$tmp" GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" \
  GITHUB_JOB=test FAKE_LOG="$log" "$runner" > "$tmp/run-stdout"
grep -F 'Report truncated at 900 KiB' "$summary" >/dev/null
test "$(grep -c 'Report truncated' "$summary")" -eq 1
test "$(wc -c < "$summary")" -lt $((1024 * 1024))
grep -Fx 'gating=true' "$output" >/dev/null
report_root="$(sed -n 's/^report-root=//p' "$output")"
test "$(wc -c < "$report_root/report.md")" -gt $((1800 * 1024))
test "$(grep -c '^<!-- gnr8-api-changes:' "$report_root/report.md")" -eq 2

# The explicit off switch emits no annotations while retaining the gate.
: > "$output"
: > "$summary"
GNR8_BIN="$fake" BASE_REF=HEAD ANNOTATE_API_CHANGES=false \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/off"
assert_absent -E '^::(error|warning|notice)' "$tmp/off"
grep -Fx 'gating=true' "$output" >/dev/null

# An interpreter prerequisite is explicit; no second JSON-reading path exists.
mkdir -p "$tmp/no-python"
for tool in bash git cut mktemp cat wc dirname mkdir sed; do
  ln -s "$(command -v "$tool")" "$tmp/no-python/$tool"
done
: > "$output"
if PATH="$tmp/no-python" GNR8_BIN="$fake" BASE_REF=HEAD ANNOTATE_API_CHANGES=true \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/run-stdout" 2> "$stderr"; then exit 1; fi
grep -F 'annotate-api-changes requires python3' "$stderr" >/dev/null

# Disabled annotations also work without the interpreter.
: > "$output"
PATH="$tmp/no-python" GNR8_BIN="$fake" BASE_REF=HEAD ANNOTATE_API_CHANGES=false \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/off"
grep -Fx 'gating=true' "$output" >/dev/null
assert_absent -E '^::(error|warning|notice)' "$tmp/off"

# Summary write and emitter failures still publish the completed gate and report path.
: > "$output"
GNR8_BIN="$fake" BASE_REF=HEAD INVALID_JSON=true \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$tmp/missing/summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/failures" 2> "$stderr"
grep -F 'could not publish the step summary' "$tmp/failures" >/dev/null
grep -F 'could not publish API change annotations' "$tmp/failures" >/dev/null
grep -Fx 'gating=true' "$output" >/dev/null
grep -F 'combined-report=' "$output" >/dev/null
assert_absent -E '^(breaking-changes|breaking-count|gating-count)=' "$output"

# Multiline runner paths cannot inject extra GitHub outputs.
multiline_temp="$tmp/line"$'\n'"gating=false"
mkdir -p "$multiline_temp"
: > "$output"
GNR8_BIN="$fake" BASE_REF=HEAD ANNOTATE_API_CHANGES=false \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$multiline_temp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/run-stdout"
python3 - "$output" <<'PYTHON'
from pathlib import Path
import sys
lines = iter(Path(sys.argv[1]).read_text().splitlines())
outputs = {}
for line in lines:
    if '<<' in line:
        name, delimiter = line.split('<<', 1)
        values = []
        for part in lines:
            if part == delimiter:
                break
            values.append(part)
        outputs[name] = '\n'.join(values)
    else:
        name, value = line.split('=', 1)
        outputs[name] = value
assert set(outputs) == {'report-root', 'artifact-name', 'marker', 'gating', 'breaking-changes',
                        'breaking-count', 'gating-count', 'combined-report', 'report-digest'}
assert outputs['gating'] == 'true'
assert '\ngating=false/' in outputs['report-root']
assert Path(outputs['combined-report']).is_file()
PYTHON

# A carriage return in a directory cannot split Markdown or workflow commands.
control_dir="$repo_root/target/gnr8-action-changes-test/a"$'\r'"## injected heading"
mkdir -p "$control_dir"
: > "$output"
: > "$summary"
GNR8_BIN="$fake" BASE_REF=HEAD WORKING_DIRECTORIES="$control_dir" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$output" GITHUB_STEP_SUMMARY="$summary" FAKE_LOG="$log" \
  "$runner" > "$tmp/control"
assert_absent -F $'\r' "$summary" "$tmp/control"
assert_absent -E '^## injected heading$' "$summary"
grep -Fx '::group::gnr8 changes project 1' "$tmp/control" >/dev/null
grep -F '%0D## injected heading/' "$tmp/control" >/dev/null

# Action metadata and its reference table expose the same advisory/filter contract. The default
# remains enforcing, and only the final status-1 gate step observes fail-on-breaking.
python3 - "$repo_root/action.yml" "$repo_root/docs/operations/artifacts-and-ci.md" <<'PYTHON'
from pathlib import Path
import re, sys
action = Path(sys.argv[1]).read_text()
docs = Path(sys.argv[2]).read_text()
inputs = action.split('\noutputs:\n', 1)[0].split('\ninputs:\n', 1)[1]
outputs = action.split('\noutputs:\n', 1)[1].split('\nruns:\n', 1)[0]
input_names = set(re.findall(r'^  ([a-z][a-z0-9-]*):$', inputs, re.M))
output_names = set(re.findall(r'^  ([a-z][a-z0-9-]*):$', outputs, re.M))
for name in ('fail-on-breaking', 'gate-operations', 'skip-check', 'go-cache-dependency-path'):
    assert name in input_names
    assert f'| `{name}` |' in docs
for name in ('breaking-changes', 'breaking-count', 'gating-count', 'report-artifact',
             'report-path', 'report-digest'):
    assert name in output_names
    assert f'`{name}`' in docs
fail_block = re.search(r'^  fail-on-breaking:\n(.*?)(?=^  [a-z][a-z0-9-]*:|\Z)',
                       inputs, re.M | re.S).group(1)
assert 'default: "true"' in fail_block
skip_block = re.search(r'^  skip-check:\n(.*?)(?=^  [a-z][a-z0-9-]*:|\Z)',
                       inputs, re.M | re.S).group(1)
assert 'default: "false"' in skip_block
check_step = action.split('    - name: Run gnr8 check\n', 1)[1].split('\n      shell:', 1)[0]
assert "inputs.skip-check != 'true'" in check_step
gate_step = action.split('    - name: Enforce API change gate\n', 1)[1]
assert "inputs.fail-on-breaking == 'true'" in gate_step.split('\n      shell:', 1)[0]
assert 'exit 1' in gate_step
PYTHON

# Earlier CLI binaries that do not expose `--markdown-output` in `changes --help` (including ones
# exposing a similar prefix such as `--markdown-output-format`) must still run cleanly via two
# invocations (`--json` and `--markdown`) without ever receiving `--markdown-output`.
fake_two_step="$tmp/gnr8-older"
cat > "$fake_two_step" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "changes" && "${2:-}" == "--help" ]]; then
  printf 'Usage: gnr8 changes [OPTIONS] --base <REF>\n  --markdown\n  --markdown-output-format <FMT>\n'
  exit 0
fi
printf '%q ' "$@" >> "$FAKE_LOG"
printf '\n' >> "$FAKE_LOG"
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
    "file": "handlers/books.go",
    "line": 42
  }]
}
JSON
else
  cat <<'MARKDOWN'
Summary: 1 breaking changes detected; 1 protected-surface breaking changes.

    BREAKING  DELETE /books/{id}  operation removed
MARKDOWN
fi
exit 1
SH
chmod +x "$fake_two_step"

older_output="$tmp/output-older"
older_summary="$tmp/summary-older"
older_log="$tmp/args-older"
: > "$older_output"
: > "$older_summary"
: > "$older_log"
GNR8_BIN="$fake_two_step" BASE_REF=HEAD \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$older_output" GITHUB_STEP_SUMMARY="$older_summary" \
  GITHUB_JOB=test FAKE_LOG="$older_log" "$runner" > "$tmp/older-stdout"
test "$(wc -l < "$older_log")" -eq 2
grep -F -- '--json changes --base HEAD' "$older_log" >/dev/null
grep -F -- 'changes --base HEAD --markdown' "$older_log" >/dev/null
assert_absent -F -- '--markdown-output' "$older_log"
grep -Fx 'gating=true' "$older_output" >/dev/null
grep -Fx 'breaking-count=1' "$older_output" >/dev/null
grep -F 'BREAKING  DELETE /books/{id}  operation removed' "$older_summary" >/dev/null

# Relative GNR8_BIN, bare GNR8_BIN via relative PATH, relative RUNNER_TEMP, and CDPATH decoys
# must all resolve against the real working directory without polluting JSON output.
rel_work="$tmp/rel-run"
mkdir -p "$rel_work/rt" "$tmp/decoy-cdpath/examples/bookstore" "$tmp/rel-bin"
(
  cd "$tmp/decoy-cdpath/examples/bookstore"
  git init -q
  git config user.email test@example.com
  git config user.name test
  touch README.md
  git add README.md
  git commit -qm decoy
)
cp "$fake" "$tmp/rel-bin/fake-gnr8-rel"
chmod +x "$tmp/rel-bin/fake-gnr8-rel"
rel_out="$tmp/output-rel"
rel_sum="$tmp/summary-rel"
rel_log="$tmp/args-rel"
: > "$rel_out"
: > "$rel_sum"
: > "$rel_log"
(
  cd "$repo_root"
  CDPATH="$tmp/decoy-cdpath" FAIL_PROJECT="$tmp/decoy-cdpath/examples/bookstore" \
    GNR8_BIN="$fake" BASE_REF=HEAD \
    WORKING_DIRECTORIES="examples/bookstore" RUNNER_TEMP="$rel_work/rt" \
    GITHUB_OUTPUT="$rel_out" GITHUB_STEP_SUMMARY="$rel_sum" \
    GITHUB_JOB=test FAKE_LOG="$rel_log" "$runner" > "$tmp/rel-stdout"
)
test "$(wc -l < "$rel_log")" -eq 1
grep -Fx 'gating=true' "$rel_out" >/dev/null
grep -Fx 'gating-count=1' "$rel_out" >/dev/null
rel_report_root="$(sed -n 's/^report-root=//p' "$rel_out")"
python3 - "$rel_report_root/001/report.json" <<'PYTHON'
import json, sys
data = json.loads(open(sys.argv[1]).read())
assert data["summary"]["gating"] == 1
PYTHON

# Relative GNR8_BIN (`./gnr8`) and bare GNR8_BIN resolved through a relative PATH entry must both
# normalize to absolute paths before cd'ing into working directories.
for mode in "./gnr8" "fake-gnr8-rel"; do
  safe_mode="${mode//\//_}"
  rel_path_out="$tmp/output-rel-$safe_mode"
  rel_path_sum="$tmp/summary-rel-$safe_mode"
  rel_path_log="$tmp/args-rel-$safe_mode"
  : > "$rel_path_out"
  : > "$rel_path_sum"
  : > "$rel_path_log"
  (
    cd "$tmp"
    CDPATH="$tmp/decoy-cdpath" PATH="rel-bin:$PATH" GNR8_BIN="$mode" BASE_REF=HEAD \
      WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="rel-run/rt" \
      GITHUB_OUTPUT="$rel_path_out" GITHUB_STEP_SUMMARY="$rel_path_sum" \
      GITHUB_JOB=test FAKE_LOG="$rel_path_log" "$runner" > "$tmp/rel-path-stdout"
  )
  test "$(wc -l < "$rel_path_log")" -eq 1
  grep -Fx 'gating=true' "$rel_path_out" >/dev/null
done

# Physical directory resolution must match kernel lookup for `symlink/../bin` in PATH, and
# directories must be rejected as GNR8_BIN.
mkdir -p "$tmp/phys-actual/inner" "$tmp/phys-actual/bin" "$tmp/bin"
ln -s "$tmp/phys-actual/inner" "$tmp/phys-shim"
cp "$fake" "$tmp/phys-actual/bin/fake-phys"
cat > "$tmp/bin/fake-phys" <<'SH'
#!/usr/bin/env bash
echo "wrong decoy binary" >&2
exit 99
SH
chmod +x "$tmp/bin/fake-phys"
phys_out="$tmp/output-phys"
phys_sum="$tmp/summary-phys"
phys_log="$tmp/args-phys"
: > "$phys_out"
: > "$phys_sum"
: > "$phys_log"
(
  cd "$tmp"
  PATH="phys-shim/../bin:$PATH" GNR8_BIN="fake-phys" BASE_REF=HEAD \
    WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="rel-run/rt" \
    GITHUB_OUTPUT="$phys_out" GITHUB_STEP_SUMMARY="$phys_sum" \
    GITHUB_JOB=test FAKE_LOG="$phys_log" "$runner" > "$tmp/phys-stdout"
)
test "$(wc -l < "$phys_log")" -eq 1
grep -Fx 'gating=true' "$phys_out" >/dev/null

# Working-directory traversal, base-ref verification, and annotation paths must all use physical
# resolution (`cd -P`) so `symlink/../proj` checks and annotates the physical target rather than a
# logical sibling decoy directory. Leaving the decoy without `.git` also pins the base-ref check.
mkdir -p "$tmp/wd-actual/inner" "$tmp/wd-actual/proj" "$tmp/proj"
(
  cd "$tmp/wd-actual/proj"
  git init -q
  git config user.email test@example.com
  git config user.name test
  touch README.md
  git add README.md
  git commit -qm real-proj
)
ln -s "$tmp/wd-actual/inner" "$tmp/wd-shim"
wd_out="$tmp/output-wd-phys"
wd_sum="$tmp/summary-wd-phys"
wd_log="$tmp/args-wd-phys"
: > "$wd_out"
: > "$wd_sum"
: > "$wd_log"
(
  cd "$tmp"
  FAIL_PROJECT="$(cd -P -- "$tmp/proj" && pwd -P)" GNR8_BIN="$fake" BASE_REF=HEAD \
    WORKING_DIRECTORIES="wd-shim/../proj" RUNNER_TEMP="rel-run/rt" \
    GITHUB_OUTPUT="$wd_out" GITHUB_STEP_SUMMARY="$wd_sum" \
    GITHUB_JOB=test FAKE_LOG="$wd_log" "$runner" > "$tmp/wd-phys-stdout"
)
test "$(wc -l < "$wd_log")" -eq 1
grep -Fx 'gating=true' "$wd_out" >/dev/null
grep -F 'file=wd-actual/proj/handlers/<books>.go,' "$tmp/wd-phys-stdout" >/dev/null
assert_absent -F 'file=proj/handlers/' "$tmp/wd-phys-stdout"

# Symlink targeting a directory with a trailing newline must not collapse onto a clean sibling,
# leading-dash directories must annotate without argparse option errors, and workspace root `.`
# must relativize to `.`.
nl_real="$tmp/service"$'\n'
mkdir -p "$nl_real" "$tmp/service" "$tmp/-api/project"
(
  cd "$nl_real"
  git init -q
  git config user.email test@example.com
  git config user.name test
  touch README.md
  git add README.md
  git commit -qm nl-real
)
(
  cd "$tmp/-api/project"
  git init -q
  git config user.email test@example.com
  git config user.name test
  touch README.md
  git add README.md
  git commit -qm dash-proj
)
ln -s "$nl_real" "$tmp/nl-link"
nl_out="$tmp/output-nl"
nl_sum="$tmp/summary-nl"
nl_log="$tmp/args-nl"
: > "$nl_out"
: > "$nl_sum"
: > "$nl_log"
(
  cd "$tmp"
  FAIL_PROJECT="$(cd -P -- "$tmp/service" && pwd -P)" GNR8_BIN="$fake" BASE_REF=HEAD \
    WORKING_DIRECTORIES="nl-link" RUNNER_TEMP="rel-run/rt" \
    GITHUB_OUTPUT="$nl_out" GITHUB_STEP_SUMMARY="$nl_sum" \
    GITHUB_JOB=test FAKE_LOG="$nl_log" "$runner" > "$tmp/nl-stdout"
)
test "$(wc -l < "$nl_log")" -eq 1
grep -Fx 'gating=true' "$nl_out" >/dev/null

dash_out="$tmp/output-dash"
dash_sum="$tmp/summary-dash"
dash_log="$tmp/args-dash"
: > "$dash_out"
: > "$dash_sum"
: > "$dash_log"
(
  cd "$tmp"
  GNR8_BIN="$fake" BASE_REF=HEAD \
    WORKING_DIRECTORIES="./-api/project" RUNNER_TEMP="rel-run/rt" \
    GITHUB_OUTPUT="$dash_out" GITHUB_STEP_SUMMARY="$dash_sum" \
    GITHUB_JOB=test FAKE_LOG="$dash_log" "$runner" > "$tmp/dash-stdout"
)
grep -F 'file=-api/project/handlers/<books>.go,' "$tmp/dash-stdout" >/dev/null
assert_absent -F 'could not publish API change annotations' "$tmp/dash-stdout"

dot_out="$tmp/output-dot"
dot_sum="$tmp/summary-dot"
dot_log="$tmp/args-dot"
: > "$dot_out"
: > "$dot_sum"
: > "$dot_log"
(
  cd "$tmp/-api/project"
  GNR8_BIN="$fake" BASE_REF=HEAD \
    WORKING_DIRECTORIES="." RUNNER_TEMP="$tmp" \
    GITHUB_OUTPUT="$dot_out" GITHUB_STEP_SUMMARY="$dot_sum" \
    GITHUB_JOB=test FAKE_LOG="$dot_log" "$runner" > "$tmp/dot-stdout"
)
grep -F '::error file=handlers/<books>.go,' "$tmp/dot-stdout" >/dev/null

# Absolute working directory inside workspace_root relativizes cleanly for annotations, and bare
# GNR8_BIN lookup preserves trailing newlines and leading-dash executable names on PATH.
abs_in_ws_out="$tmp/output-abs-in-ws"
abs_in_ws_sum="$tmp/summary-abs-in-ws"
abs_in_ws_log="$tmp/args-abs-in-ws"
: > "$abs_in_ws_out"
: > "$abs_in_ws_sum"
: > "$abs_in_ws_log"
(
  cd "$tmp"
  GNR8_BIN="$fake" BASE_REF=HEAD \
    WORKING_DIRECTORIES="$tmp/wd-actual/proj" RUNNER_TEMP="$tmp" \
    GITHUB_OUTPUT="$abs_in_ws_out" GITHUB_STEP_SUMMARY="$abs_in_ws_sum" \
    GITHUB_JOB=test FAKE_LOG="$abs_in_ws_log" "$runner" > "$tmp/abs-in-ws-stdout"
)
grep -F '::error file=wd-actual/proj/handlers/<books>.go,' "$tmp/abs-in-ws-stdout" >/dev/null

mkdir -p "$tmp/bare-edge-bin"
cat > "$tmp/bare-edge-bin/fake-nl" <<'SH'
#!/usr/bin/env bash
echo "wrong stripped-newline decoy" >&2
exit 99
SH
chmod +x "$tmp/bare-edge-bin/fake-nl"
cp "$fake" "$tmp/bare-edge-bin/fake-nl"$'\n'
cp "$fake" "$tmp/bare-edge-bin/-fake-dash"
for bare_name in $'fake-nl\n' "-fake-dash"; do
  bare_tag="${bare_name//$'\n'/_nl}"
  bare_out="$tmp/output-bare-$bare_tag"
  bare_sum="$tmp/summary-bare-$bare_tag"
  bare_log="$tmp/args-bare-$bare_tag"
  : > "$bare_out"
  : > "$bare_sum"
  : > "$bare_log"
  (
    cd "$tmp"
    PATH="$tmp/bare-edge-bin:$PATH" GNR8_BIN="$bare_name" BASE_REF=HEAD \
      WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
      GITHUB_OUTPUT="$bare_out" GITHUB_STEP_SUMMARY="$bare_sum" \
      GITHUB_JOB=test FAKE_LOG="$bare_log" "$runner" > "$tmp/bare-$bare_tag-stdout"
  )
  test "$(wc -l < "$bare_log")" -eq 1
  grep -Fx 'gating=true' "$bare_out" >/dev/null
done

# Literal `-` directory names (for GNR8_BIN and WORKING_DIRECTORIES) resolve `./-` instead of
# `$OLDPWD`, and `-type` with `-t` on PATH fails closed.
mkdir -p "$tmp/-" "$tmp/oldpwd-clean"
(
  cd "$tmp/-"
  git init -q
  git config user.email test@example.com
  git config user.name test
  touch README.md
  git add README.md
  git commit -qm literal-dash
)
cp "$fake" "$tmp/-/gnr8-in-dash"
cat > "$tmp/bare-edge-bin/-t" <<'SH'
#!/usr/bin/env bash
echo "wrong -t binary" >&2
exit 99
SH
chmod +x "$tmp/bare-edge-bin/-t"
lit_dash_out="$tmp/output-lit-dash"
lit_dash_sum="$tmp/summary-lit-dash"
lit_dash_log="$tmp/args-lit-dash"
: > "$lit_dash_out"
: > "$lit_dash_sum"
: > "$lit_dash_log"
(
  cd "$tmp/oldpwd-clean"
  cd "$tmp"
  FAIL_PROJECT="$(cd -P -- "$tmp/oldpwd-clean" && pwd -P)" GNR8_BIN="-/gnr8-in-dash" BASE_REF=HEAD \
    WORKING_DIRECTORIES="-" RUNNER_TEMP="$tmp" \
    GITHUB_OUTPUT="$lit_dash_out" GITHUB_STEP_SUMMARY="$lit_dash_sum" \
    GITHUB_JOB=test FAKE_LOG="$lit_dash_log" "$runner" > "$tmp/lit-dash-stdout"
)
test "$(wc -l < "$lit_dash_log")" -eq 1
grep -Fx 'gating=true' "$lit_dash_out" >/dev/null
grep -F '::error file=-/handlers/<books>.go,' "$tmp/lit-dash-stdout" >/dev/null

type_miss_status=0
PATH="$tmp/bare-edge-bin:$PATH" GNR8_BIN="-type" BASE_REF=HEAD \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$tmp/type-miss-out" GITHUB_STEP_SUMMARY="$tmp/type-miss-sum" \
  GITHUB_JOB=test "$runner" > "$tmp/type-miss-stdout" 2> "$tmp/type-miss-stderr" || type_miss_status=$?
test "$type_miss_status" -eq 2
grep -F "GNR8_BIN '-type' was not found on PATH" "$tmp/type-miss-stderr" >/dev/null

dir_bin_status=0
GNR8_BIN="$tmp/rel-bin" BASE_REF=HEAD \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$tmp/dir-bin-out" GITHUB_STEP_SUMMARY="$tmp/dir-bin-sum" \
  GITHUB_JOB=test "$runner" > "$tmp/dir-bin-stdout" 2> "$tmp/dir-bin-stderr" || dir_bin_status=$?
test "$dir_bin_status" -eq 2
grep -F 'is not executable' "$tmp/dir-bin-stderr" >/dev/null

# Empty report outputs must fail with exit 2 rather than succeeding silently in advisory mode.
fake_empty="$tmp/gnr8-empty"
cat > "$fake_empty" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "changes" && "${2:-}" == "--help" ]]; then
  printf 'Usage: gnr8 changes [OPTIONS] --base <REF>\n  --markdown\n'
  exit 0
fi
exit 1
SH
chmod +x "$fake_empty"
: > "$tmp/empty-out"
: > "$tmp/empty-sum"
empty_status=0
GNR8_BIN="$fake_empty" BASE_REF=HEAD FAIL_ON_BREAKING=false \
  WORKING_DIRECTORIES="$repo_root/examples/bookstore" RUNNER_TEMP="$tmp" \
  GITHUB_OUTPUT="$tmp/empty-out" GITHUB_STEP_SUMMARY="$tmp/empty-sum" \
  GITHUB_JOB=test "$runner" > "$tmp/empty-stdout" 2> "$tmp/empty-stderr" || empty_status=$?
test "$empty_status" -eq 2
grep -F 'produced an empty JSON report' "$tmp/empty-stderr" >/dev/null

echo "action changes tests: OK (29 cases)"
