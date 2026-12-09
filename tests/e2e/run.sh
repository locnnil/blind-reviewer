#!/usr/bin/env bash
# End-to-end test of blind-orchestrator against the real `workshop` CLI.
#
# The agents are fakes (fake-copilot and fake-opencode next to this script):
# they script ticket ABC-1 over two review rounds and check what crosses
# between the workshops, so no agent credentials are needed. Launching the
# workshops needs network access, and Workshop must be able to create its
# ZFS pool: run this on a host or in an LXD VM, not in a nested container.
# Run it from a login session, or turn on lingering first (`loginctl
# enable-linger`): otherwise systemd stops the user manager that the
# `workshop` snap runs in, which ends long calls.
#
#   cargo build && tests/e2e/run.sh [path/to/blind-orchestrator]
#
# Everything lives under $E2E_ROOT (default ~/blind-e2e). The workshops are
# removed after a successful run unless E2E_KEEP=1, and kept for inspection
# after a failure.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
bin=${1:-$repo/target/debug/blind-orchestrator}
root=${E2E_ROOT:-$HOME/blind-e2e}
config=$root/orch/config.json
marker=.blind-e2e
dev_timeout=30
out=""

step() { printf '\n=== %s\n' "$*"; }
fact() { printf 'FACT: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf 'The workshops are left in %s for inspection.\n' "$root" >&2
  exit 1
}
assert_eq() { [ "$1" = "$2" ] || fail "$3: got [$1], want [$2]"; }
assert_has() { grep -qF -- "$2" <<<"$1" || fail "$3: [$2] not in [$1]"; }

# wexec <project> [flags...] <workshop> -- <command...>
wexec() {
  local name=$1
  shift
  workshop exec -p "$root/$name" -I "$@"
}

# orch <expected exit status> <args...>: the orchestrator's stdout ends up
# in $out, its progress lines in $root/last.err.
orch() {
  local want=$1 rc=0
  shift
  out=$("$bin" --config "$config" "$@" 2>"$root/last.err") || rc=$?
  sed 's/^/  | /' "$root/last.err"
  printf '%s\n' "$out"
  [ "$rc" -eq "$want" ] || fail "blind-orchestrator $* exited $rc, expected $want"
}

# Processes named sleep in the dev workshop (reads /proc: no procps needed).
sleepers() {
  wexec dev dev -- sh -c 'for d in /proc/[0-9]*; do
    c=$(tr "\0" " " <"$d/cmdline" 2>/dev/null) || continue
    case $c in "sleep "*) echo "${d#/proc/}: $c" ;; esac
  done'
}

remove_workshops() {
  local name
  for name in dev review; do
    if [ -d "$root/$name/.workshop" ]; then
      workshop remove -p "$root/$name" "$name" >/dev/null 2>&1 || true
    fi
  done
}

# launch <name>: the SDK store sometimes resets connections mid-launch, and
# a fresh launch after removing the half-made workshop succeeds.
launch() {
  local name=$1 attempt=1
  until workshop launch -p "$root/$name" "$name"; do
    [ "$attempt" -lt 3 ] || fail "could not launch the $name workshop"
    printf 'Launching %s failed; retrying.\n' "$name" >&2
    workshop remove -p "$root/$name" "$name" >/dev/null 2>&1 || true
    sleep $((attempt * 15))
    attempt=$((attempt + 1))
  done
}

step "Preflight"
command -v workshop >/dev/null || fail "the workshop CLI is not installed"
[ -x "$bin" ] || fail "no orchestrator binary at $bin (run cargo build)"
fact "workshop $(workshop --version)"
if [ -e "$root" ]; then
  [ -e "$root/$marker" ] || fail "$root exists and was not made by this script"
  remove_workshops
  rm -rf "$root"
fi

step "Building $root"
mkdir -p "$root"/{dev,review}/.workshop "$root"/orch "$root"/tickets
touch "$root/$marker"
git init -q --bare -b main "$root/upstream.git"
seed=$root/seed
git init -q -b main "$seed"
printf '# Demo\n\nA repository for the end-to-end test.\n' >"$seed/README.md"
git -C "$seed" add README.md
git -C "$seed" -c user.name=Owner -c user.email=owner@example.com commit -q -m "Initial commit"
git -C "$seed" push -q "$root/upstream.git" main
rm -rf "$seed"
for dir in dev/src review/src orch/trusted; do
  git clone -q "$root/upstream.git" "$root/$dir"
done

# The shipped definitions minus their SDKs: the fakes stand in for the agents.
strip_sdks() { sed '/^sdks:/,/^actions:/{/^actions:/!d}' "$1"; }
strip_sdks "$repo/examples/dev.yaml" >"$root/dev/.workshop/dev.yaml"
strip_sdks "$repo/examples/review.yaml" >"$root/review/.workshop/review.yaml"
if grep -q '^sdks:' "$root"/{dev,review}/.workshop/*.yaml; then
  fail "the SDKs were not stripped"
fi
cp "$repo/examples/tickets/ABC-1.md" "$root/tickets/"

cat >"$config" <<EOF
{
  "state_dir": "$root/orch/state",
  "tickets_dir": "$root/tickets",
  "trusted_clone": "$root/orch/trusted",
  "pin_manifest": "$root/orch/definitions.sha256",
  "base_ref": "origin/main",
  "implementer": { "name": "Alex", "email": "alex@example.com" },
  "reviewer": { "name": "Sam", "email": "sam@example.com" },
  "dev": {
    "project": "$root/dev",
    "workshop": "dev",
    "agent": "copilot",
    "credentials": [{ "env": "COPILOT_GITHUB_TOKEN" }],
    "timeout_secs": $dev_timeout,
    "transcript_dir": "/project/logs"
  },
  "review": {
    "project": "$root/review",
    "workshop": "review",
    "agent": "opencode",
    "credentials": [{ "env": "OPENAI_API_KEY" }],
    "timeout_secs": 120
  },
  "limits": { "step_timeout_secs": 120 }
}
EOF

step "Launching the workshops"
launch dev
launch review
workshop list -p "$root/dev"
workshop list -p "$root/review"

step "Workshop CLI behaviour the orchestrator relies on"
head -c 3000000 /dev/urandom >"$root/blob.bin"
want=$(sha256sum <"$root/blob.bin" | cut -d' ' -f1)
got=$(wexec dev dev -- sha256sum <"$root/blob.bin" | cut -d' ' -f1)
assert_eq "$got" "$want" "binary stdin reaches the workshop intact"
got=$(wexec dev dev -- cat <"$root/blob.bin" | sha256sum | cut -d' ' -f1)
assert_eq "$got" "$want" "binary stdout leaves the workshop intact"
rm -f "$root/blob.bin"
fact "3 MB of binary stdin and stdout pass through byte for byte"

got=$(wexec dev dev -- sh -c 'echo out; echo err >&2' 2>/dev/null)
assert_eq "$got" out "stdout carries only the command's stdout"
got=$(workshop run -p "$root/dev" -I dev -- status)
assert_eq "$got" "" "an action's stdout is just its output"
rc=0
wexec dev dev -- sh -c 'exit 7' || rc=$?
assert_eq "$rc" 7 "the exit status passes through"
fact "stdout is clean (no banners), stderr is separate, exit statuses pass through"

got=$(BLIND_E2E_PROBE=leaked wexec dev dev -- env)
if grep -q BLIND_E2E_PROBE <<<"$got"; then
  fail "the CLI's environment leaks into the workshop"
fi
got=$(BLIND_E2E_PROBE=passed wexec dev --env BLIND_E2E_PROBE dev -- printenv BLIND_E2E_PROBE)
assert_eq "$got" passed "--env NAME passes the CLI's value"
fact "only --env variables reach the workshop; --env NAME takes the CLI's value"

fact "workshop user: $(wexec dev dev -- sh -c 'echo "$(id -un) uid=$(id -u) HOME=$HOME cwd=$PWD"')"
got=$(wexec dev dev -- git --version) || fail "git is not in the base image"
fact "$got in the base image"
wexec dev dev -- git -C /project/src status --short >/dev/null ||
  fail "git refuses /project/src inside the workshop"
fact "git works on the host-made clone (no safe.directory needed)"
assert_eq "$(ls -A "$root/dev/.workshop")" dev.yaml ".workshop/ holds only the definition"
fact "project root after launch: $(ls -A "$root/dev" | tr '\n' ' ')"

start=$SECONDS rc=0
wexec dev --timeout 3s dev -- sh -c 'sleep 60 & wait' || rc=$?
elapsed=$((SECONDS - start))
fact "--timeout 3s: exit status $rc after ${elapsed}s"
[ "$rc" -ne 0 ] || fail "a timed-out command exited 0"
[ "$elapsed" -lt 30 ] || fail "--timeout did not stop the command"
left=$(sleepers)
if [ -n "$left" ]; then
  # Why the definitions run agents in a systemd scope and have `stop`.
  fact "--timeout ends only the top process; still running: $left"
  # shellcheck disable=SC2046 # one PID per word
  wexec dev dev -- kill $(cut -d: -f1 <<<"$left")
fi
[ -z "$(sleepers)" ] || fail "could not clean up after the --timeout check"

got=$(workshop run -p "$root/dev" -I dev -- stop </dev/null) || fail "stop fails when no agent runs"
assert_eq "$got" "" "stop prints nothing"
fact "the stop action succeeds when no agent runs"

step "Installing the fake agents"
wexec dev --uid 0 dev -- sh -c 'cat >/usr/local/bin/copilot && chmod 755 /usr/local/bin/copilot' \
  <"$here/fake-copilot"
wexec review --uid 0 review -- sh -c 'cat >/usr/local/bin/opencode && chmod 755 /usr/local/bin/opencode' \
  <"$here/fake-opencode"

export COPILOT_GITHUB_TOKEN=e2e-gh-token OPENAI_API_KEY=e2e-sk-review

step "pin, setup, status"
orch 0 pin
assert_has "$out" "pinned 2 definition file(s)" "pin"
orch 0 setup
assert_has "$out" "dev: includeCoAuthoredBy=false" "setup"
assert_has "$out" "review: ~/.config/opencode/agents/review.md" "setup"
orch 0 status
assert_has "$out" "no tickets started yet" "status"

step "A changed definition stops the run"
cp "$root/dev/.workshop/dev.yaml" "$root/dev.yaml.pinned"
echo "# edited by the agent" >>"$root/dev/.workshop/dev.yaml"
orch 1 run ABC-1
assert_has "$(cat "$root/last.err")" "workshop definitions changed since they were pinned" "pin check"
cp "$root/dev.yaml.pinned" "$root/dev/.workshop/dev.yaml"

step "ABC-1: telltales, a stray file and two review rounds"
orch 0 run ABC-1
assert_has "$out" "ABC-1: approved, ready to merge" "ABC-1"
trusted=$root/orch/trusted
v2=$(git -C "$trusted" rev-parse refs/tags/abc-1-v2)
git -C "$trusted" rev-parse -q --verify refs/tags/abc-1-v1 >/dev/null || fail "no v1 tag"
assert_eq "$(git -C "$trusted" rev-parse alex/abc-1)" "$v2" "the branch is at v2"
assert_eq "$(git -C "$trusted" log --format='%an <%ae> %cn|%s' origin/main..alex/abc-1)" \
  "Alex <alex@example.com> Alex|Greet the world
Alex <alex@example.com> Alex|Add a greeting" "re-authored commits"
assert_eq "$(git -C "$trusted" diff --name-only origin/main alex/abc-1)" hello.txt "files on the branch"
assert_eq "$(git -C "$trusted" show alex/abc-1:hello.txt)" "hello world" "hello.txt"
if grep -qiE 'copilot|co-authored' <<<"$(git -C "$trusted" log -p origin/main..alex/abc-1)"; then
  fail "a telltale reached the trusted clone"
fi
assert_eq "$(git -C "$root/review/src" rev-parse origin/alex/abc-1)" "$v2" "review: origin/alex/abc-1"
assert_eq "$(git -C "$root/review/src" rev-parse HEAD)" "$v2" "review: checked out"
assert_eq "$(git -C "$root/dev/src" rev-parse HEAD)" "$v2" "dev: continues on the sanitized branch"
[ -s "$root/dev/logs/abc-1-r1-1.md" ] || fail "no transcript in $root/dev/logs"
log=$(cat "$root/orch/state/abc-1/log.txt")
assert_has "$log" "r1 uncommitted changes; asking to commit" "the stray file was sent back"
assert_has "$log" "r1 banned-words check failed:" "the telltale was sent back"
assert_has "$log" "r2 approved; ready to merge" "approved in round 2"

orch 0 status
assert_has "$out" "ABC-1" "status"
assert_has "$out" "round 2" "status"
orch 0 run
assert_has "$out" "ABC-1: skipped (already finished)" "second run"

step "ABC-2: an implementer that never finishes"
printf '# ABC-2: Hang\n\nSLEEP FOREVER\n' >"$root/tickets/ABC-2.md"
start=$SECONDS
orch 2 run ABC-2
elapsed=$((SECONDS - start))
assert_has "$out" "ABC-2: escalated: the implementer did not finish within ${dev_timeout}s" "timeout"
[ "$elapsed" -lt $((dev_timeout + 60)) ] || fail "the timeout took ${elapsed}s"
fact "a ${dev_timeout}s agent timeout escalated after ${elapsed}s"
left=$(sleepers)
[ -z "$left" ] || fail "the timed-out agent is still running: $left"
assert_has "$(cat "$root/orch/state/abc-2/log.txt")" "r1 dev: stopped the timed-out agent" "stop note"
fact "stop ended the agent and its detached child"
orch 0 status
assert_has "$out" "blind-orchestrator reopen ABC-2" "status of an escalated ticket"
orch 0 reopen ABC-2
assert_has "$out" "ABC-2 will continue at" "reopen"

step "Usage errors"
rc=0
"$bin" --config "$config" frobnicate >/dev/null 2>&1 || rc=$?
assert_eq "$rc" 64 "an unknown command"

step "PASSED"
if [ "${E2E_KEEP:-0}" != 1 ]; then
  remove_workshops
fi
