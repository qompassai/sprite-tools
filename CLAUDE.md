# CLAUDE.md — sprite-tools

Read `AGENTS.md` first: it is the primary instruction file for this
repo. Do not assume another instruction file was auto-loaded. If
anything here conflicts with `AGENTS.md`, surface the conflict instead
of silently weakening the repo rules in `AGENTS.md`.

## What this repo is (from the evidence)

sprite-tools is the pixel-art toolchain behind the light-show
pipeline: native plugins for VoidSprite (written in Rust), automation
scripts for Aseprite (Lua), and the skill docs that describe how to
develop both. Sprites are drawn or generated, assembled into a tagged
384×1152 sheet, verified against the sprite contract, then cleaned up
and varied with the plugins. Nothing here is a game engine — the game
reads the sheets and builds its atlas from its own Rust constants.
Licensed Apache-2.0.

Layout per the README: `plugins/voidsprite/` (vs-lightshow,
vs-sheet-qa, vs-defringe, vs-palette-variants, vs-character-creator —
each an independent Cargo crate building a `cdylib`), `scripts/aseprite/`
(assemble_sheet.lua, verify_sheet.lua, export_sheet_json.lua,
build_montage.lua, new_character.lua), and `skills/`.

## Claude Code notes

- Skills discovery: this repo carries skills under `skills/` —
  `aseprite-scripting` (Aseprite Lua scripting and the headless CLI,
  including the sheet pipeline) and `voidsprite-plugin-dev` (native
  VoidSprite plugin development, C-ABI exports and FFI boundary
  discipline). Read the relevant skill before plugin or script work.
  Claude Code skills, if added in its own slot, live under
  `.claude/skills/`; do not confuse the two locations.
- Memory: the evidence shows memory at `.ai/memory/current.md`
  (status and standing rules, including that code changes are pushed
  only under the Owner's explicit direction). Read it before starting
  work.
- Verification evidence in the memory file: all five plugin crates
  were verified 2026-10-11 with `cargo test` green (90 tests, 0
  failures, each crate under its pinned toolchain), and the Aseprite
  scripts parse clean (`luac -p`) but run only inside Aseprite. Use
  those as the verification routes for plugin and script changes
  respectively; do not claim a script ran headlessly outside Aseprite.
