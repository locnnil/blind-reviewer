# blind-reviewer

[![CI](https://github.com/locnnil/blind-reviewer/actions/workflows/ci.yml/badge.svg)](https://github.com/locnnil/blind-reviewer/actions/workflows/ci.yml)
[![E2E](https://github.com/locnnil/blind-reviewer/actions/workflows/e2e.yml/badge.svg)](https://github.com/locnnil/blind-reviewer/actions/workflows/e2e.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](Cargo.toml)
![Platform: Linux](https://img.shields.io/badge/platform-Linux-lightgrey.svg)

**Two AI coding agents work through your tickets together, and neither one knows the other is an AI.**

`blind-orchestrator` runs an implement/review loop over a queue of tickets. [GitHub Copilot CLI](https://github.com/features/copilot/cli) implements each ticket in one [Workshop](https://ubuntu.com/workshop/docs/), and [OpenCode](https://opencode.ai/docs/) reviews it in another. They go back and forth until the reviewer approves or the loop hands the ticket to you.

Neither model is asked to pretend to be a person. Each tool does what it was built for, which is helping a developer:
- Copilot helps *Alex* work on a ticket.
- OpenCode helps *Sam* review Alex's merge request.

Only the colleague on the other side is presented as a person, and nothing that crosses between the workshops suggests otherwise. The orchestrator on the host is the only part that knows both agents exist.

```mermaid
flowchart LR
    subgraph dev["dev workshop"]
        copilot["Copilot CLI<br/>helps Alex"]
    end
    subgraph host["host: blind-orchestrator"]
        relay["sanitize and<br/>re-author commits"]
        render["clean and<br/>re-render reviews"]
    end
    subgraph review["review workshop"]
        opencode["OpenCode<br/>helps Sam"]
    end
    copilot -- patches --> relay
    relay -- commits --> opencode
    opencode -- review --> render
    render -- review --> copilot
```

The reasoning behind each design decision is in [blind-review-loop.md](blind-review-loop.md).

## Contents

- [Highlights](#highlights)
- [How it works](#how-it-works)
- [Requirements](#requirements)
- [Install](#install)
- [Quick start](#quick-start)
- [Operating the loop](#operating-the-loop)
- [Reference](#reference)
- [Responsible use](#responsible-use)
- [Limitations](#limitations)
- [Development](#development)
- [License](#license)

## Highlights

- **Blind by construction.** Each agent has its own Workshop project, clone, sessions and credentials. Only two things cross between them, both through the host: patches go one way and review text the other.
- **A sanitizing relay.** The host drops agent files such as `AGENTS.md`, `.copilot/` and `opencode.json`, along with AI trailers. It rebuilds every commit as Alex in a host-only clone. Before Copilot reads a review as Sam's, the host removes emoji and Markdown styling from it and drops any line that names a tool.
- **A real review loop.** Each comment is a thread with an ID and a severity. The implementer replies to each comment and may push back. The reviewer sees the replies and a range-diff of what changed, then resolves each thread or keeps it open.
- **Fails closed.**
  - A telltale word in code or in a commit message goes back to the implementer as a failed CI check, and nothing crosses.
  - The workshop definitions are pinned by hash and checked before every call.
  - Whatever the loop can't settle is escalated to you, with a reason.
- **Crash-safe.** The state is saved after every step. After a crash or Ctrl-C, run the same command again and the ticket continues where it stopped.
- **You stay in charge.** The loop never pushes. Approved branches wait in a trusted clone for you to review and publish them.

## How it works

### Two personas

The configuration names two developers: the **implementer** (Alex in the examples) and the **reviewer** (Sam).

- **Copilot** gets personal instructions saying that it's helping Alex, a developer on the team. Each ticket arrives the way Alex would pass it on, and so does Sam's review later.
- **OpenCode** runs a `review` agent that helps Sam, a senior engineer, review teammates' merge requests. The agent may run commands, such as the tests, but its permissions deny file edits, `git commit` and `git push`.
- **Commits:** every commit that reaches the reviewer has Alex as its author and committer.

`setup` installs these instructions in each workshop's user configuration, never in the repository. The built-in instructions are in [templates/](templates/).

### The loop

```mermaid
sequenceDiagram
    autonumber
    participant D as dev workshop<br/>Copilot CLI, helping Alex
    participant O as blind-orchestrator<br/>on the host
    participant R as review workshop<br/>OpenCode, helping Sam
    O->>D: Ticket ABC-1. Work on branch alex/abc-1, commit, don't push.
    D-->>O: the branch, exported as a patch series
    Note over O: parse, drop agent files and AI trailers,<br/>rebuild every commit as Alex in the trusted clone
    O->>R: bundle as origin/alex/abc-1, and "Alex opened MR !865"
    R-->>O: review JSON: verdict, summary, comments
    Note over O: clean the prose, re-render it as Sam's review
    O->>D: Sam reviewed the MR and requested changes ...
    D-->>O: new commits, and a JSON reply per comment
    Note over D,R: steps 3 to 6 repeat, and the reviewer also sees the replies and a range-diff,<br/>until Sam approves or the loop escalates to you
```

1. **Implement.** Copilot gets the ticket and a branch name, works in its clone, and commits. Its closing summary becomes the merge request (MR) description.
2. **Relay.** The host exports the branch as a patch series and parses it itself.
   1. It drops agent files and AI trailers.
   2. It sends any telltale words back to Copilot as a failed `banned-words` check, and nothing crosses.
   3. It rebuilds every commit as Alex in the trusted clone.
   4. It tags the version (`abc-1-v1`) and delivers it to both workshops as a git bundle.
3. **Review.** OpenCode reviews `origin/alex/abc-1` and ends its answer with JSON. The JSON holds a verdict, a summary, and comments with a path, a line and a severity: `blocking`, `nit` or `question`. Only blocking comments hold up an approval.
4. **Address.** The host cleans the review and renders it as Sam's. Copilot addresses the review, commits, and replies to each comment with `fixed`, `wontfix` or `answered`.
5. **Repeat.** From round 2 the reviewer also sees the replies and a range-diff, and marks each thread `resolved` or `open`. The loop ends when Sam approves with no blocking comment open. If that doesn't happen, the loop escalates the ticket to you, for example when the rounds run out or the two keep disagreeing.

### Safety model

Both workshops are treated as hostile. An agent controls everything in its project directory, including `.git`, and git hooks or git config that it writes there could run commands as you.

- **Bytes over `workshop`, and nothing else.** The host never runs git in an agent's directory. Prompts, patches and bundles travel over the stdin and stdout of `workshop run` and `workshop exec`. Git runs only in the trusted clone, which no workshop mounts.
- **Untrusted patches.** The host parses the exported series strictly and within size limits before it applies anything. It scans binary files for telltales too, and sends back a binary file larger than `max_binary_bytes` instead of letting it cross unread.
- **Separate credentials.** Each agent call gets only its own side's secret, which is passed by variable name (`--env NAME`), so the value never appears in an argument list. The other workshop never sees it.
- **Pinned definitions.** `pin` hashes every file under both `.workshop/` directories and refuses symlinks. The orchestrator checks the hashes before every workshop call and stops if a file changed.
- **No pushing.** Copilot runs with `git push` denied. The reviewer's agent has file edits, `git commit` and `git push` denied. The orchestrator never pushes either.
- **Stopping the agents.** Each agent runs in the systemd user scope `blind-agent.scope`. The orchestrator stops that scope after a timeout and before the first ticket of a run. This is hygiene, not a security boundary.

## Requirements

- **Workshop:** Linux with [Workshop](https://ubuntu.com/workshop/docs/) (`sudo snap install --classic workshop`). Workshop needs LXD 6.10 or later (`sudo snap install --channel=6/stable lxd`).
- **On the host:** Rust 1.88 or later, git, and `secret-tool` (`sudo apt install libsecret-tools`).
- **Accounts:** a GitHub account with access to Copilot CLI, and an API key for the model provider that OpenCode should use.

Copilot CLI and OpenCode run only inside the workshops, where the `copilot` and `opencode` [SDKs](https://ubuntu.com/workshop/docs/reference/sdks/) install them. This was tested with Workshop 0.9.10, Copilot CLI 1.0.117 and OpenCode 1.19.6.

## Install

```sh
git clone https://github.com/locnnil/blind-reviewer.git
cd blind-reviewer
cargo install --locked --path .
```

This installs `blind-orchestrator` in `~/.cargo/bin`. Run `blind-orchestrator help` to list the commands.

## Quick start

This guide sets up the layout below and takes the example ticket `ABC-1` through the loop. Try it on a scratch repository first.

```text
~/blind/
├── orch/                      host only: no workshop mounts it
│   ├── config.json
│   ├── definitions.sha256     written by `pin`
│   ├── state/                 one directory per ticket: state, prompts, outputs, log
│   └── trusted/               the clone where branches are rebuilt
├── tickets/                   one Markdown file per ticket
├── dev/                       Workshop project of the `dev` workshop
│   ├── .workshop/dev.yaml
│   ├── logs/                  Copilot transcripts (created by `setup`)
│   └── src/                   full clone, /project/src inside the workshop
└── review/                    Workshop project of the `review` workshop
    ├── .workshop/review.yaml
    └── src/                   full clone
```

### 1. Lay out the projects

Run this from your checkout of this repository, with your project's URL:

```sh
mkdir -p ~/blind/orch ~/blind/tickets ~/blind/dev/.workshop ~/blind/review/.workshop
cp examples/config.json ~/blind/orch/
cp examples/dev.yaml ~/blind/dev/.workshop/
cp examples/review.yaml ~/blind/review/.workshop/
cp examples/tickets/ABC-1.md ~/blind/tickets/
for dir in orch/trusted dev/src review/src; do
  git clone https://github.com/you/your-project.git ~/blind/$dir
done
```

Use full clones, not worktrees: a worktree's `.git` points outside the directory that the workshop mounts.

Then adjust the copies:

- **`~/blind/orch/config.json`:** set the personas. Also set `base_ref` if your default branch isn't `main`. [Configuration](#configuration) explains every other setting.
- **Both workshop definitions:** add the [SDKs](https://ubuntu.com/workshop/docs/reference/sdks/) your project needs to build and test, so that the reviewer can run the tests too. Leave `actions:` as they are, because the orchestrator relies on them (see [Workshop actions](#workshop-actions)).

### 2. Launch the workshops

```sh
workshop launch -p ~/blind/dev dev
workshop launch -p ~/blind/review review
```

### 3. Pin and set up

```sh
blind-orchestrator pin
blind-orchestrator setup
```

`pin` records a hash of every file under both `.workshop/` directories.

`setup` installs these items in the workshops:
- the implementer's git identity;
- Copilot's personal instructions, with its `Co-authored-by` trailer turned off;
- OpenCode's `review` agent.

`setup` prints:

```text
dev: git identity Alex <alex@example.com>
dev: transcript directory /project/logs
dev: includeCoAuthoredBy=false
dev: ~/.copilot/copilot-instructions.md
review: ~/.config/opencode/agents/review.md
```

Run `setup` again after every `workshop launch`, `refresh` or `restore`.

### 4. Store the credentials

```sh
secret-tool store --label='blind: Copilot token' service copilot account blind
secret-tool store --label='blind: OpenAI key' service openai account blind
```

Each command prompts for the secret. The orchestrator looks the secrets up for every agent call and gives each one only to its own side: `COPILOT_GITHUB_TOKEN` to Copilot and `OPENAI_API_KEY` to OpenCode. If a lookup fails, the orchestrator uses the variable from its own environment instead. `secret-tool` needs a Secret Service keyring such as GNOME Keyring. Without one, export the two variables before you run the orchestrator.

- **Copilot** needs a [fine-grained personal access token](https://github.com/settings/personal-access-tokens/new) owned by your personal account, with the **Copilot Requests** permission. Classic `ghp_` tokens don't work with Copilot CLI ([docs](https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/authenticate-copilot-cli)). Don't reuse your `gh` token, because an agent can read its own environment.
- **OpenCode** supports many [providers](https://opencode.ai/docs/providers/). To use another one, change the `env` name in `review.credentials` and choose the model with `review.agent_args`, for example `["--model", "provider/model"]`.

### 5. Write a ticket

A ticket is a Markdown file named after its ID. Here is [examples/tickets/ABC-1.md](examples/tickets/ABC-1.md):

```markdown
# ABC-1: Greet the user

Add a `hello.txt` at the top of the repository that greets the user.

- One line of text is enough.
- Keep it lowercase, like the other text files.
```

The ticket text is all the context the agents get, so write it as you would for a new colleague. If your tickets are in a single Markdown file, see [Importing a backlog](#importing-a-backlog).

### 6. Run

```console
$ blind-orchestrator run
[ABC-1 r1] started on alex/abc-1 (MR !865) at base 3f9c2b7e8a41d06c5be2f71a9d03c4e86b5a2f17
[ABC-1 r1] dev: implement (implement)
[ABC-1 r1] delivered abc-1-v1 (1 commit(s), head e41a7c2)
[ABC-1 r1] review: review (review)
[ABC-1 r1] review: request changes (new comments: c1, c2; open blocking: c1)
[ABC-1 r2] dev: implement (address)
[ABC-1 r2] replies on c1, c2
[ABC-1 r2] delivered abc-1-v2 (2 commit(s), head 9b0d5f3)
[ABC-1 r2] review: review (review)
[ABC-1 r2] review: approve (new comments: none; open blocking: none)
[ABC-1 r2] approved; ready to merge
ABC-1: approved, ready to merge
```

`run` takes every unfinished ticket in ID order (`ABC-2` before `ABC-10`), and `run ABC-1` takes just that one. An agent turn prints one line when it starts and nothing more until it ends, which can take a while. The example configuration allows 45 minutes per implementer turn and 30 minutes per review. To follow along, see [Watching a ticket](#watching-a-ticket).

Start it from a login session, such as a terminal or SSH. Outside one, for example from cron, run `loginctl enable-linger` first. Otherwise systemd can stop your user manager during a turn, which ends the `workshop` call, and the turn fails with `exited with 143`.

### 7. Land the branch

The approved branch waits in the trusted clone, sanitized and authored by Alex. Review it like any other contribution:

```sh
cd ~/blind/orch/trusted
git log --stat origin/main..alex/abc-1
git diff origin/main...alex/abc-1
```

The MR description that Copilot wrote, and the whole review history, are in `~/blind/orch/state/abc-1/state.json`.

Then put the commits under your name, add the AI attribution that your project expects (see [Responsible use](#responsible-use)), and publish them yourself. For example, with the trailer your project asks for:

```sh
git switch alex/abc-1
git rebase origin/main --exec 'git commit --amend --no-edit --reset-author --trailer "Assisted-by: GitHub Copilot CLI and OpenCode"'
git push origin alex/abc-1
```

## Operating the loop

### Watching a ticket

- **Progress lines** go to stderr (`--quiet` turns them off) and to `~/blind/orch/state/abc-1/log.txt`.
- **Prompts and outputs:** every prompt and every agent output is saved in the same directory, numbered by call:
  - `001-dev-r1.prompt.md` and `001-dev-r1.out.jsonl`, plus a `.stderr.txt` file when the agent wrote to stderr;
  - `r1-001.patch`, the series exported after call 001;
  - `002-review-r1.prompt.md`, and so on.
- **Copilot transcripts** are written to `~/blind/dev/logs/` when each turn ends.

During a turn, run these from another terminal:

```sh
# Prints "active" while the agent runs (use ~/blind/review review for the reviewer)
workshop exec -p ~/blind/dev -I dev -- systemctl --user is-active blind-agent.scope
# Copilot's last 15 tool calls, with times in UTC
workshop exec -p ~/blind/dev -I dev -- sh -c 'jq -c "select(.data.toolName) | [.timestamp[11:19], .data.toolName, (.data.arguments.description // .data.arguments.path)]" $(ls -t ~/.copilot/session-state/*/events.jsonl | head -1) | tail -n 15'
```

> [!WARNING]
> Look from inside the workshops, as shown above. Never run git or open an IDE in `~/blind/dev/src` or `~/blind/review/src` on the host. The agents control the git config and hooks of those repositories, which can run commands as you.

### When a ticket is escalated

`run` prints the reason and exits with status 2. `status` shows the reason again, with the command that continues the ticket:

```console
$ blind-orchestrator status
ABC-1        done       round 2  alex/abc-1 (MR !865, abc-1-v2, 0 open blocking) Greet the user
ABC-2        escalated  round 6  alex/abc-2 (MR !232, abc-2-v5, 1 open blocking) Retry failed uploads
    reason: no approval after 5 review rounds
    then:   blind-orchestrator reopen ABC-2 (continues at `address`)
```

To see what happened, read the ticket's `log.txt` and the saved prompts and outputs. Fix the cause if there is one, then run:

```sh
blind-orchestrator reopen ABC-2
blind-orchestrator run ABC-2
```

`reopen` clears the escalation and resets the retry budgets. When the round limit was the reason, it also grants one more round. You can also take over the branch by hand in the trusted clone.

<details>
<summary>Why a ticket gets escalated</summary>

- There was no approval after `loop.max_rounds` review rounds.
- The implementer declined a blocking comment (`wontfix`), and the reviewer kept it open.
- A blocking comment was reopened `loop.max_reopens` times.
- The reviewer approved with blocking comments still open, even after `loop.mismatch_retries` reminders.
- A round changed nothing while blocking comments were open, and the implementer hadn't declined them.
- Banned words remained after `loop.lint_retries` reports.
- The reviewer's answer couldn't be read as a review.
- The exported patches couldn't be read, or don't apply to the base.
- Every change touched files that never cross (`sanitizer.deny_paths`).
- The branch has no commits on top of the base.
- An agent didn't finish within its `timeout_secs`.

</details>

### If the run dies

After a Ctrl-C or a closed terminal, run the same command again. The orchestrator then:
- stops any agent still running from the old run;
- repeats the interrupted turn in the same agent session;
- reuses any agent output that it had already saved.

The work in the dev clone stays.

A lock at `~/blind/orch/state/orchestrator.lock` keeps two orchestrators from running at the same time. The orchestrator clears a lock left behind by a process that is no longer running.

### Keeping the base current

The orchestrator never fetches. A ticket starts from `base_ref` as the trusted clone has it, and both workshop clones need that commit. Tickets that have already started keep their base. After changes land upstream, update all three clones while no orchestrator command is running:

```sh
git -C ~/blind/orch/trusted fetch --prune origin
for side in dev review; do
  git -C ~/blind/orch/trusted bundle create -q - refs/remotes/origin/main |
    workshop exec -p ~/blind/$side -I $side -- sh -euc '
      cat > /tmp/base.bundle
      git -C /project/src fetch -q /tmp/base.bundle +refs/remotes/origin/main:refs/remotes/origin/main
      rm -f /tmp/base.bundle'
done
```

The workshop clones get the new base as a bundle through `workshop exec`, the same way branches cross, because it isn't safe to run git in their directories on the host.

### Changing a workshop definition

The agents can write to their project directories, `.workshop/` included. That's why the orchestrator stops if any definition file has changed since `pin`.

- **If you made the change:**
  1. If the change affects the launched workshop (for example `sdks:`), run `workshop refresh -p ~/blind/dev dev`, or the same for the review workshop. Edits to `actions:` take effect without a refresh.
  2. Run `blind-orchestrator pin`.
  3. If you refreshed, run `blind-orchestrator setup`.
- **If you didn't make the change:** assume that an agent wrote it.
  1. Compare the file with your copy, for example with `diff examples/dev.yaml ~/blind/dev/.workshop/dev.yaml`.
  2. Restore your copy.
  3. Never run `workshop refresh` from a definition that changed without you, because SDK hooks run as root.

## Reference

### Commands

```text
blind-orchestrator [--config PATH] [--quiet] <command>
```

| Command | What it does |
| --- | --- |
| `run [TICKET]` | Works through every unfinished ticket in ID order, or just `TICKET`. Prints one result line per ticket. |
| `status` | Shows where every ticket stands. For an escalated ticket, it also shows the reason and how to continue. |
| `pin` | Hashes every file under both projects' `.workshop/` into `pin_manifest`. |
| `setup` | Configures both workshops: the git identity, the transcript directory, Copilot's trailer setting and instructions, and OpenCode's `review` agent. |
| `reopen TICKET` | Resumes an escalated ticket on the next `run`, where it stopped. |
| `import-tickets FILE --id REGEX [--context HEADING]... [--exclude ID]... [--force]` | Splits a Markdown backlog into ticket files. |
| `example-config` | Prints a configuration with every default filled in. |
| `help` | Shows the usage. |

- **Options:** `--config PATH` selects the configuration file (the default is `~/blind/orch/config.json`). `--quiet` (`-q`) turns off the progress lines on stderr; the ticket logs still get them. Options can come before or after the command.
- **Exit status:**
  - `0` means success;
  - `1` means an error, for example a missing credential. Fix it and run again, and the ticket continues where it stopped;
  - `2` means that a ticket was escalated;
  - `64` means a usage error.
- **Lock:** every command except `status`, `example-config` and `help` holds the lock in `state_dir`.

### Tickets

A ticket is the file `<tickets_dir>/<ID>.md`:

- **ID:** letters, digits, `.`, `_` and `-`, starting with a letter or a digit, with at most 64 characters. A file named `README.md` is ignored.
- **Title and description:** the first non-blank line is the title, without its leading `#`s or a leading `ID:` or `ID -`. The rest of the file is the description.
- **Order:** tickets run in natural ID order, so `ABC-2` comes before `ABC-10`.
- **Branch:** `<branch_prefix>/<slug>`, where the slug is the ID in lowercase, with every run of other characters replaced by a `-`. For example, `ABC-1` gets the branch `alex/abc-1`.
- **Versions:** each delivered version is tagged `<slug>-v<round>` in the trusted clone.
- **MR number:** derived from the ID.

### Importing a backlog

If your tickets are in one Markdown file, for example an export from your issue tracker, `import-tickets` splits the file into ticket files:

```sh
blind-orchestrator import-tickets backlog.md --id 'ABC-\d+' --context Conventions
```

```text
ABC-1: created
ABC-2: created
2 ticket(s) in /home/you/blind/tickets
```

- **Where a ticket starts:** at a heading, outside code blocks, whose first word fully matches `--id`. A trailing `:` on that word is allowed. All of these headings work: `## ABC-2: Retry failed uploads`, `## ABC-2 - Retry failed uploads` and `## ABC-2 Retry failed uploads`.
- **Where a ticket ends:** at the next heading of the same or a higher level.
- **`--context HEADING`:** appends that section to every ticket, for project-wide rules. The match ignores case. Repeat the option to add more sections.
- **`--exclude ID`:** skips a ticket. The ID must exist in the file. Repeat the option to skip more tickets.
- **Output files:** each file is written as `# ID: title`, followed by the section. Files whose text hasn't changed are left alone. If any ticket's text has changed, nothing is written unless you pass `--force`.

### Configuration

`config.json` rejects unknown keys. Paths can start with `~`, and relative paths are resolved against the directory of the configuration file. `blind-orchestrator example-config` prints every key with its default.

| Key | Meaning |
| --- | --- |
| `state_dir` | Per-ticket state, prompts, agent output and logs. |
| `tickets_dir` | Directory of `<ID>.md` ticket files. |
| `trusted_clone` | Host-only clone where branches are rebuilt. |
| `pin_manifest` | Where `pin` writes the definition hashes, in `sha256sum` format. |
| `base_ref` | Upstream base, resolved in the trusted clone when a ticket starts, for example `origin/main`. |
| `implementer`, `reviewer` | The personas, as `{"name": ..., "email": ...}`. The names must differ. Commits are authored as the implementer. |
| `branch_prefix` | Optional. Defaults to the implementer's first name in lowercase. |
| `dev`, `review` | The two sides (see below). |
| `loop`, `sanitizer`, `limits` | Optional policy sections (see below). |
| `programs` | Optional: `workshop`, `git` and `secret_tool`, as program names or absolute paths. |

The two projects must be separate and must not be nested in each other. `state_dir`, `tickets_dir`, `trusted_clone` and `pin_manifest` must be outside both projects.

**`dev` and `review`**

| Key | Default | Meaning |
| --- | --- | --- |
| `project` | required | Host path of the Workshop project, the directory that holds `.workshop/`. |
| `workshop` | required | Workshop name in that project. |
| `agent` | required | Output format of the agent action: `copilot`, `opencode`, or `text`. `text` means plain output with no sessions, for scripted agents. |
| `credentials` | `[]` | Secrets for the agent action, as `[{"env": "NAME", "keyring": {"attribute": "value"}}]`. Each secret is looked up with `secret-tool lookup`, falls back to `NAME` from the orchestrator's environment, and is passed to that call only. |
| `timeout_secs` | `2700` | Time budget of one agent turn. |
| `agent_args` | `[]` | Arguments added to every agent call, for example `["--model", "..."]`. Read on every turn, so `setup` isn't needed after a change. |
| `transcript_dir` | none | Absolute directory inside the workshop for Copilot transcripts (`--share`). `setup` creates it. |
| `instructions` | built-in | Host file that `setup` installs as the persona instructions, with `{implementer}` and `{reviewer}` filled in. The defaults are [templates/copilot-instructions.md](templates/copilot-instructions.md) for a Copilot implementer and [templates/review-agent.md](templates/review-agent.md) for an OpenCode reviewer. |

**`loop`**

| Key | Default | Meaning |
| --- | --- | --- |
| `max_rounds` | `5` | Escalate after this many review rounds without approval. |
| `max_reopens` | `2` | Escalate when one blocking comment is reopened this many times. |
| `lint_retries` | `2` | Banned-words reports sent back in a round before escalating. |
| `format_retries` | `2` | Requests to resend unreadable JSON, per round and side. |
| `mismatch_retries` | `1` | Approvals with blocking comments still open that are sent back, per round. |
| `commit_retries` | `1` | Reminders about uncommitted changes, per round. |
| `check_dirty` | `true` | Ask the dev workshop for uncommitted changes before exporting. |
| `restore_between_tickets` | `false` | Run `workshop restore` on both workshops, then `setup`, before each new ticket. |
| `fresh_final_review` | `false` | Before accepting an approval, review once more in a fresh reviewer session. |

<details>
<summary><b><code>sanitizer</code></b>: what may cross</summary>

All patterns are case-insensitive. A list that you set replaces its default.

| Key | Default |
| --- | --- |
| `deny_paths` | Files that never cross, as gitignore-style patterns: `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `plan.md`, `.opencode/`, `opencode.json`, `opencode.jsonc`, `.claude/`, `.copilot/`, `.github/copilot-instructions.md`, `.github/instructions/**`, `.github/copilot/`, `.github/agents/`, `copilot-session-*.md` and `.workshop/`. A pattern without a `/` inside it matches at any depth, and a leading `/` anchors it at the root. If your repository tracks one of these files, remove it from the list or anchor it, or changes to the file never cross. |
| `strip_trailers` | Trailer keys removed from commit messages: `co-authored-by`, `assisted-by`, `generated-by` and `made-with`. |
| `strip_lines` | Regular expressions for commit-message lines to remove: lines that start with 🤖 or with "generated with" or "generated by". |
| `telltales` | Regular expressions that must not cross: `copilot`, `\bopen[-_ ]?code`, `claude`, `\bopus\b`, `anthropic`, `openai`, `chat[-_ ]?gpt`, `\bgpt`, `\bllms?\b`, `\bas an ai\b`, `\b(?:ai\|language) model\b`, `\bai[- ](?:generated\|assisted)\b`, `\bgenerated (?:with\|by)\b` and 🤖. Hits in code, file names and commit messages go back to the implementer. In review text, the lines that contain them are dropped. |
| `allow` | Patterns whose matches are exempt from the telltale scan, for example a dependency with a telltale in its name. Empty by default. |
| `filler` | Openers stripped from the start of the implementer's replies, such as "Great catch", "You're right", "Thanks for …" and "Overall this is a solid …". |
| `max_description_chars` | `4000`: the cap for the MR description. |
| `max_comment_chars` | `2000`: the cap for each review comment and for the summary. |
| `max_note_chars` | `600`: the cap for each reply. |
| `max_findings` | `40`: the maximum number of findings listed in one banned-words report. |

</details>

<details>
<summary><b><code>limits</code></b>: sizes and time</summary>

| Key | Default | Meaning |
| --- | --- | --- |
| `step_timeout_secs` | `600` | Time budget of every workshop or git call that isn't an agent turn. |
| `max_patch_bytes` | `67108864` (64 MiB) | Largest patch series accepted from the dev workshop. |
| `max_binary_bytes` | `33554432` (32 MiB) | Largest binary file that is scanned. Larger files are sent back to the implementer. |
| `max_agent_output_bytes` | `67108864` (64 MiB) | Largest agent output that is captured. |
| `max_prompt_bytes` | `100000` | Prompts are trimmed to stay below this size, and the minimum is `4096`. An action may receive the prompt as one argument, and Linux caps a single argument at 128 KiB. |
| `max_range_diff_chars` | `40000` | Cap on the range-diff shown to the reviewer. |
| `max_status_chars` | `4000` | Cap on the `git status` output shown to the implementer. |

</details>

### Workshop actions

The orchestrator talks to the workshops only through the [actions](https://ubuntu.com/workshop/docs/how-to/customize-workshops/add-actions/) in [examples/dev.yaml](examples/dev.yaml) and [examples/review.yaml](examples/review.yaml). It runs them as `workshop run -p <project> -I [--env NAME]... --timeout <N>s <workshop> -- <action> [args]`, with payloads on stdin and results on stdout.

| Workshop | Action | Contract |
| --- | --- | --- |
| dev | `start <branch> <base>` | Create the branch at the base commit for a new ticket. |
| dev | `implement [flags] < prompt` | Run one Copilot turn in `blind-agent.scope`, with JSON Lines on stdout. The orchestrator adds `--session-id` and `--share`. |
| dev | `status` | Print `git status --short` for the clone. |
| dev | `export-patches <base>` | Print the branch as a `git format-patch` series. |
| review | `review [flags] < prompt` | Run one OpenCode turn with the `review` agent in `blind-agent.scope`. The orchestrator adds `--session <id>` once the session exists. |
| both | `import-bundle <branch> < bundle` | Fetch the rebuilt branch. The dev workshop checks it out and continues on top of it. The review workshop stores it as `origin/<branch>` and checks it out. |
| both | `stop` | End the agent and everything that it started, and succeed when no agent is running. |

`setup` uses `workshop exec`, and `restore_between_tickets` uses `workshop restore`.

### State and logs

`state_dir` (`~/blind/orch/state/`) contains:

- `orchestrator.lock`, the lock taken by every command except `status`, `example-config` and `help`;
- one directory per ticket, named after its slug (`abc-1/`), with these files:
  - `state.json`: the step, round, sessions, MR description, review threads and verdicts. It's saved after every step;
  - `log.txt`: the progress lines;
  - `NNN-<side>-r<round>.prompt.md`, `.out.jsonl` and `.stderr.txt`: every agent call;
  - `r<round>-NNN.patch`: every exported series, as it was received.

The trusted clone holds each ticket's branch (`alex/abc-1`) and one tag per delivered version (`abc-1-v1`, `abc-1-v2`, …).

## Responsible use

Only the loop is blind, and everything that leaves it goes through you.

- **Review before you publish.** The loop never pushes. Approved work waits in the trusted clone until you've reviewed it.
- **Be open about AI assistance where the code lands.** The sanitizer removes AI trailers so that the agents can't see them. Restore the attribution that your destination asks for. Many projects have a policy on this, for example the Linux kernel's [guidelines for tool-generated content](https://docs.kernel.org/process/generated-content.html).
- **Publish under a real name.** Commits are authored by the implementer persona. Before you publish them, put them under your name, because you're accountable for them. [Land the branch](#7-land-the-branch) shows how to do this and add the attribution in one step.
- **Follow the terms of service** of GitHub Copilot and of your model provider.

## Limitations

- **Scope:** one ticket at a time, from Markdown files. There's no issue-tracker integration and no CI stage. The reviewer can run the tests in its workshop, but nothing runs your CI pipeline between rounds.
- **Base:** you keep the base current yourself (see [Keeping the base current](#keeping-the-base-current)).
- **Telltales:** the telltale list catches known names and phrases, not every possible hint. The binary scan reads runs of printable text, so it misses compressed or UTF-16 text.
- **Stopping agents:** stopping `blind-agent.scope` is hygiene, not a security boundary. Processes that leave the scope survive it, such as root daemons started with `sudo` or units started with `systemd-run`.
- **Platform:** Linux only, tested with the versions listed under [Requirements](#requirements).

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
```

`cargo test` runs the unit tests and the whole-loop tests in [src/orchestrator/tests.rs](src/orchestrator/tests.rs). The whole-loop tests fake `workshop` with real git repositories and with scripted agents that answer in the real Copilot and OpenCode output formats.

The end-to-end test takes ticket `ABC-1` through two review rounds with the real `workshop` CLI and fake agents, so it needs no credentials:

```sh
cargo build && tests/e2e/run.sh
```

It needs network access, and a machine where Workshop can create its ZFS pool: a host or an LXD VM, not a nested container. Like `run`, it needs a login session or lingering. Everything goes under `E2E_ROOT`, which defaults to `~/blind-e2e`. The workshops are kept after a failure. After a successful run they're removed, unless you set `E2E_KEEP=1`.

GitHub Actions runs all of these on every push to `main` and every pull request, and you can start the workflows by hand from the Actions tab:
- [ci.yml](.github/workflows/ci.yml) runs the four checks above. It runs `cargo test` on both stable Rust and 1.88, the minimum supported version.
- [e2e.yml](.github/workflows/e2e.yml) runs the end-to-end test on a hosted Ubuntu 26.04 runner, which is a VM, after it loads ZFS and installs LXD and Workshop. It also runs weekly, so a Workshop release that breaks the orchestrator shows up.

```text
src/
├── main.rs                  command line
├── orchestrator.rs          the loop: whose turn it is, what crosses, when to stop
├── prompt.rs                every prompt that the agents see
├── review.rs                review and reply JSON, comment threads
├── sanitize.rs, scan.rs     path denylist, trailers, prose cleaning, telltale scan
├── patch.rs                 strict `git format-patch` parser
├── git.rs                   plumbing in the trusted clone
├── workshop.rs, agent.rs    the `workshop` CLI and the agents' output formats
├── pin.rs, sha256.rs        definition pinning
├── setup.rs                 per-workshop setup
├── state.rs                 ticket state, artifacts, lock
├── ticket.rs, backlog.rs    ticket files and `import-tickets`
└── config.rs, error.rs, exec.rs, glob.rs, util.rs
examples/                    configuration, workshop definitions, a ticket
templates/                   built-in persona instructions
tests/e2e/                   end-to-end test with fake agents
.github/workflows/           CI: checks, unit tests and the end-to-end test
.workshop/dev.yaml           a workshop for developing this project
```

[AGENTS.md](AGENTS.md) and [.kb/](.kb/) hold the rules and the knowledge base for coding agents that work on this repository. [.kb/orchestrator.md](.kb/orchestrator.md) has the module map, the step machine and the verified Workshop facts. The crate depends only on `regex`, `serde`, `serde_json`, `thiserror` and `tokio`, so please open an issue before you add a dependency.

## License

Copyright 2026 Lincoln Wallace. Licensed under the [Apache License, Version 2.0](LICENSE).
