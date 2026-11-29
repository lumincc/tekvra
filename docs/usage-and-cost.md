# Usage, Cost, and Health

## `tekvra usage` — local spend ledger

Every turn's token/cost accounting is recorded in `<state_dir>/state.db` (table
`usage_ledger`, one row per turn per serving model; MCP-sampling calls attribute under
`<rpc_id>_mcp_sampling`). The `tekvra usage` subcommand reads this ledger statelessly —
no session, plugins, or network:

```bash
tekvra usage                       # grouped by model, whole ledger, human table
tekvra usage --days 7              # trailing 7-day window
tekvra usage --by day              # group by local calendar day
tekvra usage --by session          # group by session id
tekvra usage --json                # machine-readable: { by, days, rows: [...] }
tekvra usage --csv out.csv         # full per-turn export (RFC 4180 quoting)
```

Table columns: `KEY / INPUT / CACHED / OUTPUT / REASON / COST` (4-decimal USD). An empty
ledger prints `no usage recorded.` Grouping rows sum tokens and cost; cost ordering is
descending.

## Headless result record (`--json`)

Every headless run with `--json` (or `--output-format json|stream-json`) ends with exactly one additional line after the `SessionEvent` stream:

```json
{"type":"result","text":"…","stop_reason":"completed","num_turns":2,"duration_ms":1830,
 "total_cost_usd":0.0123,
 "usage":{"input_tokens":1234,"cached_input_tokens":100,"output_tokens":567,
          "reasoning_tokens":12,"cost_usd":0.0123},
 "error":null}
```

`text` is the final answer (or the validated JSON under `--output-schema`), `stop_reason` is `completed | interrupted | max_turns | schema_violation | error`, `num_turns` counts prompts that produced a `TurnCompleted`, `duration_ms` is wall time since the runner started, `error` carries the message for non-`completed` reasons, and `usage`/`total_cost_usd` come from the session's cumulative ledger — a resumed session includes its earlier spend. Exit codes: `0` completed, `1` interrupted / `max_turns` / `error`, `2` schema violation. A spend-cap refusal (`TurnRefused`) ends the run with `error` instead of waiting for a turn that never starts. Consumers that deserialize every line as a `SessionEvent` must skip `type: "result"`; text mode prints no extra line.

## OTLP metrics export (`[telemetry.otlp]`)

Opt in from the **global** `tekvra.toml` (a project cannot redirect usage data; a project-level
`[telemetry]` table is ignored with a `project_telemetry_ignored` notice) to push the ledger to an
OpenTelemetry collector or any OTLP/HTTP JSON endpoint. No SDK, no new dependency, no network
until configured:

```toml
[telemetry.otlp]
endpoint = "https://otel.example:4318/v1/metrics"   # presence enables the export
interval_secs = 300        # first export at session start, then every interval (default 300)
timeout_secs = 10          # per-request budget (default 10)
headers = { "x-tenant" = "acme" }                   # extra HTTP headers (optional)
auth_token_env_var = "OTLP_TOKEN"                   # Authorization: Bearer <env value> (optional)
traces = true                                      # also export turn / tool-call spans (default true)
traces_endpoint = "https://otel.example:4318/v1/traces"  # optional; derived from `endpoint` when unset
```

- Every export POSTs one `ExportMetricsServiceRequest` (`Content-Type: application/json`) with the
  ledger's **cumulative** per-model totals as monotonic sums (`aggregationTemporality: 2`):
  `tekvra.llm.tokens` (`asInt`, attribute `type` = `input|cached|output|reasoning`), `tekvra.llm.cost`
  (`asDouble`, USD), and `tekvra.llm.turns` (`asInt`), all attributed by `model`. Cumulative sums need
  no buffering: an export missed because the process exited loses nothing.
- Resource attributes: `service.name = tekvra`, `service.version`, and `service.instance.id` — 16 hex
  characters derived from the state directory path (stable per installation, never the path).
- Nothing is sent for an empty ledger; redirects are not followed; failures (transport or non-2xx)
  are logged once per distinct message and never affect the session; an invalid `[telemetry.otlp]`
  disables the export with a warning instead of failing startup.
- Runs in session-bearing hosts only: the TUI (`resume`/`fork` included), `exec`, and `review`.
  The `app-server` and `acp` protocol hosts never export.
- Traces (default on; `traces = false` turns them off): each export also POSTs one
  `ExportTraceServiceRequest` with the spans finished since the last export — a root `turn` span per
  agent turn (`tekvra.turn.status|model|steps|used_tools|input_tokens|cached_input_tokens|output_tokens|reasoning_tokens|cost_usd`)
  and one `tool <name>` child per model-initiated tool call (`tekvra.tool.name|call_id|status`). Every
  span carries `tekvra.workspace` (`owner/repo` parsed from the `origin` remote in `.git/config`,
  else the workspace directory name) and `tekvra.session.id`; tool arguments, paths, prompts, and
  error text are never sent (failed spans set `status.code = 2` without a message). Spans are
  buffered in memory (4096 max, oldest dropped) and sent 1024 per export to `traces_endpoint` — by
  default the metrics endpoint with `/v1/metrics` replaced by `/v1/traces` (any other path gets
  `/v1/traces` appended); a rejected trace export keeps its spans for the next interval.
- `tekvra usage --json` rows include `turns` (ledger rows per group) alongside the token/cost totals.

## `tekvra memory` — project memory panel

```bash
tekvra memory                      # prints memory file path + current content
tekvra memory --append "note"      # appends one dated entry (- YYYY-MM-DD: note)
```

## `tekvra doctor` — read-only health checks

`tekvra doctor` diagnoses config/trust/provider/MCP/state problems without healing:

```bash
tekvra doctor            # human table: [ OK ] / [WARN] / [FAIL] per check
tekvra doctor --json     # {"checks": [{name, status, detail}...], "healthy": bool}
tekvra doctor --net      # additionally probes builtin provider endpoints (bounded TCP)
```

Checks: global config load (notices → warn), workspace trust, per-provider key-env
resolution + stored account names (never values), MCP server command PATH resolution,
`state.db` open + SQLite `integrity_check`, state-dir writability, and `git`/`cargo`
presence (warn-only). Exit code 1 when any check reports `FAIL`; a broken global config is
exactly what it diagnoses, so doctor runs before the strict config load.
