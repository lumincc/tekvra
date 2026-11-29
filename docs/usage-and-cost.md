# Usage, Cost, and Health

## `tekvra usage` — local spend ledger

Every turn's token/cost accounting is recorded in `<state_dir>/state.db` (table
`usage_ledger`, one row per turn per serving model; MCP-sampling calls attribute under
`<rpc_id>_mcp_sampling`). The `tekvra usage` subcommand reads this ledger statelessly —
no session, plugins, or network:

```bash
tekvra usage                       # grouped by model, whole ledger, human table
tekvra usage --days 7              # trailing 7-day window
tekvra usage --by day              # group by UTC day ('localtime' of the recording host)
tekvra usage --by session          # group by session id
tekvra usage --json                # machine-readable: { by, days, rows: [...] }
tekvra usage --csv out.csv         # full per-turn export (RFC 4180 quoting)
```

Table columns: `KEY / INPUT / CACHED / OUTPUT / REASON / COST` (4-decimal USD). An empty
ledger prints `no usage recorded.` Grouping rows sum tokens and cost; cost ordering is
descending.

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
