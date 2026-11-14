# MCP server + private flag — implementation plan

Status: phases 1–4 (private flag, read-only server, write tools, stdio bridge)
implemented; the optional `AiActivity` follow-up is not. Where the code
differs from this plan, see section 9; the code is authoritative. Written 2026-11-06.

Goal: let Claude (or any MCP client) work with the BenchVault library while the
user is using the app, and let the user mark folders and objects as **private**
so the AI can never list, read, search or modify them.

Read `CLAUDE.md` first. Its rules apply to everything below: strict
`commands → service → repository → db` layering, never edit an existing
migration, never hand-edit `src/lib/bindings.ts`, keep code comments minimal.

---

## 1. Decisions

These are the defaults this plan assumes. Change them here before implementing.

| # | Decision | Chosen | Alternative |
|---|----------|--------|-------------|
| D1 | Where the server runs | Inside the running Tauri app, Streamable HTTP on `127.0.0.1` | Standalone stdio binary opening the same DB |
| D2 | Privacy storage | `is_private` column on `folders` and `objects` | Polymorphic `entity_flags` table |
| D3 | Privacy scope | Inherited: a private folder hides its whole subtree | Flag applies to the row only |
| D4 | Default visibility | New items are visible to AI unless private or inside a private folder | Private by default, opt in per item |
| D5 | Write access | Opt-in setting; no delete tools at all | Deletes behind a second setting |
| D6 | Server default | Off until enabled in Settings | — |

Why D1: the watcher's `IgnoreSet` (`library.rs`) is per-process, so a second
process copying files into the library looks like an external drop and can be
ingested twice. A second process also cannot emit `AppEvent::LibraryChanged` or
ping autosync, so the UI would go stale after AI edits. The cost is that the
server only works while BenchVault is open.

"Models" in the request is read as **objects** (the `objects` table).

---

## 2. Privacy rules

An entity is **hidden from AI** when any of these holds:

- Folder: its own `is_private = 1`, or any ancestor folder is private.
- Object: its own `is_private = 1`, or its folder is hidden.
- Asset: not attached to any visible object, or attached to at least one hidden
  object. Unattached assets are hidden (deny by default).
- Tag: not attached to at least one visible object.

Enforcement rules:

1. MCP handlers call **only** `service::ai::*`. They never call `repository::*`
   or any other service module directly.
2. Reads go through the SQL views in section 3. No handler re-implements the
   rule in Rust.
3. A hidden id returns the same `ServiceError::NotFound` as a missing id, with
   the same message shape, so existence is not leaked.
4. MCP output uses its own DTO structs (`mcp/dto.rs`). Domain structs are never
   serialized to the AI. DTOs omit `relative_path`, `sha256`, `dir_name`,
   `metadata_json` and any absolute path.
5. The private flag itself is never readable or writable through MCP.
6. Counts and aggregates are computed over visible rows only.

Known limitation (document in README): the flag controls what the MCP server
returns. Library files are unencrypted under
`~/.local/share/dev.manzari.benchvault/library`, so an agent with filesystem
access can read them directly. Mitigation is a `Read(...)` deny rule for that
directory in the agent's settings; only encryption would close it.

---

## 3. Phase 1 — private flag

### 3.1 Migration `src-tauri/migrations/0012_private_flag.sql`

```sql
ALTER TABLE folders ADD COLUMN is_private INTEGER NOT NULL DEFAULT 0;
ALTER TABLE objects ADD COLUMN is_private INTEGER NOT NULL DEFAULT 0;

CREATE VIEW ai_hidden_folders AS
WITH RECURSIVE hidden(id) AS (
  SELECT id FROM folders WHERE is_private = 1
  UNION
  SELECT f.id FROM folders f JOIN hidden h ON f.parent_id = h.id
)
SELECT id FROM hidden;

CREATE VIEW ai_visible_folders AS
SELECT f.* FROM folders f
WHERE f.deleted_at IS NULL
  AND f.id NOT IN (SELECT id FROM ai_hidden_folders);

CREATE VIEW ai_visible_objects AS
SELECT o.* FROM objects o
WHERE o.deleted_at IS NULL
  AND o.is_private = 0
  AND (o.folder_id IS NULL
       OR o.folder_id NOT IN (SELECT id FROM ai_hidden_folders));

CREATE VIEW ai_visible_assets AS
SELECT a.* FROM assets a
WHERE a.deleted_at IS NULL
  AND EXISTS (
    SELECT 1 FROM object_assets oa
    JOIN ai_visible_objects o ON o.id = oa.object_id
    WHERE oa.asset_id = a.id)
  AND NOT EXISTS (
    SELECT 1 FROM object_assets oa
    WHERE oa.asset_id = a.id
      AND oa.object_id NOT IN (SELECT id FROM ai_visible_objects));
```

No FTS trigger changes: `search_index` keeps indexing everything, and the AI
search filters by joining the views.

### 3.2 Backend

- `domain/folder.rs`: add `is_private: bool` to `Folder`.
- `domain/object.rs`: add `is_private: bool` to `Object` and `ObjectSummary`.
- `repository/folders.rs`: read the column in `map_row`; add
  `set_private(pool, id, bool)`; add `is_effectively_private(pool, id)` (query
  `ai_hidden_folders`).
- `repository/objects.rs`: read the column in `map_object`, `list_in_folder`,
  `list_all`; add `set_private(pool, id, bool)`.
- `service/folders.rs`, `service/objects.rs`: `set_private` wrappers that also
  bump `updated_at`.
- **Leak fix in `service::folders::delete`**: it reparents direct children to
  root. Before reparenting, if the folder is effectively private, set
  `is_private = 1` on each direct child folder and object so they do not become
  visible.
- `commands/folders.rs`: `set_folder_private(id, is_private)`.
- `commands/objects.rs`: `set_object_private(id, is_private)`.
  (`private` is a reserved word in the generated ESM bindings.)
- `lib.rs`: add both to `collect_commands![...]`.
- Run `make bindings`; update `src/lib/api.ts` and `src/lib/types.ts`.

### 3.3 Frontend

- `lib/stores/library.ts`: helper `isFolderEffectivelyPrivate(folderId)` that
  walks `parent_id` over the loaded folders, plus
  `isObjectEffectivelyPrivate(summary)`.
- `components/FolderTree.tsx`: "Hide from AI" toggle in the folder menu; lock
  icon on private folders, dimmed lock on inherited ones.
- `components/ObjectCard.tsx`: lock badge when effectively private.
- `routes/ObjectDetailPage.tsx`: "Hide from AI" switch in the sidebar for the
  object's own flag. It stays editable when privacy is inherited (so an object
  can be marked private before it is moved out) and notes
  "hidden via folder <name>".
- Move flows (folder and object drag/move): when the source is effectively
  private through an ancestor and the target is not private, ask for
  confirmation ("This will make <name> visible to AI").
- The app's own lists and search are unchanged.

### 3.4 Tests (Rust, `src-tauri/tests/privacy.rs`)

- Views: nested private folder hides grandchildren and their objects.
- Private object in a public folder is hidden; siblings are visible.
- Asset shared by a public and a private object is hidden.
- Deleting a private folder leaves its former children private.
- Migration applies on a DB created from migrations 0001–0011 with data.

---

## 4. Phase 2 — read-only MCP server

### 4.1 Dependencies (`src-tauri/Cargo.toml`)

- `rmcp = { version = "3", features = ["server", "macros", "transport-streamable-http-server"] }`
  (3.9.0 at time of writing; requires Rust 1.88).
- `axum` (version matching what `rmcp` 3.x expects), `schemars`, `rand`.
- Bump `rust-version` from `1.77` to `1.88`.

Check the `rmcp` 3.x docs for the exact server and tool-macro API before
writing handlers; do not assume the 0.x API.

### 4.2 Visibility layer

- `repository/visibility.rs`: all SQL against the `ai_*` views.
  - `visible_folders`, `visible_objects(folder, tag, limit, offset)`,
    `visible_object_full(id)`, `visible_asset(id)`, `visible_tags`,
    `search_visible(query, kinds)`.
  - `search_visible` filters by entity kind against the matching view **inside
    the SQL, before `LIMIT`**. Reuse `build_match_expr` from
    `repository/search.rs` (make it `pub(crate)`).
- `service/ai.rs`: the only API the MCP module may use.
  - Read functions returning domain types.
  - Guards `ensure_folder_visible`, `ensure_object_visible`,
    `ensure_asset_visible` returning `NotFound` when hidden.
  - `read_asset_text(id, max_bytes)` and `read_asset_image(id)`; both call the
    asset guard, then resolve the path through `Library`.

### 4.3 MCP module `src-tauri/src/mcp/`

- `mod.rs`: `McpController` with `start`, `stop`, `status`. Stored in
  `AppState`. Started in `lib.rs::run()` setup when `mcp.enabled` is true.
- `server.rs`: `rmcp` server handler and tool router. Handlers are as thin as
  `commands/`: parse input, call `service::ai`, map to DTO.
- `dto.rs`: `schemars`-derived output and input structs.
- `auth.rs`: axum middleware.
  - Require `Authorization: Bearer <mcp.token>`, constant-time compare.
  - Reject requests whose `Host` is not `127.0.0.1:<port>` or
    `localhost:<port>`, and any request with a non-local `Origin` (DNS
    rebinding protection).
- Bind `127.0.0.1` only. If the port is taken, report the error in status
  rather than panicking.

### 4.4 Tools (read-only)

| Tool | Input | Returns |
|------|-------|---------|
| `list_folders` | — | Visible folder tree with visible object counts |
| `list_objects` | `folder_id?`, `tag?`, `limit`, `offset` | Object summaries |
| `get_object` | `id` | Fields, tags, assets with gcode and mesh metadata |
| `search` | `query`, `kinds?` | Visible hits with snippets |
| `list_tags` | — | Tags used by at least one visible object |
| `read_asset_text` | `asset_id`, `max_bytes?` | Text of markdown, text, scad, cadquery; head of gcode |
| `get_asset_image` | `asset_id` | MCP image content, size-capped |

Mark all with the read-only tool annotation.

### 4.5 Settings

- Keys via `repository/settings.rs`: `mcp.enabled` (default false), `mcp.port`
  (default 47821), `mcp.token` (32 random bytes hex, created on first enable),
  `mcp.access` (`read` or `write`, default `read`).
- `service/settings.rs` (or a new `service/mcp_settings.rs`): typed getters and
  setters.
- `commands/mcp.rs`: `get_mcp_status`, `set_mcp_enabled`, `set_mcp_port`,
  `set_mcp_access`, `regenerate_mcp_token`. Enabling or changing port/token
  restarts the server through `McpController`. Add to `collect_commands![...]`,
  regenerate bindings, update `api.ts`.
- `routes/SettingsPage.tsx`: new "AI access (MCP)" card with enable switch,
  access level, port, token regenerate, running/error status, and a copy button
  for:

  ```sh
  claude mcp add --transport http benchvault http://127.0.0.1:<port>/mcp \
    --header "Authorization: Bearer <token>"
  ```

### 4.6 Tests

- **Canary test** (`src-tauri/tests/ai_visibility.rs`): seed public and private
  data where every private name, note, filename and tag contains the string
  `CANARY`. Call every `service::ai` read function, serialize each result
  through its MCP DTO to JSON, and assert `CANARY` never appears.
- Hidden id and missing id produce identical errors.
- Search with more than 100 private matches still returns the visible ones.
- Auth: missing token, wrong token, bad `Host`, foreign `Origin` are rejected.

---

## 5. Phase 3 — write tools

Only registered when `mcp.access = write`.

| Tool | Delegates to |
|------|--------------|
| `create_folder`, `rename_folder`, `move_folder` | `service::folders` |
| `create_object`, `update_object`, `move_object` | `service::objects` |
| `add_tag`, `remove_tag` | `repository::tags` via a `service::ai` wrapper |
| `write_doc` | `service::files::write_doc` |
| `add_file_from_path` | `service::files::add_*` after classification |
| `import_from_url` | `service::imports::import_from_url` |

Rules:

- Each `service::ai` write function runs the visibility guard on **every** id
  it receives (source, target folder, object, asset) before delegating.
- After a successful write the MCP handler emits `AppEvent::LibraryChanged` and
  calls `autosync.ping()`, exactly as the Tauri commands and watcher do.
- AI-created items are never private and the AI cannot change the flag.
- Not exposed: delete of anything, settings, API tokens, USB sync, "open in"
  handoffs.
- Extend the canary test: every write tool called with a private id fails with
  `NotFound` and changes nothing.

Optional follow-up: `AppEvent::AiActivity { tool, summary }` and a toast so the
user sees what the AI changed.

---

## 6. Phase 4 (optional) — stdio bridge

`benchvault mcp` subcommand handled in `main.rs` before Tauri starts: proxies
stdio to the running app's HTTP endpoint, reading port and token from the
settings table. Needed for clients that only launch stdio servers (Claude
Desktop local config). Exits with a clear message when the app is not running.

---

## 7. Work packages

Shared files that cause merge conflicts if edited in parallel: `lib.rs`
(`collect_commands!`, `AppState`), `Cargo.toml`, `src/lib/bindings.ts`,
`src/lib/api.ts`, `routes/SettingsPage.tsx`. Each is owned by one package at a
time.

| WP | Scope | Depends on | Parallel with |
|----|-------|------------|---------------|
| WP1 | 3.1 + 3.2 + 3.4: migration, domain, repo, service, commands, bindings, tests | — | — |
| WP2 | 3.3: privacy UI | WP1 | WP3 |
| WP3 | 4.2 + canary test: `repository/visibility.rs`, `service/ai.rs` reads | WP1 | WP2 |
| WP4 | 4.1 + 4.3 + 4.4 + 4.5 backend: deps, `mcp/`, settings, commands, auth tests | WP3 | — |
| WP5 | 4.5 UI: Settings card | WP4 | WP6 |
| WP6 | Phase 3: write facade, write tools, tests | WP4 | WP5 |
| WP7 | Phase 4: stdio bridge | WP4 | WP5, WP6 |
| WP8 | README + CLAUDE.md updates (MCP section, privacy limitation, new layer rule) | WP6 | — |

Commit each package separately to `master` in small steps.

## 8. Verification

```sh
make check        # cargo check
make test         # cargo test
make bindings     # regenerate bindings.ts after command changes
npm run build     # tsc -b && vite build
```

End-to-end: enable the server in Settings, run the `claude mcp add` line, then
confirm that a private folder, its objects and their files cannot be found via
`list_folders`, `list_objects`, `search`, `list_tags` or by guessing ids, and
that a rename made through MCP appears in the open app without a reload.

---

## 9. Deviations from the plan

Checked against the code after phases 1–3 were implemented.

Privacy rules (section 2):

- Tag visibility: a tag is visible when it is on at least one visible object,
  folder **or asset**, not only objects (`repository::visibility::tag_visible`,
  `visible_tags`). `list_tags` `usage_count` counts all three.
- `add_tag` with a name used only by hidden items re-issues that tag
  (`repository::tags::reissue`): new id, the AI's color or none, same name and
  attachments, so it looks like a freshly created tag. The hidden items lose the
  tag's old color.
- DTOs also omit `is_private` and `deleted_at`. The tests check that
  `relative_path`, `sha256`, `metadata_json`, `is_private`, `deleted_at` and
  `dir_name` never appear in a response. `service::ai` also clears
  `relative_path` on returned assets.
- Errors other than `NotFound`/`Validation`/`Conflict` reach the client only as
  `internal error (<code>)` (`mcp::server::tool_error`); the detail goes to
  stderr. Import errors and warnings are scrubbed of stored credentials, the MCP
  token and `key=`/`token=` query values.

Phase 1:

- `updated_at` is bumped in `repository::{folders,objects}::set_private`, not in
  the service wrappers. Both commands return the updated `Folder` / `Object`.
- The folder toggle is a robot icon button on each folder row in the sidebar
  tree; there is no folder menu.
- The move confirmation covers object moves only (sidebar drag and drop, folder
  picker on the object page). The UI has no folder-move flow (`api.moveFolder`
  is unused), so there is nothing to confirm there.

Phase 2:

- Dependencies: `rmcp` 3.9 with default features off, `axum` 0.8, `tokio-util`,
  `base64`, and `getrandom` 0.4 for the token instead of `rand`. `schemars` is
  used through `rmcp::schemars`.
- Host and Origin checks are `rmcp`'s own (`with_allowed_hosts`,
  `enforce_origin_validation` in `mcp/mod.rs`); `auth.rs` only checks the token
  (SHA-256 digests, constant-time compare). **Any** request with an `Origin`
  header is refused, including `http://127.0.0.1:<port>` and `null`, not only
  non-local ones.
- `McpController` also has `restart`, `ensure_running` and
  `set_write_enabled`. `lib.rs::run()` always calls `commands::mcp::sync_server`
  in a detached task, which starts the server only when `mcp.enabled` is set.
- Changing `mcp.access` does not restart the server: write tools are added to or
  removed from the live tool list (`McpDeps::write_enabled`) and connected
  sessions get `notifications/tools/list_changed`. Port and token changes
  restart as planned. Disabling keeps the token. Ports below 1024 are rejected.
- `list_folders` returns a flat list (`id`, `parent_id`, `name`, slash-separated
  `path`, `object_count`), not a nested tree. `list_objects` also takes
  `root_only`; `limit` defaults to 50, max 200. `search` also takes `limit`
  (default 50, max 100); snippets come from object notes only.
  `read_asset_text` defaults to 64 KiB, max 1 MiB. `get_asset_image` rejects
  images over 5 MiB instead of shrinking them.
- `visible_objects` takes a `FolderScope` (`All`, `Root`, `Folder`) and
  `search_visible` a `limit`. `service::ai` also exposes `get_asset`.
- The service-level canary test (`tests/ai_visibility.rs`) serializes
  `service::ai` results directly, not through the DTOs. The DTO-level canary,
  forbidden-key and path checks run over real HTTP in `tests/mcp_server.rs` and
  `tests/mcp_write.rs`. Shared fixtures are in `tests/common/`.

Phase 3:

- Write tool inputs, which the plan left open: `move_folder` takes `parent_id`
  or `to_top_level: true`; `move_object` takes `folder_id` or `to_root: true`;
  `add_tag` / `remove_tag` take `object_id` and `tag` (a name, matched
  case-insensitively; `add_tag` has an optional `color`); `add_file_from_path`
  takes `object_id` and an absolute `path`; `write_doc` takes `asset_id` and
  `content`; `import_from_url` takes `url` and an optional `folder_id`.
  `update_object` changes only the fields passed, and an empty string clears a
  field (not the name). All tool inputs reject unknown fields.
- `write_doc` only replaces the content of an existing markdown or text asset
  (up to 1 MiB); it cannot create a document. It refuses a file that is a
  symlink, sits behind one, or has a second hard link, and reports it as not
  found.
- `add_file_from_path` accepts the watcher's known extensions only (no `.svg`,
  `.pdf` or other "other" kinds; `.py` only when it looks like CadQuery), up to
  100 MiB, with a single hard link, and nothing inside the app data directory
  (library or database folder, also via symlinks). Missing, unreadable,
  protected, oversized and multi-linked paths all give the same error.
- Input limits: names 255 characters, other text fields 2048, notes 256 KiB,
  tags 64 characters, colors a hex value or a name.
- With access set to `read`, calling a write tool fails as an unknown tool; each
  write handler also checks `ensure_writable()`.
- The optional `AppEvent::AiActivity` follow-up is not implemented.

Phase 4 is implemented as `src/mcp_bridge.rs`, a raw JSON-RPC relay over reqwest (rmcp's
HTTP client would pull in a second reqwest). It does not reconnect: it exits when the app
closes, the port changes, the token is regenerated or the session ends.

Changes after security review:

- F1: `service::paths::resolve_for_ingest` (watcher, reconcile, rescan) never
  creates a folder or object that shares a sibling's directory. A file directly
  in a folder's directory is not ingested; a file below an object's directory is
  attached to that object and inherits its privacy.
- F2: a repository subpath from an import URL must be plain names (no `.`, `..`,
  `:`, `\`), and the joined directory must resolve inside the downloaded repo.
- F3: AI search is ordered by name match, then name, kind and id, not by bm25
  `rank`, whose statistics include hidden rows. The app's own search is unchanged.
- F5: GitHub, GitLab and Codeberg are always reached over https; tokens are sent
  only with https requests, and the git importer refuses redirects off https.
- F6: AI `import_from_url` accepts only https links to Thingiverse, MyMiniFactory,
  GitHub, GitLab and Codeberg, checked before any network or git activity. The
  app's own import still takes generic `.git` URLs.
- F7: every `add_file_from_path` refusal that depends on the file (missing,
  protected, not a regular file, too large, extra hard links, a `.py` that is not
  CadQuery) gives one message; only path-string checks have their own.
- F8: `read_asset_text` and `get_asset_image` apply `write_doc`'s check (file at
  its recorded path, no symlink on the way, one hard link) and report anything
  else as not found.
