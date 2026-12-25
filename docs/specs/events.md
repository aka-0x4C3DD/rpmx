# rpmX NDJSON Event Schema (`v1`)

When `rpmx` is invoked with `--output json`, **stdout** emits newline-delimited JSON (NDJSON) — one JSON object per line — for **every** command (both mutating operations and read-only queries). Human-readable diagnostic/verbose logs go strictly to **stderr**.

## 1. Common Envelope

Every line on stdout shares this top-level envelope:

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:00Z",
  "type": "<event-type>"
}
```

| Field | Type | Description |
|---|---|---|
| `event` | string | Schema version. Frozen at `"v1"` for all v1 events. |
| `ts` | string | UTC RFC 3339 timestamp of when the event was emitted. |
| `type` | string | Discriminator (`start`, `item`, `progress`, `confirm-required`, `warning`, `error`, `done`). |

### Forward Compatibility
- Consumers (including `rpmx-gui`) **must** ignore unknown fields on any event.
- Consumers **must** ignore unknown `type` values so additive event types in `v1.x` remain non-breaking.

### Validating a command result

Each CLI process owns one event stream. The GUI scheduler accepts a successful result only when the stream has one `start`, no `error`, and one final `done` with `ok: true` and a matching process exit code. Exit `10` requires exactly one `confirm-required`. Exit `0` requires none. Both the initial plan and the plan rechecked before applying a change must return `10`.

Malformed known events, a different schema version, a missing result or a conflicting status invalidate success. A failing CLI exit code still identifies the failure even if the process stopped before writing a complete stream. If a mutation was interrupted, check the installed state before retrying. The event stream alone cannot establish which filesystem changes persisted.

---

## 2. Event Types

### `start`
Emitted once at the beginning of a command invocation.

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:00Z",
  "type": "start",
  "command": "install",
  "dry_run": false,
  "elevated": false
}
```

### `item`
Emitted zero or more times by query and listing commands (`detect`, `search`, `list`, `info`, `history`, `sources list`) to stream structured results incrementally.

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:01Z",
  "type": "item",
  "kind": "package",
  "data": {
    "name": "ripgrep",
    "version": "14.1.1",
    "source": "native",
    "installed": false,
    "summary": "Line-oriented search tool",
    "verified": true
  }
}
```

Standard `kind` values: `"distro"`, `"package"` (carries optional additive `"verified"` boolean when upstream/repository provenance is known: `true` for verified publishers/official distro repositories, `false` for unverified/third-party sources, omitted when unavailable or offline; and optional additive `"scope"` string `"user"` / `"system"` when install-scoped), `"package-info"`, `"source"` (each `source` entry carries optional `"source"` owning provider ID), `"history-entry"` (carries optional additive `"source"` and `"rollback_id"` for explicit transaction rollback), `"config-entry"`, and `"diagnostics"`.

### `progress`
Emitted during multi-step or long-running backend execution.

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:02Z",
  "type": "progress",
  "stage": "download",
  "message": "Downloading ripgrep-14.1.1...",
  "percent": 45.0,
  "cancellable": true
}
```

`percent` and `cancellable` are optional (`null` or omitted when indeterminate; `cancellable: false` marks critical transaction-commit phases where cancellation signals are deferred until completion).

### `confirm-required`
Emitted during two-phase planning when `--yes` was not supplied and the operation would mutate system or user state. After emitting `confirm-required` and `done`, `rpmx` exits with exit code **`10`**. The caller re-invokes `rpmx` with `--yes` to proceed (triggering a single `pkexec` elevation if `requires_elevation` is `true`).

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:03Z",
  "type": "confirm-required",
  "action": "install",
  "source": "native",
  "requires_elevation": true,
  "reboot_required": false,
  "summary": "Install 1 package (ripgrep)",
  "changes": [
    { "action": "install", "name": "ripgrep", "version": "14.1.1", "source": "native" }
  ]
}
```

### `warning`
Non-fatal diagnostic emitted during execution.

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:04Z",
  "type": "warning",
  "code": "stale_cache",
  "message": "Repository metadata is older than 24h; planning from cached data."
}
```

### `error`
Fatal or operation-aborting error. Always followed by a `done` event with `"ok": false`.

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:05Z",
  "type": "error",
  "code": "unsupported_distro",
  "message": "Unsupported distribution: arch",
  "hint": "rpmx supports Fedora and openSUSE variants."
}
```

### `done`
Always the final event emitted before process exit (except on unrecoverable panic or immediate `SIGKILL`).

```json
{
  "event": "v1",
  "ts": "2026-11-29T00:35:06Z",
  "type": "done",
  "ok": true,
  "exit_code": 0,
  "staged": false,
  "reboot_required": false,
  "summary": "Installed ripgrep 14.1.1"
}
```

For immutable/atomic backends (`rpm-ostree`, `transactional-update`), successful mutating operations set `"staged": true` and `"reboot_required": true`.

---

## 3. Exit Code Table

| Code | Name | Meaning |
|---|---|---|
| `0` | `OK` | Command completed successfully. |
| `1` | `GENERAL_ERROR` | Unclassified runtime error. |
| `2` | `CLI_USAGE` | Invalid CLI arguments or flags (`clap` parse error). |
| `10` | `CONFIRM_REQUIRED` | Planning succeeded; awaiting `--yes` confirmation. |
| `11` | `UNSUPPORTED_DISTRO` | Host OS is not a supported Fedora/openSUSE variant. |
| `12` | `ELEVATION_FAILED` | `pkexec`/polkit authentication failed or was cancelled. |
| `13` | `BACKEND_ERROR` | Underlying package manager (`dnf`, `zypper`, `rpm-ostree`, etc.) failed. |
| `14` | `CANCELLED` | Interrupted by `SIGINT`/`SIGTERM`. |
| `15` | `NOT_FOUND` | Requested package or source was not found. |
