# Canonical Configuration (`macc.yaml`)

MACC uses a single source of truth for all AI tool configurations, stored in `.macc/macc.yaml`. This file is tool-agnostic and allows MACC to generate tool-specific artifacts (like `CLAUDE.md`, `GEMINI.md`, etc.) deterministically.

## Structure

```yaml
version: v1

# Tool activation and per-tool settings
tools:
  enabled:
    - claude
    - gemini

  # Recommended: Structured tool-specific settings
  config:
    claude:
      model: sonnet
      language: English
      context:
        protect: true
    gemini:
      user_mcp_merge: true
      context:
        protect: true

  # Legacy/Flattened: Top-level keys are also mapped to tool IDs
  # (Supported for backward compatibility, but 'config' is preferred)
  codex:
    model: o1-preview

# Project-wide standards
standards:
  # Path to a file containing global instructions
  path: docs/STANDARDS.md
  
  # Inline standards (key-value pairs)
  inline:
    language: English
    style: functional

# Global feature selections
selections:
  skills:
    - implement
    - test
  agents:
    - architect
  mcp:
    - brave-search

# Custom MCP server templates
mcp_templates:
  - id: custom-server
    title: My Custom MCP
    description: A template for a custom MCP server
    command: node
    args: ["scripts/my-mcp.js"]
    env_placeholders:
      - name: API_KEY
        placeholder: "${MY_API_KEY}"

# Automation settings
automation:
  ralph:
    enabled: true
    iterations_default: 5
    branch_name: ralph
    stop_on_failure: true
  coordinator:
    coordinator_tool: codex
    reference_branch: main
    prd_file: prd.json
    tool_priority: [codex, claude, gemini]
    max_parallel_per_tool:
      codex: 3
      claude: 2
    tool_specializations:
      frontend: [claude, gemini]
      rust: [codex]
    max_dispatch: 0
    max_parallel: 2
    timeout_seconds: 0
    phase_runner_max_attempts: 1
    stale_claimed_seconds: 0
    stale_in_progress_seconds: 0
    stale_changes_requested_seconds: 0
    stale_action: abandon
```

## Tools Configuration

### `tools.enabled`
A list of tool IDs that are active for the project. Adapters for these tools will run during `macc apply`.

### `tools.config`
A map where each key is a tool ID and the value is an arbitrary JSON/YAML object containing settings for that tool. This is the preferred way to store tool-specific configuration because it avoids naming collisions with core MACC fields and doesn't require updating MACC's internal Rust structs when a tool adds a new setting.

Recommended context protection flag per tool:

```yaml
tools:
  config:
    codex:
      context:
        protect: true
        fileName: AGENTS.md
    claude:
      context:
        protect: true
        fileName: CLAUDE.md
    gemini:
      context:
        protect: true
        fileName: GEMINI.md
```

When `context.protect: true` is set for a tool, `macc apply` will not overwrite an existing context file for that tool. This preserves files updated by `macc context` or manual edits.

### Legacy Flattened Settings
For compatibility, MACC also supports placing tool settings directly under the `tools` key (e.g., `tools.claude:`). These are merged into the resolved configuration but may be deprecated in the future in favor of the `config` map.

Resolution behavior:

- `tools.enabled` is normalized at resolve-time (sorted + deduplicated).
- `tools.config` and legacy flattened `tools.<id>` are both preserved in resolved output.

## Standards

Standards provide high-level context to all AI assistants.
- `standards.path`: Relative path to a markdown file with project rules.
- `standards.inline`: A dictionary of key-value pairs that adapters can inject into templates (e.g., `language: TypeScript`).

Resolution behavior:

- If `standards.inline.language` is missing, MACC injects `language: English` by default.

## Selections

Selections represent global choices made from the MACC catalog (skills, agents, MCPs).
- `skills`: Functional capabilities (e.g., `refactor`, `audit`).
- `agents`: Specialized personas.
- `mcp`: Model Context Protocol servers to be enabled across all tools.

Resolution behavior:

- `skills`, `agents`, and `mcp` are normalized at resolve-time (sorted + deduplicated).

## Automation

### `automation.ralph`
Controls Ralph loop script generation/behavior (`scripts/Ralph/ralph.sh`).

### `automation.coordinator`
Controls coordinator runtime defaults for `.macc/automation/coordinator.sh`.
- `coordinator_tool`: fixed tool for coordinator phase hooks (`review`/`fix`).
- `reference_branch`: default git base/reference branch used when a task does not define `base_branch`.
- `prd_file`: PRD source path (default commonly `prd.json`).
- `storage_mode` defaults to `sqlite`. Both `sqlite` and `dual-write` use `.macc/state/coordinator.sqlite` as the authoritative registry. They import legacy JSON only when initializing an empty store. The `json` mode keeps tasks in JSON. SQLite can still contain run history and telemetry.
- `task_registry_file` sets the JSON registry or mirror path. The default is `.macc/automation/task/task_registry.json`.
- `macc coordinator status` prints the selected registry path. An explicit `--storage-mode` overrides the YAML for that command, including a coordinator restarted by `resume`. Set the YAML option for a persistent choice.
- `json_compat` defaults to `false`. Enable it to refresh the JSON mirror from SQLite on startup and synchronization.
- `tool_priority`: preferred tool order for task assignment.
- `max_parallel_per_tool` sets per-tool worker concurrency. A zero limit
  excludes a worker from coordinator startup account probes and automatic
  supervisor fallback. An explicitly assigned coordinator or supervisor tool
  still requires verification for its own role. A run override replaces the
  configured worker limits for that run. Apply still checks the enabled tools.
- `tool_specializations`: category-to-tools routing map.
- `max_dispatch`: max tasks launched per `dispatch` run (`0` means no cap).
- `max_dispatch_retries`: max dispatch preparation retries per task before blocking it with `dispatch_retry_limit_exceeded` (default `5`, minimum effective runtime value `1`).
- `max_parallel`: max concurrent performer runs.
- `timeout_seconds`: lock wait timeout (`0` disables timeout).
- `phase_runner_max_attempts` controls phase runner fallback. For a retained performer error the coordinator counts retries after the initial launch, with a minimum retry budget of one. E902 reports the total, initial launch and retry count separately. A configured retry budget of two allows up to three launches. Other stop conditions can end the task earlier.
- `stale_claimed_seconds` (usize, default `0`): auto-stale timeout for tasks in the `claimed` state; `0` disables.
- `stale_in_progress_seconds` (usize, default `0`): hard kill timeout for the performer process in seconds. When the process exceeds this limit the coordinator sends SIGTERM, then SIGKILL after `force_kill_grace_seconds`. `0` disables the timeout (process runs until it exits on its own). Set this to limit runaway tasks, e.g. `stale_in_progress_seconds: 3600` for a 1-hour ceiling.
- `stale_changes_requested_seconds` (usize, default `0`): auto-stale timeout for tasks in the `changes_requested` state; `0` disables.
- `stale_action`: action taken when a stale threshold fires: `block` (default), `retry`, or `requeue`.

**Reliability feature toggles** (all default to enabled):
- `salvage_before_retry` (bool, default `true`): attempt to salvage partial work before retrying a failed task.
- `retry_on_same_worktree` (bool, default `true`): retry a failed task on the same worktree slot when possible.
- `merge_gate_on_dispatch` (bool, default `true`): on retry, check whether the assigned branch tip already has recorded delivery evidence for this task on the reference branch. Retained commits awaiting delivery go through validation and review.
- `tag_abandoned_branches` (bool, default `true`): tag branches for abandoned tasks so they are discoverable after cleanup.
- `sync_unmerged_branches` defaults to `true`. During `macc coordinator sync`, MACC checks every commit unique to a local branch. Each must belong to an eligible task. A tagged checkpoint requires a later delivery of the same task on its line of history. MACC verifies the source revision, both merge parents and the complete Git tree before publication. If the branch moves, contains unrelated work or fails a delivery check, inspect the file summary and run the printed `git diff` command. Separate unrelated commits or resolve the task's blocker before retrying. Set this option to `false` to reconcile reference history without publishing local branches.
  If Git published the merge but the registry update failed, keep `.macc/state/sync-publication.json` and rerun `macc coordinator sync`. MACC verifies the published SHA and its parents before completing the registry update. It preserves unrelated edits. If a delivered task itself changed, MACC keeps the receipt and reports the conflict for inspection.
- `remove_worktree_on_sanitize_failure` (bool, default `true`): when sanitize fails on a newly created worktree, remove that orphan worktree automatically.
- `salvage_merge_timeout_seconds` (u64, default `120`): timeout in seconds for the salvage-merge operation.
- `max_salvage_attempts_per_task` (u32, default `1`): maximum number of salvage attempts allowed per task before giving up.
- `session_cache_ttl_seconds` (u64, default `300`): warm-session TTL used by dispatch preference logic; recent activity inside this window gets higher reuse priority.
- `runtime_ledger_enabled` (bool, default `true`): toggle to enable durable ledger transitions.
- `event_replay_max_events` (usize, default `10000`): max events for replaying event history.
- `expose_processes_endpoint` (bool, default `true`): exposes running performer PIDs.
- `health_include_runtime_summary` (bool, default `true`): injects runtime summary inside `/api/v1/health`.

These values are used by `macc coordinator` as defaults and can be overridden via CLI flags or environment variables.

## MCP Templates

`mcp_templates` defines reusable MCP server templates for the project.

- If omitted, MACC injects built-in templates at load time.
- Template IDs must be unique and non-empty.
- `command` is required.
- `env_placeholders` entries require both `name` and `placeholder`.

## JSON Pointers

ToolSpecs use JSON pointers to map these configuration values into tool-specific files. To ensure stability and avoid drift, MACC enforces the following canonical roots for pointers:

| Root | Description | Example |
|------|-------------|---------|
| `/tools/enabled` | The list of active tools. | `/tools/enabled` |
| `/tools/config/<id>/` | Tool-specific configuration. | `/tools/config/claude/model` |
| `/selections/skills` | Global skill selections. | `/selections/skills` |
| `/selections/agents` | Global agent selections. | `/selections/agents` |
| `/selections/mcp` | Global MCP server selections. | `/selections/mcp` |
| `/standards/path` | Path to global standards file. | `/standards/path` |
| `/standards/inline/` | Inline standards key-value pairs. | `/standards/inline/language` |

Pointers used in ToolSpecs that do not start with one of these roots will be rejected during validation.

Note:

- Exact root `/tools/config/<id>` (without trailing slash) is also valid.

## O2 P1 policies

The optional top-level sections `memory`, `context_engine`,
`adaptive_compaction` and `code_intelligence` use a shared typed field catalog
and revision-checked preview/apply in TUI and Web. Features default to disabled;
Context Engine depends on Memory Ledger. Native compaction configuration requires
a separate opt-in and matching adapter version/help probe. See [O2 P1](O2_P1.md)
for defaults, SQLite upgrade, client routes, commands and capability boundaries.

### O2 activation and ownership

O2 P1 schema version 2 records native-setting ownership. Existing SQLite stores,
including P1 version 1, require `macc o2 upgrade` preview, stopped owners and the
checksum-confirmed apply with backup. Fresh SQLite migrations include version 2.
Owned native overrides follow the next invocation’s policy; independently edited
settings remain user-owned. Legacy overrides can be explicitly adopted through
Compaction preview/confirmation in TUI/Web. Web previews bind an exact draft and
revision; edits during a save remain pending. See [O2 P1](O2_P1.md).

O2 budgets measure the complete canonical compact agent payload, including its
newline; optional push also includes explanation/manifest framing. Reducers require
explicit bundles for classified output. Unclassified output is bounded raw, and
nonzero exits preserve raw diagnostics. Native configuration validates the current
read-only version before applying; a stale capability requires an explicit re-probe.
These refinements use existing fields and need no additional SQLite migration.

### Managed Graphify (P2-A)

The eight `code_intelligence.graphify_*` settings are exposed in both policy
editors, including typed Python/uv executable paths. Enabling the provider does
not install it. Use the Code Intelligence manager's reviewed install, deploy and
index plans. Only explicit install/update can use the network; offline mode blocks
them. See [Managed Graphify](O2_P2_GRAPHIFY.md) for the pinned release, defaults,
platform support, progress, A/B comparison and ownership/recovery boundaries.

### Managed Serena (P2-B)

The seven `code_intelligence.serena_*` settings are available in both policy
editors. The optional provider uses an isolated, pinned Serena SolidLSP subset
and Python/Jedi server. Enable it, select adaptive routing, then review and apply
separate install/deploy plans. Query and comparison forms accept a definition
file path, required by Serena to avoid incomplete mixed-language results.
Other languages remain explicitly unsupported and use the available fallback.
See [Managed Serena](O2_P2_SERENA.md) for exact defaults, lifecycle operations,
platform/dependency diagnosis, source restrictions and validation.

### Memory extraction and scoped MCP (P2-C)

The six `memory.phase_extraction_enabled`, `memory.mcp_enabled`,
`memory.agent_proposals_allowed`, `memory.mcp_output_tokens`,
`memory.mcp_input_bytes` and `memory.mcp_max_proposals_per_session` settings use
the shared O2 policy editors in TUI and Web. Extraction and MCP default off.
See [Memory proposals and scoped MCP](O2_P2_MEMORY_MCP.md) for defaults, bounds,
explicit client registration, runtime capability forwarding and review boundaries.

### Consolidated O2 workflows (P2-D)

[O2 Overview](O2_P2_CLIENT_WORKFLOWS.md) connects task evidence with existing domain
editors in both clients. Domain configuration routes show matching typed controls
and keep the complete revision-bound draft. The overview adds query filters and
paging, with no new persistent configuration or automatic provider operations.
