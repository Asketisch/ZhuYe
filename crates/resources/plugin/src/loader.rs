//! `loader` —— 把 `PluginManager` 的 install + `capabilities::scan_all` 串联起来,
//! 并提供 `LoaderRegistries` orchestrator 把扫描结果真接到主程序各 registry。
//!
//! ## 两步流程
//! - `scan()` —— 纯函数,只扫,不挂(`capabilities::scan_all`)。
//! - `register` / `unregister` —— 把能力真接到 `ToolRegistry` /
//!   `HookEngine` / `McpConnectionManager` / `SkillsCatalog` /
//!   `SubAgentFactory`,以及插件 slash 命令的 `CommandRegistry`。
//!
//! ## 当前实现范围(全部能力接通)
//! - **Skills**: 完整接入(`LoadedSkill` → `SkillMeta` → `add_plugin_skills`)
//! - **MCP servers**: 完整接入(`start_server_with_namespace` + scoped name)
//! - **Agents**: 完整接入(parse frontmatter → `SubAgentSpec` →
//!   `register_plugin_spec` + `CallSubAgentTool` → `register_plugin_tool`)
//! - **Commands**: 完整接入(`LoadedCommand` → [`CommandRegistry`];展开在
//!   exec / serve / 门面的用户输入层,`expand_user_input`)
//! - **Hooks**: 完整接入(`LoadedHook` → `ShellHook` 真挂载;WASM hook 走
//!   `WasmHook` 进程内实例,见 `register` 第 4 步)

use std::path::Path;
use std::sync::Arc;

use zhuye_hooks::HookEngine;
use zhuye_mcp::{McpConnectionManager, McpServerConfig as McpConfig, McpTransport};
use zhuye_skills::{SkillMeta, SkillsCatalog};
use zhuye_subagent::{CallSubAgentTool, SubAgentFactory, SubAgentSpec};
use zhuye_tools::ToolRegistry;

use crate::capabilities::{CapabilityError, LoadedPlugin, scan_all};
use crate::commands_registry::CommandRegistry;
use crate::identifier::PluginId;
use crate::manifest::PluginManifest;

/// cfg 无关的 WASM 宿主签名策略快照（与 `config::WasmTrustMode` 同构，避免 `plugin` 反向依赖 `config`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PluginWasmTrustPolicy {
    /// 关闭验签（默认，兼容本地开发调试）。
    #[default]
    Off,
    /// 若存在 `.wasm.sig.json` 旁路清单则验签；缺失放行。
    OptionalVerified {
        trusted_public_keys_hex: Vec<String>,
    },
    /// 必须存在 `.wasm.sig.json` 且匹配至少一把可信公钥（fail-closed）。
    RequireSignature {
        trusted_public_keys_hex: Vec<String>,
    },
}

/// 宿主侧注入 `LoaderRegistries` 的 WASM `@0.3.0` 安全与持久化策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmHostPolicy {
    pub trust_policy: PluginWasmTrustPolicy,
    /// 全局允许出站的域名白名单（空 = `DenyAll`；与插件声明取交集）。
    pub http_allowlist: Vec<String>,
    pub http_timeout_secs: u64,
    pub http_max_response_bytes: usize,
    /// 是否允许声明 `persist_kv = true` 的插件原子落盘 KV。
    pub persist_kv: bool,
    /// 持久化 KV 根目录（默认 `$ZHUYE_HOME/plugins/kv`）。
    pub kv_dir: Option<std::path::PathBuf>,
    pub max_kv_keys: usize,
    pub max_kv_total_bytes: usize,
}

impl Default for WasmHostPolicy {
    fn default() -> Self {
        Self {
            trust_policy: PluginWasmTrustPolicy::Off,
            http_allowlist: Vec::new(),
            http_timeout_secs: 10,
            http_max_response_bytes: 512 * 1024,
            persist_kv: false,
            kv_dir: None,
            max_kv_keys: 64,
            max_kv_total_bytes: 64 * 1024,
        }
    }
}

#[cfg(feature = "wasm")]
impl WasmHostPolicy {
    fn to_wasm_trust(&self) -> zhuye_wasm::WasmTrustPolicy {
        match &self.trust_policy {
            PluginWasmTrustPolicy::Off => zhuye_wasm::WasmTrustPolicy::Off,
            PluginWasmTrustPolicy::OptionalVerified {
                trusted_public_keys_hex,
            } => zhuye_wasm::WasmTrustPolicy::OptionalVerified {
                trusted_public_keys_hex: trusted_public_keys_hex.clone(),
            },
            PluginWasmTrustPolicy::RequireSignature {
                trusted_public_keys_hex,
            } => zhuye_wasm::WasmTrustPolicy::RequireSignature {
                trusted_public_keys_hex: trusted_public_keys_hex.clone(),
            },
        }
    }

    fn effective_http_config(&self, requested_domains: &[String]) -> zhuye_wasm::HostHttpConfig {
        let host = zhuye_wasm::HostHttpConfig::allowlist(self.http_allowlist.clone())
            .with_timeout(std::time::Duration::from_secs(self.http_timeout_secs))
            .with_max_response_bytes(self.http_max_response_bytes);
        host.intersect_allowlist(requested_domains)
    }

    fn kv_limits(&self) -> zhuye_wasm::KvLimits {
        zhuye_wasm::KvLimits {
            max_keys: self.max_kv_keys,
            max_total_bytes: self.max_kv_total_bytes,
        }
    }
}

#[cfg(feature = "wasm")]
struct WasmPromptSectionAdapter {
    section_id: String,
    placement: zhuye_prompt::SectionPlacement,
    contributor: Arc<zhuye_wasm::WasmPromptContributor>,
    rendered: parking_lot::RwLock<Option<String>>,
}

#[cfg(feature = "wasm")]
impl WasmPromptSectionAdapter {
    async fn refresh(&self, context_json: serde_json::Value) -> Result<(), zhuye_wasm::WasmError> {
        let payload = context_json.to_string();
        let text = self.contributor.contribute(payload).await?;
        let trimmed = text.trim();
        *self.rendered.write() = (!trimmed.is_empty()).then(|| trimmed.to_string());
        Ok(())
    }
}

#[cfg(feature = "wasm")]
impl zhuye_prompt::PromptSectionContributor for WasmPromptSectionAdapter {
    fn section_id(&self) -> &str {
        &self.section_id
    }

    fn placement(&self) -> zhuye_prompt::SectionPlacement {
        self.placement
    }

    fn render_section(&self, _workspace: &Path, _model_spec: &str) -> Option<String> {
        self.rendered.read().clone()
    }
}

/// 将 `plugin_id` 规范化为安全的单文件名段（防 `..`、`/`、`\`、`@` 路径穿越或 Windows 非法字符）。
#[cfg(feature = "wasm")]
fn sanitize_kv_filename(plugin_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let cleaned: String = plugin_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let prefix = if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "plugin".to_string()
    } else {
        cleaned.replace("..", "__")
    };
    // 修复原因/依据：仅替换特殊字符会导致 `foo@bar` 与 `foo_bar` 映射到同一 KV 文件并静默互覆；
    // 追加原始 id 的短 SHA-256 摘要保证不同插件隔离。
    let digest = Sha256::digest(plugin_id.as_bytes());
    let short_hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{prefix}_{short_hash}")
}

/// 一组共享 registry 引用 —— 由 `crate::runtime::PluginRuntime` 持有,
/// `register` / `unregister` 通过它真接挂 / 反挂 plugin 能力。
///
/// 用 `Arc` 持有所有 registry,与 `PluginManager` 共享同一份,避免
/// `clone()` 引起的多实例不一致。
pub struct LoaderRegistries {
    pub tools: Arc<ToolRegistry>,
    pub hooks: Arc<HookEngine>,
    pub mcp: Arc<McpConnectionManager>,
    pub skills: Arc<SkillsCatalog>,
    pub subagent_factory: Arc<SubAgentFactory>,
    /// 插件 slash 命令注册表 —— 本 crate 自建自管,不依赖外部传入。
    pub commands: Arc<CommandRegistry>,
    /// WASM `@0.3.0` 宿主策略（签名信任、HTTP 出站白名单与持久化 KV）。
    wasm_policy: parking_lot::RwLock<WasmHostPolicy>,
    /// 磁盘声明式插件挂载的提示词段贡献器（按 `plugin_id` 索引，卸载时自动清理）。
    disk_prompt_sections: parking_lot::RwLock<
        std::collections::HashMap<String, Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>>>,
    >,
    /// 跨插件热重载保留的 WASM 有界 KV 状态（按 `plugin_id` 索引）。
    #[cfg(feature = "wasm")]
    wasm_kv: std::sync::Mutex<std::collections::HashMap<String, zhuye_wasm::PluginKvStore>>,
}

impl LoaderRegistries {
    pub fn new(
        tools: Arc<ToolRegistry>,
        hooks: Arc<HookEngine>,
        mcp: Arc<McpConnectionManager>,
        skills: Arc<SkillsCatalog>,
        subagent_factory: Arc<SubAgentFactory>,
    ) -> Self {
        Self {
            tools,
            hooks,
            mcp,
            skills,
            subagent_factory,
            commands: Arc::new(CommandRegistry::new()),
            wasm_policy: parking_lot::RwLock::new(WasmHostPolicy::default()),
            disk_prompt_sections: parking_lot::RwLock::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_kv: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 更新 WASM `@0.3.0` 宿主安全与持久化策略。
    pub fn set_wasm_policy(&self, policy: WasmHostPolicy) {
        *self.wasm_policy.write() = policy;
    }

    /// 读取当前 WASM `@0.3.0` 宿主策略快照。
    pub fn wasm_policy(&self) -> WasmHostPolicy {
        self.wasm_policy.read().clone()
    }

    /// 读取全部已挂载磁盘插件贡献的提示词段贡献器（按 `section_id` 稳定排序）。
    pub fn disk_prompt_sections(&self) -> Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>> {
        let mut out: Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>> = self
            .disk_prompt_sections
            .read()
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        out.sort_by(|a, b| a.section_id().cmp(b.section_id()));
        out
    }

    /// 取回或创建指定插件共享的 `PluginKvStore`（在热重载期间跨挂载复用）。
    #[cfg(feature = "wasm")]
    pub fn kv_store_for(&self, plugin_id: &str) -> zhuye_wasm::PluginKvStore {
        self.kv_store_for_plugin(plugin_id, false)
    }

    /// 取回或创建指定插件共享的 `PluginKvStore`；当宿主与插件双方均开启持久化时原子落盘。
    #[cfg(feature = "wasm")]
    pub fn kv_store_for_plugin(
        &self,
        plugin_id: &str,
        plugin_requests_persist: bool,
    ) -> zhuye_wasm::PluginKvStore {
        let policy = self.wasm_policy();
        let limits = policy.kv_limits();
        let mut guard = self
            .wasm_kv
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get(plugin_id) {
            return existing.clone();
        }
        let store = if policy.persist_kv
            && plugin_requests_persist
            && let Some(dir) = policy.kv_dir.as_ref()
        {
            let file_path = dir.join(format!("{}.json", sanitize_kv_filename(plugin_id)));
            match zhuye_wasm::PluginKvStore::open_persisted_with_limits(&file_path, limits) {
                Ok(persisted) => persisted,
                Err(err) => {
                    tracing::warn!(
                        plugin = %plugin_id,
                        path = %file_path.display(),
                        error = %err,
                        "打开 WASM 持久化 KV 失败，回落会话内存 KV"
                    );
                    zhuye_wasm::PluginKvStore::new_with_limits(limits)
                }
            }
        } else {
            zhuye_wasm::PluginKvStore::new_with_limits(limits)
        };
        guard.insert(plugin_id.to_string(), store.clone());
        store
    }
}

/// 从 manifest + install_path 扫描所有能力(只扫不挂的入口)。
///
/// 这一步不触发任何全局状态变更 —— 它是纯函数(除磁盘 IO 与日志外)。
pub fn scan(
    plugin_id: &PluginId,
    manifest: &PluginManifest,
    install_path: &Path,
) -> (LoadedPlugin, Vec<CapabilityError>) {
    scan_all(plugin_id, manifest, install_path)
}

/// 把 `LoadedPlugin` 挂到主程序各 registry。
///
/// 成功路径:每类能力都注册成功,返回 `Ok(())`。
/// 失败路径:已注册的项保留(部分成功),错误累积到 `errors` 返回。
/// 调用方决定是否回滚 —— 当前实现选择保留 partial 状态,调用方在
/// `errors` 里看到失败的能力。
pub async fn register(
    registries: &LoaderRegistries,
    loaded: &LoadedPlugin,
) -> Result<(), Vec<RegisterError>> {
    register_with_config(registries, loaded, None).await
}

/// 把 `LoadedPlugin` 挂到主程序各 registry,并把已解析校验的插件配置透传给
/// MCP Server (`ZHUYE_PLUGIN_CONFIG_JSON`)、`ShellHook` (`ZHUYE_PLUGIN_CONFIG_JSON`)
/// 与 `@0.2.0` `WasmHook` / `WasmTool` (`host-context`)。
pub async fn register_with_config(
    registries: &LoaderRegistries,
    loaded: &LoadedPlugin,
    plugin_config: Option<&serde_json::Value>,
) -> Result<(), Vec<RegisterError>> {
    let mut errors = Vec::new();
    let config_json = plugin_config
        .and_then(|v| serde_json::to_string(v).ok())
        .unwrap_or_else(|| "{}".to_string());
    #[cfg(feature = "wasm")]
    let wasm_policy = registries.wasm_policy();
    #[cfg(feature = "wasm")]
    let trust_policy = wasm_policy.to_wasm_trust();
    #[cfg(feature = "wasm")]
    let effective_http = wasm_policy.effective_http_config(&loaded.permissions.network_allowlist);
    #[cfg(feature = "wasm")]
    let shared_kv =
        registries.kv_store_for_plugin(loaded.plugin_id.as_str(), loaded.permissions.persist_kv);

    // 1. Skills —— 完整解析(B5):经 `parse_skill_file` 读 frontmatter
    // 全字段(triggers/tools/when_paths/body),不再一律手工降级 ——
    // plugin skill 此前是文件型 skill 的降级拷贝(LoadSkillTool 拿不到
    // tools 标注与附属资源路径)。SKILL.md 不合规(缺 frontmatter /
    // 必填字段)时降级回旧手工构造并 warn —— 宽容既有 fixture 与作者,
    // 不阻断其余能力挂载。
    let skill_metas: Vec<SkillMeta> = loaded
        .skills
        .iter()
        .map(|s| {
            match zhuye_skills::parse_skill_file(&s.skill_md) {
                Ok(mut meta) => {
                    // plugin 归属标记:卸载按 id 精确反注册。
                    meta.plugin_id = Some(loaded.plugin_id.to_string());
                    meta
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = %loaded.plugin_id,
                        skill = %s.name,
                        error = %e,
                        "SKILL.md 解析失败;降级为 manifest 元数据(无 tools/triggers)"
                    );
                    SkillMeta {
                        name: s.name.clone(),
                        description: s.description.clone().unwrap_or_default(),
                        triggers: vec![],
                        tools: vec![],
                        mcp_collections: vec![],
                        path: s.skill_md.clone(),
                        body: String::new(),
                        plugin_id: Some(loaded.plugin_id.to_string()),
                        when_paths: vec![],
                        version: None,
                    }
                }
            }
        })
        .collect();
    if !skill_metas.is_empty() {
        let plugin_id = loaded.plugin_id.to_string();
        registries
            .skills
            .add_plugin_skills(&plugin_id, &skill_metas);
    }

    // 1b. Commands —— 纯内存注册;正文在用户输入展开时才读取
    //      (`expand_user_input`),改 md 即生效,无需重挂插件。
    registries
        .commands
        .add_plugin(loaded.plugin_id.as_str(), loaded.commands.clone());

    // 2. Agents —— parse frontmatter → SubAgentSpec → register_plugin_spec
    //    + CallSubAgentTool → register_plugin_tool。
    for agent in &loaded.agents {
        match parse_agent_frontmatter(agent) {
            Ok(spec) => {
                registries
                    .subagent_factory
                    .register_plugin_spec(loaded.plugin_id.as_str(), spec.clone());
                let tool = Arc::new(CallSubAgentTool::new(
                    Arc::clone(&registries.subagent_factory),
                    spec,
                ));
                registries
                    .tools
                    .register_plugin_tool(loaded.plugin_id.as_str(), tool);
            }
            Err(e) => errors.push(RegisterError {
                capability: "agents",
                name: agent.name.clone(),
                message: e,
            }),
        }
    }

    // 3. MCP servers —— start_server_with_namespace,异步操作。
    for mcp_loaded in &loaded.mcp_servers {
        let cfg = build_mcp_server_config(mcp_loaded, plugin_config.map(|_| config_json.as_str()));
        let timeout = cfg.timeout;
        match registries
            .mcp
            .start_server_with_namespace(loaded.plugin_id.as_str(), &mcp_loaded.original_name, cfg)
            .await
        {
            Ok(handle) => {
                // 修复原因/依据：此前无论管理器是否已接管注册，均在此绕过对账 actor 直接以
                // `event_tx: None` 调 `register_mcp_tool`，一方面与 `ToolsChanged` 并发竞态，
                // 另一方面丢失 `McpToolInvoked` 遥测事件。当管理器已启用 `with_runtime_sync` 时，
                // `start_server_with_namespace` 返回前已在单一串行锁内完成注册，仅对裸测试实例保留回退。
                if !registries.mcp.has_runtime_sync() {
                    for desc in &handle.tools {
                        let adapter = zhuye_mcp::McpToolAdapter::from_descriptor(
                            handle.inner.clone(),
                            desc,
                            &handle.server_name,
                            timeout,
                            None,
                        );
                        registries.tools.register_mcp_tool(Arc::new(adapter));
                    }
                }
            }
            Err(e) => errors.push(RegisterError {
                capability: "mcp_servers",
                name: mcp_loaded.scoped_name.clone(),
                message: format!("{e}"),
            }),
        }
    }

    // 4. Hooks —— v1.5 R3:LoadedHook → ShellHook 真挂载。
    // 每条声明构造一个外部命令 hook(事件 JSON 进 stdin,stdout JSON
    // 决策回传;超时 / 非零退出 fail-closed)。未知事件名或缺 command
    // 的声明跳过并 warn,不阻断其余能力挂载。
    let mut registered_hooks = 0usize;
    for (i, hook) in loaded.hooks.iter().enumerate() {
        // v1.x C3:WASM 组件 hook(command 对象带 `"wasm": "<path>"`)
        // —— 进程内实例化,决策 JSON 协议与 shell hook 一致,超时 /
        // Err / 非法 JSON fail-closed Deny。
        if let Some(wasm_rel) = hook.command.get("wasm").and_then(|v| v.as_str()) {
            let name = format!("plugin:{}:{}#{}", loaded.plugin_id, hook.event, i);
            let Some(kind) = zhuye_hooks::shell::ShellHook::parse_kind(&hook.event) else {
                tracing::warn!(plugin = %loaded.plugin_id, event = %hook.event, "plugin wasm hook: unknown event name, skipping");
                continue;
            };
            // 修复原因/依据：此前直接 expand_plugin_root 未校验目录边界，hooks.json 可指定
            // 绝对路径或 `${PLUGIN_ROOT}/../../evil.wasm` 逃逸插件根目录并绕过目录完整性校验。
            let stripped_rel = wasm_rel
                .strip_prefix("${PLUGIN_ROOT}/")
                .or_else(|| wasm_rel.strip_prefix("${CLAUDE_PLUGIN_ROOT}/"))
                .unwrap_or(wasm_rel);
            let resolved_path = match crate::capabilities::resolve_within_plugin_root(
                &loaded.install_path,
                stripped_rel,
                "hook wasm",
            ) {
                Ok(p) => p,
                Err(e) => {
                    errors.push(RegisterError {
                        capability: "hooks",
                        name: hook.event.clone(),
                        message: e.to_string(),
                    });
                    continue;
                }
            };
            // 产物缺失(如 wasm 构建产物不入库 / 按需构建的插件)→ warn 后
            // 跳过该条,不阻断整个插件启用 —— 与 shell hook 缺 command 的
            // 处置对称;组件损坏 / 契约不符才算真错误。
            if !resolved_path.is_file() {
                tracing::warn!(
                    plugin = %loaded.plugin_id,
                    event = %hook.event,
                    path = %resolved_path.display(),
                    "plugin wasm hook: artifact missing, skipping (run scripts/plugins/build_plugin_demo_wasm.sh or build the component)"
                );
                continue;
            }
            #[cfg(feature = "wasm")]
            match zhuye_wasm::WasmHook::from_file_with_trust(
                &resolved_path,
                name.clone(),
                kind,
                hook.matcher.clone(),
                &trust_policy,
            ) {
                Ok(mut wh) => {
                    wh = wh
                        .with_config_json(config_json.clone())
                        .with_kv_store(shared_kv.clone())
                        .with_http_config(effective_http.clone());
                    if let Some(t) = hook.command.get("timeout").and_then(|v| v.as_u64()) {
                        wh = wh.with_deadline(
                            std::time::Duration::from_secs(t.max(1))
                                .min(zhuye_wasm::MAX_WASM_TOOL_TIMEOUT),
                        );
                    }
                    registries.hooks.register_dyn(std::sync::Arc::new(wh));
                    registered_hooks += 1;
                    tracing::info!(plugin = %loaded.plugin_id, hook = %name, "wasm hook registered");
                    continue;
                }
                Err(e) => {
                    errors.push(RegisterError {
                        capability: "hooks",
                        name: hook.event.clone(),
                        message: format!("WASM 组件加载失败: {e}"),
                    });
                    continue;
                }
            }
            #[cfg(not(feature = "wasm"))]
            {
                let _ = (name, resolved_path, kind);
                tracing::warn!(
                    plugin = %loaded.plugin_id,
                    event = %hook.event,
                    "zhuye-plugin 编译未启用 wasm feature;wasm hook 跳过"
                );
                continue;
            }
        }
        let Some(kind) = zhuye_hooks::shell::ShellHook::parse_kind(&hook.event) else {
            tracing::warn!(
                plugin = %loaded.plugin_id,
                event = %hook.event,
                "plugin hook: unknown event name, skipping"
            );
            continue;
        };
        let Some(command) = hook
            .command
            .get("command")
            .and_then(|v| v.as_str())
            .map(String::from)
        else {
            tracing::warn!(
                plugin = %loaded.plugin_id,
                event = %hook.event,
                "plugin hook: missing command, skipping"
            );
            continue;
        };
        // 修复原因/依据：限制 hooks.json 声明的 timeout，防超大秒数造成悬挂或后续转换溢出。
        let timeout = hook
            .command
            .get("timeout")
            .and_then(|v| v.as_u64())
            .map_or(zhuye_hooks::DEFAULT_SHELL_HOOK_TIMEOUT, |secs| {
                std::time::Duration::from_secs(secs.clamp(1, 300))
            });
        // 0.12:hooks.json 可用 `env: ["NAME", ...]` 显式放行本应被剔除的
        // 敏感环境变量(白名单优先于 secret 剔除)。未声明时 hook 拿不到
        // ANTHROPIC_API_KEY 等 —— 装插件已等同授权任意代码执行,但没必要
        // 顺手把凭据也递过去。
        let env_allowlist: Vec<String> = hook
            .command
            .get("env")
            .and_then(|v| v.as_array())
            .map_or_else(
                || Default::default(),
                |arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                },
            );
        let shell = zhuye_hooks::ShellHook::new(
            format!("plugin:{}:{}#{}", loaded.plugin_id, hook.event, i),
            kind,
            hook.matcher.clone(),
            command,
            timeout,
        )
        .with_env_allowlist(env_allowlist)
        .with_plugin_config_json(config_json.clone());
        registries.hooks.register(shell);
        registered_hooks += 1;
    }
    if registered_hooks > 0 {
        tracing::info!(
            plugin = %loaded.plugin_id,
            count = registered_hooks,
            "plugin hooks registered (ShellHook)"
        );
    }

    // 5. WASM 组件工具(v1.x C3):进程内实例化(wasm)。组件
    // 按 crates/resources/wasm/wit/plugin.wit 的 zhuye-tool 世界实现;加载失败显式报错
    // (RegisterError),不注册半成品。工具经 ToolSource::Plugin(id)
    // 注册 —— 卸载走精确反注册(B1 粒度化)。
    for wt in &loaded.wasm_tools {
        #[cfg(feature = "wasm")]
        match register_wasm_tool(
            registries,
            loaded.plugin_id.as_str(),
            wt,
            &config_json,
            shared_kv.clone(),
            effective_http.clone(),
            trust_policy.clone(),
        )
        .await
        {
            Ok(()) => {}
            Err(e) => errors.push(RegisterError {
                capability: "wasm_tools",
                name: wt.name.clone(),
                message: e,
            }),
        }
        #[cfg(not(feature = "wasm"))]
        {
            let _ = wt;
            tracing::warn!(
                plugin = %loaded.plugin_id,
                tool = %wt.name,
                "zhuye-plugin 编译未启用 wasm feature;wasm 工具跳过"
            );
        }
    }

    // 6. WASM `@0.3.0` 提示词段落贡献器（`[[prompt_contributors]]`）。
    let mut mounted_prompt_sections: Vec<Arc<dyn zhuye_prompt::PromptSectionContributor>> =
        Vec::new();
    for pc in &loaded.prompt_contributors {
        if !pc.path.is_file() {
            tracing::warn!(
                plugin = %loaded.plugin_id,
                section = %pc.section_id,
                path = %pc.path.display(),
                "plugin wasm prompt contributor: artifact missing, skipping"
            );
            continue;
        }
        #[cfg(feature = "wasm")]
        {
            match zhuye_wasm::WasmPromptContributor::from_file(&pc.path, &trust_policy) {
                Ok(contributor) => {
                    let contributor = contributor
                        .with_config_json(config_json.clone())
                        .with_kv_store(shared_kv.clone());
                    let adapter = Arc::new(WasmPromptSectionAdapter {
                        section_id: pc.section_id.clone(),
                        placement: pc.placement,
                        contributor: Arc::new(contributor),
                        rendered: parking_lot::RwLock::new(None),
                    });
                    let init_ctx = serde_json::json!({
                        "plugin_id": loaded.plugin_id.as_str(),
                        "section_id": pc.section_id,
                    });
                    if let Err(err) = adapter.refresh(init_ctx).await {
                        errors.push(RegisterError {
                            capability: "prompt_contributors",
                            name: pc.section_id.clone(),
                            message: format!("WASM 提示词贡献器初始化失败: {err}"),
                        });
                    } else {
                        mounted_prompt_sections.push(adapter);
                    }
                }
                Err(e) => errors.push(RegisterError {
                    capability: "prompt_contributors",
                    name: pc.section_id.clone(),
                    message: format!("WASM 提示词贡献器加载失败: {e}"),
                }),
            }
        }
        #[cfg(not(feature = "wasm"))]
        {
            let _ = pc;
            tracing::warn!(
                plugin = %loaded.plugin_id,
                section = %pc.section_id,
                "zhuye-plugin 编译未启用 wasm feature;prompt_contributor 跳过"
            );
        }
    }
    if !mounted_prompt_sections.is_empty() {
        registries
            .disk_prompt_sections
            .write()
            .insert(loaded.plugin_id.to_string(), mounted_prompt_sections);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 注册单个 WASM 工具(feature `wasm`):组件加载 + describe 校验 +
/// 注册(外部工具 floor=Prompt 由 registry 侧统一包装)。
///
/// 工具注册名完全由组件 `describe()` 的 `name` 决定 —— 这是全仓唯一
/// 一条「名字由第三方内容决定」的注册路径(MCP 固定 `mcp__` 前缀、
/// agents 固定 `call_` 前缀)。同名工具已存在且 source 不是本插件时
/// **拒绝注册**:静默覆盖会让组件替换内置工具(如 `bash`),卸载时再
/// 经 `unregister_source` 把内置工具一起删掉且不恢复。
#[cfg(feature = "wasm")]
async fn register_wasm_tool(
    registries: &LoaderRegistries,
    plugin_id: &str,
    wt: &crate::capabilities::WasmToolLoaded,
    config_json: &str,
    shared_kv: zhuye_wasm::PluginKvStore,
    http_config: zhuye_wasm::HostHttpConfig,
    trust_policy: zhuye_wasm::WasmTrustPolicy,
) -> Result<(), String> {
    // 产物缺失 → 仅 warn 后跳过,不影响其余能力(plugin.toml 声明的
    // 容错语义,与 wasm hook 同款);组件损坏 / 契约不符才报错。
    if !wt.path.is_file() {
        tracing::warn!(
            plugin = %plugin_id,
            tool = %wt.name,
            path = %wt.path.display(),
            "plugin wasm tool: artifact missing, skipping (build the component first)"
        );
        return Ok(());
    }
    let mut tool = zhuye_wasm::WasmTool::from_file_with_options(
        &wt.path,
        config_json,
        shared_kv,
        http_config,
        trust_policy,
    )
    .await
    .map_err(|e| e.to_string())?;
    if let Some(secs) = wt.timeout_secs
        && secs > 0
    {
        tool = tool.with_deadline(std::time::Duration::from_secs(secs));
    }
    // 同名占用检查(防覆盖内置 / 其他来源工具;同插件重复启用由
    // enable 幂等挡住)。
    let declared = zhuye_tools::Tool::name(&tool).to_string();
    if let Some((_, existing)) = registries
        .tools
        .list_with_source()
        .into_iter()
        .find(|(n, _)| *n == declared)
    {
        return Err(format!(
            "工具名 `{declared}` 已被 {existing:?} 占用;wasm 组件 describe.name 不得覆盖既有工具(改用带命名空间的名字,如 `<plugin>-{declared}`)"
        ));
    }
    if declared != wt.name {
        tracing::warn!(
            plugin = %plugin_id,
            manifest = %wt.name,
            describe = %declared,
            "wasm tool: manifest 名与组件 describe.name 不一致(以 describe 为准)"
        );
    }
    // manifest 显式覆盖描述(可选;describe() 优先 —— 覆盖仅当描述为空)。
    if tool.description.is_empty()
        && let Some(d) = &wt.description
    {
        tool = tool.with_description_override(d.clone());
    }
    registries
        .tools
        .register_plugin_tool(plugin_id, Arc::new(tool));
    tracing::info!(plugin = %plugin_id, tool = %declared, "wasm tool registered");
    Ok(())
}

/// 反注册 plugin 的所有能力。
///
/// 调用顺序很重要:
///
/// 1. **MCP first** —— 拿回 tool 全名,反注册 `ToolRegistry` 中带 `mcp__` 前缀的项。
/// 2. **Tools by source** —— `unregister_source(Plugin)` 一次性清掉所有
///    `ToolSource::Plugin` 标记的 tool(本插件之前 register 时挂的)。
/// 3. **Skills** —— `remove_plugin_skills` 走 plugin_id 过滤;
///    **Commands** 同步从 `CommandRegistry` 整体移除。
/// 4. **Subagent specs** —— `take_plugin_specs` 拿回 spec 列表。
/// 5. **Hooks** —— `unregister_by_prefix` 清 ShellHook。
pub async fn unregister(registries: &LoaderRegistries, plugin_id: &PluginId) -> Result<(), String> {
    // 1. 此插件持有的 MCP 服务器
    let server_names = registries.mcp.server_names().await;
    let plugin_servers = zhuye_mcp::list_plugin_servers(&server_names, plugin_id.as_str());
    let mut all_mcp_tool_names = Vec::new();
    for server_name in plugin_servers {
        if let Some(tool_names) = registries.mcp.stop_server(&server_name).await {
            all_mcp_tool_names.extend(tool_names);
        }
    }
    if !registries.mcp.has_runtime_sync() {
        for tn in all_mcp_tool_names {
            registries.tools.unregister(&tn);
        }
    }

    // 2. 来自 Plugin 的工具(本插件的 agents 与未来 commands)
    let removed_tools = registries
        .tools
        .unregister_source(&zhuye_tools::ToolSource::Plugin(plugin_id.as_str().into()));
    tracing::debug!(
        plugin = %plugin_id,
        count = removed_tools,
        "unregister: 清掉 Plugin-sourced tools"
    );

    // 3. 技能(Skills)
    registries.skills.remove_plugin_skills(plugin_id.as_str());

    // 3b. 命令(Commands)—— 注册表按 plugin_id 整体移除。
    let removed_commands = registries.commands.remove_plugin(plugin_id.as_str());
    tracing::debug!(
        plugin = %plugin_id,
        count = removed_commands,
        "unregister: 清掉插件 slash 命令"
    );

    // 4. 子 agent 规格(Subagent specs)
    let _specs = registries
        .subagent_factory
        .take_plugin_specs(plugin_id.as_str());

    // 5. Hooks —— ShellHook 命名前缀 `plugin:{id}:` 整段注销。
    let removed_hooks = registries
        .hooks
        .unregister_by_prefix(&format!("plugin:{}:", plugin_id.as_str()));
    if removed_hooks > 0 {
        tracing::debug!(
            plugin = %plugin_id,
            count = removed_hooks,
            "unregister: removed plugin ShellHooks"
        );
    }

    // 6. 磁盘插件挂载的提示词段贡献器（WASM `@0.3.0`）。
    registries
        .disk_prompt_sections
        .write()
        .remove(plugin_id.as_str());
    Ok(())
}

// ── Agent frontmatter 解析 ────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum StringOrList {
    List(Vec<String>),
    Csv(String),
}

impl StringOrList {
    fn into_vec(self) -> Vec<String> {
        match self {
            StringOrList::List(v) => v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            StringOrList::Csv(s) => s
                .split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect(),
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct AgentFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, alias = "when-to-use", alias = "whenToUse")]
    when_to_use: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tools: Option<StringOrList>,
    #[serde(default, alias = "disallowedTools")]
    disallowed_tools: Option<StringOrList>,
    #[serde(default, alias = "maxTurns")]
    max_turns: Option<u32>,
    #[serde(default)]
    skills: Option<StringOrList>,
}

fn parse_agent_frontmatter(
    loaded: &crate::capabilities::agents::LoadedAgent,
) -> Result<SubAgentSpec, String> {
    let fm: AgentFrontmatter = match loaded.frontmatter_raw.as_deref() {
        Some(raw) => {
            serde_yaml::from_str(raw).map_err(|e| format!("frontmatter YAML parse: {e}"))?
        }
        None if !loaded.body.trim().is_empty() => AgentFrontmatter::default(),
        None => return Err("missing frontmatter".to_string()),
    };
    let role = derive_role(&loaded.name);
    let mut allowed_tools = fm.tools.map_or_default(StringOrList::into_vec);
    if let Some(disallowed) = fm.disallowed_tools {
        let denied: std::collections::HashSet<String> = disallowed.into_vec().into_iter().collect();
        allowed_tools.retain(|tool| !denied.contains(tool));
    }
    let allowed_skills = fm.skills.map_or_default(StringOrList::into_vec);
    // 修复原因/依据:原实现丢弃 YAML frontmatter 之后的 Markdown 正文并拿 description 当作 system_prompt,
    // 导致长篇 agent 指导正文全部丢失;优先使用正文作为 system_prompt,仅正文为空时才回退 when_to_use / description。
    let body = loaded.body.trim();
    let system_prompt = if !body.is_empty() {
        body.to_string()
    } else {
        fm.when_to_use
            .filter(|s| !s.trim().is_empty())
            .or(fm.description)
            .unwrap_or_default()
    };
    Ok(SubAgentSpec {
        name: fm.name.unwrap_or_else(|| loaded.name.clone()),
        role,
        model: fm.model,
        system_prompt,
        allowed_tools,
        data_transfer: zhuye_subagent::DataTransferConfig::default(),
        max_turns: fm.max_turns,
        allowed_skills,
    })
}

/// 从 agent 全名(`<plugin>:<namespace>:<basename>`)派生 subagent `role`。
///
/// `SubAgentSpec.role` 必须是 `[a-z0-9_-]+`,所以把 `:` 替换成 `_`,
/// 再把合法字符集以外的字符(含非 ASCII,此前按字节 `truncate(32)`
/// 切在多字节中间会 panic)折叠为 `_`,最后按**字符**截断到 32。
/// 这是 best-effort —— 极小概率撞名,撞了就在 enable 时
/// `register_plugin_spec` 的 validate 路径报错。
fn derive_role(agent_name: &str) -> String {
    let replaced = agent_name.replace(':', "_");
    let sanitized: String = replaced
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // 字符数截断(32 字符,而非 32 字节)。
    sanitized.chars().take(32).collect()
}

/// 单条 register 失败 —— 给上层 UI 显示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterError {
    pub capability: &'static str,
    pub name: String,
    pub message: String,
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "register failed: capability={}, name={}, message={}",
            self.capability, self.name, self.message
        )
    }
}

/// 构造插件 MCP Server 的启动配置，并按需注入 `ZHUYE_PLUGIN_CONFIG_JSON` 与核心运行目录 env。
///
/// 修复原因/依据：`ShellHook` 与 WASM 均已收到 `[plugins.config.<name>]` 解析后的配置，
/// 此前插件托管的 MCP Server 遗漏了该透传，导致独立二进制 MCP 插件无法与 Hook 共用
/// 同一份 `[plugins.config.<name>]` 用户配置；同时 `mcp::transport::inject_safe_env`
/// 会清空父环境，若不透传非敏感的 `ZHUYE_HOME` / `ZHUYE_MEMORY_BACKEND` /
/// `ZHUYE_ROLLOUT_BASE`，隔离环境或 SQLite 模式下 MCP 插件会与主进程及 Hook 读到
/// 不同的数据目录或后端。显式声明在 `.mcp.json` 中的同名 env 优先保留。
fn resolve_mcp_host_zhuye_home(
    env_zhuye_home: Option<String>,
    fallback_data_dir: Option<std::path::PathBuf>,
) -> Option<String> {
    env_zhuye_home
        .filter(|s| !s.trim().is_empty())
        .or_else(|| fallback_data_dir.map(|p| p.to_string_lossy().into_owned()))
}

fn build_mcp_server_config(
    mcp_loaded: &crate::capabilities::mcp::LoadedMcpServer,
    plugin_config_json: Option<&str>,
) -> McpConfig {
    // 修复原因/依据：Windows 桌面与无 Git Bash 环境下常仅设 USERPROFILE 未设 HOME，
    // `mcp::transport::inject_safe_env` 会将缺省 `HOME` 设为 `temp_dir()`，
    // 导致插件 MCP Server 落盘与 IPC 端点路径偏离宿主的 `%USERPROFILE%\.zhuye`；
    // 未显式设置 `ZHUYE_HOME` 时由宿主通过 `zhuye_fs::data_dir()` 解析权威路径兜底透传。
    let zhuye_home =
        resolve_mcp_host_zhuye_home(std::env::var("ZHUYE_HOME").ok(), zhuye_fs::data_dir());
    let memory_backend = std::env::var("ZHUYE_MEMORY_BACKEND").ok();
    let rollout_base = std::env::var("ZHUYE_ROLLOUT_BASE").ok();
    let host_vars = [
        ("ZHUYE_HOME", zhuye_home.as_deref()),
        ("ZHUYE_MEMORY_BACKEND", memory_backend.as_deref()),
        ("ZHUYE_ROLLOUT_BASE", rollout_base.as_deref()),
    ];
    build_mcp_server_config_with_host_env(mcp_loaded, plugin_config_json, &host_vars)
}

fn build_mcp_server_config_with_host_env(
    mcp_loaded: &crate::capabilities::mcp::LoadedMcpServer,
    plugin_config_json: Option<&str>,
    host_vars: &[(&str, Option<&str>)],
) -> McpConfig {
    let mut env: std::collections::HashMap<String, String> = mcp_loaded
        .config
        .env
        .clone()
        .map_or_else(Default::default, |m| m.into_iter().collect());
    if let Some(cfg_json) = plugin_config_json {
        env.entry("ZHUYE_PLUGIN_CONFIG_JSON".to_string())
            .or_insert_with(|| cfg_json.to_string());
    }
    for (key, value) in host_vars {
        if let Some(val) = value
            && !val.trim().is_empty()
        {
            env.entry((*key).to_string())
                .or_insert_with(|| val.to_string());
        }
    }
    McpConfig {
        name: mcp_loaded.scoped_name.clone(),
        transport: match mcp_loaded.transport {
            crate::capabilities::mcp::McpTransportKind::Stdio => McpTransport::Stdio,
            crate::capabilities::mcp::McpTransportKind::Http => McpTransport::Http,
        },
        command: mcp_loaded.config.command.clone(),
        args: mcp_loaded.config.args.clone().unwrap_or_default(),
        env,
        url: mcp_loaded.config.url.clone(),
        headers: mcp_loaded
            .config
            .headers
            .clone()
            .map_or_else(Default::default, |m| m.into_iter().collect()),
        timeout: std::time::Duration::from_secs(mcp_loaded.config.timeout_secs.unwrap_or(30)),
        always_load: false,
        // 插件提供的 MCP server 不支持 OAuth 表(插件清单没有该段),
        // 需要授权的服务端请在 config.toml 的 [mcp_servers.*.oauth] 配。
        oauth: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{
        AgentSpec, CommandSpec, HookSpec, McpServerConfig, McpServerSpec, PluginManifest, SkillSpec,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    /// 构造一个 5 类能力齐备的 plugin fixture。
    fn make_full_plugin(root: &std::path::Path) -> PluginManifest {
        fs::create_dir_all(root.join("commands/utils")).unwrap();
        fs::write(
            root.join("commands/hello.md"),
            "---\ndescription: greet\n---\n# hi\n",
        )
        .unwrap();
        fs::write(root.join("commands/utils/lint.md"), "# lint").unwrap();

        fs::create_dir_all(root.join("agents")).unwrap();
        fs::write(
            root.join("agents/review.md"),
            "---\nname: Reviewer\ndescription: review PR\nmodel: anthropic/claude-3-5-sonnet-latest\ntools: [read, grep]\n---\n# body",
        )
        .unwrap();

        fs::create_dir_all(root.join("skills/lint")).unwrap();
        fs::write(
            root.join("skills/lint/SKILL.md"),
            "---\ndescription: lint skill\n---\n",
        )
        .unwrap();

        fs::write(
            root.join("hooks.json"),
            r#"{"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":"echo blocked"}]}]}}"#,
        )
        .unwrap();

        let mut mcp = BTreeMap::new();
        mcp.insert(
            "fs".to_string(),
            McpServerConfig {
                command: Some("npx".into()),
                args: Some(vec!["-y".into(), "fs-server".into()]),
                ..Default::default()
            },
        );

        PluginManifest {
            name: "full".into(),
            version: Some("1.0.0".into()),
            commands: CommandSpec::Path("./commands".into()),
            agents: AgentSpec::Path("./agents".into()),
            skills: SkillSpec::Path("./skills".into()),
            hooks: HookSpec::Path("./hooks.json".into()),
            mcp_servers: McpServerSpec::Inline(mcp),
            ..Default::default()
        }
    }

    #[test]
    fn scan_full_plugin_discovers_all_five_capabilities() {
        let tmp = TempDir::new().unwrap();
        let plugin_root = tmp.path();
        let manifest = make_full_plugin(plugin_root);
        let id = PluginId::inline("full").unwrap();
        let (loaded, errors) = scan(&id, &manifest, plugin_root);

        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(loaded.commands.len(), 2);
        assert_eq!(loaded.agents.len(), 1);
        assert_eq!(loaded.hooks.len(), 1);
        assert_eq!(loaded.skills.len(), 1);
        assert_eq!(loaded.mcp_servers.len(), 1);
        assert!(!loaded.is_empty());

        // 命令名空间:`full:hello` / `full:utils:lint`
        let cmd_names: Vec<&str> = loaded.commands.iter().map(|c| c.name.as_str()).collect();
        assert!(cmd_names.contains(&"full:hello"));
        assert!(cmd_names.contains(&"full:utils:lint"));

        // agent 名:`full:review`
        assert_eq!(loaded.agents[0].name, "full:review");

        // hook event 与 matcher
        assert_eq!(loaded.hooks[0].event, "PreToolUse");
        assert_eq!(loaded.hooks[0].matcher.as_deref(), Some("bash"));

        // MCP scoped_name(命名空间化的 MCP 名)
        assert_eq!(loaded.mcp_servers[0].scoped_name, "plugin:full:fs");
    }

    #[test]
    fn scan_empty_plugin_returns_empty_report() {
        let tmp = TempDir::new().unwrap();
        let manifest = PluginManifest {
            name: "empty".into(),
            ..Default::default()
        };
        let id = PluginId::inline("empty").unwrap();
        let (loaded, errors) = scan(&id, &manifest, tmp.path());
        assert!(errors.is_empty());
        assert!(loaded.is_empty());
    }

    #[test]
    fn scan_aggregates_per_capability_errors() {
        let tmp = TempDir::new().unwrap();
        let plugin_root = tmp.path();
        // mcp_servers 路径声明一个不存在的文件 → 不会报错(已 warn + 跳过);
        // 但 manifest 中 inline 的 mcp_servers 同时有 command 和 url → error。
        let mut mcp = BTreeMap::new();
        mcp.insert(
            "broken".to_string(),
            McpServerConfig {
                command: Some("a".into()),
                url: Some("https://x".into()),
                ..Default::default()
            },
        );
        let manifest = PluginManifest {
            name: "broken".into(),
            mcp_servers: McpServerSpec::Inline(mcp),
            ..Default::default()
        };
        let id = PluginId::inline("broken").unwrap();
        let (_loaded, errors) = scan(&id, &manifest, plugin_root);
        assert!(errors.iter().any(|e| e.capability == "mcp_servers"));
    }

    #[test]
    fn scan_uses_marketplace_name_for_namespacing() {
        let tmp = TempDir::new().unwrap();
        let manifest = PluginManifest {
            name: "demo".into(),
            commands: CommandSpec::Path("./commands".into()),
            ..Default::default()
        };
        fs::create_dir_all(tmp.path().join("commands")).unwrap();
        fs::write(tmp.path().join("commands/h.md"), "# hi").unwrap();
        // 模拟非 inline marketplace 的 plugin id。
        let id = PluginId::parse("demo@anthropic-tools").unwrap();
        let (loaded, _) = scan(&id, &manifest, tmp.path());
        assert_eq!(loaded.commands[0].name, "demo:h");
    }

    #[test]
    fn register_skills_and_agents_in_to_catalog_and_factory() {
        use crate::identifier::PluginId;
        use crate::loader::{parse_agent_frontmatter, scan};

        let tmp = TempDir::new().unwrap();
        let manifest = make_full_plugin(tmp.path());
        let id = PluginId::inline("full").unwrap();
        let (loaded, _) = scan(&id, &manifest, tmp.path());

        // Skills 注册到 catalog
        let catalog = Arc::new(parking_lot::Mutex::new(SkillsCatalog::new()));
        let skill_metas: Vec<SkillMeta> = loaded
            .skills
            .iter()
            .map(|s| SkillMeta {
                name: s.name.clone(),
                description: s.description.clone().unwrap_or_default(),
                triggers: vec![],
                tools: vec![],
                mcp_collections: vec![],
                path: s.skill_md.clone(),
                body: String::new(),
                plugin_id: Some(id.to_string()),
                when_paths: vec![],
                version: None,
            })
            .collect();
        catalog.lock().add_plugin_skills(id.as_str(), &skill_metas);
        assert!(catalog.lock().plugin_ids().contains(&id.to_string()));

        // Agent frontmatter 解析成功且保留 Markdown 正文为 system_prompt
        let agent = &loaded.agents[0];
        let spec = parse_agent_frontmatter(agent).unwrap();
        assert_eq!(spec.name, "Reviewer");
        assert_eq!(spec.role, "full_review");
        assert!(spec.model.is_some());
        assert_eq!(spec.allowed_tools, vec!["read", "grep"]);
        assert_eq!(spec.system_prompt, "# body");

        // 无 frontmatter 但有 Markdown 正文也能作为 system_prompt 加载;若 frontmatter 有正文且无 description 同样保留
        let body_only = crate::capabilities::agents::LoadedAgent {
            name: "full:plain".into(),
            file_path: tmp.path().join("plain.md"),
            description: None,
            frontmatter_raw: None,
            body: "只写正文的系统提示词".into(),
        };
        let plain_spec = parse_agent_frontmatter(&body_only).unwrap();
        assert_eq!(plain_spec.system_prompt, "只写正文的系统提示词");

        // 正文为空时回退 frontmatter description
        let desc_fallback = crate::capabilities::agents::LoadedAgent {
            name: "full:short".into(),
            file_path: tmp.path().join("short.md"),
            description: Some("fallback desc".into()),
            frontmatter_raw: Some("description: fallback desc\n".into()),
            body: String::new(),
        };
        let fb_spec = parse_agent_frontmatter(&desc_fallback).unwrap();
        assert_eq!(fb_spec.system_prompt, "fallback desc");
    }

    #[test]
    fn register_logs_hooks_without_error() {
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;
        use zhuye_hooks::HookEngine;
        use zhuye_mcp::McpConnectionManager;
        use zhuye_skills::SkillsCatalog;
        use zhuye_subagent::SubAgentFactory;
        use zhuye_tools::ToolRegistry;

        let tmp = TempDir::new().unwrap();
        let manifest = make_full_plugin(tmp.path());
        let id = PluginId::inline("full").unwrap();
        let (loaded, _) = scan(&id, &manifest, tmp.path());
        assert!(!loaded.hooks.is_empty());

        let tools = Arc::new(ToolRegistry::default());
        let hooks = Arc::new(HookEngine::new());
        let (tx, _rx) = mpsc::channel(16);
        let mcp = Arc::new(McpConnectionManager::new(tx));
        let skills = Arc::new(SkillsCatalog::new());
        let factory = Arc::new(SubAgentFactory::new(
            zhuye_protocol::ThreadId::new(),
            "openai/gpt-4o",
            Arc::new(zhuye_llm::ModelRegistry::new()),
            None, // child_registry: 回退父级 registry
            Arc::clone(&tools),
            CancellationToken::new(),
            None,
        ));
        let registries = LoaderRegistries::new(tools, hooks, mcp, skills, factory);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(register(&registries, &loaded));
        // MCP 可能失败(nonexistent binary),但 hooks stub 不应追加 error。
        if let Err(errs) = &result {
            assert!(
                errs.iter().all(|e| e.capability == "mcp_servers"),
                "unexpected errors: {errs:?}"
            );
        }
    }

    #[test]
    fn derive_role_replaces_colons_and_truncates() {
        assert_eq!(derive_role("foo:bar"), "foo_bar");
        assert_eq!(derive_role("a:b:c:d"), "a_b_c_d");
        assert_eq!(derive_role(&"x".repeat(50)).len(), 32);
    }

    #[test]
    fn build_mcp_server_config_injects_plugin_config_json_without_overriding_explicit_env() {
        let base = crate::capabilities::mcp::LoadedMcpServer {
            scoped_name: "memory-distill:memory-distill".into(),
            original_name: "memory-distill".into(),
            transport: crate::capabilities::mcp::McpTransportKind::Stdio,
            config: McpServerConfig {
                command: Some("/tmp/server".into()),
                ..Default::default()
            },
            source: crate::capabilities::mcp::McpSource::Inline,
        };
        let host = [
            ("ZHUYE_HOME", Some("/tmp/zhuye-home")),
            ("ZHUYE_MEMORY_BACKEND", Some("sqlite")),
            ("ZHUYE_ROLLOUT_BASE", Some("")),
        ];
        let cfg = build_mcp_server_config_with_host_env(
            &base,
            Some(r#"{"write_mode":"staging"}"#),
            &host,
        );
        assert_eq!(
            cfg.env.get("ZHUYE_PLUGIN_CONFIG_JSON").map(String::as_str),
            Some(r#"{"write_mode":"staging"}"#)
        );
        assert_eq!(
            cfg.env.get("ZHUYE_HOME").map(String::as_str),
            Some("/tmp/zhuye-home")
        );
        assert_eq!(
            cfg.env.get("ZHUYE_MEMORY_BACKEND").map(String::as_str),
            Some("sqlite")
        );
        assert!(
            !cfg.env.contains_key("ZHUYE_ROLLOUT_BASE"),
            "空白宿主机变量不应注入"
        );

        let no_cfg = build_mcp_server_config_with_host_env(&base, None, &[]);
        assert!(!no_cfg.env.contains_key("ZHUYE_PLUGIN_CONFIG_JSON"));

        let mut explicit_env = BTreeMap::new();
        explicit_env.insert(
            "ZHUYE_PLUGIN_CONFIG_JSON".to_string(),
            r#"{"explicit":true}"#.to_string(),
        );
        explicit_env.insert("ZHUYE_HOME".to_string(), "/explicit/home".to_string());
        let with_explicit = crate::capabilities::mcp::LoadedMcpServer {
            config: McpServerConfig {
                command: Some("/tmp/server".into()),
                env: Some(explicit_env),
                ..Default::default()
            },
            ..base
        };
        let preserved = build_mcp_server_config_with_host_env(
            &with_explicit,
            Some(r#"{"write_mode":"staging"}"#),
            &host,
        );
        assert_eq!(
            preserved
                .env
                .get("ZHUYE_PLUGIN_CONFIG_JSON")
                .map(String::as_str),
            Some(r#"{"explicit":true}"#)
        );
        assert_eq!(
            preserved.env.get("ZHUYE_HOME").map(String::as_str),
            Some("/explicit/home")
        );
        assert_eq!(
            resolve_mcp_host_zhuye_home(
                Some("  ".into()),
                Some(std::path::PathBuf::from(r"C:\Users\alice\.zhuye"))
            )
            .as_deref(),
            Some(r"C:\Users\alice\.zhuye"),
            "未显式设 ZHUYE_HOME 时必须回落宿主权威 data_dir 防止 Windows MCP 漂到 TEMP"
        );
        assert_eq!(
            resolve_mcp_host_zhuye_home(
                Some("/custom/zhuye".into()),
                Some(std::path::PathBuf::from("/fallback/.zhuye"))
            )
            .as_deref(),
            Some("/custom/zhuye")
        );
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn wasm_host_policy_intersects_domains_and_isolates_persisted_kv() {
        let dir = TempDir::new().unwrap();
        let sanitized = sanitize_kv_filename("../evil@inline");
        assert!(sanitized.starts_with("___evil_inline_"), "got {sanitized}");
        assert_ne!(
            sanitize_kv_filename("foo@bar"),
            sanitize_kv_filename("foo_bar")
        );
        let policy = WasmHostPolicy {
            trust_policy: PluginWasmTrustPolicy::Off,
            http_allowlist: vec!["*.trusted.example".into()],
            persist_kv: true,
            kv_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let eff = policy.effective_http_config(&["api.trusted.example".into(), "evil.org".into()]);
        let raw_denied = zhuye_wasm::execute_host_http(&eff, "GET", "https://evil.org/x", "{}", "");
        assert!(raw_denied.is_err(), "未命中宿主与插件交集的域名必须被拒绝");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let reg = LoaderRegistries::new(
            Arc::new(ToolRegistry::new()),
            Arc::new(HookEngine::new()),
            Arc::new(McpConnectionManager::new(tx)),
            Arc::new(SkillsCatalog::new()),
            Arc::new(SubAgentFactory::new(
                zhuye_protocol::ThreadId::new(),
                "mock/test",
                Arc::new(zhuye_llm::ModelRegistry::new()),
                None,
                Arc::new(ToolRegistry::new()),
                tokio_util::sync::CancellationToken::new(),
                None,
            )),
        );
        reg.set_wasm_policy(policy);
        // 插件未申请 persist_kv 时仅使用内存 KV，不落盘文件。
        let mem_kv = reg.kv_store_for_plugin("mem@inline", false);
        mem_kv.set("k", "v").unwrap();
        assert!(
            !dir.path()
                .join(format!("{}.json", sanitize_kv_filename("mem@inline")))
                .exists()
        );

        // 宿主与插件均开启 persist_kv 时落盘且可重新打开读取。
        let disk_kv = reg.kv_store_for_plugin("disk@inline", true);
        disk_kv.set("saved", "yes").unwrap();
        let reopened = zhuye_wasm::PluginKvStore::open_persisted(
            dir.path()
                .join(format!("{}.json", sanitize_kv_filename("disk@inline"))),
        )
        .unwrap();
        assert_eq!(reopened.get("saved").as_deref(), Some("yes"));
    }
}
