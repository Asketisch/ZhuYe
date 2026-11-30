# wit/ — 烛夜 WASM 插件契约(社区接口权威定义)

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

`plugin.wit` 定义了宿主与 WASM 插件组件之间的语言无关接口。任何能产出
**组件模型 .wasm** 的工具链都可实现:

| 语言 | 工具链 | 成熟度 |
|---|---|---|
| Rust | wit-bindgen(`wasm32-wasip2` target) | 生产可用(仓库已验证) |
| TypeScript / JS | jco(componentize-js) | 接口兼容,未经本仓库验证 |
| Python | componentize-py | 接口兼容,未经本仓库验证 |
| Go | tinygo + wasm-tools | 接口兼容,未经本仓库验证 |

ABI 刻意选 **JSON 字符串进出**(而非细粒度 WIT record):动态语言作者
无需生成强类型绑定即可参与;schema 由 `plugin.wit` 注释与
`docs/plugins.md` 定义。

## 版本策略

- 包名 `zhuye:plugin`,语义化版本。**`@0.x` 期间允许 additive 演进**
  (新增 world / 新增可选导出);**破坏性变更升主版本**并保持旧世界
  文件共存(当前为根目录 `@0.1.0` 与 [v0.2.0/plugin.wit](v0.2.0/plugin.wit) `@0.2.0` 并存)。
- 宿主按包名 + 版本自适应实例化组件:
  - `zhuye:plugin@0.2.0`:链接 `host-context` 受控能力(`get-config` 读取合并后配置 JSON、`state-get`/`state-set`/`state-delete` 读写会话期有界内存 KV,单插件实例上限 64 键 / 64 KiB);
  - `zhuye:plugin@0.1.0`:无状态纯沙箱组件继续无缝向后兼容;
  - 未知主版本 → 显式报错(不 panic、不静默降级)。
- 沙箱约束保持不变:即使在 `@0.2.0` 中开放了 `host-context`,组件依然**无文件系统、无网络、无环境变量**读取权限。

## 超时与安全语义

- 每次导出调用有宿主施加的 deadline(epoch 中断);超时 = 立即截断。
- hook 决策:超时 / `Err` / 非法 JSON / 缺 `action` 一律 **Deny**
  (fail-closed,与 shell hook 同语义)。
- tool:超时 / `Err` → 工具错误(`is_error = true`),不 panic。
- 权限:WASM 工具走既有外部工具 floor = `Prompt` —— 组件声明 `Auto`
  不会生效(与 MCP 工具同基线)。
- 沙箱边界:组件默认无文件系统、无网络、无环境变量、无时钟以外的
  host 能力。

## 构建一个组件(以 Rust 为例)

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2   # 独立项目,不进主 workspace
# 产物: target/wasm32-wasip2/release/<name>.wasm → 拷进插件 bin/
```

`zhuye plugin new` 脚手架命令当前尚未实现;手工按上面的 target 构建即可,
完整 WASM 教程见 `docs/plugin-dev-guide.md` 的「WASM 组件」章节。
