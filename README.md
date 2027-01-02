<div align="center">

# Craft Updater

<img src="assets/readme/icon.png" width="140" alt="Craft Updater icon">

**Keep the portable apps you already have up to date.**<br>
No installers and no reconfiguring: point it at a folder, choose what to keep,<br>
and get new versions straight from GitHub Releases.

[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-E8573F?style=for-the-badge)](https://github.com/mutant-77/craft-updater/releases/latest)
[![How to add an app](https://img.shields.io/badge/How_to_add_an_app-2B2B30?style=for-the-badge)](#add-an-app-you-already-have)

[![Release](https://img.shields.io/github/v/release/mutant-77/craft-updater?style=flat-square&label=release&color=E8573F)](https://github.com/mutant-77/craft-updater/releases)
[![Downloads](https://img.shields.io/github/downloads/mutant-77/craft-updater/total?style=flat-square&label=downloads&color=2B2B30)](https://github.com/mutant-77/craft-updater/releases)
![Platform](https://img.shields.io/badge/platform-Windows_x64-2B2B30?style=flat-square)
![Rust + Slint](https://img.shields.io/badge/Rust_+_Slint-2B2B30?style=flat-square&logo=rust)
[![License](https://img.shields.io/badge/license-MIT-2B2B30?style=flat-square)](LICENSE)

<img src="assets/readme/update.png" width="836" alt="Craft Updater after updating an app: download, verification, backup, and install">

</div>

## Why Craft Updater

- **Starts from what you have.** Add the portables already on your disk; nothing needs reinstalling.
- **Your data stays.** You choose which files and folders survive every update.
- **Always a way back.** The current version is backed up before it is replaced, and one click rolls back.
- **Checked downloads.** Packages are verified with SHA-256 when GitHub publishes the digest.
- **One native executable.** Built in Rust, with no Electron and no browser engine.

## Getting started

1. Download `craft-updater.exe` from the [latest release](https://github.com/mutant-77/craft-updater/releases/latest).
2. Put it in its **own** folder, not inside an app's folder.
3. Open it and click `+`.

## Add an app you already have

<img align="right" src="assets/readme/add-app.png" width="430" alt="The Add app form">

1. **Choose folder…**: open the app's folder.
2. **Executable**: select the app's `.exe`.
3. **Keep when updating**: check your settings and data, not program files. If the app stores its data elsewhere, leave everything unchecked.
4. **GitHub repository**: enter `owner/name` or paste a link, click **Look up**, and pick the package.
5. Click **Got it, add**.

Adding an app does not change its files. Nothing is guessed: you choose from what is in the folder and in the latest release. To change it later, open `⋯` → **Edit**.

<br clear="right">

> [!WARNING]
> **Portable apps: everything you do not choose to keep is deleted when updating.** It remains in the backup made just before. Installer updates skip that cleanup; the installer manages its own files.

<details>
<summary><b>Apps that are a single <code>.exe</code></b></summary>
<br>

Apps such as `yt-dlp.exe`, `jq-windows-amd64.exe`, or `rufus-4.16.exe` can be added even before they are installed:

1. Choose a folder **used only by that app**. It can be empty.
2. Look up the repository and pick the `.exe` package. The form offers a stable name: `rufus-4.16.exe` is installed as `rufus.exe`.
3. Add the app and click **Install**.

If the app later creates settings next to its `.exe`, check them in `⋯` → **Edit**.

</details>

<details>
<summary><b>Apps whose release is an installer <code>.exe</code></b></summary>
<br>

For apps already installed by a downloaded `.exe` package:

1. Choose the app's existing installation folder and its main `.exe`.
2. Look up the repository and pick the installer package, then choose **Installer - run the downloaded .exe**.
3. Leave **Installer type** on **Detect automatically** (Inno Setup or NSIS) and **Silent** selected. The arguments preview shows the exact built-in command, always including the app folder. Choose **Interactive** to show the installer wizard instead; the folder is still passed when the installer supports it. **Custom arguments** are only needed for other installers and must include `{folder}`.
4. Add the app. Updates verify the package, back up the folder, run the installer, and check the installed executable's version before marking the update as done. If the installer type cannot be detected, the update stops before running the installer instead of installing to an unknown location.

Backups cover only the files inside the app folder; changes the installer makes elsewhere (registry, services, AppData, other folders) cannot be rolled back. Data listed under `preserve` is left alone and is not included in backups. `.msi` packages are not supported.

</details>

## Updates and backups

<img src="assets/readme/up-to-date.png" width="836" alt="An app that is up to date, with its data protected and a version to roll back to">

- Every update shows each step, and warns you if the app is still running.
- Backups are stored in the app's own folder, in `.craft-updater-backups`. The last 5 are kept by default.
- In **Saved backups** you can restore, pin, or delete any version. Pinned backups are never removed automatically.
- Restoring checks the backup and saves the current version first.

## Optional: reuse a setup with JSON

You never need to write JSON. Every app you add can also be exported as a small file, which lets you:

- **Set it up once, use it anywhere**: carry your apps to another PC.
- **Share it**: send a ready-made setup. It contains no paths from your computer.
- **Fine-tune it**: change options the form does not show, such as how many backups to keep.

Export with `⋯` → **Export JSON**, and load one with `+` → **Import JSON…**. All the options are in the [profile reference](docs/PROFILE.md).

## Good to know

- **Supported:** portable `.zip` packages, standalone `.exe` files, and `.exe` installers marked as Installer.
- **Not supported:** `.msi` packages, other installer formats, and `.7z` or `.rar` packages.
- **GitHub token:** optional. Without one, GitHub allows 60 requests per hour. To raise the limit, set `GITHUB_TOKEN` or create `craft-updater.toml` next to the executable, and never share that file:

  ```toml
  github_token = "your-token"
  ```

## Build from source

```powershell
cargo test
.\build-release.ps1
```

The script runs `cargo build --release` without embedding your local folder paths. The result is `target\release\craft-updater.exe`.

<details>
<summary><b>How the code is organized</b></summary>
<br>

- `src/core/`: updates, restores, GitHub, archives, and backups, with no dependency on the interface.
- `src/platform/`: Windows APIs for versions, icons, and processes.
- `src/controller.rs` and `src/form.rs`: app state and the add/edit form.
- `ui/`: the Slint interface.

App settings are stored next to the executable, in `apps/<id>/`: `profile.json` (shareable) and `state.json` (local).

</details>

## License

[MIT](LICENSE). The interface is built with [Slint](https://slint.dev), used under its royalty-free license.

<a href="https://slint.dev"><img src="https://github.com/slint-ui/slint/raw/master/logo/MadeWithSlint-logo-whitebg.png" height="60" alt="Made with Slint"></a>
