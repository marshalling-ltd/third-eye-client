<div align="center">

<img src="assets/logo.png" alt="third-eye-client logo" width="120">

# third-eye-client

**Cross-platform desktop client for underwater ROVs**

Built with Rust 🦀 and [Slint](https://slint.dev/) — native GUI on macOS, Windows and Linux.

[![codecov](https://codecov.io/gh/marshalling-ltd/third-eye-client/graph/badge.svg?token=W0Ys8TfmQA)](https://codecov.io/gh/marshalling-ltd/third-eye-client)
[![CI](https://github.com/marshalling-ltd/third-eye-client/actions/workflows/ci.yml/badge.svg)](https://github.com/marshalling-ltd/third-eye-client/actions/workflows/ci.yml)
[![Release](https://github.com/marshalling-ltd/third-eye-client/actions/workflows/release.yml/badge.svg)](https://github.com/marshalling-ltd/third-eye-client/actions/workflows/release.yml)
![Rust edition](https://img.shields.io/badge/rust-edition%202024-orange)
![License](https://img.shields.io/badge/license-GPL--3.0--only-blue)

</div>


**📖 Documentation: <https://marshalling-ltd.github.io/third-eye-client/>**

It shows the live camera from the ROV, lets you take photos and videos, and puts your position on a map from a GPS at the surface.

<img src="docs/assets/screenshots/app_stream_1_light.png" alt="Live ROV video with depth, temperature, heading, attitude, position and battery along the bottom">

<table>
  <tr>
    <td width="50%">
      <img src="docs/assets/screenshots/map_1_light.png" alt="Map with the surface GPS position and offline tiles">
    </td>
    <td width="50%">
      <img src="docs/assets/screenshots/devices_1_light.png" alt="Editing a device: network, video, telemetry and capture settings">
    </td>
  </tr>
  <tr>
    <td align="center">Map with your surface GPS position</td>
    <td align="center">Device settings in Profile</td>
  </tr>
</table>

Dark and light themes are both built in. A short tour of the screens is in the [docs](https://marshalling-ltd.github.io/third-eye-client/guide/app-tour/).

## 🌊 Why this exists: BioProtect

<img src="assets/bioprotect-logo.webp" alt="BioProtect logo" width="160" align="right">

third-eye-client is a helper for [BioProtect](https://bioprotect-project.eu/about/), a Horizon Europe project under the EU Mission Ocean and Waters. BioProtect develops ecosystem-based tools to speed up the protection and restoration of marine biodiversity in European seas, and looking at what is on the seabed is part of that work.

The idea behind this repository is to bring **ROVs of any make into one public project and make them work for free, all the time**. The app is open source (GPL-3.0), so anyone monitoring the sea can use it, and anyone can add support for another ROV.

It has been used in BioProtect's [Croatian associated region](https://bioprotect-project.eu/associated-regions/croatia-2/) (Lumbarda, on the island of Korčula). More on the [why](https://marshalling-ltd.github.io/third-eye-client/explanation/why-this-project/) and on [supported ROVs](https://marshalling-ltd.github.io/third-eye-client/reference/supported-rovs/) is in the docs.

### Supported ROVs

| ROV | Status |
|---|---|
| **Chasing M2S** | Supported. Tested with a real ROV on macOS; Linux and Windows are tested against the simulator only so far. |
| Other Chasing models and firmware | Expected to work, not verified. |
| Other makes | Wanted. [Open an issue](https://github.com/marshalling-ltd/third-eye-client/issues/new) with your ROV's documentation and we will support it; we build a simulator for it first. See [how](https://marshalling-ltd.github.io/third-eye-client/reference/supported-rovs/#request-support-for-your-rov). |

For development without hardware there is a [`chasing-simulator`](https://marshalling-ltd.github.io/third-eye-client/development/simulator/) that stands in for a Chasing ROV (telemetry, video, camera API). It is not a real ROV, so it cannot prove everything works on one.

| | Where to look |
|---|---|
| 🧭 **Using the app** | [Install](https://marshalling-ltd.github.io/third-eye-client/guide/install/), [connect to the ROV](https://marshalling-ltd.github.io/third-eye-client/guide/connect/), [GPS](https://marshalling-ltd.github.io/third-eye-client/guide/gps/), [troubleshooting](https://marshalling-ltd.github.io/third-eye-client/guide/troubleshooting/) |
| 🧱 **Reference** | [Supported ROVs](https://marshalling-ltd.github.io/third-eye-client/reference/supported-rovs/), [features](https://marshalling-ltd.github.io/third-eye-client/reference/features/), [architecture](https://marshalling-ltd.github.io/third-eye-client/reference/architecture/) |
| 💡 **Explanation** | [Why this project exists](https://marshalling-ltd.github.io/third-eye-client/explanation/why-this-project/), [how the app finds the ROV](https://marshalling-ltd.github.io/third-eye-client/explanation/finding-the-rov/), [how position gets onto the map](https://marshalling-ltd.github.io/third-eye-client/explanation/gps-and-position/), [working offline](https://marshalling-ltd.github.io/third-eye-client/explanation/offline-and-storage/) |
| 🛠️ **Development** | [Contributing](https://marshalling-ltd.github.io/third-eye-client/development/contributing/), [building and testing](https://marshalling-ltd.github.io/third-eye-client/development/building/), [ROV simulator](https://marshalling-ltd.github.io/third-eye-client/development/simulator/), [release process](https://marshalling-ltd.github.io/third-eye-client/development/release/) |

## 📥 Installing

Download the installer for your platform from the [Releases page](https://github.com/marshalling-ltd/third-eye-client/releases): `.dmg` (macOS), NSIS installer (Windows) or `.AppImage` (Linux).

On Debian and Ubuntu, install from the signed apt repository to get updates with `apt upgrade`:

```sh
curl -fsSL https://marshalling-ltd.github.io/third-eye-client/apt/third-eye.gpg | sudo gpg --dearmor -o /usr/share/keyrings/third-eye.gpg
echo "deb [signed-by=/usr/share/keyrings/third-eye.gpg] https://marshalling-ltd.github.io/third-eye-client/apt stable main" | sudo tee /etc/apt/sources.list.d/third-eye.list
sudo apt update && sudo apt install third-eye-client
```

## 🤝 Contributing

Contributions are welcome. In short:

1. **Fork** this repository on GitHub, clone your fork and add this repository as `upstream`:

   ```sh
   git clone git@github.com:<your-user>/third-eye-client.git
   cd third-eye-client
   git remote add upstream git@github.com:marshalling-ltd/third-eye-client.git
   ```

2. **Install the tools** and check that it works (Linux needs a few system packages, see the docs):

   ```sh
   make requirements   # one-time tool setup (Rust nightly and cargo tools)
   cargo run           # start the app
   make check          # fmt, clippy, audit, deny, typos, the full test run and the strict docs build
   ```

3. **Branch** off `upstream/master`, make a focused change with tests, run `make check`, push to your fork and **open a pull request** against `master`.

The full guide, with prerequisites, commit style, the ROV simulator for working without hardware, and the release process, is in the [Contributing](https://marshalling-ltd.github.io/third-eye-client/development/contributing/) section of the docs.

## 📝 Documentation source

The docs live in [`docs/`](docs/) and are built with [MkDocs Material](https://squidfunnel.github.io/mkdocs-material/) and published to GitHub Pages by the [`Docs` workflow](.github/workflows/docs.yml) on every push to `master` that touches them. To preview locally:

```sh
uv run --with-requirements docs/requirements.txt mkdocs serve
```

## 📄 License

Copyright (c) 2026 Marshalling d.o.o. Licensed under the [GNU General Public License v3.0 only](LICENSE) (`GPL-3.0-only`).
