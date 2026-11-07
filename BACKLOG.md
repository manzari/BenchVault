# Backlog

Loose, unprioritized ideas. Not commitments — a place to park things before they get scoped.

## MCP server: follow-ups

The embedded MCP server and the "Hide from AI" flag are implemented (see README and
`docs/mcp-plan.md`). What's left:

- **stdio bridge** — a `benchvault mcp` subcommand, handled in `main.rs` before Tauri
  starts, that proxies stdio to the running app's HTTP endpoint using the port and token
  from the settings table. Needed for clients that only launch stdio servers, such as
  Claude Desktop's local config. Should exit with a clear message when the app isn't
  running. (Phase 4 of the plan.)
- **Create a new document** — `write_doc` only replaces the content of an existing
  markdown/text asset. A tool to add a new markdown note to an object is missing; today
  the assistant has to write a file to disk and use `add_file_from_path`.
- **Show what the AI changed** — an `AppEvent::AiActivity { tool, summary }` plus a toast,
  so the user sees MCP edits as they happen. Today write tools only emit
  `LibraryChanged`.
- **At-rest protection for hidden items** — hiding only filters MCP output; the library
  files and the database stay readable by any agent with filesystem access. Only
  encryption would close that.

## "Open in" handoff for more programs

We already support handing a file off to OrcaSlicer (`service/orca.rs`, command
`open_asset_in_orca`, settings key `tools.orca_path` with `$PATH`/AppImage auto-detection;
currently `.3mf` only). Generalize this so any asset kind can be opened in an appropriate
external program, with a small registry of known apps modeled on the existing Orca path
resolution.

Candidates:
- **Slicers**: PrusaSlicer, Cura, BambuStudio, SuperSlicer (STL/gcode/3mf).
- **CAD**: FreeCAD, Blender, Fusion (STEP/OBJ/CadQuery `.py`).
- **Editors**: system default / VS Code for Markdown and CadQuery scripts.
- **Generic**: "reveal in file manager" + OS "open with default app".

Investigate:
- A configurable app registry (path per program, per-OS discovery of install locations)
  instead of hardcoding the Orca path.
- Mapping `AssetKind` → list of applicable programs so the UI only offers valid targets.
- Per-OS launch (`open` on macOS, `xdg-open`/direct exec on Linux, `start` on Windows).

## allow editing vars in scad