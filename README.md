<h1 align="center">
  <strong>MACC</strong>
</h1>

<p align="center">
  <strong>Multi-Assistant Code Config + Coordinator</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/github/license/mod-one/macc?style=flat" alt="License"></a>
</p>

MACC manages tool configuration across Claude Code, Codex, Gemini CLI, and others from a single source of truth, then coordinates them as autonomous agents running parallel tasks across git worktrees.

If you run more than one AI coding tool on the same codebase, or want to leave tasks running unattended across multiple branches, this is the layer that keeps it coherent.

<p align="center">
  <a href="#30-second-quickstart">Quickstart</a> ·
  <a href="#why-macc">Why MACC?</a> ·
  <a href="#core-workflows">Workflows</a> ·
  <a href="#troubleshooting">Troubleshooting</a> ·
  <a href="#documentation">Docs</a>
</p>

---

## Quickstart

```bash
# Install
curl -sSL https://raw.githubusercontent.com/Brand201/macc/master/scripts/install.sh | bash -s -- --release

# Inside your git repository
cd your-project
macc quickstart
```

`macc quickstart` guides you through:

1. detecting your installed AI tools,
2. selecting a tool adapter,
3. installing starter skills,
4. creating or selecting a first task,
5. applying generated config,
6. running diagnostics,
7. starting the coordinator.

```bash
# Then check what is happening
macc status

# Open the local Web UI
macc web
```

### Works with...

<table align="center">
	<tr>
		<td align="center" width="12.5%">
			<a href="https://claude.com/product/claude-code"><img src="https://github.com/claude.png?size=120" alt="Claude Code" width="48" height="48" /></a><br/>
			<strong>Claude Code</strong><br/>
		</td>
		<td align="center" width="12.5%">
			<a href="https://github.com/openai/codex"><img src="https://github.com/openai.png?size=120" alt="Codex CLI" width="48" height="48" /></a><br/>
			<strong>Codex CLI</strong><br/>
		</td>
		<td align="center" width="12.5%">
			<a href="https://github.com/google-gemini/gemini-cli"><img src="https://github.com/google-gemini.png?size=120" alt="Gemini CLI" width="48" height="48" /></a><br/>
			<strong>Gemini CLI</strong><br/>
		</td>
		<td align="center" width="12.5%">
			<a href="https://github.com/google-antigravity/antigravity-cli"><img src="https://github.com/google-antigravity.png?size=120" alt="Antigravity CLI" width="48" height="48" /></a><br/>
			<strong>Antigravity CLI</strong><br/>
		</td>
		<td align="center" width="12.5%">
			<a href="https://github.com/mistralai/mistral-vibe"><img src="https://github.com/mistral-vibe.png?size=120" alt="Mistral Vibe" width="48" height="48" /></a><br/>
			<strong>Mistral Vibe</strong><br/>
		</td>
	</tr>
</table>



## Why MACC?

AI coding assistants each require different configuration files, instruction formats, skills, agents, MCP settings, and permission models.

| Without MACC | With MACC |
|---|---|
| Duplicated tool configs | One canonical config (`macc.yaml`) |
| Different setup per machine | Reproducible project setup |
| Manual worktree orchestration | Coordinator-driven parallelism |
| Opaque failures | `macc doctor` and `macc status` |
| Hard-to-share conventions | Versioned standards and skills |

---

## Visual overview

```mermaid
flowchart LR
    A[.macc/macc.yaml] --> B[MACC resolver]
    B --> C[Codex config]
    B --> D[Claude config]
    B --> E[Gemini config]
    B --> F[MCP config]
    B --> G[Skills and agents]

    H[PRD tasks] --> I[Coordinator]
    I --> J[Worktree 1]
    I --> K[Worktree 2]
    I --> L[Worktree 3]
    J --> M[Performer]
    K --> N[Performer]
    L --> O[Performer]
```

---

## Core workflows

| I want to... | Command |
|---|---|
| Start from scratch | `macc quickstart` |
| Initialize manually | `macc init` |
| Preview generated changes | `macc plan` |
| Apply configs and prepare enabled features | `macc apply` |
| Check what is broken | `macc doctor` |
| See what is happening | `macc status` |
| Open the TUI | `macc` or `macc tui` |
| Open the Web UI | `macc web` |
| Run the coordinator | `macc coordinator run` |
| Create worktrees | `macc worktree create <slug> --tool <tool>` |
| Run a skill | `macc run <skill>` |

---

## First-run readiness

`macc quickstart` and `macc doctor` track progress through a readiness ladder:

```text
1. Project initialized        ✅
2. Tool adapter selected      ✅  codex
3. Config applied             ✅
4. PRD/task available         ✅  QS-001
5. Git identity configured    ✅
6. Coordinator running        ✅
7. Performer connected        ✅
8. First task dispatched      ✅
```

If anything is blocked:

```bash
macc doctor
```

`macc doctor --json` emits structured findings with stable error codes and recommended actions.

---

## Installation

**From GitHub (recommended):**

```bash
curl -sSL https://raw.githubusercontent.com/Brand201/macc/master/scripts/install.sh | bash -s -- --release
```

**From a local clone:**

```bash
git clone https://github.com/Brand201/macc.git
cd macc
./scripts/install.sh --release
```

**Installer flags:**

| Flag | Effect |
|---|---|
| `--release` | Build optimized binary |
| `--prefix <dir>` | Install into a custom directory |
| `--system` | Install to `/usr/local/bin` (uses `sudo`) |
| `--no-path` | Skip updating shell profile `PATH` |
| `--ref <ref>` | Branch, tag, or commit (default: `master`) |
| `--skip-tests` | Install a local build with uncommitted changes without running `make test` first (not recommended) |

**Uninstall:**

```bash
macc-uninstall
```

---

## Troubleshooting

### No coordinator is running

```text
No MACC coordinator is running.
```

Start one:

```bash
macc coordinator run
```

Then check status:

```bash
macc status
```

### Git identity is missing

```text
Git identity is missing.
```

Fix:

```bash
git config --global user.name "Your Name"
git config --global user.email "you@example.com"
```

Or let MACC do it:

```bash
macc doctor --fix --git-name "Your Name" --git-email "you@example.com"
```

### No ready task found

```bash
macc quickstart --starter-task
```

Or sync from your PRD:

```bash
macc coordinator sync-prd
```

<details>
<summary>Advanced coordinator recovery</summary>

```bash
macc coordinator status
macc coordinator sync-prd
macc coordinator reconcile
macc coordinator unlock
macc coordinator cleanup
macc coordinator run
```

</details>

---

## Interfaces

MACC has three surfaces that share the same state model.

### CLI

```bash
macc quickstart         # guided first-run flow
macc status             # runtime overview
macc doctor             # diagnostics and readiness
macc watch              # live TUI observer
macc run <skill>        # run a skill
```

All commands support `--quiet`, `--offline`, and `--json` where applicable.

### TUI

Every page and dialog shows a command area at the bottom: **:** or **Ctrl+P** opens the searchable palette, **?** opens contextual help, and **Esc** goes back or cancels. See [TUI commands](docs/TUI_COMMANDS.md) and [action reviews](docs/CLIENT_ACTION_REVIEWS.md) for Apply confirmation, adaptive coordinator launch and PRD Queue diagnostics.

```bash
macc tui
```

Screens: Home (with readiness ladder), Tools, Automation/Coordinator, Coordinator Live, Skills, MCP, Logs, Observer.

Navigation: `h` Home · `t` Tools · `o` Automation · `v` Coordinator Live · `m` MCP · `g` Logs · `?` Help · `q`/`Esc` Back.

### Web UI

```bash
macc web                   # localhost:3450; prints a tunnel command over SSH
macc web --tailscale       # private HTTPS URL on your tailnet
macc web --lan --port 5555 # direct LAN access over HTTPS
```

Open the URL printed in the terminal. For remote access, enter the single-use pairing code to connect your browser. For LAN access with a temporary certificate, verify its fingerprint first. With Tailscale, existing Serve routes keep their ports and MACC selects a free one. [Certificates, sessions and unattended access](docs/architecture/decision-management.md)

The dashboard shows the readiness ladder, queue summary, active workers, and throttled tools via `GET /api/v1/snapshot`.

Development:

```bash
cd web && npm install && npm run dev  # frontend at localhost:5173
macc web                               # API at localhost:3450
```

---

## Core commands

<details>
<summary>Project lifecycle</summary>

```bash
macc quickstart [-y] [--tool <tool>] [--starter-task] [--start-coordinator] [--check-only]
macc init [--force] [--wizard] [--profile <name>]
macc plan [--tools t1,t2] [--json] [--explain]
macc apply [--tools ...] [--dry-run] [--allow-user-scope] [--json] [--yes] [--verbose | --quiet]
macc doctor [--fix] [--json] [--git-name "Name"] [--git-email "email"] [--coordinator]
macc status [--json] [--watch] [--events N] [--verbose]
macc watch                     # alias for status --watch
```

Apply also prepares and verifies enabled O2 features. Its interactive assistant
handles missing prerequisites and approvals in CLI, TUI and Web. See
[Apply preparation](docs/APPLY_PREPARATION.md) and [output modes](docs/APPLY_OUTPUT.md).


</details>

<details>
<summary>Coordinator</summary>

```bash
macc coordinator run                # launch review, then choose TUI / Web / headless
macc coordinator run --client tui   # skip prompt, open TUI coordinator view
macc coordinator run --client web   # skip prompt, run headless + print dashboard URL
macc coordinator run --client none  # skip prompt, run headless (alias: --no-client)
macc coordinator run --in 30m          # start after 30m relative delay
macc coordinator run --at "2026-06-28T02:00"  # start at absolute target date-time
macc coordinator status
macc coordinator sync-prd           # reconcile tasks from PRD
macc coordinator reconcile
macc coordinator unlock
macc coordinator cleanup
macc coordinator approvals                   # read and decide waiting approval gates (interactive in a terminal)
macc coordinator approve <GATE> --role <ROLE> --revision <sha> --evidence <url>
macc coordinator reject <GATE> --role <ROLE> --reason "…"
macc coordinator request-changes <GATE> --role <ROLE> --reason "…"
macc coordinator stop [--graceful] [--remove-worktrees]
macc prd audit --tool claude             # moved from coordinator audit-prd
```

Human approval gates are also decided in the TUI and the Web UI: an approval window opens by itself when a gate waits, with the full request (subject, revision, diff, risks, approvers, consequences). In the TUI, `A` re-opens it.

`macc coordinator run` in an interactive terminal shows a **Coordinator Launch Review** — a summary of project, execution settings, and reference branch — before asking which client to open.

Runtime overrides: `--max-parallel`, `--max-dispatch`, `--tool-priority`, `--disable-testing`, `--disable-review`.

**Reference branch safety:**

```bash
macc coordinator run --preflight-only           # check and exit
macc coordinator run --allow-dirty-reference    # bypass dirty check for this run
macc coordinator run --create-reference-branch --reference-branch-base main
```

</details>

<details>
<summary>Worktrees</summary>

```bash
macc worktree create <slug> --tool <tool> [--count N] [--base BRANCH]
macc worktree list
macc worktree status
macc worktree open <id>
macc worktree run <id>
macc worktree remove <id> [--force]
macc worktree prune
```

</details>

<details>
<summary>Run-skills (YAML workflows)</summary>

```bash
macc run <skill> [--tool <tool>] [--dry-run] [--watch] [--json] [--yes]
macc skills list [--tool <tool>]
macc skills show <skill>
macc skills explain <skill>
macc skills doctor
```

Run-skills are defined in `.macc/skills/*.yaml`. Risk levels: safe, caution, dangerous.

</details>

<details>
<summary>PRD generation and audit</summary>

```bash
# Generate a new PRD from a brief file (uses fixed macc-prd-planner skill)
macc prd generate --from brief.md
macc prd generate --from brief.md --tool claude --model-routing auto
macc prd generate --from brief.md --dry-run           # print prompt without invoking tool
macc prd generate --from brief.md --promote           # generate + promote to prd.json
macc prd generate --from brief.md --instructions-file planning-notes.md

# Audit an existing PRD against delivered commits
macc prd audit                                        # coordinator PRD queue (else prd_file, else prd.json), prints prompts
macc prd audit --tool claude                          # generate and invoke tool, one PRD after the other
macc prd audit --prd path/to/prd.json --diff-stat
macc prd audit --prd docs/prd/                        # every PRD file of a directory, in name order

# Promote, validate, inspect runs
macc prd promote .macc/generated/prd/macc-prd-planner/<run-id>/prd.json
macc prd validate prd.json
macc prd runs
macc prd show-run <run-id>
```

Generated outputs land in `.macc/generated/prd/macc-prd-planner/<run-id>/`.
`--performer` and `--skill` are intentionally not exposed — the skill is fixed internally.
For `prd validate`, relative input paths resolve from the effective `--cwd`
directory (the current directory when omitted); absolute paths are preserved.

When adding a folder to the coordinator PRD queue (TUI or `macc coordinator prds add <folder>`), MACC checks the immediate `.json` files in name order. Valid PRDs are retained; invalid files are skipped with a warning naming the file and validation error. Empty task lists, malformed tasks, duplicate task IDs, dependency cycles, queue ordering conflicts, and invalid decision requests or gates are rejected. Source files and saved execution progress are unchanged. Existing queue entries are preserved; errors in those entries must be fixed explicitly. In the TUI, use PgUp/PgDn to read the import report, Enter to accept the queue, then `s` in configuration to save it.

</details>

<details>
<summary>Catalog skills (package lifecycle)</summary>

```bash
macc skills available [--tool <tool>] [--tag <tag>] [--refresh] [--json]
macc skills status [--tool <tool>] [--verbose] [--json]
macc skills install <id> --tool <tool> [--reference <ref>] [--pin] [--dry-run]
macc skills update [<id>] [--tool <tool>] [--dry-run]
macc skills verify [--tool <tool>] [--json]
macc skills prune [--tool <tool>] [--dry-run]
macc skills diff [<id>] [--tool <tool>]
macc skills uninstall <id> [--tool <tool>] [--all-tools]
```

Git skill installs now pin exact commits and copy files through a shared immutable cache. Both `macc skills install` and `macc install skill` perform a reviewed installation. Apply honors `.macc/skills.lock.json`; move versions explicitly with `macc skills update`. See [reproducible installation](docs/CATALOGS.md#reproducible-installation-and-explicit-updates).

Catalog skills follow a **four-state model**: available (from catalog) → selected (in `macc.yaml`) → installed (on disk) → locked (`skills.lock.json`). Hook bundles (`category: hook-bundle`) reduce noisy tool output before it enters assistant context.

Skill source availability is checked automatically and cached. Confirmed missing entries are disabled in CLI, TUI and Web; network/access failures stay unverified. Use `macc skills available --refresh` to recheck. See [catalog availability](docs/CATALOGS.md#automatic-skill-availability-checks).

**Lockfile:** `.macc/skills.lock.json` — commit this; it records resolved refs and file digests for reproducibility.

**Cache:** `~/.macc/cache/` holds shared source snapshots; `.macc/cache/` holds project artifacts and serves as a fallback. Keep caches out of version control.

**Web API:** `GET /api/v1/catalog/skills/available`, `/status`, `/installed`, `POST /verify`.

</details>

<details>
<summary>Save / restore bundles</summary>

```bash
macc save <name> [--overwrite] [--description "..."]
macc restore [<name>] [--latest] [--dry-run] [--apply]
macc config save <name>
macc config restore <name>
macc config list
```

Save bundles include JSON sessions or a consistent SQLite snapshot by default,
including checkpoints and usage history. See [Save and Restore](docs/SAVE_RESTORE.md)
for restore requirements and configuration-only options.

</details>

---

## Error codes

| Code | Meaning | Retryable |
|---|---|---|
| `MACC-GIT-IDENTITY-MISSING` | Git identity not configured | Fix with `macc doctor --fix` |
| `MACC-COORDINATOR-IPC-MISSING` | No coordinator running | Start with `macc coordinator run` |
| `MACC-COORDINATOR-IPC-STALE` | Stale coordinator socket | Run `macc doctor --fix --coordinator` |
| `MACC-TASK-NONE-READY` | No dispatchable tasks | Create with `macc quickstart --starter-task` |
| `MACC-TOOL-NOT-RUNNABLE` | Tool not authenticated | Run tool login, then `macc doctor` |
| `MACC-WORKTREE-DISK-LOW` | Insufficient disk for worktrees | Free space or reduce `max_parallel` |
| `MACC-CONFIG-NOT-APPLIED` | Config not applied | Run `macc apply` |
| `E701` | Reference branch not found | Create branch or update config |
| `E702` | Reference branch has uncommitted changes | Commit, stash, discard, or use `--allow-dirty-reference` |
| `E703` | Reference branch inspection failed | Run `macc doctor` |
| `E704` | Reference branch creation declined | Re-run and choose a branch |
| `E705` | Reference branch creation failed | Fix Git error and retry |
| `E706` | Invalid reference branch name | Correct `automation.coordinator.reference_branch` |
| `E707` | Bare repository unsupported | Run MACC in a normal worktree |
| E101–E901 | Coordinator / performer runtime codes | See `docs/ERRORS.md` |

### Coordinator reference branch safety

Before running the coordinator, MACC verifies that the configured reference branch exists locally and is clean. If the branch is missing, MACC can create it after confirmation. If the branch has uncommitted changes, MACC blocks by default.

```yaml
# automation.coordinator in macc.yaml
reference_branch: main
require_clean_reference_branch: true   # MVP setting

# Full policy (optional)
reference_branch_preflight:
  enabled: true
  missing_branch_policy: prompt     # prompt | fail | create
  dirty_policy: block               # block | warn | allow
  include_untracked: true
```

---

## Key paths

| Path | Purpose |
|---|---|
| `.macc/macc.yaml` | Canonical config |
| `.macc/state/coordinator.sqlite` | Coordinator runtime ledger |
| `.macc/state/onboarding.json` | Quickstart progress state |
| `.macc/log/coordinator/` | Coordinator events and logs |
| `.macc/log/performer/` | Per-worktree performer logs |
| `.macc/log/run/` | Skill run logs |
| `.macc/skills/` | Local skill definitions |
| `.macc/backups/` | Project backup sets |
| `~/.macc/profiles/` | Saved configuration profiles |

---

## Documentation

| Topic | Doc |
|---|---|
| Full architecture and specification | `MACC.md` |
| Release notes | `CHANGELOG.md` |
| Coordinator resilience and recovery | `docs/COORDINATOR_RESILIENCE.md` |
| Canonical config schema | `docs/CONFIG.md` |
| ToolSpec format | `docs/TOOLSPEC.md` |
| Adding a new tool | `docs/TOOL_ONBOARDING.md` |
| Short O2 performance experiments | [O2 performance protocol](docs/O2_PERFORMANCE_PROTOCOL.md) |
| Web API | `docs/WEB_API_CONTRACT.md` |
| Error codes | `docs/ERRORS.md` |
| Security | `SECURITY.md` |
| Contribution workflow | `CONTRIBUTING.md` |

---

## Security model

MACC is local-first.

- No secrets are committed.
- Remote packages are data-only.
- User-level writes require backup and consent (`--allow-user-scope` + interactive confirmation).
- Web UI binds to `localhost` by default.
- Mutating Web API requests are audit-logged.
- Secret scanning blocks unsafe generated output.

See [Supervisor recovery](docs/SUPERVISOR.md) for automatic diagnosis, repair, reports and detached operation.

Managed output and evidence hooks: see [Hooks](docs/HOOKS.md) for the dedicated catalogue, client workflows and external package contract.
