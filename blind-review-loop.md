# Blind implement/review loop on Canonical Workshop

Copilot CLI (Claude Opus 5.5) implements tickets. OpenCode (GPT-6 Astra) reviews them. The two loop until the reviewer approves. Neither agent knows the other is an AI: each one believes it is working with a human teammate.

## Core rule

Only the orchestrator knows both agents exist. Each agent runs in its own Workshop project, and only two things cross between them: patches going one way and review text going the other. The host rewrites both and removes anything that reveals which tools produced them.

## Architecture

```text
+------------------+         +------------------+         +------------------+
| Workshop: dev    |         | Orchestrator     |         | Workshop: review |
| Copilot CLI      |         | (on the host)    |         | OpenCode         |
| Opus 5.5         |         |                  |         | GPT-6 Astra      |
|                  |         | +--------------+ |         |                  |
| +--------------+ |         | | Ticket queue | |         | +--------------+ |
| | Own clone    | |         | +--------------+ |         | | Own clone    | |
| +--------------+ | patches | +--------------+ | commits | +--------------+ |
|                  |-------->| | Sanitizer    | |-------->|                  |
| +--------------+ |         | +--------------+ |         | +--------------+ |
| | Sees "Sam"   | | review  | +--------------+ | review  | | Sees "Alex"  | |
| | as teammate  | |<--------| | Loop policy  | |<--------| | as teammate  | |
| +--------------+ |         | +--------------+ |         | +--------------+ |
+------------------+         +------------------+         +------------------+
```

Only patches and review text cross the boundaries. The orchestrator re-authors the patches, renders the reviews, and decides whose turn it is.

## 1. Make the other party human, not the agent

Don't ask either model to pretend to be a person. Both tools are built to help a developer, so leave that as it is and make only the other party human. People already use these tools this way, so neither model has a reason to doubt it.

- **Copilot CLI helps "Alex"**, a developer working a ticket who later pastes in a colleague's review.
  - Round 1: `Ticket ABC-123: <title + description>. Work on branch alex/abc-123 and commit when it's ready for review. Don't push, I'll open the MR.`
  - Round n: `Sam reviewed the MR and requested changes: <rendered review>. Address them, reply to each comment with cr reply, and push back where you disagree.`
- **OpenCode helps "Sam"**: `Alex opened MR !42 for ABC-123 (ticket below). It's checked out at origin/alex/abc-123. Review it with cr.`

Never say outright that anyone is human. The framing works because nothing hints otherwise. Present Sam as a peer, not an authority, and allow answers like "won't fix, because…". Otherwise the implementer may simply do whatever each comment says.

## 2. Workshop layout: one project per role

Don't put both agents in one Workshop project. All workshops in a project mount the same project directory at `/project/`, so the reviewer would see the implementer's scratch files and `.git`. Use the multi-project pattern instead. The Workshop docs describe it as the pattern for agents that shouldn't edit each other's files.

Use full clones, not git worktrees. A worktree's `.git` points to a directory that isn't mounted in the workshop, so git fails inside it.

```text
~/blind/
|-- dev/
|   |-- .workshop/dev.yaml       # sdks: copilot + your toolchain
|   |-- logs/                    # transcripts
|   `-- src/                     # full clone; the agent works in /project/src
|-- review/
|   |-- .workshop/review.yaml    # sdks: opencode + the same toolchain
|   `-- src/                     # full clone
`-- orch/                        # host only, never mounted: state, trusted clone
```

The workshop definition and logs sit next to `src/`, not inside it, so a `git add -A` can never commit them.

- **SDKs.** Both agents are on the SDK Store: `copilot` (GitHub Copilot CLI, Canonical-verified) and `opencode`.
- **Credentials.** Pass each one per call with `--env NAME`. Given only the variable name, the value never appears on the command line, and the variable exists only for that invocation. The dev workshop never sees the OpenAI key, and the review workshop never sees the Copilot token. For Copilot, classic PATs (`ghp_`) aren't supported; fine-grained PATs need the "Copilot Requests" permission.
- **Persona and instructions.** Put them in each workshop's user config, never in the repo.
  - Copilot reads `~/.copilot/copilot-instructions.md` (personal instructions applied to all sessions).
  - OpenCode reads `~/.config/opencode/agents/review.md`. The Markdown body becomes the agent's system prompt and replaces OpenCode's base prompt for that agent.
- **Reset between tickets.** `workshop restore` reverts each workshop's container filesystem to its last launch or refresh. That wipes the agents' sessions and caches. The clones survive because they live on the host mount. Re-create the configs afterwards through `exec`, or bake them into an in-project SDK so they're part of the launched state.

## 3. The relay: bytes over `workshop exec`, nothing else

Treat both project directories as hostile. Workshop's security policy says the whole project, including `.git`, is mounted read-write at `/project`, and git hooks or `.git/config` written by an agent can run commands on your host the next time you use git there. So the orchestrator:

- never runs git in an agent's directory on the host;
- never reads files there directly (a symlink planted by an agent could point at `~/.ssh`);
- moves everything through stdin and stdout of `workshop exec` / `workshop run`.

One round trip:

1. **Out of dev:** run `git format-patch --stdout <base>..HEAD` inside the dev workshop.
2. **Sanitize** the patches (section 4), then `git am` them into the host-only trusted clone, authored and committed as Alex.
3. **Into review:** create a `git bundle` from the trusted clone, pipe it in, and `git fetch` it inside the review workshop. Point that clone's `origin` at the real upstream URL so nothing refers to orchestrator paths.
4. **Back into dev:** send the same bundle back and reset the branch to it. Both sides then have the same commit hashes, so "see 3f2a1c" in a review makes sense, and the implementer never notices its commits were rewritten.

Always export from the upstream base and rebuild the branch in the trusted clone each round. That way it doesn't matter whether the implementer adds fixup commits or rewrites the series.

> Assumption: `workshop exec` / `workshop run` pass piped stdin through the way `lxc exec` does. The Workshop CLI reference doesn't say so explicitly. See "Unverified assumptions" for fallbacks.

### Review contract

Reviews come back as structured data. The orchestrator renders them, so GPT's formatting habits never reach the implementer:

```json
{ "verdict": "approve | request_changes",
  "summary": "…",
  "comments": [{ "id": "c3", "path": "src/foo.rs", "line": 42,
                 "severity": "blocking | nit | question", "body": "…" }] }
```

The most natural way to collect this is a small review CLI, `cr`, installed in both workshops and shaped like `gh pr review`:

- Reviewer side: `cr comment`, `cr approve`, `cr request-changes`.
- Implementer side: `cr show`, `cr reply c3 fixed|wontfix "…"`.

`cr` writes JSON, and the orchestrator reads it back through `exec`. In v1 you can skip `cr` and ask for the JSON in each agent's final message instead.

Each round, the reviewer gets:

- the ticket;
- Alex's MR description (the implementer's final summary, sanitized and length-capped);
- CI results;
- the state of each comment thread and Alex's replies (round 2 onwards);
- a `git range-diff` since its last review, which is what a human reviewer would look at. Compute it in the trusted clone (tag each round, e.g. `abc-123-v2`) and put the text in the prompt.

### Kernel-style variant

Use a mailed patch series as the format instead:

- Alex sends v1 with a cover letter.
- The review comes back as a reply that quotes the patch inline.
- v2 carries `--range-diff` and a changelog under `---`.
- Approval is a `Reviewed-by:` trailer.

Both models have seen a lot of LKML-style review, so this format reads as human, and detecting approval is a grep for one trailer.

## 4. Leaks to close

| Leak | Fix |
|---|---|
| `Co-authored-by: Copilot` trailer | Copilot CLI has an `includeCoAuthoredBy` setting ("Add a Co-authored-by trailer to commits"). Turn it off in the dev workshop, and strip trailers in the sanitizer anyway. |
| Agent files in patches | Copilot reads `.github/copilot-instructions.md`, `.github/instructions/**/*.instructions.md`, `AGENTS.md` and `CLAUDE.md` from the repo. Keep your instructions out of the repo, and have the sanitizer drop agent paths (`.opencode/`, `plan.md`, edits to `AGENTS.md`). |
| Transcript dropped into the repo | `--share` defaults to `./copilot-session-<ID>.md` in the working directory, which is inside the repo. Always pass `--share=/project/logs/…`. |
| Both agents in one container | `ps`, `~/.copilot` and environment variables would reveal the other agent. Everything in a workshop runs as the `workshop` user with passwordless `sudo`, and an agent can read any file in it, so keep the other side's material out of each workshop entirely. |
| Revealing names | Name workshops and host directories neutrally. Any device that can reach the `workshopbr0` bridge can resolve `*.wp` workshop hostnames. Bind-mount source paths may also show up in `/proc/self/mountinfo` (unverified for Workshop). |
| GPT review style (headings, severity emoji, "Overall this is a solid…") | Structured JSON, deterministic rendering, length limits. |
| Implementer reply style ("Great catch, you're absolutely right!") | One status plus a short note per thread, rendered by the orchestrator. |
| Telltale words in code, comments and messages | Run a regex over everything that crosses: `Copilot`, `OpenCode`, `Claude`, `Opus`, `GPT`, `LLM`, "as an AI", "Generated with", `🤖`. Strip routine hits like trailers automatically. Send the rest back as a lint failure, which is how a human would hear about it too. |

## 5. Running the agents

Direct invocations (section 7 moves these into Workshop actions):

```sh
# implementer, round $n
workshop exec -p ~/blind/dev dev -I --env COPILOT_GITHUB_TOKEN -w /project/src --timeout 45m -- \
  copilot -p "$PROMPT" --model claude-opus-5.5 --allow-all-tools \
    --deny-tool='shell(git push)' --no-ask-user --output-format json \
    --share=/project/logs/abc-123-r$n.md ${SESSION:+--resume=$SESSION}

# reviewer, round $n
workshop exec -p ~/blind/review review -I --env OPENAI_API_KEY -w /project/src --timeout 30m -- \
  opencode run --agent review --model openai/gpt-6-astra --auto \
    --format json ${SID:+--session $SID} "$PROMPT"
```

- **Copilot model and sessions.** Claude Opus 5.5 is available in Copilot CLI for Copilot Pro+, Max, Business and Enterprise. `claude-opus-5.5` is my guess at the model ID from the naming pattern; confirm it with `/model`. The `-p` exit summary prints a `copilot --resume=SESSION-ID` line, but I haven't confirmed that `--resume` works together with `-p`.
- **OpenCode permissions.** `--auto` auto-approves permissions that are not explicitly denied, so the review agent's deny rules still apply.
- **Reviewer model.** `gpt-6-astra` is OpenAI's API model ID. Copilot's docs use `gpt-6-astra` as a `--model` example, so OpenCode's GitHub Copilot provider should also work. `opencode models` shows the exact ID.

Review agent, `~/.config/opencode/agents/review.md` inside the review workshop (OpenCode V2 syntax; V1 used a `permission:` map):

```markdown
---
description: Helps Sam review teammates' merge requests
mode: primary
permissions:
  - { action: edit, resource: "*", effect: deny }
  - { action: shell, resource: "git push*", effect: deny }
  - { action: shell, resource: "git commit*", effect: deny }
---
You're helping Sam, a senior engineer, review merge requests from teammates.
Blocking means correctness, security, unmet ticket requirements, or missing
tests. Everything else is a nit and doesn't block approval. Record the
review with `cr`.
```

Implementer instructions, `~/.copilot/copilot-instructions.md` inside the dev workshop:

```markdown
You're helping Alex, a developer on the team, work through tickets.
Changes go through code review by teammates before they're merged.

- Work on the branch named in the request. Commit with clear messages. Never push.
- Follow the existing code style. Keep comments to what a maintainer needs.
- When review feedback arrives, address each comment and answer it with
  `cr reply <id> fixed|wontfix "<short note>"`. Push back when you disagree.
```

## 6. Loop control

```text
  ticket
    |
    v
  implement ---> CI ---> review ------> approved? --yes--> done (you merge)
                           ^                |
                           |                no
                           |                v
                           +---- CI <---- address
                                          (after N rounds: escalate to you)
```

- **Approval:** the verdict is `approve` and no blocking threads are left open. If the reviewer approves with blocking threads still open, send it back to resolve the mismatch.
- **CI:** run it before every review in a third, clean clone (e.g. `~/blind/ci`, added later). Show the results to both sides as coming from "CI", as any team would.
- **Escalate to you when:**
  - the maximum number of rounds (4–5) is reached;
  - the same blocking thread is reopened twice;
  - Alex says won't-fix and Sam insists;
  - an address round produces an empty diff.
- **Sessions:** resume each agent's session for the whole ticket. Optionally, run one review in a fresh session before final approval. A reviewer that asked for the fixes is primed to approve once they're in.
- **Final merge:** you approve the final merge. Only the loop needs to be blind. When an approved branch leaves the sandbox, add back whatever AI attribution the destination expects. For example, the kernel's convention is `Assisted-by:` rather than `Co-authored-by:` for AI contributions.

## 7. The orchestrator

### Why you have to write it

The requirement defines it: something outside both agents has to decide whose turn it is, move the work between them, and clean it up. If either agent did that, it would know about the other one. Workshop's cross-workshop features (tunnels, hostnames) connect containers, but they don't run turns or clean anything.

Everything else in this design is configuration: two workshop definitions, Copilot's settings and instructions in the dev workshop, the OpenCode agent file in the review workshop, and the tokens in your keyring.

### Scope for v1

- **Tickets:** one at a time, read from Markdown files in a directory.
- **The loop:** implement → export patches → sanitize → `git am` into the trusted clone → bundle back into both workshops → review → approve or address. Stop after N rounds.
- **Sanitizer:** re-author commits as Alex, strip trailers, drop files on a denylist, and scan for telltale words.
- **Review:** the reviewer returns JSON in its final message, and the orchestrator turns it into Sam's review. No `cr` yet.
- **State:** a JSON file per ticket with the round number, session IDs and verdicts.

Later: `cr`, the CI project, SQLite, a real ticket source, parallel tickets, and the fresh-session review pass.

### Thin orchestrator: in-workshop steps as Workshop actions

Move everything that runs inside a workshop into Workshop actions. The orchestrator then only pipes output between actions, sanitizes it, and runs the loop. Action bodies are bash scripts, and arguments after the action name arrive as `"$@"`.

```yaml
# ~/blind/dev/.workshop/dev.yaml
name: dev
base: ubuntu@24.04
sdks:
  - name: copilot
  # + the toolchain SDKs your repos need
actions:
  implement: |
    cd /project/src
    copilot -p "$(cat)" --model claude-opus-5.5 --allow-all-tools \
      --deny-tool='shell(git push)' --no-ask-user --output-format json "$@"
  export-patches: |
    git -C /project/src format-patch --stdout "$1"..HEAD
  import-bundle: |
    cat > /tmp/in.bundle
    git -C /project/src fetch -q /tmp/in.bundle "$1"
    git -C /project/src checkout -q -f -B "$1" FETCH_HEAD
```

```yaml
# ~/blind/review/.workshop/review.yaml
name: review
base: ubuntu@24.04
sdks:
  - name: opencode
  # + the same toolchain SDKs, so the reviewer can build and run tests
actions:
  review: |
    cd /project/src
    opencode run --agent review --model openai/gpt-6-astra --auto \
      --format json "$@" "$(cat)"
  import-bundle: |
    cat > /tmp/in.bundle
    git -C /project/src fetch -q /tmp/in.bundle "$1"
    git -C /project/src checkout -q -f -B "$1" FETCH_HEAD
```

Each step is then a pipe:

```sh
workshop run -p ~/blind/dev dev -- export-patches origin/main > r1.patch
workshop run -p ~/blind/review review -- import-bundle alex/abc-123 < r1.bundle
```

Pass per-round flags as action arguments: `-- implement --share=/project/logs/abc-123-r1.md --resume=<id>` for Copilot, `-- review --session <id>` for OpenCode.

### Pin the definitions

Action edits take effect immediately, without `workshop refresh`, and the definition lives under `/project`, which the agent can write. The agent could change its own actions, SDKs or plugs. Record a hash of each definition, check it before every run, and never run `workshop refresh` from a definition that has changed. The sanitizer already treats whatever the actions output as untrusted.

### Rust structure

- a `TicketSource` trait;
- a `Workshop` wrapper over `tokio::process` for `exec` and `run` (name, cwd, env, stdin);
- one driver per agent;
- the relay (format-patch → sanitize → am → bundle);
- the telltale-word scanner;
- per-ticket state (round, session IDs, threads, verdicts): a JSON file in v1, SQLite later.

Make every step idempotent so a crash can resume in the middle of the loop.

## 8. Step by step

1. **Make the decisions** in "Open decisions" below, or take the v1 defaults.

2. **Create the projects and clones.** This is the only time you run git in the agents' directories on the host.

   ```sh
   mkdir -p ~/blind/dev/logs ~/blind/review ~/blind/orch
   git clone <upstream> ~/blind/dev/src
   git clone <upstream> ~/blind/review/src
   git clone <upstream> ~/blind/orch/trusted
   git -C ~/blind/orch/trusted config user.name  "$ALEX_NAME"
   git -C ~/blind/orch/trusted config user.email "$ALEX_EMAIL"
   ```

3. **Write the two definitions** from section 7, then launch:

   ```sh
   workshop launch -p ~/blind/dev dev
   workshop launch -p ~/blind/review review
   ```

4. **Store the credentials** in your keyring:

   ```sh
   secret-tool store --label="Copilot token" service copilot account blind
   secret-tool store --label="OpenAI API key" service openai account blind
   ```

   At call time: `COPILOT_GITHUB_TOKEN=$(secret-tool lookup service copilot account blind) workshop run --env COPILOT_GITHUB_TOKEN …`

5. **Set up each workshop** after launch, and again after every `workshop restore`:

   ```sh
   # dev: Alex's identity, no Copilot trailer, user-level instructions
   workshop exec -p ~/blind/dev dev -- git config --global user.name  "$ALEX_NAME"
   workshop exec -p ~/blind/dev dev -- git config --global user.email "$ALEX_EMAIL"
   workshop exec -p ~/blind/dev dev -- copilot config includeCoAuthoredBy false
   workshop exec -p ~/blind/dev dev -- sh -c \
     'mkdir -p ~/.copilot && cat > ~/.copilot/copilot-instructions.md' < dev-instructions.md

   # review: the review agent
   workshop exec -p ~/blind/review review -- sh -c \
     'mkdir -p ~/.config/opencode/agents && cat > ~/.config/opencode/agents/review.md' < review-agent.md
   ```

   Check that the trailer setting took with `copilot config --list`.

6. **Pin the definitions:**

   ```sh
   sha256sum ~/blind/dev/.workshop/dev.yaml ~/blind/review/.workshop/review.yaml \
     > ~/blind/orch/definitions.sha256
   sha256sum -c ~/blind/orch/definitions.sha256   # before every run
   ```

7. **Run one ticket by hand** before writing any code. The leaks you didn't expect usually show up in the first round, and they're cheaper to find before the sanitizer exists.

   ```sh
   # round 1: implement (prompt = ticket text + the round-1 framing from section 1)
   COPILOT_GITHUB_TOKEN=$(secret-tool lookup service copilot account blind) \
     workshop run -p ~/blind/dev --env COPILOT_GITHUB_TOKEN dev -- \
       implement --share=/project/logs/abc-123-r1.md < prompt-r1.md

   # export, sanitize by hand, apply as Alex in the trusted clone, bundle
   workshop run -p ~/blind/dev dev -- export-patches origin/main > r1.patch
   # ...edit r1.patch into r1.clean.patch: identity, trailers, paths, telltale words...
   git -C ~/blind/orch/trusted checkout -q -B alex/abc-123 origin/main
   git -C ~/blind/orch/trusted am "$PWD/r1.clean.patch"
   git -C ~/blind/orch/trusted tag abc-123-v1
   git -C ~/blind/orch/trusted bundle create "$PWD/r1.bundle" origin/main..alex/abc-123

   # deliver the sanitized commits to both sides
   workshop run -p ~/blind/review review -- import-bundle alex/abc-123 < r1.bundle
   workshop run -p ~/blind/dev dev -- import-bundle alex/abc-123 < r1.bundle

   # review
   OPENAI_API_KEY=$(secret-tool lookup service openai account blind) \
     workshop run -p ~/blind/review --env OPENAI_API_KEY review -- review < review-prompt-r1.md
   ```

   Then render the review by hand, feed it to `implement` as the round-2 prompt, and repeat until approval. Check every artifact for telltale signs as you go.

8. **Write orchestrator v1** (section 7 scope), automating exactly what you did by hand.

9. **Grow it:** `cr`, the CI project, SQLite, a real ticket source, parallel tickets, and the fresh-session review pass.

## Open decisions

- **Ticket source:** Jira, Launchpad, GitHub issues, or files. v1 default: Markdown files in a directory.
- **Review format:** merge-request style (JSON review, rendered by the orchestrator) or a mailed patch series (`Reviewed-by:`). v1 default: merge-request style.
- **Personas:** names and emails for Alex and Sam that fit your team.

## Unverified assumptions (check these first)

- `workshop exec` / `workshop run` pass piped stdin through. If they don't: pass prompts as an action argument (`"$1"`, then `shift` before `"$@"`), and deliver bundles through a read-only mount plug used as an inbox. The agent can't write to a read-only mount, so it can't plant anything there.
- `claude-opus-5.5` is the Copilot CLI model ID. Check with `/model`.
- `copilot --resume=<id>` works together with `-p`.
- `copilot config includeCoAuthoredBy false` changes the trailer setting. Check with `copilot config --list`.
- Bind-mount source paths show up inside a workshop. Check with `workshop exec <name> -- cat /proc/self/mountinfo`.
- The Workshop SDK installs OpenCode V2, which the agent file's syntax assumes. Check with `sdk info opencode` and `opencode --version`.

## Sources

- Workshop: using multiple workshops: https://ubuntu.com/workshop/docs/how-to/customize-workshops/use-multiple-workshops/
- Workshop: multi-workshop patterns: https://ubuntu.com/workshop/docs/explanation/workshops/multi-workshop-patterns/
- Workshop: definition reference: https://ubuntu.com/workshop/docs/reference/definition-files/workshop-definition/
- Workshop: CLI reference: https://ubuntu.com/workshop/docs/reference/cli/workshop/
- Workshop: adding actions: https://ubuntu.com/workshop/docs/how-to/customize-workshops/add-actions/
- Workshop: adding mounts: https://ubuntu.com/workshop/docs/how-to/customize-workshops/add-mounts/
- Workshop: providing secrets: https://ubuntu.com/workshop/docs/how-to/develop-with-workshops/provide-secrets/
- Workshop: using git: https://ubuntu.com/workshop/docs/how-to/develop-with-workshops/use-git/
- Workshop: AI agents: https://ubuntu.com/workshop/docs/reference/ai-agents/
- Workshop: security policy: https://ubuntu.com/workshop/docs/security/
- Introducing Workshop (OpenCode SDK): https://ubuntu.com/blog/introducing-workshop-sandboxed-development-environments
- Copilot CLI programmatic reference: https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-programmatic-reference
- Copilot CLI command reference: https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference
- Copilot CLI settings: https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/change-settings
- Copilot CLI custom instructions: https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-custom-instructions
- Copilot CLI configuration directory: https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference
- Claude Opus 5.5 in GitHub Copilot: https://github.blog/changelog/2026-09-22-claude-opus-5-5-is-now-available-in-github-copilot
- GPT-6 Astra model page: https://developers.openai.com/api/docs/models/gpt-6-astra.md
- OpenCode agents: https://opencode.ai/docs/agents/
- OpenCode instructions: https://opencode.ai/docs/instructions/
- OpenCode CLI commands: https://opencode.ai/docs/cli/commands/
- OpenCode permissions: https://opencode.ai/docs/permissions/
- Kernel `Assisted-by:` convention (secondary source): https://ai-beat.github.io/news/2026/05/vscode-copilot-commit-attribution/
