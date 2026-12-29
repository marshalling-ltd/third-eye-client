# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A native desktop client (Rust edition 2024 + Slint UI) for underwater ROVs, currently the Chasing M2S. It shows live RTSP video, takes photos/video through the ROV's camera HTTP API, reads UDP telemetry, puts GPS position on an OSM map, and talks to the third-eye backend. One binary, no embedded server, everything cached offline in one SQLite file. GPL-3.0-only.

The detailed architecture (peers, ports, auth sequence, tables, file-by-file layout) is in `docs/reference/architecture.md`. Read it before any non-trivial change.

## Commands

The Makefile and CI use the **nightly** toolchain (`rustup run nightly ...`); CI pins a dated nightly via `NIGHTLY` in `.github/workflows/ci.yml`, bumped about monthly. Linux builds need the system packages listed in `scripts/linux-packages.txt` (shared by CI and `scripts/build_linux.sh`; notably `libdbus-1-dev`, `libudev-dev`). Live video needs `ffmpeg` on `PATH`.

```sh
cargo run                                   # run the app
cargo test                                  # fast local iteration: one process for the whole suite
cargo test --test storage                   # one integration test file (tests/<name>.rs)
cargo test some_test_name                   # one test by name filter
cargo nextest run                           # what CI runs: one process per test, slower but authoritative
cargo fmt --check
cargo clippy --all-targets --all-features -- -W clippy::pedantic -D warnings   # CI lint gate
cargo test --doc
make check                                  # full local gate: deps update, machete, audit, deny, typos, fmt, clippy --fix, nextest, strict mkdocs build
```

Note that `make code`/`make check` run `cargo update`/`cargo upgrade` and `clippy --fix`, so they modify the working tree.

CI (`.github/workflows/ci.yml`) runs fmt, pedantic clippy with warnings denied, doc tests, and nextest on macOS, Windows and Linux. Code must compile on all three: much of the code is `#[cfg(target_os = ...)]` gated (Bluetooth, native location, Windows ports), so check that a change touching one platform's branch doesn't break the others' signatures.

### Simulator and test tools

The `test-tools` feature enables the `simulator` module and three binaries in `src/bin/`:

```sh
cargo run --features test-tools --bin chasing-simulator     # fake ROV: UDP 8500, RTSP 8554, HTTP 8080 (needs ffmpeg + mediamtx)
cargo run --features test-tools --bin test-udp-server       # telemetry only
cargo run --release --features test-tools --bin forwarder-probe -- --url <rtsp-url> --interface <if>
```

Tests marked `#[ignore = "needs chasing-simulator running"]` (`tests/recording_e2e.rs`, `tests/simulator_media_e2e.rs`) need the simulator started first, then `cargo test --test <name> -- --ignored`. `ROV_HOST=192.168.1.88 cargo test --test rov_link_diagnostic -- --nocapture` prints interface detection without the GUI. See `docs/development/simulator.md`.

## Architecture essentials

- **Crate split.** `src/lib.rs` (crate `third_eye_client`) holds the testable modules; `src/main.rs` is a large binary that owns all UI state and wiring, and it also declares `mod map` privately (map is not in the lib). Integration tests in `tests/` can only reach lib modules.
- **Threading.** Slint is single-threaded. All UI state lives in one `ThirdEyeState` on the main thread. Anything slow (UDP, NMEA, tiles, downloads, server calls, ffmpeg pipe) runs on its own thread and reports back over `mpsc` channels, which a 16 ms Slint timer drains into UI properties. Never block the UI thread on I/O, and keep per-tick work cheap (the tick runs ~60×/s).
- **UI.** `build.rs` compiles `ui/app.slint` (style `fluent-dark`) via `slint-build`; pages are under `ui/pages/`, the top bar under `ui/shell/`. A property or callback added in `.slint` must be wired in `main.rs`.
- **Video.** ffmpeg runs as a child process pulling RTSP over TCP and emitting MJPEG on stdout; a reader thread splits JPEG frames. ffmpeg connects through the in-process `rtsp_forwarder`, which pins the socket to the ROV's network interface (`network.rs` does detection; Windows uses `IP_UNICAST_IF`). Startup probing is tuned by `RTSP_INPUT_ARGS`.
- **Storage.** `storage::AppStore` is the facade over SQLite (WAL) in the OS data dir. Migrations are embedded SQL in `src/storage/migrations/` registered in order in `src/storage/db.rs`: add a new numbered file and a new `M::up`, never edit an existing migration.
- **Backend.** Every server call goes through `storage::api::ApiSession`, which refreshes the access token from the persisted `HttpOnly` refresh cookie and retries once on 401/403. Only a rejected refresh signs the user out; transport errors must not (the app is used offshore without internet). Devices use the generated client; nearby search (`storage/search.rs`) is hand-written.
- **Generated API client.** `generated/` (crate `openapi`, imported as `third_eye_openapi`) comes from `make open-api`. Don't hand-edit it; regenerate. `scripts/patch_open_api.sh` then sets its `reqwest` version to 0.13 so types match the app's, and lets sources and satellites this client doesn't know be read as `Unknown`.
- **Bluetooth GPS.** Linux uses BlueZ RFCOMM (`bluez.rs`); macOS runs IOBluetooth in a helper subprocess (`--bluetooth-helper`, `iobt.rs`) because channels only open from a process main thread.

## Conventions

- Lint allowances for pedantic clippy are set crate-wide at the top of `src/lib.rs`; follow them rather than adding scattered `#[allow]`s.
- Commit messages: `client: what changed #issue` (e.g. `client: Bluetooth GPS pairing options Ubuntu #129`).
- Update the relevant page in `docs/` (MkDocs, strict build in CI) when user-visible behaviour changes. Preview with `uv run --with-requirements docs/requirements.txt mkdocs serve`.
- `specs/` holds Spec Kit feature specs (`.specify/` tooling); the constitution there is still an unfilled template.

## Agent skills

### Issue tracker

GitHub Issues on `marshalling-ltd/third-eye-client` (upstream; the `origin` fork has issues disabled). See `docs/agents/issue-tracker.md`.

### Triage labels

Default vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
