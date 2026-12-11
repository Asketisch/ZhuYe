# 烛夜插件市场(Marketplace)

<p align="center">  <b>中文</b> · <a href="marketplace.en.md">English</a>  </p>

> marketplace 是一个**插件集合**:一个 JSON manifest 列出多个插件条目,
> 每个条目告诉用户去哪儿拉。发布侧格式与使用侧流程都在本文。
> 插件本身怎么写见 [`dev-guide.md`](dev-guide.md)(上手教程);
> 安装 / 启用视角见 [`overview.md`](overview.md)。

## 1. manifest 格式(发布者向)

如果你要发布一个 marketplace,在仓库里放
`.claude-plugin/marketplace.json`(JSON,不是 TOML):

```json
{
  "name": "my-tools",
  "owner": { "name": "me", "url": "https://example.com" },
  "plugins": [
    {
      "name": "formatter",
      "description": "代码格式化插件",
      "source": { "source": "github", "repo": "me/formatter", "ref": "v1" },
      "category": "devtools",
      "tags": ["format"],
      "strict": true
    }
  ]
}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `name` | 是 | marketplace 名,不能仿冒 `inline` / `builtin` |
| `owner` | 是 | `PluginAuthor`,`name` 必填 |
| `plugins` | 是 | entry 数组 |
| `force_remove_deleted_plugins` | 否(默认 `false`) | 已定义但**运行时尚未消费**,当前不会自动卸载插件,请勿依赖 |

每个 entry(`PluginMarketplaceEntry`):

- `#[serde(flatten)] manifest` —— schema 将完整 manifest 字段平铺进
  entry（注意：安装期目前**尚未接线** `entry.manifest` 字段覆盖与
  `strict = false` 内联 manifest，目标插件目录仍需自带 `plugin.toml`
  或 `.claude-plugin/plugin.json`）；
- `source` —— **必填**,marketplace 的唯一职责:告诉用户去哪儿拉插件;
- `category` / `tags` —— 检索用;
- `strict`(默认 `true`)—— manifest 元数据字段（安装期接线限制见上）。

## 2. source 类型

`source` 的 variant(`#[serde(tag = "source", rename_all = "kebab-case")]`):

| `source` 值 | 附加字段 | 拉取方式 |
|---|---|---|
| `github` | `repo`(owner/name 必填)、`ref?`、`sha?` | 转 git 浅克隆（CLI `--from github` 暂不透传 `--ref`/`--sha`） |
| `git` | `url`(必填)、`ref?`、`sha?`、`path?`(子目录) | `git clone --depth 1`（`GitFetcher` 克隆仓库根，当前忽略 `path`） |
| `url` | `url`(必填)、`headers?` | HTTP GET,响应体即 marketplace.json（CLI `--from url` 无 `--header` 参数） |
| `file` | `path`(必填) | 本地 `.json` 文件 |
| `directory` | `path`(必填) | 本地目录,零 IO,只验证 manifest 存在 |

## 3. 使用侧:注册、安装与刷新

```bash
# 注册 marketplace 源并拉取 manifest
zhuye plugin marketplace add my-tools --from github --repo me/zhuye-plugins
zhuye plugin marketplace add my-tools --from git    --url https://…  --ref v1
zhuye plugin marketplace add my-tools --from url    --url https://…/marketplace.json
zhuye plugin marketplace add my-tools --from file   --path ./marketplace.json
zhuye plugin marketplace add my-tools --from directory --path ./plugins

zhuye plugin marketplace ls                        # 列出已知 marketplace
zhuye plugin marketplace refresh --name my-tools   # 增量刷新
zhuye plugin marketplace refresh                   # 刷全部 auto_update = true 的
zhuye plugin marketplace discover --topic devtools # 按主题发现(可 --limit)
zhuye plugin marketplace remove my-tools           # 删除(远端缓存型删 cache 目录;directory 源保留原目录)
```

流程:

1. `marketplace add` 拉取并缓存 `.claude-plugin/marketplace.json`;
2. `zhuye plugin install <name>@<mkt>` 从缓存里找 entry,经 `DepResolver`
   解析插件路径（当前仅直接支持 `file` / `directory` 条目源，`github` /
   `git` / `url` 需先单独 fetch）,**依赖闭包按 DFS 后序安装**(依赖先、
   根插件后);
3. 其余无阻塞分支会继续收集错误进 `InstallReport`,但任一前置依赖未安装成功会返回 `MissingDependency` **中止父插件安装**(已装依赖算幂等成功);
4. `refresh [--name]` 增量更新(覆盖已知 cache);不带 `--name` 只刷
   `auto_update = true` 的。

已注册的 marketplace 也可以写进 `~/.zhuye/config.toml` 的
`[plugins.marketplaces.<名>]` —— 但该段缺少 `git` 变体且**当前无运行时消费点**,
marketplace 的实际状态由 CLI 读写 `~/.zhuye/plugins/marketplaces.json`
维护,以 `zhuye plugin marketplace ...` 为准。详见
[`overview.md`](overview.md) 的状态模型章节。

## 4. `directory` 源移除行为

`--from directory --path <dir>` 注册时**不复制**目录,仅将 `<dir>` 记为
清单路径。执行 `zhuye plugin marketplace remove` 时**只清理已登记的
marketplace 元数据,保留你的原始 `<dir>` 目录**。

## 5. 错误

拉取与解析相关的 `PluginError` 变体见
[`overview.md` 排障表格](overview.md#排障)。
