# cleaver-core

Rust background recorder: Windows DXGI/WGC screen capture + WASAPI audio -> FFmpeg DASH/fMP4 rolling buffer -> Turso metadata, controlled over named-pipe IPC. Capture and audio are Windows-only; non-Windows targets compile but hit `todo!()` at runtime.

## Commands

- `cargo check --all-targets` / `cargo test --all-targets` — no CI, linter, or task runner in this repo. `cargo fmt` uses `rustfmt.toml` (only `newline_style = "Auto"`).
- `cargo run -- --daemon` — normal mode: starts `SessionMan` + IPC server idle. Recording starts only via the `record_start` IPC operation.
- `cargo run -- <name>` — legacy one-shot recording mode. `--duration/--fps/--monitor/--encoder/--output` are parsed but ignored; behavior comes from `settings.json`.
- `cargo run --bin cleaver-audio-test -- --seconds 3` — WASAPI capture to WAV. Also `--list-applications` and `--process-name <name>`.
- Run one test: `cargo test --all-targets <filter>`. Tests are compiled into three targets (lib, `cleaver-core` bin, `cleaver-audio-test` bin), so shared module tests run multiple times.
- All 86 tests passed on 2026-11-14; there is no known failing suite. (`temp/DOCKET.md` still claims a `FragStore` eviction failure — that is stale.)

## External dependencies

- **FFmpeg must be on `PATH`**; no binary is bundled. Used for DASH muxing (`-f dash`), clip remux (`-c copy`), and clip trim (re-encodes libx264/aac). Tests only assert the constructed argv, so they do not need FFmpeg.
- Thumbnails are produced with the `image` crate (WebP), not FFmpeg.

## Architecture

- Two Cargo targets share the same `src/*.rs` module files: `src/lib.rs` is a capture-only façade (no `db`/`ipc`/`session`/`models`) consumed by `../cleaver-native` via a path dependency; `src/main.rs` is the full daemon. Adding a module used only by the daemon means declaring it in `main.rs` only.
- `main.rs` -> `SessionMan` (`src/session.rs`, owns the `CoreCommand` loop, DB, settings, active `Recorder`) -> `Recorder` (`src/recorder.rs`, owns capture, FFmpeg, both `FragStore`s, manifest, playback state). IPC dispatch maps wire operations to `CoreCommand`.
- Media layout: `init-0.mp4` (video), `init-1.mp4` (audio), `chunk-0-NNNN.m4s` / `chunk-1-NNNN.m4s`, `thumbnail-NNNN.webp`. FFmpeg writes `manifest.mpd`; the core writes `retained.mpd` from the retained fragments.
- Audio reaches FFmpeg through a Windows named pipe `\\.\pipe\cleaver-audio-<uuid>`; video goes to FFmpeg stdin as raw BGRA. Expects 48 kHz stereo float PCM.
- Rolling buffer: `FragStore` evicts by `max_frags = record_duration / 2s` and pins fragments during export. Clip export is segment-aligned and remuxed with `-c copy`; non-aligned ranges trigger a re-encoding trim pass.
- Segment/thumbnail lookup parses the numeric `id`; `id == 0` resolves to `None`.

## IPC

- Windows `\\.\pipe\cleaver-core`; Unix `$TMPDIR/cleaver-core.sock` (mode `0600`). One request/response per connection, 64 pipe instances.
- Wire format: `u32` little-endian length prefix + JSON request; response is a length-prefixed JSON `ResponseHeader` followed by the raw body. Limits: 1 MiB JSON frame, 64 MiB response body.
- `IpcOperation` is `snake_case` in `src/ipc/protocol.rs`. `../cleaver-client/src-tauri/src/core_client/mod.rs` duplicates this enum and framing — update both when changing the protocol.

## Storage and paths (Windows, via `dirs`)

- Settings: `%APPDATA%\cleaver\settings.json` (missing fields default; `framerate` must be 30 or 60).
- Database: `%APPDATA%\cleaver\cleaver.db` (Turso). Media and settings stay outside the DB.
- Fragments: `%LOCALAPPDATA%\cleaver-data\<recording-id>\`; clip previews: `%LOCALAPPDATA%\cleaver-data\clip-thumbnails\<clip-id>\`; clips: `%USERPROFILE%\Videos\cleaver`.
- Error log: `%APPDATA%\cleaver\cleaver-errors.log` (also the panic hook target; entries include UTC timestamps). Set `DEBUG_MODE=1|true|yes|on` to additionally write diagnostics to `cleaver-info.log` in the same directory; without it the info log stays empty.
- Migrations are hardcoded batches (`INITIAL_SCHEMA`, `CLIP_SCHEMA`) in `src/db.rs`, applied idempotently via `CREATE ... IF NOT EXISTS` + `INSERT OR IGNORE schema_migrations`. Append a new batch; there is no migration framework.

## Fixtures and scratch

- `test/frags/*.m4s` and `test/mpds/*.mpd` are unit-test fixtures; manifest tests `include_str!` the MPDs and fragment tests read the chunks via relative `./test/...` paths. Keep them, and run tests from the crate root.
- `temp/` is gitignored scratch: `DOCKET.md` (implementation work log), `DEFINE.md`/`PLAN.md`/`MISC.md`, `temp/archive/` (old code), `temp/scratch/` (media). Untracked and not authoritative; `DOCKET.md` in particular lags the code.

## Version control

- Plain git. Commit titles use `<type>: <summary>`, where type is `feat`, `fix`, `chore`, `docs`, or `refactor`. Keep the summary lowercase, imperative, and under ~72 characters. `wip:` is for local branches only; squash or reword those commits before they reach `main`.
- LF line endings (`.editorconfig`, `.gitattributes`); avoid bulk line-ending conversion.
- Toolchain: `nightly-2026-08-05` (pinned in `rust-toolchain.toml`), edition 2024. `turso_core` 0.8.1 doesn't compile on stable, so keep the nightly pin.
