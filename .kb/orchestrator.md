# Preface

The `blind-orchestrator` crate: the host app that runs the blind implement/review loop of `blind-review-loop.md`. Copilot (helping "Alex") implements in the `dev` Workshop and OpenCode (helping "Sam") reviews in the `review` Workshop. The orchestrator relays sanitized patches one way and rendered reviews the other. Read this before changing the code, the shipped definitions in `examples/`, or the tests.

IMPORTANT: Read the `.kb/agents.md` file.


# Laws

## §1 - Workshop output is untrusted

Everything that comes out of a workshop is attacker-controlled input, including patches, agent output, `git status` and transcripts. Parse it strictly and fail closed. Only commits parsed by `patch.rs`, sanitized by `sanitize.rs` and rebuilt by `git.rs` may reach the trusted clone. Never run git in a workshop-writable tree on the host.

## §2 - Pins before every workshop call

Every workshop call (`action()`, `agent()`, `setup`, `restore`) verifies the definition pins first. No new code path may call a workshop without that check.

## §3 - Credentials by name only

Credentials go to the `workshop` CLI as `--env NAME`, with the value only in the CLI's environment. Every other call scrubs them. Values never appear in arguments, logs, artifacts or prompts.

## §4 - Personas hold

Each side is told it is helping its own developer, and the other side is only ever a teammate. All prose that crosses goes through `clean_prose`/`clean_note` and the telltale scan. `review.rs` re-renders threads, verdicts and reply statuses deterministically; only the cleaned comment bodies and notes keep the agents' own wording.

## §5 - Crash safety

Save the ticket state after every step, and save agent output before processing it. A crash or Ctrl-C must resume without repeating a finished agent call.

## §6 - Definitions are an interface

The actions in `examples/dev.yaml` and `examples/review.yaml` form a contract with `orchestrator.rs`. When the contract changes, update these together:
- the definitions;
- the copies in the deploy kits (`deploy/*/dev.yaml`, `deploy/*/review.yaml`), whose `actions:` match `examples/` byte for byte;
- the actions table in `README.md`;
- the fake workshop in `src/orchestrator/tests.rs`;
- `tests/e2e/`.

## §7 - Rust policy

- Approved crates are tokio, serde, serde_json, thiserror and regex; ask before adding one. That is why `sha256.rs` exists.
- No `unwrap`, `expect` or `unsafe` outside tests.
- The MSRV is 1.88 (`rust-version` in `Cargo.toml`): let-chains and `slice::as_chunks` need it, and 1.87 fails. When raising it, update the README badge and the test matrix in `.github/workflows/ci.yml` too.
- The code must stay clean under `cargo fmt` and `cargo clippy --all-targets -- -D warnings`.


# Concepts

## Commands

`blind-orchestrator [--config PATH] [--quiet] run [TICKET] | status | pin | setup | reopen TICKET | import-tickets FILE --id REGEX [--context HEADING]... [--exclude ID]... [--force] | example-config | help`. The default config is `~/blind/orch/config.json` (see `examples/config.json`). Exit status: 0 ok, 1 error, 2 a ticket escalated, 64 usage error.

`import-tickets` splits a Markdown backlog into `<tickets_dir>/<ID>.md`:
- Each ATX heading whose first word fully matches `--id` starts a ticket, which runs to the next heading of the same or a higher level. Headings inside code fences don't count.
- Each `--context` heading's section is appended to every ticket.
- It writes atomically and holds the run lock. Unchanged files are left alone. Changed ones need `--force`; without it, nothing is written at all.

Operator flow:
1. Copy the definitions into `~/blind/{dev,review}/.workshop/` and clone the repository into each `src/`, plus a trusted clone.
2. `workshop launch` each workshop.
3. Run `pin`, then `setup`.
4. Run `run` repeatedly; use `reopen` after fixing an escalation.

`README.md` is the user guide. It walks through this flow and documents every command, config key and default, so keep it in sync with `main.rs`, `config.rs` and `sanitize.rs`.

Deploy kits for particular repositories live in `deploy/<name>/`, which is gitignored because kits name private repositories. A kit typically has:
- a `bootstrap.sh` that does step 1;
- an in-project SDK that installs the repository's CI toolchain;
- persona files that adapt the repository's AGENTS.md to the loop;
- a `sync-base.sh` that brings upstream `main` into all three clones while holding the run lock.

## Module map

| Module | Role |
|---|---|
| `main.rs` | CLI parsing, exit codes, `status` table |
| `orchestrator.rs` | Step machine, relay, agent calls, escalation, stop |
| `state.rs` | `<state_dir>/<slug>/state.json`, artifacts, `log.txt` (`r<round> msg`), run lock |
| `workshop.rs` | `workshop run/exec/restore -p <proj> -I [--env N]... --timeout Ns <name> -- ...` |
| `exec.rs` | `Runner` trait (real and fake), output caps, timeouts |
| `patch.rs` | Strict `format-patch --stdout` parser (limits: 500 commits, 20k files) |
| `sanitize.rs` | Denylist, trailer and line stripping, telltale and binary scans, prose caps |
| `scan.rs`, `glob.rs` | Telltale regexes; gitignore-style deny patterns |
| `git.rs` | Trusted clone: temp-index rebuild (`apply --cached`, `commit-tree`), refs, bundles |
| `review.rs` | Reviewer verdict JSON, implementer replies JSON, threads, rendering |
| `prompt.rs` | Every prompt text |
| `agent.rs` | Copilot/OpenCode output parsing and session carry-over |
| `setup.rs` | Git identity, `includeCoAuthoredBy=false`, Copilot instructions, OpenCode `review` agent (`templates/`) |
| `pin.rs`, `sha256.rs` | Hash every file under each `.workshop/`; refuse symlinks and special files |
| `config.rs`, `ticket.rs`, `util.rs`, `error.rs` | Config, Markdown tickets, helpers, errors |
| `backlog.rs` | `import-tickets`: backlog splitting and safe writes |

## Step machine

The steps are `Start → Implement → Relay → Review → (Address → Relay → Review)* → Done`. The detours are:
- `Commit`: the tree is dirty.
- `NoCommits`: the branch has no commits.
- `Lint`: a telltale was found; it is reported back as a CI failure.
- `Replies`: replies were missing.
- `Mismatch`: the reviewer approved while blocking threads were open.
- `Reformat`: the review JSON was unreadable.

Each detour has a retry budget in `loop`, and the budgets reset every round. `Escalated` records a reason and the step to resume at, and `reopen` resumes there.

Relay pipeline:
1. `status`, then `export-patches <base>`; the raw patch is saved as an artifact.
2. Parse, sanitize, then rebuild on the base as Alex.
3. Scan the binary blobs. Binaries are only readable once the commits exist; no ref points at them yet.
4. Set `refs/heads/<branch>` and tag `<slug>-v<round>`.
5. Bundle and `import-bundle` into review (as `origin/<branch>`, as the review prompt says), then into dev, so work continues on the sanitized history.

## Shipped definitions

dev actions:
- `start <branch> <base>`
- `implement [flags] < prompt`
- `status`
- `export-patches <base>`; its flags neutralize `format.*`/`diff.*` settings in the agent-writable git config.
- `import-bundle <branch> < bundle`
- `stop`

review actions:
- `review [flags] < prompt`
- `import-bundle <branch>`
- `stop`

Payloads travel on stdin and results on stdout. `-I` forces non-interactive mode, so a terminal never changes the output.

## Agent scope and stop

`workshop run --timeout` ends only the top process: verified, children survive re-parented. So `implement` and `review` run as `exec systemd-run --user --scope --unit=blind-agent --collect --quiet -p TimeoutStopSec=10 -- <agent>`, which passes stdin, stdout, environment and exit status through.

`stop` runs `systemctl --user stop blind-agent.scope || [ $? -eq 5 ]`, where 5 means "not loaded", so it is a no-op when nothing runs. The orchestrator calls it:
- after an agent timeout, once the escalation is saved;
- once per `run`, before the first ticket with work, to recover from a crash.

A failing stop aborts the run (exit 1). The fixed unit name also stops a second agent from starting while an old one lingers.

Rejected alternatives:
- `kill -1` as uid 1000 would also kill the exec's own `sudo` parent and the user's `systemd --user`.
- Environment markers and session ids are defeated by `setsid` and environment scrubbing.

Hygiene, not a security boundary: anything that leaves the cgroup survives, such as `sudo` daemons or `systemd-run` units.

## Verified Workshop 0.9.10 behaviour

These facts were checked in an LXD VM and are re-checked by `tests/e2e/run.sh`, which also passes with 0.9.11.

The CLI:
- `launch -p <dir> <name>` reads `<dir>/.workshop/<name>.yaml`, and `base: ubuntu@26.04` works.
- Launch adds `.workshop.lock` to the project root. `.workshop/` keeps only the definitions, so pinning it is stable.
- `remove -p <dir> <name>` asks no questions.

Stdio and environment:
- Binary stdin and stdout pass byte for byte (3 MB tested). Stdout has no banners, stderr is separate, and exit statuses pass through.
- The CLI's environment does not leak in. `--env NAME` takes the CLI's value.
- `--timeout 3s` exits 1 after 3s with `timed out after 3s: context deadline exceeded` on stderr.

Inside the workshop:
- The user is `workshop` (uid 1000), with HOME `/home/workshop` and cwd `/project`. Commands run via `sudo -u #1000`, alongside a persistent `systemd --user`.
- git 2.53 is in the base image, and host-made clones need no `safe.directory`.

Checked by hand, with a deploy kit or a probe workshop; the E2E doesn't re-check these:
- **The `ubuntu@26.04` base** has `ps`, `jq`, `python3` and `systemctl`.
- **`workshop exec` sets `XDG_RUNTIME_DIR`**, so `systemctl --user is-active blind-agent.scope` shows whether a concurrent `workshop run` agent is alive. `exec` and `run` can run at the same time.
- **In-project SDK files:** `.workshop/<name>/sdk.yaml` (`name: <name>`) plus `hooks/setup-base` and `hooks/setup-project`. A definition lists it as `project-<name>`. Its hooks are copied to `/var/lib/workshop/sdk/<name>/sdk/hooks/`.
- **Hook order:** the system SDK, the listed SDKs in order, then the sketch.
- **`setup-base`** runs as root while the base is built, before mounts. Its result is cached with the base.
- **`setup-project`** runs as uid 1000 in `/project`, in a login shell with `errexit` and `pipefail`. It runs after the mounts, on every launch and refresh.
- **`.workshop/` stays unchanged** across launch, setup and runs: `pin` hashes the definition plus 3 SDK files per side.
- **PATH under `run`/`exec`:**
  - `~/.local/bin` comes first, then the SDK bins (`rust/bin`, then `opencode/bin` or `copilot/wrapper`), then the system directories.
  - So tools installed in `~/.local/bin` (and test fakes) shadow the SDKs.
- **The `rust` SDK** ships `rustup`, and `~/.rustup` and `~/.cargo` are in the writable layer. Only `~/.cargo/registry` is a plug mount.
- **Launch failures:** launch can fail with `connection reset by peer` from `api.pkg.store`, the SDK store. Retrying works, and `run.sh` retries twice after a `workshop remove`.
- **Callers without a login session** (0.9.11): for most CLI calls (`launch`, `run`, `list`, `info`, `remove`), workshopd runs `systemctl --machine=<uid>@.host --user show-environment`, which starts the caller's systemd user manager. The snap then runs the CLI in a `snap.workshop.workshop-<uuid>.scope` under that manager. With no session and no lingering (CI, cron, `sudo -u`), logind stops the manager 10 s after the query and SIGTERMs every CLI still running, so a long call exits 143. `loginctl enable-linger` prevents it.

## Agent CLI notes

Copilot 1.0.117:
- The definition passes `-p`, `--allow-all-tools`, `--deny-tool='shell(git push)'`, `--no-ask-user` and `--output-format json` (JSONL).
- The orchestrator appends `--session-id=` and `--share=<transcript>`, then the side's `agent_args`, such as `--model claude-opus-5.5`. `--model` takes any model name.
- `config includeCoAuthoredBy false` must read back `false`. This works without a token.
- `--session-id` resumes the session if it exists and otherwise names a new one. So repeating an interrupted turn continues the same session.
- `--share` writes the transcript only when the session ends. While it runs, `~/.copilot/session-state/<id>/events.jsonl` grows. Its `tool.execution_start` events are the only ones with `data.toolName`, which the watch command in `README.md` relies on.
- The prompt is an argument (`-p "$(cat)"`), so it shows in `ps` and `systemctl status`. `limits.max_prompt_bytes` (100 000) keeps it under Linux's 128 KiB argument cap.

OpenCode 1.19.6:
- `run --agent review --auto --format json [-s ID]`, then `agent_args`, such as `--model openrouter/anthropic/claude-opus-5.5`.
- A provider loads only when its key is in the environment. Without `OPENROUTER_API_KEY`, `opencode models openrouter` fails with "Provider not found".
- The agent file needs the V1 `permission:` map (`edit: deny`). The V2 `permissions:` key is silently ignored. `opencode agent list` shows the installed agent as `review (primary)`.

Review contract:
- The reviewer ends with JSON: `verdict`, `summary`, `comments` (`id`, `path`, `line`, `severity`, `body`) and `threads` (`id`, `status`).
- The implementer ends with `{"replies":[{"id","status","note"}]}`.
- Parsing is lenient on synonyms, and the last matching JSON object wins.

## Testing

- `cargo test --offline` runs unit tests plus `src/orchestrator/tests.rs`. That whole-loop harness uses real git repositories, a fake `workshop` that implements the shipped actions, and scripted agents in the real output formats. Faults (`Timeout`, `Exit(n)`, `Pass`) hit the next matching action.
- `tests/e2e/run.sh [binary]` runs against the real `workshop` CLI, with `fake-copilot`/`fake-opencode` installed in the workshops:
  - It checks the CLI facts above, pin/setup/status, tamper detection, a two-round approval with telltales and a stray file, a timeout that stops a detached child, and `reopen`.
  - It needs Workshop and network access and no agent credentials. `E2E_ROOT` defaults to `~/blind-e2e`; set `E2E_KEEP=1` to keep the workshops.
- Workshop needs a ZFS pool, which an unprivileged nested container cannot create. Run the E2E on a host or in an LXD **VM** (`lxc launch --vm`).
  - In the VM, make `/home/ubuntu` owned by `ubuntu` if a disk was mounted under it before cloud-init created the user; otherwise snaps fail.
  - Retry `snap install` when the store connection resets.
  - Feed `</dev/null` to `workshop exec` inside heredoc-driven scripts, or it swallows the script.
- GitHub Actions, in `.github/workflows/`:
  - `ci.yml` runs fmt, Clippy, docs and `cargo test --locked` on stable and on the MSRV.
  - `e2e.yml` runs `run.sh` on a hosted `ubuntu-26.04` runner, which is a VM, on pushes to `main`, pull requests, weekly and by hand.
  - Before the test, `e2e.yml` loads ZFS: the runner's azure kernel lacks the module, so it installs `linux-main-modules-zfs-$(uname -r)`. Then it installs LXD `6/stable` with `lxd init --auto` and adds `DOCKER-USER` accept rules for `lxdbr0` and `workshopbr0`, because Docker sets the `FORWARD` policy to `DROP`. Last, it installs Workshop with retries and turns on lingering for the runner user (see the Workshop facts above).
  - The whole workflow passed in a VM that mimics the runner: uid 1001, Docker, no login session. workshopd's sockets are mode 0666, so the runner needs no extra group, and git in the workshop accepts clones made by host uid 1001.

## Known limitations

- The binary scan reads printable runs of at least 8 chars. It misses compressed or UTF-16 text and shorter runs.
- The dev and review clones must already contain the base commit; the operator keeps them fetched (`README.md` shows how, with bundles).
- Real agent runs need the configured credentials, such as a Copilot token and an OpenAI or OpenRouter key, from `secret-tool` or the environment.
