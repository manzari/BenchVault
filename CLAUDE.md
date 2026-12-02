# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

All commands run from the repo root. Tauri orchestrates both the Rust backend and the Vite/React frontend.

```sh
npm install                   # install JS deps (npm/pnpm/bun all fine)
npm run tauri dev             # dev: launches Vite + builds & runs the Rust app, hot reload on both sides
npm run tauri build           # production bundles (.deb / .rpm / .AppImage on Linux)
npm run dev                   # frontend-only Vite (no Tauri shell — most invoke() calls will fail)
npm run build                 # tsc -b && vite build (frontend only)
```

Rust-side (run from `src-tauri/`):

```sh
cargo check
cargo build
cargo run --bin export_bindings   # regenerate src/lib/bindings.ts from Rust types/commands
cargo test <name>                 # single test by name substring
```

The `Makefile` wraps these (`make check`, `make test NAME=…`, `make bindings`, `make clippy`; `make help` lists all). Besides unit tests in `src/`, there are Rust integration tests in `src-tauri/tests/` (shared fixtures, including the `CANARY` privacy seed, in `tests/common/`); the `mcp_*.rs` tests drive the real server over HTTP on `127.0.0.1`. There is no JS test runner or linter wired up yet. There is no CI.

`promo/` is the landing page: content for the apppage engine, a copy of which is vendored in `promo/engine` (the commit is named in `promo/Dockerfile`). Don't edit `promo/engine` by hand; engine changes belong in the apppage repo and are copied over. `make promo-up` builds and serves the page, `make promo-shots` recaptures `promo/images/` with `demo/docker/promo_shots.py`.

## Architecture

This is a **Tauri 2** desktop app: a Rust binary that hosts a webview rendering a React/Vite frontend. The two halves talk via Tauri's `invoke()` IPC and an event channel.

### The IPC contract is generated, not hand-written

`tauri-specta` walks `#[tauri::command] #[specta::specta]` functions registered in `src-tauri/src/lib.rs::build_specta_builder()` and emits TypeScript signatures to `src/lib/bindings.ts`. Generation runs automatically in debug builds inside `lib.rs::run()`, and on demand via `cargo run --bin export_bindings`. **Never hand-edit `bindings.ts`.** When you add or change a command, also add it to the `collect_commands![...]` list in `lib.rs` — otherwise it won't be exposed to the frontend and the types won't refresh.

`src/lib/api.ts` is a thin hand-written wrapper around `invoke()` that re-types each command for ergonomics; `src/lib/types.ts` re-exports types from `bindings.ts`. When you rename a command or change a parameter shape, update all three.

### Backend layering (`src-tauri/src/`)

The Rust code follows a strict `commands → service → repository → db` flow. Skipping layers (e.g. SQL inside a command) is wrong.

- `commands/` — Tauri command handlers. Thin: validate inputs, call a service, map `ServiceError` → `AppError` (`{ code, message }`). Do not put business logic here.
- `mcp/` — the embedded MCP server (`rmcp`, Streamable HTTP on `127.0.0.1:<port>/mcp`), a second front-end and a sibling of `commands/`. `server.rs` holds the read tools, `write.rs` the write tools, `dto.rs` every tool input and output, `auth.rs` the bearer-token check (Host/Origin checks are `rmcp` config in `mod.rs`). `McpController` (start/stop/status, live write toggle) sits in `AppState`; `lib.rs::run()` applies the stored settings through `commands::mcp::sync_server`. The module is free of Tauri types so `tests/mcp_*.rs` can run it. See "AI access" below for its rules.
- `mcp_bridge.rs` — `benchvault mcp` (dispatched in `main.rs` before Tauri starts): a stdio MCP server that relays JSON-RPC unchanged to the running app's HTTP endpoint, reading port and token via `service::mcp_settings` over a read-only DB connection. It serves no tools itself, so the `mcp/` rules don't apply to it.
- `service/` — orchestrates filesystem + DB work (e.g. `add_gcode` parses the file, copies it into the library, writes asset + metadata + object_assets rows, touches the parent object). Returns `ServiceResult<T>`.
- `repository/` — every SQL query lives here, one module per table family.
- `parsers/` — pure functions that turn a file on disk into a `ParsedGcode` / STL metadata struct. The gcode parser sniffs the first/last 64 KiB and dispatches to a slicer-specific module (`prusa_family` for PrusaSlicer/SuperSlicer/OrcaSlicer/BambuStudio, `cura`).
- `domain/` — serde + specta types. `ids.rs` declares newtype IDs (`FolderId`, `ObjectId`, `AssetId`, `TagId`); use them through service/repository signatures rather than raw `i64`. `kinds.rs` defines the polymorphic `EntityKind` / `AssetKind` / `ObjectAssetRole` enums. `domain/mod.rs` re-exports everything, so `use crate::domain::Foo` works.
- `library.rs` — owns the on-disk file layout, which mirrors the folder tree (`<app_data>/library/<folder dir>/…/<object dir>/<file>`, dir names stored as `dir_name`). Path segments are sanitized (ASCII alphanumerics, space, `.`, `-`, `_`); sibling collisions get an id suffix (`pick_dir_name`, `unique_filename`).
- `db.rs` — SQLx pool factory (WAL mode, foreign keys on) and `sqlx::migrate!("./migrations")` runner. Migrations run automatically on app start.
- `events.rs` — typed `AppEvent` bus emitted as `"app-event"` to the frontend. `jobs/` (file watcher, USB auto-sync), a few commands and MCP write tools (via `McpDeps::on_change`, which also pings auto-sync) emit on it.
- `AppState` (in `lib.rs`) holds `db: SqlitePool`, `library: Arc<Library>`, `autosync`, `mcp: Arc<McpController>` and the USB-sync / OpenSCAD-render locks; commands receive it via `State<'_, AppState>`.

### Schema is intentionally polymorphic

The schema is designed so future entity types (printers, filaments, print jobs, slicer profiles, costs, CAD sources, …) drop in without re-architecting. Treat this as a hard constraint, not a stylistic preference.

- **`assets`** is generic — any kind of file (STL, gcode, image, CAD, other) goes here. Per-kind structured fields live in sidecar tables keyed by `asset_id` (`gcode_metadata`, `stl_metadata`). Don't add narrow columns to `assets`.
- **`tags` + `entity_tags`** — `entity_tags(entity_kind, entity_id, tag_id)` lets any entity type be tagged.
- **`entity_links(from_kind, from_id, to_kind, to_id, relation)`** — generic graph between entities for any future relationships.
- **`search_index`** is a single FTS5 virtual table keyed by `(entity_kind, entity_id)`. New entities get indexed by adding insert/update/delete triggers in a new migration; the schema doesn't change.
- v1 entities (`folders`, `objects`, `object_assets`) are concrete tables, but they coexist with — and reference — the polymorphic primitives.

When adding a new entity type:
1. New migration file under `src-tauri/migrations/` (numbered, `NNNN_name.sql`). Never edit existing migration files — append new ones.
2. New `EntityKind` variant in `domain/kinds.rs`.
3. New `*_ai/au/ad` triggers in the migration to keep `search_index` populated.
4. New domain struct, repository module, service functions, commands. Wire commands into `collect_commands![...]` in `lib.rs`.
5. Decide its AI visibility (see below). Either add an `ai_visible_*` view in the migration plus `repository::visibility` / `service::ai` functions, or leave it out of MCP entirely. Either way, handle the new `EntityKind` in the exhaustive match in `repository::visibility::visible_kind_clause` (search), and in `tag_visible` / `visible_tags` if it can carry tags. Anything not covered there stays hidden from AI.

### AI access (MCP) and the private flag

`folders.is_private` and `objects.is_private` (migration `0012_private_flag.sql`) mark items "Hide from AI". The rule lives in SQL views, not in Rust:

- A folder is hidden if it or any ancestor is private (`ai_hidden_folders`, recursive). An object is hidden if it is private or its folder is hidden. An asset is visible only if it is attached to at least one visible object and to no hidden one; unattached assets are hidden. A tag is visible if it is on at least one visible object, folder or asset.
- `ai_visible_folders`, `ai_visible_objects`, `ai_visible_assets` are the only source for AI reads. The app's own lists and search ignore the flag.
- `service::folders::delete` sets the flag on direct children before reparenting them to root when the deleted folder is hidden, so they don't become visible. Keep that in mind for any new code that reparents.

Hard rules:

- MCP handlers call **only** `service::ai` (`service/ai.rs`, writes in `service/ai/write.rs`). Never `repository::*` or any other service module from `mcp/`. `service::ai` runs a visibility guard on every id it receives before delegating to the normal services.
- All SQL against the `ai_*` views lives in `repository/visibility.rs`; nothing outside `service::ai` uses that module.
- A hidden id must be indistinguishable from a missing one: same `ServiceError::NotFound("<kind> <id>")`, same message shape, and no side effects. Don't add a check that reports "hidden" or behaves differently for hidden rows.
- MCP output goes through the DTOs in `mcp/dto.rs`, never domain structs. DTOs must never expose `relative_path` or any absolute path, `sha256`, `metadata_json`, `dir_name`, `is_private`, `deleted_at`, or stored credentials and tokens. `service::ai` also clears `relative_path` on assets it returns.
- Tool errors go through `mcp::server::tool_error`: `NotFound`/`Validation`/`Conflict` messages pass through (they carry only kinds and ids), anything else becomes `internal error (<code>)`. Keep NotFound and Validation messages free of names and paths.
- The private flag is never readable or writable through MCP. There are no delete tools.
- Write tools are served only while `McpDeps::write_enabled` is set, and each handler calls `ensure_writable()`, then `on_change` after success.

### Frontend (`src/`)

- TanStack Router: routes are declared imperatively in `main.tsx` (`/`, `/objects/$objectId`, `/settings`).
- Mantine 7 for UI; theme set in `main.tsx`.
- Zustand stores in `src/lib/stores/` (`library`, `ui`, `usb`). `library.ts` also holds the client-side "Hide from AI" helpers (`privacyResolver`, `objectPrivacy`, `confirmMoveOutOfPrivate`), which mirror the inheritance rule over the loaded folders.
- `@react-three/fiber` + `three` for STL preview (`components/StlViewer.tsx`); STL bytes are pulled across IPC via `read_asset_bytes`.
- File-picker flows use `@tauri-apps/plugin-dialog`; the user picks a path, then commands like `add_stl(object_id, source_path)` ingest it (the Rust side copies into the managed library).

## Long-term scope

This is a 3D **project** database, not just a 3D-printing file manager