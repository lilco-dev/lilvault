# MCP Streamable HTTP

The gateway exposes the official `rmcp` 3.9 transport at **`/mcp`** on the same listener as REST. Rust 1.88+ is declared for the SDK. No bespoke JSON-RPC transport or proprietary Sync implementation is used.

## Transport and authorization

Configure a remote MCP client with the Streamable HTTP URL and `Authorization: Bearer <agent-token>`. The same strict token configuration and vault-scoped service used by REST applies. Every HTTP request is authenticated, including initialization, discovery, notifications, and later calls. The bearer header is removed after authentication; handlers receive only a trusted per-request agent extension, not the raw token. Permission checks run again in the shared service for each tool operation.

The server uses the SDK's **stateless** mode (`NeverSessionManager`, `legacy_session_mode=false`) and JSON preference. Initialization and version/transport semantics remain SDK-managed. No session ID is issued and no credential is bound permanently to a reusable handler. Requests cannot reuse another credential's legacy session or SSE event history. This does not offer resumable session/event streams; clients must support standard stateless Streamable HTTP. Simple calls use JSON; SDK-required stream/error behavior is not replaced by a custom protocol.

The SDK validates `Host`; defaults are `localhost`, `127.0.0.1`, and `::1`. For an approved HTTPS reverse proxy or private tunnel, explicitly set its authority under `[server]`:

```toml
mcp_allowed_hosts = ["127.0.0.1", "localhost", "your-approved-host.example:443"]
```

This is an illustrative hostname, not a provisioned endpoint. Wildcards, URLs, and whitespace are rejected in this setting; changing it does not provision TLS or authorize public exposure. Keep the gateway on loopback until transport is agreed.

**Browser clients are not enabled:** every present `Origin` value, including `null` and localhost origins, is rejected by the SDK. Non-browser Hermes/agent clients normally omit Origin. There is no CORS or OAuth flow. Invalid bearer requests receive 401 before SDK dispatch; unauthorized/unknown vault identities remain indistinguishable at the tool layer. SDK transport/protocol errors retain SDK semantics, while application errors use structured tool results.

## Tools

| Tool | Arguments | Structured result |
|---|---|---|
| `list_vaults` | `{}` | `vaults`: authorized IDs and `read`/`read-write` access |
| `list_files` | `vault_id`, optional `path` (root by default: omit `path` or pass an empty string; `"/"` is rejected) | `files`: immediate visible Markdown/Bases files and directories, path/type/size; a nonexistent directory lists empty |
| `read_file` | `vault_id`, `path` | Markdown or Bases `content`, unquoted SHA-256 `revision` |
| `write_file` | `vault_id`, `path`, `content`, **either** `create_only: true` **or** `expected_revision`; missing parent directories are created | `revision`, `local_write: true`, `cloud_sync: "unknown"`; `.base` content must be a valid YAML mapping |
| `delete_file` | `vault_id`, `path`, `expected_revision` | `deleted: true`, `cloud_sync: "unknown"` |
| `search_files` | `vault_id`, `query`, optional `limit` (default 20, max 100) | `matches`: Markdown/Bases `path` plus lowercased `snippet` (empty for filename-only matches) |
| `query_base` | `vault_id`, `.base` `path`; optional `view`, `limit` (default 100, max 500), opaque `cursor`, `include_properties` | selected view rows, `next_cursor`, explicit `unsupported`, malformed-frontmatter `skipped`, and `index.state: "scan"` |
| `get_vault_status` | `vault_id` | `vault_id`, `access`, `local_available`, `sync: "unknown"` — the gateway cannot observe cloud/sync state |

A revision is exactly 64 lowercase hex characters, not a quoted HTTP ETag. `create_only: false` with no revision is rejected; a revision and `create_only: true` together are rejected. Unknown argument fields are denied. Blind overwrite is never inferred. Tool descriptions, input schemas, tool discovery, and initialization are supplied through the MCP SDK.

`query_base` reads the requested `.base` file, scans at most 10,000 visible vault entries, parses each Markdown note's leading YAML frontmatter, and returns rows ordered by the view's `sort` plus path as a deterministic tiebreak. Serialized results are capped at 2 MiB; reduce `limit`, omit `include_properties`, or request fewer columns after a `too_large` result. The default view is the first view. View `order` selects returned values; without it, rows include `file.name` plus each property present in that note. Row revisions can be used for a subsequent conditional write. A cursor is only valid while the matching row remains in the result set; stale or malformed cursors are rejected.

The evaluator supports literals; bare and `note.*` properties; `file.name/path/folder/ext/size/ctime/mtime/tags`; `formula.*`; boolean, comparison, and arithmetic operators; member/index access including negative indices; recursive `and`/`or`/`not` filters; and the bounded function/method subset documented in the Bases design (`if`, `list`, `number`, `string`, `file.hasTag`, `file.inFolder`, `file.hasLink`, `length`, `isEmpty`, `contains`, case/trim, floor/round, starts/ends-with). Unsupported features such as `groupBy`, `summaries`, date functions, regex, and view-specific card/map behavior are returned in `unsupported` rather than silently approximated. Formula cycles, unknown functions, ASTs over 512 nodes, or evaluations over 10,000 steps produce null/false values and an `unsupported` entry instead of executing arbitrary code.

Application errors have `isError: true` and structured content like:

```json
{"error":{"code":"precondition_failed","message":"revision precondition did not match"}}
```

They preserve the core/REST error codes. Invalid argument shapes may instead be SDK invalid-params protocol errors. Do not retry a rejected write without rereading or fixing its condition. File and path restrictions, single-instance write serialization, external-writer races, temporary-file durability, timeout uncertainty, and default Sync merge limitations are exactly those in [API.md](API.md).

Markdown content is capped at 2 MiB. Bases writes are capped at 256 KiB and must parse as one YAML mapping; queried frontmatter is capped at 64 KiB. YAML parsing rejects duplicate keys and merge keys and applies depth, node, alias, replay, and scalar-byte budgets. The MCP HTTP envelope is separately capped at `6 * 2 MiB + 64 KiB` to allow worst-case JSON escaping plus protocol metadata; this does not increase the file limit. The common HTTP deadline remains 30 seconds. Readiness and write success do not acknowledge cloud synchronization. Server logging defaults suppress SDK debug/trace request dumps; do not enable payload tracing on sensitive vaults.

## Verification and remote demo boundary

Automated tests use temporary vaults, a real official SDK MCP client over an ephemeral loopback HTTP listener, and explicit protocol requests for authentication, host/origin checks, credential isolation, preconditions, and size/path rejection. These checks do not establish compatibility with an unconfigured remote Hermes installation or prove an MCP-created note reached desktop Obsidian.

Before the real Hermes demo, agree the remote client location, approved HTTPS/private transport, allowed Host authority, and a dedicated vault-scoped random agent token. Do not alter the existing Tailscale Funnel/proxy route or another service without approval. Gateway deployment must never mount the sync credential home or Docker socket.
