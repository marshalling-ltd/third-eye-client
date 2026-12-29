# Building and testing

## Run from source

Every platform needs the same three things: a Rust toolchain, the system libraries the UI and device code link against, and **ffmpeg** for live video. To see the app working without a ROV you also need [`mediamtx`](https://github.com/bluenviron/mediamtx) for the [simulator](simulator.md).

The `Makefile` and CI use the Rust **nightly** toolchain, so install that. The code uses no nightly-only features, and the release installers are built with the runner's default stable toolchain, but nightly is the toolchain the tests run on. CI pins a dated nightly (`NIGHTLY` in `.github/workflows/ci.yml`) so its build cache survives between runs; bump that date about once a month.

=== "🍎 macOS"

    1. Install the Xcode command line tools: `xcode-select --install`.
    2. Install [rustup](https://rustup.rs), then the toolchain and the cargo tools:

        ```sh
        make requirements
        ```

    3. Install ffmpeg and mediamtx with [Homebrew](https://brew.sh):

        ```sh
        brew install ffmpeg mediamtx
        ```

    4. Build and run:

        ```sh
        cargo run
        ```

=== "🪟 Windows"

    These steps mirror what the Windows CI and release jobs do (native MSVC build). Run them in PowerShell.

    1. Install the **Visual Studio Build Tools** with the *Desktop development with C++* workload. Rust's MSVC target needs its linker and the Windows SDK.

        ```powershell
        winget install Microsoft.VisualStudio.2022.BuildTools
        ```

        Then open the Visual Studio Installer and tick *Desktop development with C++*.

    2. Install [rustup](https://rustup.rs) (keep the default `x86_64-pc-windows-msvc` host), then nightly:

        ```powershell
        winget install Rustlang.Rustup
        rustup toolchain install nightly
        rustup default nightly
        ```

    3. Install ffmpeg, and download `mediamtx.exe` from the [mediamtx releases](https://github.com/bluenviron/mediamtx/releases) into a folder on `PATH`:

        ```powershell
        winget install Gyan.FFmpeg
        ```

        Open a new terminal afterwards so `ffmpeg` is on `PATH`.

    4. Build and run:

        ```powershell
        cargo run
        ```

    `make` is not needed to build or run. See [Without `make`](#without-make) for the check commands.

=== "🐧 Linux"

    1. Install the system packages. On Debian and Ubuntu (the list in `scripts/linux-packages.txt`, which CI and `scripts/build_linux.sh` both read):

        ```sh
        sudo apt-get update
        sudo apt-get install -y \
          libwayland-dev libxkbcommon-dev libx11-dev libxcb1-dev \
          libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
          libfontconfig-dev libegl1-mesa-dev libgl1-mesa-dev \
          libudev-dev libdbus-1-dev pkg-config build-essential
        ```

        | Package | Needed for |
        |---|---|
        | `libwayland-dev`, `libxkbcommon-dev`, `libx11-dev`, `libxcb*-dev` | Window and input (Wayland and X11) |
        | `libfontconfig-dev` | Fonts |
        | `libegl1-mesa-dev`, `libgl1-mesa-dev` | Rendering |
        | `libudev-dev` | Serial ports (GPS) |
        | `libdbus-1-dev` | Bluetooth GPS |
        | `pkg-config`, `build-essential` | Finding and linking the above |

        Only apt is tested. On other distributions install the matching development packages; these names are the usual equivalents and have not been verified by the project:

        - **Fedora:** `sudo dnf install wayland-devel libxkbcommon-devel libX11-devel libxcb-devel fontconfig-devel mesa-libEGL-devel mesa-libGL-devel systemd-devel dbus-devel pkgconf-pkg-config gcc gcc-c++ make`
        - **Arch:** `sudo pacman -S --needed wayland libxkbcommon libx11 libxcb fontconfig mesa systemd-libs dbus pkgconf base-devel`

    2. Install [rustup](https://rustup.rs), then the toolchain and the cargo tools:

        ```sh
        make requirements
        ```

    3. Install ffmpeg from your package manager (`sudo apt-get install -y ffmpeg`) and download the `mediamtx` binary from the [mediamtx releases](https://github.com/bluenviron/mediamtx/releases) into a directory on `PATH`.

    4. Build and run:

        ```sh
        cargo run
        ```

### Where the app looks for ffmpeg

The app uses the first `ffmpeg` (`ffmpeg.exe` on Windows) it finds, in this order:

1. Beside the app binary: `bin/<arch>/ffmpeg` (`arm64` or `x86_64`), then `bin/ffmpeg`, then `ffmpeg`.
2. The same three paths under the current working directory.
3. `ffmpeg` on `PATH`.

So when running from source, either install ffmpeg system-wide or put a copy at `bin/ffmpeg` in the repository root. Without ffmpeg the app still starts; only live video and video preview fail.

### Check it against the simulator

In one terminal start the fake ROV, in another the app:

```sh
cargo run --features test-tools --bin chasing-simulator
cargo run
```

Point the client at the simulator's addresses as described in [ROV simulator](simulator.md). You should see telemetry and live video.

## Everyday commands

| Command | What it does |
|---|---|
| `make requirements` | One-time setup: nightly toolchain plus `cargo-audit`, `cargo-deny`, `cargo-edit`, `cargo-llvm-cov`, `cargo-machete`, `cargo-nextest`, `typos-cli` and `openapi-generator-cli` (npm; `make open-api` also needs Java) |
| `make code` | Update deps, machete, audit, deny, typos, fmt, fix, clippy (pedantic), doc tests |
| `make check` | `code` + full `nextest` run + `docs` |
| `make docs` | Strict MkDocs build, the same one CI runs (needs `uv`) |
| `make test` / `make nextest` | Run the test suite (see [Testing](building.md#testing)) |
| `make coverage` | Write `lcov.info` |
| `make open-api` | Regenerate the backend API client in `generated/` |
| `make bump-patch` | Bump the patch version in `Cargo.toml` |

!!! warning
    `make code` and `make check` change the working tree: they update and upgrade dependencies and apply `cargo fix` and `clippy --fix`.

### Without `make`

The `Makefile` assumes a Unix shell. On Windows, either run `make` from Git Bash or WSL, or run the same checks CI runs directly. With nightly as the default toolchain:

```powershell
cargo install cargo-nextest --locked   # once
cargo fmt --check
cargo clippy --all-targets --all-features -- -W clippy::pedantic -D warnings
cargo test --doc
cargo nextest run
```

These are the commands in [`ci.yml`](https://github.com/marshalling-ltd/third-eye-client/blob/master/.github/workflows/ci.yml); they work on every platform and do not modify dependencies.

## Build targets

The local scripts produce a package for testing. Each bundles ffmpeg if it finds one (`FFMPEG_SOURCE=/path/to/ffmpeg`, then `bin/ffmpeg` in the repository, then `PATH`), and takes `BUILD_PROFILE=debug` for a debug build.

| Platform | How | Output |
|---|---|---|
| 🍎 macOS | `scripts/build_macos_app.sh` | Universal (arm64 + x86_64) `.app` bundle, ad-hoc code signed |
| 🪟 Windows | Native: `cargo build --release --bin third-eye-client` | `target\release\third-eye-client.exe` |
| 🪟 Windows (from macOS) | `scripts/build_windows.sh`, cross-compiled with MinGW | Zip package |
| 🐧 Linux | `scripts/build_linux.sh` (must run on Linux, apt-based) | AppImage |

### Release installers

Official installers (DMG, NSIS installer, AppImage) are built by the [`Release` workflow](https://github.com/marshalling-ltd/third-eye-client/blob/master/.github/workflows/release.yml), which also bundles ffmpeg. They differ from the local script output:

| Platform | Local script | Release | To produce the release form locally |
|---|---|---|---|
| macOS | `.app` with one ffmpeg | DMG; each architecture gets its own self-contained ffmpeg + dylibs directory, the x86_64 one taken from the DMG in the `ffmpeg-macos-intel` release because Homebrew no longer publishes Intel packages | Wrap the `.app` with `hdiutil create -volname "Third Eye" -srcfolder <dir with the .app> -ov -format UDZO out.dmg`. The bundled ffmpeg then runs on your architecture only |
| Windows | Zip (MinGW) or bare `.exe` (MSVC) | NSIS installer from the MSVC build | See below |
| Linux | AppImage with your system ffmpeg | AppImage with a static ffmpeg build | Pass `FFMPEG_SOURCE` pointing at a static ffmpeg |

To build the Windows installer locally, on Windows:

```powershell
cargo build --release --bin third-eye-client
New-Item -ItemType Directory -Force -Path package\bin | Out-Null
Copy-Item target\release\third-eye-client.exe package\third-eye-client.exe
Copy-Item (Get-Command ffmpeg).Source package\bin\ffmpeg.exe
winget install NSIS.NSIS   # once; then add its folder to PATH
makensis /DPKG_DIR="$((Resolve-Path package).Path)" /DOUT_FILE="$PWD\Third.Eye.Client.windows-x64-setup.exe" installer\windows.nsi
```

## Testing

| Use case | Command | Why |
|---|---|---|
| **Local iteration** | `cargo test` | Runs the whole suite in one process, so the ~2–4 s per-process loader overhead of this large, statically-linked binary is paid once instead of once per test |
| **CI / pre-push gate** | `make nextest` | Isolates each test in its own process — slower, but authoritative |
| **Coverage** | `make coverage` | Writes `lcov.info` |
| **HTML coverage** | `make test-cov` / `make nextest-cov` | Opens an HTML report |
