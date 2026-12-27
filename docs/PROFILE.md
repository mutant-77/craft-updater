# Profile schema v1

Optional reference: the form writes this file for you. Read on only if you want to edit or create profiles by hand. Profiles contain no machine-specific paths.

Example profile for a generic app:

```json
{
  "schema": 1,
  "id": "acme-notes",
  "name": "Acme Notes",
  "source": {
    "repo": "acme/notes",
    "asset": "acme-notes-{version}-win-x64.zip",
    "tag_prefix": "v",
    "prerelease": false
  },
  "install": {
    "preserve": ["data", "settings.toml"],
    "exclude_from_package": ["data"],
    "verify_unchanged": ["data/settings.json"]
  },
  "version": {
    "source": "exe",
    "exe": "acme-notes.exe"
  },
  "processes": ["acme-notes.exe"],
  "backups": {
    "keep": 5
  }
}
```

## Fields

| Field | Type | Required | Default | Meaning |
|---|---|---|---|---|
| `schema` | integer (`u32`) | Yes | — | Profile schema version; must be `1`. |
| `id` | string | Yes | — | App identifier (`apps/<id>` folder and snapshot prefix). Allowed characters: `a-z`, `0-9`, `-`, `_`. |
| `name` | string | Yes | — | Display name shown in the UI (non-empty). |
| `source.repo` | string | Yes | — | GitHub repository in `owner/name` format. |
| `source.asset` | string | Yes | — | Release asset filename, ending with `.zip` or `.exe`. Use `{version}` where the version appears; without it, the name must be identical in every release. |
| `source.tag_prefix` | string | No | `""` | Prefix stripped from the GitHub tag before substituting `{version}` and parsing the version (e.g. `"v"`, `"jq-"`). |
| `source.prerelease` | boolean | No | `false` | When `true`, queries `/releases?per_page=20` and picks the first non-draft release instead of `/releases/latest`. |
| `install.preserve` | string[] | No | `[]` | Top-level file or folder names in the installation folder to keep during updates and restores. Not included in backups. Not used for cleanup when `install.method` is `"installer"`. |
| `install.exclude_from_package` | string[] | No | `[]` | Relative paths inside the extracted package to remove before copying into the installation folder. Ignored for `"installer"`. |
| `install.verify_unchanged` | string[] | No | `[]` | Relative paths in the installation folder backed up before install and restored if altered or removed. Only for `"portable"`. |
| `install.method` | string | No | `"portable"` | `"portable"` extracts or copies the package into the folder; `"installer"` runs the downloaded `.exe` installer in place. |
| `install.installer.mode` | string | No | `"interactive"` | For `"installer"`: `"interactive"` shows the installer window; `"silent"` runs it hidden with `args` and a timeout. |
| `install.installer.args` | string | Conditional | `""` | For `"installer"`: command line passed to the installer in silent mode. `{folder}` is replaced with the installation folder. Required and non-empty when `mode` is `"silent"`. |
| `install.installer.timeout_secs` | integer (`u64`) | No | `900` | For `"installer"`: seconds to wait for a silent installer; must be between `1` and `86400`. |
| `version.source` | string | No | `"tag"` | `"tag"` (reads `installed_tag` from `state.json`) or `"exe"` (reads Windows PE `ProductVersion` from `version.exe`). |
| `version.exe` | string \| null | Conditional | `null` | Relative path to the app executable. Required if `version.source` is `"exe"` or `source.asset` ends with `.exe`. |
| `processes` | string[] | No | `[]` | Executable names to check and optionally close before updating or restoring. Empty (`[]`) matches any process running from inside the installation folder. |
| `backups.keep` | integer (`u32`) | No | `5` | Maximum number of unpinned backups retained in `.craft-updater-backups/` (minimum `1`). |

## Validation rules

- `schema` must be `1`.
- `id` must be non-empty and contain only `a-z`, `0-9`, `-`, and `_`.
- `source.repo` must be in `owner/name` format.
- `source.asset` must end with `.zip` or `.exe` (case-insensitive).
- A `.exe` asset requires `version.exe`; `version.source: "exe"` also requires `version.exe`.
- `install.preserve` and `processes` entries must be single names (no `/`, `\`, `.`, or `..`).
- `install.exclude_from_package`, `install.verify_unchanged`, and `version.exe` must be valid relative paths (no drive letters, leading `/` or `\`, `.`, or `..`).
- `backups.keep` must be at least `1`.
- `install.method: "installer"` requires `source.asset` to end with `.exe` and `version.exe` to be set.
- `install.installer.mode: "silent"` requires non-empty `install.installer.args`.
- `install.installer.timeout_secs` must be between `1` and `86400`.

## Installer example

```json
{
  "schema": 1,
  "id": "acme-notes",
  "name": "Acme Notes",
  "source": {
    "repo": "acme/notes",
    "asset": "acme-notes-{version}-installer.exe",
    "tag_prefix": "v"
  },
  "install": {
    "method": "installer",
    "installer": {
      "mode": "silent",
      "args": "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\"{folder}\"",
      "timeout_secs": 900
    },
    "preserve": ["data"]
  },
  "version": {
    "source": "exe",
    "exe": "acme-notes.exe"
  },
  "processes": ["acme-notes.exe"],
  "backups": {
    "keep": 5
  }
}
```

Exit code `0` means success; `3010` and `1641` count as success with a restart reminder. After the installer closes, craft-updater checks that `version.exe` exists and that its version is not older than the release version before saving `installed_tag`. The installer runs through the Windows shell, so a UAC prompt appears when the installer requires administrator rights.
