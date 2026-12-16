# docs/ —— 正式文档目录

**何时读我**:要写或改 `docs/` 下任何文档前;要找某主题的正式说明时。

本目录是**用户面与贡献者面的正式文档**(区别于各目录的 AGENTS.md
—— 那是给 agent 的操作契约,这里是给人读的系统说明)。入口索引在根
[README.md](../README.md) 的文档表;架构总览见
[architecture/architecture.md](architecture/architecture.md)。

## 正式文档 vs Agent 治理参考

- **五组两级用户面双语文档**（下表 5×3 主题 × 2 语言）：面向用户与贡献者，必须严格双语同步（`.md` + `.en.md`）。
- **Agent 治理与横向子系统参考**（[code-standards.md](code-standards.md)、[subsystems/README.md](subsystems/README.md)）：面向开发与审查 Agent 的长期验收纪律及跨 crate 子系统契约，沿用项目 `AGENTS.md` 中文单语约定，**不列入**用户面 5×3 双语目录；仍受 [check_stale_doc_phrases.py](../scripts/checks/check_stale_doc_phrases.py) 扫描约束。

## 主题 × 语言对照(15 主题 × 2 语言)

| 分组目录 | 主题 | 中文 | 英文 |
|---|---|---|---|
| `architecture/` | 架构总览 | [architecture.md](architecture/architecture.md) | [architecture.en.md](architecture/architecture.en.md) |
| `architecture/` | 功能清单与形态判断 | [features.md](architecture/features.md) | [features.en.md](architecture/features.en.md) |
| `architecture/` | Plan mode | [plan-mode.md](architecture/plan-mode.md) | [plan-mode.en.md](architecture/plan-mode.en.md) |
| `guides/` | 配置与环境变量 | [configuration.md](guides/configuration.md) | [configuration.en.md](guides/configuration.en.md) |
| `guides/` | CLI | [cli.md](guides/cli.md) | [cli.en.md](guides/cli.en.md) |
| `guides/` | SDK（Python / TS / PyO3） | [sdk.md](guides/sdk.md) | [sdk.en.md](guides/sdk.en.md) |
| `plugins/` | 插件系统总览 | [overview.md](plugins/overview.md) | [overview.en.md](plugins/overview.en.md) |
| `plugins/` | 插件开发指南（含 WASM/WIT 契约规范） | [dev-guide.md](plugins/dev-guide.md) | [dev-guide.en.md](plugins/dev-guide.en.md) |
| `plugins/` | 插件市场 | [marketplace.md](plugins/marketplace.md) | [marketplace.en.md](plugins/marketplace.en.md) |
| `specs/` | 工具与 hooks 协议 | [tools-and-hooks.md](specs/tools-and-hooks.md) | [tools-and-hooks.en.md](specs/tools-and-hooks.en.md) |
| `specs/` | 脱敏、PII 与防护 | [sanitize.md](specs/sanitize.md) | [sanitize.en.md](specs/sanitize.en.md) |
| `specs/` | 提示词方案 | [prompts.md](specs/prompts.md) | [prompts.en.md](specs/prompts.en.md) |
| `development/` | 开发流程 | [development.md](development/development.md) | [development.en.md](development/development.en.md) |
| `development/` | 发布 | [release.md](development/release.md) | [release.en.md](development/release.en.md) |
| `development/` | 评测基线 | [eval-baseline.md](development/eval-baseline.md) | [eval-baseline.en.md](development/eval-baseline.en.md) |

## 约定与硬约束

- **双语同步**:每个主题必须同时维护 `.md` 与 `.en.md` 两份;改其一必须
  同步另一份,且**英文文档互链必须指向 `.en.md`**(有英文版时不得指向
  中文 `.md`),也不得在英文锚点中使用中文标题片段。
- **链接用相对路径**(`architecture.md` / `../guides/cli.md` / `../../README.md`),
  不用仓库根绝对路径 —— 文档会被渲染到仓库外页面。
- **五组两级子目录结构**:本目录按受众与职能分为 `architecture/`、
  `guides/`、`plugins/`、`specs/`、`development/` 五个子目录（各 3 个主题）,
  `docs/AGENTS.md` 留在根目录作总导航。增删移动文件时须同步根 README
  索引表、既有互链与仓库源码注释。
- **门禁**:[check_stale_doc_phrases.py](../scripts/checks/check_stale_doc_phrases.py)
  递归扫描 `docs/**/*.md` 的过期措辞;
  [check_brand_names.py](../scripts/checks/check_brand_names.py)(手动工具,非门禁)对
  `docs/specs/prompts.md` / `docs/specs/prompts.en.md` 有**路径限定**的品牌名豁免
  (上游数据集格式标识符)—— 若移动或改名这两个文件必须同步脚本中的
  `EXEMPT_SCOPED_PATTERNS`,否则手动扫描会误报。
- **文档门禁的 CI 落点**:上述检查与插件表 SSOT(`sync_plugin_tables.py
  --check`,含 `docs/plugins/overview(.en).md` 锚点块)、SDK README 的 Op 全集
  (`release_sdk.sh check_docs`)、COVERAGE.md 计数一并常驻在
  `.github/workflows/docs-gate.yml`(每次 push/PR 都跑);ci / release 等
  workflow 对 docs-only 变更(仅 `**.md` 与 `docs/**`)有 `paths-ignore`
  不触发 —— 文档漂移由 docs-gate 独立拦截。`docs/plugins/overview(.en).md` 的
  锚点块是**脚本生成的**,手改会被 `--check` 拦截,改内容要动
  `plugins/catalog.toml` 后重跑脚本。
- 行号会漂移:引用代码位置时优先写「文件 + 符号名」,少写「文件:行号」。

## 禁止事项

- 不在文档里写真实密钥或凭据(门禁与常识双重约束)。
- 不为尚未实现的特性写文档;新特性文档随代码同 PR 落地。
- 不把 AGENTS.md 的操作契约复制进来 —— 两套体系各管各的,交叉用链接。

## 深入阅读

- [../AGENTS.md](../AGENTS.md) —— 根篇(体系导航与开发流程检查表)
- [architecture/architecture.md](architecture/architecture.md) —— 六层 workspace 与核心数据流
- [architecture/features.md](architecture/features.md) —— 能力清单 + 形态判断(主循环 vs 插件)决策矩阵
