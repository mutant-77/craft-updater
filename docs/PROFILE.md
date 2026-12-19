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
| `install.preserve` | string[] | No | `[]` | Top-level file or folder names in the installation folder to keep during updates and restores. |
| `install.exclude_from_package` | string[] | No | `[]` | Relative paths inside the extracted package to remove before copying into the installation folder. |
| `install.verify_unchanged` | string[] | No | `[]` | Relative paths in the installation folder backed up before install and restored if altered or removed. |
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
