<div align="center">

<img src="packaging/icons/sdm-128.png" alt="SDM icon" width="72" height="72">

# SDM — Smart Download Manager

**A blazing-fast, lightweight multi-connection download manager with seamless browser integration.**

<p>
  <img alt="Written in Rust" src="https://img.shields.io/badge/Written_in-Rust-1A5FB4?style=for-the-badge&logo=rust&logoColor=white">
  <img alt="Latest release" src="https://img.shields.io/github/v/release/rohityadav-sas/sdm?style=for-the-badge&color=0284C7&logo=github&logoColor=white">
  <img alt="Platforms" src="https://img.shields.io/badge/Platform-Linux_%7C_Windows-0F315C?style=for-the-badge">
  <img alt="GPL-3.0 licensed" src="https://img.shields.io/badge/license-GPL--3.0-1F9D55?style=for-the-badge">
</p>

[Installation](#-installation) · [Usage & Updates](#-usage--updates) · [Browser Extension](#-browser-extension-setup) · [Shortcuts](#️-keyboard-shortcuts) · [Build from Source](#️-build-from-source) · [Architecture](#-architecture)

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/preview-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/preview-light.png">
  <img alt="Smart Download Manager" src="assets/preview-light.png" width="860">
</picture>

</div>

---

## 📦 Installation

### Quick Install (Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.sh | sh
```

### Quick Install (Windows PowerShell)

```powershell
irm https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.ps1 | iex
```

| Platform | Default Install Path |
| :--- | :--- |
| **Linux** | `~/.local/bin/sdm` |
| **Windows** | `%LOCALAPPDATA%\Programs\sdm\sdm.exe` |

---

## 🚀 Usage & Updates

### Direct URL Download

Pass download URLs directly from your terminal or scripts—SDM either launches or forwards the URL to your running instance:

```sh
sdm "https://example.com/largefile.iso"
```

### Atomic Self-Update

SDM updates itself in place without losing your download history or settings:

- **Terminal**:
  ```sh
  sdm --update   # or: sdm -U
  ```
- **In-App**: Open **Preferences** (<kbd>Ctrl</kbd> + <kbd>,</kbd>) → **About & Updates** → **Check for Updates** → **Update Now**.

---

## 🧩 Browser Extension Setup

1. Install [**SDM Download Capture**](https://chromewebstore.google.com/detail/lfadnbjagnoinfeampaijibgbapeddbh) from the Chrome Web Store (works on Chrome, Edge, Brave, Chromium, Vivaldi, and Opera).
2. Quick install (`sdm --install`) automatically registers SDM's native messaging host with your installed browsers. If you install a new browser later, open **SDM → Browser Extension** and click **Link Browsers** (or **Re-link Browsers**).
3. *(Developer / unpacked build)* Select `chromium/` from SDM's extension folder via `chrome://extensions` → **Load unpacked**, or build `dist/sdm-chromium.zip` with `./scripts/pack-extension.sh`.

See [PRIVACY.md](PRIVACY.md) for the extension privacy policy.

---

## ⌨️ Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| <kbd>Ctrl</kbd> + <kbd>V</kbd> | Paste URL(s) from clipboard and start downloading immediately |
| <kbd>Ctrl</kbd> + <kbd>N</kbd> | Open the **New Download** dialog |
| <kbd>Ctrl</kbd> + <kbd>,</kbd> | Open **Preferences** |
| <kbd>Ctrl</kbd> + <kbd>Q</kbd> | Pause active transfers and quit |
| **Double-click** | Open a completed file with the system default handler |

---

## 🛠️ Build from Source

### Prerequisites

- **Rust toolchain** (1.95+): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`
- **Linux system packages**:
  - **Fedora / RHEL**: `sudo dnf install gcc fontconfig-devel`
  - **Ubuntu / Debian**: `sudo apt install build-essential libfontconfig1-dev`
  - **Arch Linux**: `sudo pacman -S base-devel fontconfig`

### Compile & Install Locally

```sh
git clone https://github.com/rohityadav-sas/sdm.git
cd sdm
cargo build --release
packaging/install.sh
```

- **Uninstall**: Open **Preferences** → **About & Updates** → **Uninstall SDM** (on Windows, also available in **Settings → Apps** / **Control Panel**; RPM installs can use `dnf remove sdm`)
- **Build Fedora RPM**: `packaging/make-rpm.sh`

---

## 🏗️ Architecture

```text
sdm/
├── crates/engine    # HTTP/1.1 multi-range engine, dynamic splitting & rate limiter
├── crates/app       # `sdm` binary: Slint UI, IPC, native-messaging host, installer, updater
├── crates/testkit   # Shared test support
└── extension/       # Manifest V3 Chromium WebExtension
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for a deep dive into the segment-stealing algorithm, IPC protocol, and headless testing harness.

---

## 📄 License

Copyright © 2026 Rohit Yadav. Released under the [GNU General Public License v3.0](LICENSE).
