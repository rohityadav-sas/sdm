<div align="center">

<img src="packaging/icons/sdm-128.png" alt="SDM icon" width="72" height="72">

# SDM — Smart Download Manager

**A blazing-fast, lightweight multi-connection download manager with seamless browser integration.**

</div>

## 📦 Installation

Quick Install downloads the ZIP for your platform, checks its SHA-256 hash, extracts SDM and sets up desktop and browser integration. If you're upgrading from v3.0.0 or earlier, close SDM and run Quick Install once to enable future in-app updates.

### Quick Install (Linux)

On x86-64, extraction uses `unzip` or Python 3.

```sh
curl -fsSL https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.sh | sh
```

### Quick Install (Windows PowerShell)

```powershell
irm https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.ps1 | iex
```
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/preview-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/preview-light.png">
  <img alt="SDM showing active downloads, video thumbnails, completed files and the download speed graph" src="assets/preview-light.png" width="860">
</picture>

</div>

---

## 🧩 Browser Extension Setup

1. Install [**SDM Download Capture**](https://chromewebstore.google.com/detail/lfadnbjagnoinfeampaijibgbapeddbh) from the Chrome Web Store (works on Chrome, Edge, Brave, Chromium, Vivaldi, and Opera).
2. If you install a new browser later, open **SDM → Browser Extension** and click **Link Browsers** (or **Re-link Browsers**).

---

## 📄 License

Copyright © 2026 Rohit Yadav. Released under the [GNU General Public License v3.0](LICENSE).
