# SDK 发布指南(PyPI / npm)

<p align="center">  <b>中文</b> · <a href="release.en.md">English</a>  </p>

Python SDK 与 TS SDK 通过 `.github/workflows/release-sdks.yml` 自动发布:
**tag `v*` 驱动 + OIDC Trusted Publishing(仓库 secrets 不存任何 token)**。
CLI 二进制与 5 个独立外部二进制插件(`memory-distill` / `kms` / `shell` / `git-tools` / `computer-use`;`browser` 与 `code-search` 为本地接口/扩展 shim)的多平台独立压缩包附件(`release.yml` → GitHub Release + 统一 `SHA256SUMS.txt`；其中 CLI 与 `kms` / `shell` / `git-tools` / `computer-use` 覆盖 6 目标含 Windows ARM64，`memory-distill` 暂保留 5 目标并通过 `release-plugin-memory-distill.yml` 手动 `include_windows_arm64` 验证后并入)由同一条 tag 一并触发,各构建隔离互不依赖。
(`memory-distill` 保留 `.github/workflows/release-plugin-memory-distill.yml` 供 `plugin-memory-distill-v*` 独立发版;其余四插件共走参数化 `.github/workflows/release-plugin.yml`,支持 `plugin-<name>-v*` tag 或手动 dispatch 独立提前/热修发版。)

**四处**版本统一管理(单一版本号贯穿 Rust workspace / Python pyproject /
Python `__version__` / TS package.json),用 `scripts/release/release_sdk.sh` 维护:

```bash
./scripts/release/release_sdk.sh check        # 版本一致性 + check_docs + 本地构建双包 + 元数据检查(不发布)
./scripts/release/release_sdk.sh check_docs   # 校验协议 Op 全集在双 README 与协议类型层的收录一致性
./scripts/release/release_sdk.sh bump 0.2.0   # 四处版本同步 bump(幂等),记得提交改动
./scripts/release/release_sdk.sh tag 0.2.0    # 正式发布:创建并推送 v0.2.0(不带 v;⚠️ 触发下面两条流水线)
```

## 流水线结构

`release-sdks.yml` 共 8 个 job:

| job | 做什么 |
|---|---|
| `dispatch-guard` | 触发面守卫(只有 main / tag 可触发) |
| `gate` | 四处版本一致性校验 + 双 SDK 离线测试(mock,无网络);失败则后续 job 全不执行 |
| `binaries` | 6 平台编译 `cli` release 二进制 |
| `npm-platform` | 6 平台子包组装(binary + 动态生成 manifest) |
| `pypi` | 6 平台 wheel(maturin 自动平台 tag,内嵌二进制) |
| `pypi-sdist` | 纯源码 sdist + `twine check` |
| `pypi-publish` | 统一上传所有 wheel / sdist 到 PyPI(先按 PyPI JSON API 剔除已发布产物,重跑幂等) |
| `npm` | 主包 `zhuye` 发布(发布前动态注入 6 平台子包的 `optionalDependencies`，并在发布后执行 registry 真实安装验证) |

平台矩阵是 6 个:`darwin-arm64` / `darwin-x64` / `linux-x64` /
`linux-arm64` / `win32-x64` / `win32-arm64`。

### 全流水线平台、Runner 与产物矩阵

| 系统 + 架构 | Target Triple / SDK Slug | 主 CLI（`release.yml`） | 双 SDK（`release-sdks.yml`） | 核心/GUI 插件（`kms` / `shell` / `git-tools` / `computer-use`） | `memory-distill` 插件 | 构建 Runner 与系统基线 |
|---|---|---|---|---|---|---|
| macOS `arm64` | `aarch64-apple-darwin` / `darwin-arm64` | `.dmg` | wheel + `zhuye-darwin-arm64` | `.tar.gz` | `.tar.gz`（`--metal`） | `macos-15`（原生） |
| macOS `x86_64` | `x86_64-apple-darwin` / `darwin-x64` | `.dmg` | wheel + `zhuye-darwin-x64` | `.tar.gz` | `.tar.gz`（`--cpu-only`） | `macos-15`（交叉编译） |
| Linux `x86_64` | `x86_64-unknown-linux-gnu` / `linux-x64` | `.tar.gz` | wheel + `zhuye-linux-x64` | `.tar.gz` | `.tar.gz`（`--cpu-only --static-stdcxx`） | CLI/SDK/核心/`memory-distill` 用 `ubuntu-22.04`（glibc ≥ 2.35）；`computer-use` 用 `ubuntu-24.04`（glibc ≥ 2.39） |
| Linux `arm64` | `aarch64-unknown-linux-gnu` / `linux-arm64` | `.tar.gz` | wheel + `zhuye-linux-arm64` | `.tar.gz` | `.tar.gz`（`--cpu-only --static-stdcxx`） | `ubuntu-24.04-arm`（glibc ≥ 2.39） |
| Windows `x86_64` | `x86_64-pc-windows-msvc` / `win32-x64` | `.zip` | `win_amd64` wheel + `zhuye-win32-x64` | `.tar.gz` + `.zip` | `.tar.gz` + `.zip`（`--cpu-only`） | `windows-latest` |
| Windows `arm64` | `aarch64-pc-windows-msvc` / `win32-arm64` | `.zip` | `win_arm64` wheel + `zhuye-win32-arm64` | `.tar.gz` + `.zip` | 第二阶段暂缓（`release-plugin-memory-distill.yml` 手动 `include_windows_arm64` 验证） | `windows-11-arm` |

产出 artifact 共 5 类:`binary-<slug>` / `npm-platform-<slug>` /
`pypi-wheel-<slug>` / `pypi-sdist` / `npm-pack`。

npm 侧一共发 **7 个包**:主包 `zhuye` + 6 个平台子包
`zhuye-<os>-<arch>`(`zhuye-darwin-arm64` / `zhuye-darwin-x64` /
`zhuye-linux-x64` / `zhuye-linux-arm64` / `zhuye-win32-x64` /
`zhuye-win32-arm64`),主包通过
`optionalDependencies` 按平台锁定。**每个子包都要单独登记 Trusted
Publisher**,不能只登记主包。

## 发版演练(每晚定时 + 手动,不发布)

两条发版流水线以演练模式完整跑一遍,用的是和 tag 发版同一个工作流文件,所以
演练通过就等于打 tag 后不会卡在构建或打包上。触发方式(2026-12-14 起):

- **每晚定时**:`release` 在 UTC 19:00(北京 03:00),`release-sdks` 在 UTC 19:45
  (北京 03:45),都在 main 上运行;
- **手动 dispatch**(仅 main):Actions → 对应 workflow → Run workflow;
  `release-sdks` 保持 `dry_run = true`;
- **分支推送(含 main)不再触发演练**:此前 main 每次非文档推送都全量演练,
  实测一次推送约 190 runner 分钟,两条演练还互相抢 macOS runner(排队最长
  12 分钟)。

| workflow | 演练照跑的部分 | 只在 tag 上执行的部分 |
|---|---|---|
| `release` | 6 目标主程序分发包 + 4 个插件（`kms` / `shell` / `git-tools` / `computer-use`）6 平台插件包 + `memory-distill` 5 平台插件包 + artifacts 暂存 + `sha256sum` 校验汇总与 `gen_release_notes.py` 资产完整性检查 | Attach 到正式 GitHub Release（`softprops/action-gh-release`） |
| `release-sdks` | gate、六平台二进制、wheel / sdist、子包组装、`npm publish --dry-run`、`twine check`、发布前安装冒烟 | 三个发布步骤(PyPI 上传、npm 子包与主包发布)与 npm 发布后验证 |

- **演练不会发布**:所有发布步骤的执行条件都是 ref 为 `v*` tag,演练跑在 main
  分支上一律跳过。
- 同一 ref 上的运行一次只跑一个,不打断进行中的那次(`concurrency`);演练产物
  保留 3 天,tag 发版的保留 30 天。
- 版本已经发布过的提交(比如刚发完版的 main)演练到 `npm publish --dry-run`
  会报「cannot publish over」,流水线按幂等口径视为通过。
- **重跑幂等**:PyPI 文件名一经发布不可覆盖(同内容重传也报 `400 File
  already exists`)。发布迭代中途取消后再重跑时,`pypi-publish` 以 PyPI
  JSON API 按文件名预检,已发布的产物从上传清单剔除;全部已存在则发布
  步骤按幂等口径跳过(0.1.25 实证:被取消的 run 已把 7 个文件全部发布,
  重跑的统一发布被首个同名文件拒绝)。npm 侧同理由 `publish --dry-run` +
  `npm view` 回退保证幂等。
- 两条演练的 `cli` release 编译共用同一份 Actions 缓存(`shared-key:
  release-cli`),`release-sdks` 因此排在 `release` 之后调度;插件腿不挂缓存,
  把 10 GB 的仓库级缓存额度留给 CI。

**打 tag 前先手动触发这两条演练并确认全绿**(两条并行约 20–30 分钟)。隔夜的
定时演练验证的是当时 main 上的提交,不是待发布的那个 —— v0.1.19 的 DMG 打包
失败就是只在 tag 发版时才暴露的那类问题。

## 发版前 Dry-Run 演练检查

在配置 PyPI Pending Publisher / npm Trusted Publisher 或推送 `v*` tag 前，可先零副作用验证完整打包流水线：

1. 本地跑 `./scripts/release/release_sdk.sh check_docs` 与 `./scripts/release/release_sdk.sh check`，确认协议文档与双包构建检查通过；
2. 推送后在 GitHub **Actions → release-sdks → Run workflow** 手动触发，保持 `dry_run = true`；
3. 下载 `pypi-wheel-<slug>`、`pypi-sdist`、`npm-pack`、`npm-platform-<slug>` 核对内容与元数据，确认无误后再推真实 `v*` tag。

## 正式发布清单(包名已定为 `zhuye`)

### 第 0 步:包名

PyPI / npm 同名 **`zhuye`**(两平台均已确认未被占用)。发布名与 Python
导入名(`import zhuye`)、npm 导入名(`import { ZhuyeAgent } from 'zhuye'`)
一致。

### 第 1 步:PyPI 侧配置(Pending Publisher)

1. 注册 [pypi.org](https://pypi.org) 账号;
2. 账号设置 → Publishing → 添加 **Pending Publisher**(项目尚未存在也可预登记,
   首次发布即自动建项目),五元组必须与 workflow 精确一致:
   - PyPI project name:`zhuye`
   - Owner:`Asketisch` / Repository:`ZhuYe`
   - Workflow filename:`release-sdks.yml`
   - Environment:`pypi`

### 第 2 步:npm 侧配置(Trusted Publisher)

npm 的 Trusted Publisher 登记在**包详情页**的设置里,要求包已存在,因此
首版需先手动发一次(此后全部走 CI):

```bash
cd sdks/typescript && npm whoami   # npm ≥ 11.5.1,先 npm login
npm publish                        # 首版手动发布
```

然后在 npmjs.com 包设置页 → Trusted Publisher 登记(保存后 **2 天内必须完成
一次成功发布**,否则配置过期需重建):Owner `Asketisch` / Repository
`ZhuYe` / Workflow `release-sdks.yml` / Environment `npm`。
**6 个平台子包 `zhuye-<os>-<arch>` 各自都要登记一遍**（新增 `zhuye-win32-arm64` 亦需独立登记）。

### 第 3 步:两段式严谨发布（推荐：`同 SHA 演练全绿后再打 tag`）

日常开发无需额外重编译；正式发版采用两段式流程，确保演练过哪个 Commit SHA 就原封不动发布哪个 SHA：

```bash
# 阶段一：本地发布终检 + 四处版本 bump + 刷新 Cargo.lock + 推 main + 触发远端 6 平台演练（不打 tag）
./scripts/release/create_tag.sh --prepare X.Y.Z --dispatch

# 随时查看当前 HEAD 在远端 4 条工作流的绿灯状态（CI / docs-gate / release / release-sdks）
./scripts/release/create_tag.sh --status X.Y.Z

# 阶段二：确认 4 条工作流全绿后，对当前 HEAD 原地打 tag 并推送正式发布
./scripts/release/create_tag.sh --tag X.Y.Z
```

- 如本轮包含核心运行时/协议大改，阶段一可追加 `--full` 执行真二进制 `functional` 与 `e2e-gateway` 本地全量终检；
- 仓库可通过 `./scripts/release/git_pre_push_tag_gate.sh --install` 安装 `pre-push` 钩子：平时推分支零阻塞，仅当推送 `v*` / `plugin-*` tag 时自动校验本地静态门禁与远端演练全绿；
- `./scripts/release/release_sdk.sh tag X.Y.Z` 亦已接入同一校验门禁（应急绕过可传 `--skip-remote-check`）。

推 tag 后在 Actions 页观察 `release`(CLI → GitHub Release)与
`release-sdks`(SDK → PyPI / npm)两个 workflow。任一 registry 发布失败,
修复后单独重跑 `release-sdks` 的对应 job 即可(tag 不必重打)。

## 改名 checklist

包名已定为 `zhuye`,本节仅供将来改名时参考。包名/仓库名变更时,需要
同步的位置(流水线与脚本不写死包名,无需改动):

| 位置 | 文件 / 操作 |
|---|---|
| PyPI 包名 | `sdks/python/pyproject.toml` 的 `[project] name` |
| npm 主包名 | `sdks/typescript/package.json` 的 `name` |
| npm 平台子包名 | 流水线 `npm-platform` job 的 `zhuye-${slug}` 生成逻辑 + 主包 `optionalDependencies` |
| 仓库地址(三处) | 根 `Cargo.toml` `[workspace.package] repository`、`pyproject.toml` `[project.urls]`、`package.json` `repository`/`homepage`/`bugs` |
| Python 包导入名(如涉及) | `sdks/python/zhuye/` 目录名 + `pyproject.toml` `[tool.setuptools]` include |
| 本文档 | 上述第 1/2 步登记用的名字 |
| 平台侧 | PyPI Pending Publisher / npm Trusted Publisher 按新名重新登记 |

注意:名字一旦在正式 PyPI / npm 发布即**占用**,改名等于放弃旧名
(npm 新版 72 小时内可 unpublish 释放,PyPI 不可)。

## 流水线自带的安装冒烟

`release-sdks.yml` 在构建检查之外内置两层安装验证,捕获「构建过但装不上 /
缺文件 / 入口导入失败」类问题:

- **发布前(dry-run 也跑)**:Python 对本地 wheel 做干净 venv 安装,断言
  `import zhuye` + **内嵌二进制能解析出来并执行 `--version`**;
  npm 对 pack 出的真实 tgz 在干净目录安装,断言 ESM `import('zhuye')` 导出
  `ZhuyeAgent`,并在平台子包已可解析时进一步执行内嵌二进制的 `--version`
  (dry-run 下平台子包尚未发布,该子断言被跳过,由发布后验证把关);
- **发布后(仅 npm job)**：从 npm registry 真实安装 `zhuye@<tag 版本>`（含 CDN 重试；`pypi-publish` 在上传前已执行 `twine check` 与产物数量核对，目前未单独配置 PyPI 发布后 registry 拉取安装 job）。失败时可在 Actions 页单独重跑对应 job,tag 不必重打。

## 插件 Release 下载矩阵与目录维护

随着独立预编译插件增加，主版本 GitHub Release 会在 `body_path` 置顶输出结构化的**CLI 与插件多平台下载矩阵**（由 `scripts/release/gen_release_notes.py` 扫描实际构建产物并结合 [`plugins/catalog.toml`](../../plugins/catalog.toml) 生成，置于自动 PR 变更列表上方），单插件发布流水线亦复用同一脚本生成单插件多平台下载表：

1. **防 `latest` 劫持保护**：独立插件发布（`release-plugin.yml`、`release-plugin-memory-distill.yml`）显式设置 `make_latest: 'false'`，仅主版本 `v*` Release 保留 `make_latest: 'true'`，确保 `releases/latest` 始终指向主版本。
2. **新增或升级独立插件版本（3 步同步）**：
   - 更新 `plugins/<dir>/plugin.toml` 的 `version`（及首次接入时在 `plugins/catalog.toml` 登记条目）；
   - 若为单独推送 `plugin-<name>-vX.Y.Z` 热修且领先于下一次主 `v*` 发布，临时将该插件在 `plugins/catalog.toml` 的 `release_tag` 设为 `"plugin-<name>-vX.Y.Z"`，避免 README 的 `releases/latest/download/...` 出现 404；下一次推主 `v*` tag 前务必重置为 `"latest"`（`scripts/release/create_tag.sh` 与 `scripts/release/release_sdk.sh tag` 均会通过 `--require-latest` 校验并拦截未归位项）；
   - 运行 `python3 scripts/release/sync_plugin_tables.py` 刷新双语 README / 插件目录表格并提交（CI `docs-gate` 会执行 `--check` 校验）。
