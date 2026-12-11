# ZhuYe Plugin Marketplace

<p align="center">  <a href="marketplace.md">中文</a> · <b>English</b>  </p>

> A marketplace is a **collection of plugins**: one JSON manifest
> listing multiple plugin entries, each entry telling users where to pull
> from. Both the publisher-side format and the user-side flow are here.
> For how to write plugins themselves see
> [`dev-guide.en.md`](dev-guide.en.md) (hands-on tutorial); for
> the install / enable perspective see [`overview.en.md`](overview.en.md).

## 1. manifest format (publisher-side)

If you are publishing a marketplace, put
`.claude-plugin/marketplace.json` (JSON, not TOML) in your repo:

```json
{
  "name": "my-tools",
  "owner": { "name": "me", "url": "https://example.com" },
  "plugins": [
    {
      "name": "formatter",
      "description": "Code formatting plugin",
      "source": { "source": "github", "repo": "me/formatter", "ref": "v1" },
      "category": "devtools",
      "tags": ["format"],
      "strict": true
    }
  ]
}
```

| Field | Required | Description |
|---|---|---|
| `name` | yes | marketplace name; must not impersonate `inline` / `builtin` |
| `owner` | yes | `PluginAuthor`, `name` required |
| `plugins` | yes | array of entries |
| `force_remove_deleted_plugins` | no (default `false`) | defined but **not consumed at runtime**; nothing auto-uninstalls today, do not rely on it |

Each entry (`PluginMarketplaceEntry`):

- `#[serde(flatten)] manifest` — schema flattens full manifest fields into
  the entry (note: `entry.manifest` overrides and `strict = false`
  inline manifests are **not yet wired during installation**; the
  resolved plugin directory must still carry its own `plugin.toml` or
  `.claude-plugin/plugin.json`);
- `source` — **required**, the marketplace's sole job: telling users
  where to pull the plugin from;
- `category` / `tags` — for searching;
- `strict` (default `true`) — manifest metadata flag (see note above on
  install-time wiring).

## 2. source types

`source` variants (`#[serde(tag = "source", rename_all = "kebab-case")]`):

| `source` value | Extra fields | Fetch method |
|---|---|---|
| `github` | `repo` (owner/name required), `ref?`, `sha?` | converted to a git shallow clone (CLI `--from github` does not forward `--ref`/`--sha`) |
| `git` | `url` (required), `ref?`, `sha?`, `path?` (subdirectory) | `git clone --depth 1` (`GitFetcher` clones repo root and currently ignores `path`) |
| `url` | `url` (required), `headers?` | HTTP GET returning marketplace.json (CLI `--from url` has no `--header` flag) |
| `file` | `path` (required) | local `.json` file |
| `directory` | `path` (required) | local directory, zero IO, only verifies the manifest exists |

## 3. User side: registering, installing, refreshing

```bash
# Register a marketplace source and fetch its manifest
zhuye plugin marketplace add my-tools --from github --repo me/zhuye-plugins
zhuye plugin marketplace add my-tools --from git    --url https://…  --ref v1
zhuye plugin marketplace add my-tools --from url    --url https://…/marketplace.json
zhuye plugin marketplace add my-tools --from file   --path ./marketplace.json
zhuye plugin marketplace add my-tools --from directory --path ./plugins

zhuye plugin marketplace ls                        # list known marketplaces
zhuye plugin marketplace refresh --name my-tools   # incremental refresh
zhuye plugin marketplace refresh                   # refresh all with auto_update = true
zhuye plugin marketplace discover --topic devtools # discover by topic (with --limit)
zhuye plugin marketplace remove my-tools           # remove (deletes cache dirs for fetched sources; preserves directory source path)
```

Flow:

1. `marketplace add` fetches and caches `.claude-plugin/marketplace.json`;
2. `zhuye plugin install <name>@<mkt>` finds the entry in the cache,
   resolves the plugin body via `DepResolver` (currently supporting
   `file` and `directory` entry sources — `github` / `git` / `url`
   plugin entries must be fetched separately first), and **installs the
   dependency closure in DFS post-order** (dependencies first, the root
   plugin last);
3. sibling dependency branches continue aggregating errors into
   `InstallReport`, while any missing or failed dependency **aborts
   installing the parent plugin** with `MissingDependency`; already
   installed dependencies are idempotent no-ops;
4. `refresh [--name]` updates incrementally (overwriting the known
   cache); without `--name` only `auto_update = true` ones refresh.

Registered marketplaces can also be declared under
`[plugins.marketplaces.<name>]` in `~/.zhuye/config.toml` (which
currently omits the `git` variant and **has no runtime consumption
point today**); actual marketplace state is maintained by the CLI
reading/writing `~/.zhuye/plugins/marketplaces.json`, and
`zhuye plugin marketplace ...` is the source of truth. See the
state-model section in [`overview.en.md`](overview.en.md) for details.

## 4. `directory` source removal behavior

When registering with `--from directory --path <dir>`, the directory is
**not copied**; `<dir>` itself is directly recorded as the manifest
location. Running `zhuye plugin marketplace remove` deletes only the
registered metadata entry (`marketplaces.json` / cache registration) and
**preserves your original `<dir>` source directory**.

## 5. Errors

See the [`overview.en.md` troubleshooting error table](overview.en.md#troubleshooting) for
`PluginError` variants related to fetching and parsing.
