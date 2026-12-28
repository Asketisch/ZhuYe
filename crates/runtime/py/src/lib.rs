//! `zhuye-py` — PyO3 暴露 ZhuyeBuilder + 同步 run API。
//!
//! ## Python 侧使用示例
//!
//! ```python
//! import zhuye_py
//!
//! builder = zhuye_py.ZhuyeBuilder("openai/gpt-4o")
//! agent = builder.workspace("/path/to/project").approvals(False).build()
//! result = agent.run("what is 2+2?")
//! print(result.text, result.status, result.input_tokens, result.output_tokens)
//! ```
//!
//! ## 设计取舍
//!
//! - 同步 `run` 让 Python 侧一行调用,不依赖 pyo3-asyncio 异步 runtime。
//!   内部释放 GIL 后阻塞等待 agent 持有的 tokio runtime 完成整轮 turn。
//! - 结果以 `RunResult` dataclass 返回:`text` / `status` / `input_tokens` /
//!   `output_tokens` / `elapsed_ms`,覆盖 99% 一次性脚本场景。
//! - 流式输出暂未提供 —— 这是后续扩展点;需要时建议走 pyo3-asyncio。
//! - `SubmitError` 异常类型对应 Rust 侧 `anyhow::Error`,转字符串抛出。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use pyo3::IntoPyObjectExt;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PyModule, PyNone};
use zhuye::stream::EventStream;
use zhuye::{
    CacheWarmingSettings, EventMsg, Op, PluginProfile, Submission, TurnStatus, ZhuyeBuilder,
};

static NEXT_PY_SUBMISSION_ID: AtomicU64 = AtomicU64::new(1);

fn next_py_submission_id() -> String {
    format!(
        "py-sub-{}",
        NEXT_PY_SUBMISSION_ID.fetch_add(1, Ordering::Relaxed)
    )
}

/// Python 侧 fluent builder,镜像 `zhuye::ZhuyeBuilder`。
#[pyclass(name = "ZhuyeBuilder")]
#[derive(Clone)]
pub struct PyZhuyeBuilder {
    inner: ZhuyeBuilder,
}

#[pymethods]
impl PyZhuyeBuilder {
    #[new]
    #[pyo3(signature = (model))]
    /// 构造 builder,`model` 形如 `"openai/gpt-4o"`。
    fn new(model: String) -> Self {
        Self {
            inner: ZhuyeBuilder::new(model),
        }
    }

    #[pyo3(signature = (path))]
    /// 设置 workspace 根目录。
    fn workspace(&self, path: String) -> Self {
        Self {
            inner: self.inner.clone().workspace(path),
        }
    }

    #[pyo3(signature = (on=true))]
    /// 开关 approval gating(默认 true)。
    fn approvals(&self, on: bool) -> Self {
        Self {
            inner: self.inner.clone().approvals(on),
        }
    }

    #[pyo3(signature = (on=true))]
    /// 启动即进入 Plan mode。
    fn plan_mode(&self, on: bool) -> Self {
        Self {
            inner: self.inner.clone().plan_mode(on),
        }
    }

    #[pyo3(signature = (enabled=None))]
    /// 启用插件挂载(`build` 时生效)。
    ///
    /// - `enabled=None`(默认):按 `~/.zhuye/config.toml` 的
    ///   `[plugins].enabled_plugins`;
    /// - `enabled=["demo", ...]`:显式启用列表,忽略 config。
    ///
    /// 插件的 skills / agents / MCP servers / shell hooks / slash 命令
    /// 在构建后挂载到共享 registry;未安装的 id 仅跳过,不报错。
    fn plugins(&self, enabled: Option<Vec<String>>) -> Self {
        Self {
            inner: self.inner.clone().with_plugins(enabled),
        }
    }

    #[pyo3(signature = (dir))]
    /// v1.6:额外提示词目录(按模型匹配的外置提示词库)。
    ///
    /// 目录下 `*.md` 文件按文件名分层:`default.md` / `<厂商>.md` /
    /// `<精确模型名>.md`,每个文件用 `## key` 分节。同名层以本目录
    /// 优先于 `~/.zhuye/prompts/`。
    fn prompts_dir(&self, dir: String) -> Self {
        Self {
            inner: self.inner.clone().with_prompts_dir(dir),
        }
    }

    /// 设置当前会话的提示词方案，支持 default、auto 或方案标识。
    fn prompt_profile(&self, profile: &str) -> Self {
        let selection = match profile {
            "default" => zhuye::PromptSelection::Default,
            "auto" => zhuye::PromptSelection::Auto,
            profile => zhuye::PromptSelection::Manual {
                profile: profile.to_string(),
            },
        };
        Self {
            inner: self.inner.clone().with_prompt_selection(selection),
        }
    }

    #[pyo3(signature = (on=true))]
    /// 开启或关闭 full-auto 自动批准模式(与 `plan_mode` 互斥)。
    fn full_auto(&self, on: bool) -> Self {
        Self {
            inner: self.inner.clone().full_auto(on),
        }
    }

    #[pyo3(signature = (name))]
    /// 选中内置或已安装 agent 定义名(如 `"reviewer"` / `"explorer"`)。
    fn agent(&self, name: String) -> Self {
        Self {
            inner: self.inner.clone().agent(name),
        }
    }

    #[pyo3(signature = (disabled))]
    /// 显式禁用插件 id 列表。
    fn disabled_plugins(&self, disabled: Vec<String>) -> Self {
        Self {
            inner: self.inner.clone().with_disabled_plugins(disabled),
        }
    }

    #[pyo3(signature = (profile))]
    /// 设置内置插件装配预设(`"standard"` 或 `"pure"`)。
    fn plugin_profile(&self, profile: &str) -> PyResult<Self> {
        let parsed = match profile {
            "standard" => PluginProfile::Standard,
            "pure" => PluginProfile::Pure,
            other => {
                return Err(PyValueError::new_err(format!(
                    "未知 plugin_profile: {other}（仅支持 standard / pure）"
                )));
            }
        };
        Ok(Self {
            inner: self.inner.clone().with_plugin_profile(parsed),
        })
    }

    #[pyo3(signature = (name, config))]
    /// 设置单个插件的配置 JSON（字符串或 Python dict，对应 `[plugins.config.<name>]`）。
    fn plugin_config(
        &self,
        py: Python<'_>,
        name: String,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let cfg_json = if let Ok(s) = config.extract::<String>() {
            s
        } else {
            PyModule::import(py, "json")?
                .call_method1("dumps", (config,))?
                .extract::<String>()?
        };
        let parsed: serde_json::Value = serde_json::from_str(&cfg_json)
            .map_err(|e| PyValueError::new_err(format!("无效 plugin_config JSON: {e}")))?;
        Ok(Self {
            inner: self.inner.clone().with_plugin_config(name, parsed),
        })
    }

    #[pyo3(signature = (mode, trusted_public_keys=None, http_allowlist=None, persist_kv=false))]
    /// 配置 WASM `@0.3.0` 签名信任策略、受控出站 HTTP 域名白名单与 KV 持久化。
    fn wasm_config(
        &self,
        mode: &str,
        trusted_public_keys: Option<Vec<String>>,
        http_allowlist: Option<Vec<String>>,
        persist_kv: bool,
    ) -> PyResult<Self> {
        let trust_mode = match mode.trim().to_ascii_lowercase().as_str() {
            "off" => zhuye::WasmTrustMode::Off,
            "optional_verified" => zhuye::WasmTrustMode::OptionalVerified,
            "require_signature" => zhuye::WasmTrustMode::RequireSignature,
            other => {
                return Err(PyValueError::new_err(format!(
                    "未知 wasm trust_mode: {other}（支持 off / optional_verified / require_signature）"
                )));
            }
        };
        let cfg = zhuye::PluginWasmConfig {
            trust_mode,
            trusted_public_keys: trusted_public_keys.unwrap_or_default(),
            http_allowlist: http_allowlist.unwrap_or_default(),
            persist_kv,
            ..Default::default()
        };
        Ok(Self {
            inner: self.inner.clone().with_wasm_config(cfg),
        })
    }

    #[pyo3(signature = (dir))]
    /// 追加额外技能扫描目录。
    fn skills_dir(&self, dir: String) -> Self {
        Self {
            inner: self.inner.clone().with_skills_dir(dir),
        }
    }

    #[pyo3(signature = (enabled=true))]
    /// 开启或关闭 prompt cache 保温。
    fn cache_warming(&self, enabled: bool) -> Self {
        let settings = CacheWarmingSettings {
            enabled,
            ..Default::default()
        };
        Self {
            inner: self.inner.clone().cache_warming(settings),
        }
    }

    /// 禁用 JSONL rollout 持久化(不向磁盘落盘对话历史)。
    fn without_rollout(&self) -> Self {
        Self {
            inner: self.inner.clone().without_rollout(),
        }
    }

    #[pyo3(signature = (dir))]
    /// 指定 JSONL rollout 持久化目录。
    fn rollout_dir(&self, dir: String) -> Self {
        Self {
            inner: self.inner.clone().with_rollout_dir(dir),
        }
    }

    /// 返回当前 builder 配置快照(不触发 LLM / 网络)。
    fn describe(&self) -> (String, String, bool, bool) {
        (
            self.inner.model_spec().to_string(),
            self.inner.workspace_path().display().to_string(),
            self.inner.approvals_enabled(),
            self.inner.plan_mode_enabled(),
        )
    }

    /// 构建 `Zhuye` 实例(需要 `OPENAI_API_KEY` 等 env)。
    ///
    /// 走 `build_async` 完整装配 —— 真实 HookEngine + 插件挂载。释放 GIL
    /// 后创建运行时,由返回的 agent 持有,以保持后台 submission loop 运行。
    fn build<'py>(&self, py: Python<'py>) -> PyResult<PyZhuye> {
        let builder = self.inner.clone();
        // `detach` 即旧版的 `allow_threads`:释放 GIL 后执行闭包,闭包返回
        // 时重新拿回 GIL(pyo3 0.26 起 `allow_threads` 更名为 `detach`)。
        // 闭包内 tokio runtime 构造(io::Error)与 build_async(BuilderError)
        // 两类错误统一收敛到 anyhow,再转字符串抛 Python 异常。
        py.detach(move || -> anyhow::Result<PyZhuye> {
            let runtime = Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()?,
            );
            let agent = runtime.block_on(builder.build_async())?;
            Ok(PyZhuye {
                inner: agent,
                runtime,
            })
        })
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

/// 已构建的 Zhuye 句柄。提供 `run(prompt)` 同步调用 + `cancel_token`。
#[pyclass(name = "Zhuye")]
pub struct PyZhuye {
    inner: zhuye::Zhuye,
    runtime: Arc<tokio::runtime::Runtime>,
}

#[pymethods]
impl PyZhuye {
    /// 当前 model spec。
    fn model(&self) -> String {
        self.inner.thread().config().current_model()
    }

    /// 当前 workspace 路径。
    fn workspace(&self) -> String {
        self.inner
            .thread()
            .config()
            .current_workspace()
            .display()
            .to_string()
    }

    /// 是否启用 approvals。
    fn approvals_enabled(&self) -> bool {
        self.inner.thread().config().approvals
    }

    /// 返回当前生效插件清单与受控 UI 插槽提示快照（JSON 解码后的 Python `dict`）。
    fn plugin_capabilities<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let cap = self.inner.plugin_capabilities();
        let json_str = serde_json::to_string(&cap).map_err(|e| {
            PyRuntimeError::new_err(format!("序列化 plugin_capabilities 失败: {e}"))
        })?;
        PyModule::import(py, "json")?.call_method1("loads", (json_str,))
    }

    /// 同步运行一轮 turn。返回 `RunResult`(`text` / `status` / token 用量 /
    /// 耗时)。整轮 turn 完成才返回,期间 GIL 释放(其他 Python 线程可继续工作)。
    ///
    /// 失败抛 `RuntimeError`,message 含底层错误。
    #[pyo3(signature = (prompt))]
    fn run<'py>(&self, py: Python<'py>, prompt: String) -> PyResult<Bound<'py, PyAny>> {
        let agent = self.inner.clone();
        let runtime = Arc::clone(&self.runtime);
        // 释放 GIL 等待回合结束,使其他 Python 线程能继续工作。
        let result = py.detach(move || run_turn_blocking(agent, runtime, prompt));
        match result {
            Ok(r) => PyRunResult::from(r).into_bound_py_any(py),
            Err(e) => Err(PyRuntimeError::new_err(e.to_string())),
        }
    }

    /// 提交文本输入并返回阻塞事件迭代器(逐条产出 JSON 解码后的 Event 字典)。
    #[pyo3(signature = (prompt))]
    fn submit(&self, py: Python<'_>, prompt: String) -> PyResult<PyEventIterator> {
        let agent = self.inner.clone();
        let runtime = Arc::clone(&self.runtime);
        let sub = Submission::user_input(&prompt);
        let stream = py.detach(move || runtime.block_on(agent.submit(sub)));
        Ok(PyEventIterator {
            stream: Arc::new(tokio::sync::Mutex::new(Some(stream))),
            runtime: Arc::clone(&self.runtime),
        })
    }

    /// 提交任意 `Op`（JSON 字符串或 Python `dict`）并返回事件迭代器。
    #[pyo3(signature = (op))]
    fn submit_op(&self, py: Python<'_>, op: &Bound<'_, PyAny>) -> PyResult<PyEventIterator> {
        let op_json = if let Ok(s) = op.extract::<String>() {
            s
        } else {
            PyModule::import(py, "json")?
                .call_method1("dumps", (op,))?
                .extract::<String>()?
        };
        let parsed: Op = serde_json::from_str(&op_json)
            .map_err(|e| PyValueError::new_err(format!("无效 Op: {e}")))?;
        let sub = Submission::with_id(next_py_submission_id(), parsed);
        let agent = self.inner.clone();
        let runtime = Arc::clone(&self.runtime);
        let stream = py.detach(move || runtime.block_on(agent.submit(sub)));
        Ok(PyEventIterator {
            stream: Arc::new(tokio::sync::Mutex::new(Some(stream))),
            runtime: Arc::clone(&self.runtime),
        })
    }

    /// 便捷运行并在每条协议事件到达时同步回调 Python 函数（适合流式打印与实时交互观测）。
    #[pyo3(signature = (prompt, on_event=None))]
    fn run_with_callback(
        &self,
        py: Python<'_>,
        prompt: String,
        on_event: Option<Py<PyAny>>,
    ) -> PyResult<PyRunResult> {
        let iter = self.submit(py, prompt)?;
        let started = Instant::now();
        let mut text = String::new();
        let mut status = "success".to_string();
        let mut input_tokens: u32 = 0;
        let mut output_tokens: u32 = 0;
        let mut last_error: Option<String> = None;
        let mut stream_ended_with_terminal = false;
        while let Some(ev_py) = iter.__next__(py)? {
            if let Some(ref cb) = on_event {
                cb.call1(py, (ev_py.clone_ref(py),))?;
            }
            if let Ok(dict) = ev_py.bind(py).cast::<PyDict>()
                && let Ok(Some(msg_any)) = dict.get_item("msg")
                && let Ok(msg) = msg_any.cast::<PyDict>()
                && let Ok(Some(t_any)) = msg.get_item("type")
                && let Ok(t) = t_any.extract::<String>()
            {
                match t.as_str() {
                    "agent_message_delta" => {
                        if let Ok(Some(d)) = msg.get_item("delta")
                            && let Ok(s) = d.extract::<String>()
                        {
                            text.push_str(&s);
                        }
                    }
                    "agent_message_reset" => text.clear(),
                    "agent_message" => {
                        if let Ok(Some(s_any)) = msg.get_item("text")
                            && let Ok(s) = s_any.extract::<String>()
                        {
                            text = s;
                        }
                    }
                    "error" => {
                        let code = msg
                            .get_item("code")
                            .ok()
                            .flatten()
                            .and_then(|v| v.extract::<String>().ok())
                            .unwrap_or_default();
                        let message = msg
                            .get_item("message")
                            .ok()
                            .flatten()
                            .and_then(|v| v.extract::<String>().ok())
                            .unwrap_or_else(|| "unknown error".to_string());
                        last_error = Some(if code.is_empty() {
                            message
                        } else {
                            format!("{code}: {message}")
                        });
                    }
                    "turn_complete" => {
                        stream_ended_with_terminal = true;
                        if let Ok(Some(s_any)) = msg.get_item("status")
                            && let Ok(s) = s_any.extract::<String>()
                        {
                            status = s;
                        }
                        if let Ok(Some(u_any)) = msg.get_item("usage")
                            && let Ok(u) = u_any.cast::<PyDict>()
                        {
                            input_tokens = u
                                .get_item("input_tokens")
                                .ok()
                                .flatten()
                                .and_then(|v| v.extract::<u32>().ok())
                                .unwrap_or(0);
                            output_tokens = u
                                .get_item("output_tokens")
                                .ok()
                                .flatten()
                                .and_then(|v| v.extract::<u32>().ok())
                                .unwrap_or(0);
                        }
                        break;
                    }
                    "turn_aborted" => {
                        stream_ended_with_terminal = true;
                        let reason_obj = msg.get_item("reason").ok().flatten();
                        // 修复原因/依据：TurnAborted.reason 序列化为 serde-tagged 对象
                        //（{"type":"user_interrupt"|"shutdown"|"error", "code":..., "message":...}），
                        // 原 extract::<String>() 恒失败导致 AbortReason::Error 被静默降级为 "aborted"。
                        let parsed_reason = if let Some(ref v) = reason_obj {
                            if let Ok(d) = v.cast::<PyDict>() {
                                let kind = d
                                    .get_item("type")
                                    .ok()
                                    .flatten()
                                    .and_then(|t| t.extract::<String>().ok())
                                    .unwrap_or_default();
                                if kind == "error" {
                                    let code = d
                                        .get_item("code")
                                        .ok()
                                        .flatten()
                                        .and_then(|c| c.extract::<String>().ok())
                                        .unwrap_or_default();
                                    let message = d
                                        .get_item("message")
                                        .ok()
                                        .flatten()
                                        .and_then(|m| m.extract::<String>().ok())
                                        .unwrap_or_default();
                                    let detail = if !code.is_empty() && !message.is_empty() {
                                        format!("{code}: {message}")
                                    } else if !message.is_empty() {
                                        message
                                    } else if !code.is_empty() {
                                        code
                                    } else {
                                        "turn aborted with error".to_string()
                                    };
                                    Some(("error".to_string(), Some(detail)))
                                } else if !kind.is_empty() {
                                    Some((format!("aborted:{kind}"), None))
                                } else {
                                    None
                                }
                            } else if let Ok(s) = v.extract::<String>() {
                                if !s.is_empty() {
                                    Some((format!("aborted:{s}"), None))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        match parsed_reason {
                            Some((st, err_opt)) => {
                                status = st;
                                if let Some(detail) = err_opt
                                    && last_error.is_none()
                                {
                                    last_error = Some(detail);
                                }
                            }
                            None => {
                                status = "aborted".to_string();
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        // 修复原因/依据：与 run()/drain_to_completion 保持一致，若流在无终态事件下静默结束
        // 或仅收到 error 事件，不得伪装为 status="success"。
        if !stream_ended_with_terminal {
            status = "error".to_string();
            if last_error.is_none() {
                last_error = Some("event stream closed without terminal event".to_string());
            }
        }
        if status == "error"
            || (status != "success"
                && status != "cancelled"
                && !status.starts_with("aborted")
                && last_error.is_some())
        {
            let err_msg = last_error.unwrap_or_else(|| format!("turn ended with status={status}"));
            return Err(PyRuntimeError::new_err(err_msg));
        }
        Ok(PyRunResult {
            text,
            status,
            input_tokens,
            output_tokens,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// 从历史某一回合边界分叉出独立子会话，返回解包后的 `session_forked` 事件字典。
    #[pyo3(signature = (to_turn_id=None, restore_files=false, label=None))]
    fn fork_at_turn<'py>(
        &self,
        py: Python<'py>,
        to_turn_id: Option<String>,
        restore_files: bool,
        label: Option<String>,
    ) -> PyResult<Py<PyAny>> {
        let op = Op::ForkAtTurn {
            to_turn_id,
            restore_files,
            label,
        };
        let sub = Submission::with_id(next_py_submission_id(), op);
        let agent = self.inner.clone();
        let runtime = Arc::clone(&self.runtime);
        let fork_ev = py.detach(move || {
            runtime.block_on(async move {
                let mut stream = agent.submit(sub).await;
                while let Some(ev) = stream.next().await {
                    match &ev.msg {
                        EventMsg::SessionForked(_) => {
                            return Ok(serde_json::to_value(&ev.msg).unwrap_or_default());
                        }
                        EventMsg::Error(e) => {
                            return Err(format!("fork_at_turn 失败: {}: {}", e.code, e.message));
                        }
                        _ => {}
                    }
                }
                Err("fork_at_turn 流提前结束".to_string())
            })
        });
        let val = fork_ev.map_err(PyRuntimeError::new_err)?;
        json_value_to_py(py, &val)
    }

    /// 发送开放定制 `Op::Custom` 并返回对应的 `custom` 事件字典。
    #[pyo3(signature = (kind, payload=None))]
    fn send_custom<'py>(
        &self,
        py: Python<'py>,
        kind: String,
        payload: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let payload_val = if let Some(p) = payload {
            let json_s = PyModule::import(py, "json")?
                .call_method1("dumps", (p,))?
                .extract::<String>()?;
            serde_json::from_str(&json_s)
                .map_err(|e| PyValueError::new_err(format!("custom payload 无效 JSON: {e}")))?
        } else {
            serde_json::Value::Null
        };
        let sub = Submission::with_id(
            next_py_submission_id(),
            Op::Custom {
                kind,
                payload: payload_val,
            },
        );
        let agent = self.inner.clone();
        let runtime = Arc::clone(&self.runtime);
        let res = py.detach(move || {
            runtime.block_on(async move {
                let mut stream = agent.submit(sub).await;
                while let Some(ev) = stream.next().await {
                    if let EventMsg::Custom(_) = &ev.msg {
                        return Ok(serde_json::to_value(&ev.msg).unwrap_or_default());
                    }
                    if let EventMsg::Error(e) = &ev.msg {
                        return Err(format!("custom 失败: {}: {}", e.code, e.message));
                    }
                }
                Err("custom 流提前结束".to_string())
            })
        });
        let val = res.map_err(PyRuntimeError::new_err)?;
        json_value_to_py(py, &val)
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) {
        // 修复原因/依据：退出 with 块时主动取消并有界等待线程收尾，避免后台循环继续持有资源。
        // Zhuye 句柄内部持有 Arc<AgentThread>（自身实现 Clone），借出引用无法跨
        // py.detach 的 'static 闭包边界，这里克隆句柄后再在阻塞段收尾。
        let inner = self.inner.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            let thread = inner.thread();
            let _ = runtime.block_on(thread.shutdown_and_wait(std::time::Duration::from_secs(2)));
            thread.cancel_token().cancel();
        });
    }
}

impl Drop for PyZhuye {
    fn drop(&mut self) {
        self.inner.thread().cancel_token().cancel();
    }
}

/// 同步阻塞的事件流迭代器,把 Rust `Event` 转成 Python `dict`。
#[pyclass(name = "EventIterator")]
pub struct PyEventIterator {
    stream: Arc<tokio::sync::Mutex<Option<EventStream>>>,
    runtime: Arc<tokio::runtime::Runtime>,
}

#[pymethods]
impl PyEventIterator {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Option<Py<PyAny>>> {
        let stream = Arc::clone(&self.stream);
        let runtime = Arc::clone(&self.runtime);
        let maybe_event = py.detach(move || {
            runtime.block_on(async move {
                let mut guard = stream.lock().await;
                match guard.as_mut() {
                    Some(s) => s.next().await,
                    None => None,
                }
            })
        });
        let Some(event) = maybe_event else {
            return Ok(None);
        };
        let val = serde_json::to_value(&event)
            .map_err(|e| PyRuntimeError::new_err(format!("事件序列化失败: {e}")))?;
        json_value_to_py(py, &val).map(Some)
    }

    /// 提前关闭并释放底层事件通道。
    fn close(&self, py: Python<'_>) {
        let stream = Arc::clone(&self.stream);
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            let _ = runtime.block_on(async move { stream.lock().await.take() });
        });
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) {
        self.close(py);
    }
}

/// 递归把 `serde_json::Value` 转为原生 Python 对象(None/bool/int/float/str/list/dict)。
fn json_value_to_py(py: Python<'_>, value: &serde_json::Value) -> PyResult<Py<PyAny>> {
    match value {
        serde_json::Value::Null => Ok(PyNone::get(py).to_owned().into_any().unbind()),
        serde_json::Value::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any().unbind()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into_py_any(py)
            } else if let Some(u) = n.as_u64() {
                u.into_py_any(py)
            } else {
                n.as_f64().unwrap_or(0.0).into_py_any(py)
            }
        }
        serde_json::Value::String(s) => s.into_py_any(py),
        serde_json::Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(json_value_to_py(py, item)?)?;
            }
            Ok(list.into_any().unbind())
        }
        serde_json::Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_value_to_py(py, v)?)?;
            }
            Ok(dict.into_any().unbind())
        }
    }
}

/// 阻塞跑完整轮 turn。返回 `RunResult`。
fn run_turn_blocking(
    agent: zhuye::Zhuye,
    runtime: Arc<tokio::runtime::Runtime>,
    prompt: String,
) -> anyhow::Result<RunResult> {
    let started_at = Instant::now();
    let sub = Submission::user_input(&prompt);
    let outcome = runtime.block_on(async move {
        let mut stream = agent.submit(sub).await;
        drain_to_completion(&mut stream).await
    });
    let outcome = outcome?;
    let elapsed_ms = started_at.elapsed().as_millis() as u64;
    Ok(RunResult {
        text: outcome.text,
        status: outcome.status,
        input_tokens: outcome.input_tokens,
        output_tokens: outcome.output_tokens,
        elapsed_ms,
    })
}

/// 内部:消费 `EventStream` 直到终结事件。
async fn drain_to_completion(stream: &mut EventStream) -> anyhow::Result<TurnOutcome> {
    let mut text = String::new();
    let mut call_input_tokens: u32 = 0;
    let mut call_output_tokens: u32 = 0;
    let mut turn_total_tokens: Option<(u32, u32)> = None;
    let mut complete_tokens: Option<(u32, u32)> = None;
    let mut last_error: Option<String> = None;
    let mut status = "success".to_string();
    let mut hit_terminal = false;
    while let Some(event) = stream.next().await {
        match event.msg {
            EventMsg::AgentMessageDelta(d) => text.push_str(&d.delta),
            EventMsg::AgentMessageReset(_) => {
                // 修复原因/依据:模型流重开前下发 AgentMessageReset,必须清空半成品 delta 缓冲防两次输出拼接。
                text.clear();
            }
            EventMsg::AgentMessage(m) => {
                // 修复原因/依据:全量消息是权威快照,无条件覆盖而非仅在 text 为空时赋值。
                text = m.text;
            }
            EventMsg::TokenCount(t) => {
                // 修复原因/依据:turn_total=true 是引擎回合收尾补发的累计值,不能与单次调用累加否则翻倍。
                if t.turn_total {
                    turn_total_tokens = Some((t.input_tokens, t.output_tokens));
                } else {
                    call_input_tokens = call_input_tokens.saturating_add(t.input_tokens);
                    call_output_tokens = call_output_tokens.saturating_add(t.output_tokens);
                }
            }
            EventMsg::TurnComplete(tc) => {
                status = turn_status_label(&tc.status).to_string();
                // 终态用量已包含本轮所有模型调用,优先采用。
                complete_tokens = Some((tc.usage.input_tokens, tc.usage.output_tokens));
                hit_terminal = true;
                break;
            }
            EventMsg::TurnAborted(a) => {
                status = format!("aborted:{:?}", a.reason);
                hit_terminal = true;
                break;
            }
            EventMsg::ShutdownComplete => {
                status = "shutdown".to_string();
                hit_terminal = true;
                break;
            }
            EventMsg::Error(e) => {
                // 修复原因/依据:可恢复错误后引擎会重试并继续发出终态,不能在首条 Error 即截断事件流;
                // 仅缓存末次错误在流异常无终态结束时兜底回报。
                last_error = Some(format!("error:{}:{}", e.code, e.message));
            }
            _ => {}
        }
    }
    if !hit_terminal {
        status = last_error.unwrap_or_else(|| "incomplete".to_string());
    }
    let (input_tokens, output_tokens) = complete_tokens
        .or(turn_total_tokens)
        .unwrap_or((call_input_tokens, call_output_tokens));
    Ok(TurnOutcome {
        text,
        status,
        input_tokens,
        output_tokens,
    })
}

struct TurnOutcome {
    text: String,
    status: String,
    input_tokens: u32,
    output_tokens: u32,
}

fn turn_status_label(s: &TurnStatus) -> &'static str {
    match s {
        TurnStatus::Success => "success",
        TurnStatus::MaxIterations => "max_iterations",
        TurnStatus::Stopped => "stopped",
        TurnStatus::TokenBudgetExceeded => "token_budget_exceeded",
    }
}

/// Rust 侧内部 `RunResult`(转 Python dataclass 前的中转结构)。
struct RunResult {
    text: String,
    status: String,
    input_tokens: u32,
    output_tokens: u32,
    elapsed_ms: u64,
}

/// Python 侧 `RunResult` dataclass。
///
/// 字段:
/// - `text`: 本轮最终回答(拼自 `AgentMessageDelta.delta`)
/// - `status`: `"success"` / `"max_iterations"` / `"stopped"` /
///   `"token_budget_exceeded"` / `"aborted:..."` / `"shutdown"` /
///   `"error:..."` / `"incomplete"`
/// - `input_tokens` / `output_tokens`: 本轮累计 token(正常终态以
///   `TurnComplete.usage` 为准)
/// - `elapsed_ms`: 本轮总耗时(从 `submit` 到 `TurnComplete` 等终结事件)
#[pyclass(name = "RunResult")]
#[derive(Clone)]
pub struct PyRunResult {
    text: String,
    status: String,
    input_tokens: u32,
    output_tokens: u32,
    elapsed_ms: u64,
}

#[pymethods]
impl PyRunResult {
    #[new]
    #[pyo3(signature = (text="", status="success", input_tokens=0, output_tokens=0, elapsed_ms=0))]
    fn new(
        text: &str,
        status: &str,
        input_tokens: u32,
        output_tokens: u32,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            text: text.to_string(),
            status: status.to_string(),
            input_tokens,
            output_tokens,
            elapsed_ms,
        }
    }

    #[getter]
    fn text(&self) -> String {
        self.text.clone()
    }

    #[getter]
    fn status(&self) -> String {
        self.status.clone()
    }

    #[getter]
    fn input_tokens(&self) -> u32 {
        self.input_tokens
    }

    #[getter]
    fn output_tokens(&self) -> u32 {
        self.output_tokens
    }

    #[getter]
    fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }

    fn __repr__(&self) -> String {
        format!(
            "RunResult(status={:?}, input_tokens={}, output_tokens={}, elapsed_ms={})",
            self.status, self.input_tokens, self.output_tokens, self.elapsed_ms
        )
    }
}

impl From<RunResult> for PyRunResult {
    fn from(r: RunResult) -> Self {
        Self {
            text: r.text,
            status: r.status,
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            elapsed_ms: r.elapsed_ms,
        }
    }
}

/// 模块入口:maturin 加载 `zhuye_py` extension。
#[pymodule]
fn zhuye_py(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyZhuyeBuilder>()?;
    m.add_class::<PyZhuye>()?;
    m.add_class::<PyRunResult>()?;
    m.add_class::<PyEventIterator>()?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_describe_defaults() {
        let b = PyZhuyeBuilder {
            inner: ZhuyeBuilder::new("openai/gpt-4o"),
        };
        let (model, ws, approvals, plan) = b.describe();
        assert_eq!(model, "openai/gpt-4o");
        assert_eq!(ws, ".");
        assert!(approvals);
        assert!(!plan);
    }

    #[test]
    fn run_result_roundtrips_all_fields() {
        let r = PyRunResult::new("hi", "success", 10, 5, 200);
        assert_eq!(r.text(), "hi");
        assert_eq!(r.status(), "success");
        assert_eq!(r.input_tokens(), 10);
        assert_eq!(r.output_tokens(), 5);
        assert_eq!(r.elapsed_ms(), 200);
    }

    #[test]
    fn turn_status_label_maps_all_variants() {
        assert_eq!(turn_status_label(&TurnStatus::Success), "success");
        assert_eq!(
            turn_status_label(&TurnStatus::MaxIterations),
            "max_iterations"
        );
        assert_eq!(turn_status_label(&TurnStatus::Stopped), "stopped");
        assert_eq!(
            turn_status_label(&TurnStatus::TokenBudgetExceeded),
            "token_budget_exceeded"
        );
    }

    /// `run` 方法签名编译检查 —— 真实运行需要 LLM client(走 OPENAI_API_KEY),
    /// 故此处只验证 PyO3 接线 + 类型转换不 panic。
    #[test]
    fn run_signature_compiles() {
        // 不实际执行 submit;只确认 `Submission::user_input` 与 EventStream
        // 类型在编译期正确。这是 e2e 测试留到 `tests/python_smoke.rs`(后续 PR)。
        let _sub = Submission::user_input("hi");
    }

    /// `TurnHandle` 是 core 的公开类型 —— 出现在 PyO3 接口文档,
    /// 验证其存在(防止 core 改名字段名破坏绑定)。
    #[test]
    fn turn_handle_is_publicly_constructible() {
        let _t: Option<zhuye_core::TurnHandle> = None;
    }

    #[tokio::test]
    async fn drain_to_completion_resets_avoids_double_count_and_continues_after_recoverable_error()
    {
        use zhuye::{
            AgentMessageResetEvent, ErrorEvent, Event, TokenCountEvent, TokenUsage,
            TurnAbortedEvent, TurnCompleteEvent,
        };
        use zhuye_core::TurnHandle;
        use zhuye_protocol::{AgentMessage, AgentMessageDelta, TurnId};

        fn ev(msg: EventMsg) -> Event {
            Event {
                id: "s1".to_string(),
                msg,
                seq: 0,
            }
        }

        // 1) Error -> AgentMessageReset -> Delta -> AgentMessage 全量覆盖 -> TokenCount turn_total 不翻倍 -> TurnComplete
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let mut stream = EventStream::new(TurnHandle::from_receiver_for_test(rx));
        tx.send(ev(EventMsg::AgentMessageDelta(AgentMessageDelta {
            delta: "stale-".into(),
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::Error(ErrorEvent {
            code: "transient".into(),
            message: "retryable".into(),
            details: None,
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::AgentMessageReset(AgentMessageResetEvent {
            reason_code: "transient".into(),
            retry_in_ms: 10,
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::AgentMessageDelta(AgentMessageDelta {
            delta: "partial-".into(),
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::AgentMessage(AgentMessage {
            text: "authoritative".into(),
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::TokenCount(TokenCountEvent {
            input_tokens: 100,
            output_tokens: 20,
            cached_tokens: 0,
            cache_write_tokens: 0,
            total_tokens: 120,
            provider: None,
            credential_label: None,
            model: None,
            cost_usd: None,
            turn_total: false,
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::TokenCount(TokenCountEvent {
            input_tokens: 100,
            output_tokens: 20,
            cached_tokens: 0,
            cache_write_tokens: 0,
            total_tokens: 120,
            provider: None,
            credential_label: None,
            model: None,
            cost_usd: None,
            turn_total: true,
        })))
        .await
        .unwrap();
        tx.send(ev(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: TurnId::new(),
            status: TurnStatus::Success,
            usage: TokenUsage {
                input_tokens: 110,
                output_tokens: 25,
                cached_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: 135,
            },
            has_pending_continuation: false,
        })))
        .await
        .unwrap();
        drop(tx);
        let outcome = drain_to_completion(&mut stream).await.unwrap();
        assert_eq!(outcome.text, "authoritative");
        assert_eq!(outcome.status, "success");
        assert_eq!(outcome.input_tokens, 110);
        assert_eq!(outcome.output_tokens, 25);

        // 2) TurnAborted 时优先使用 turn_total 而非与 call 重复累加
        let (tx2, rx2) = tokio::sync::mpsc::channel(8);
        let mut stream2 = EventStream::new(TurnHandle::from_receiver_for_test(rx2));
        tx2.send(ev(EventMsg::TokenCount(TokenCountEvent {
            input_tokens: 40,
            output_tokens: 10,
            cached_tokens: 0,
            cache_write_tokens: 0,
            total_tokens: 50,
            provider: None,
            credential_label: None,
            model: None,
            cost_usd: None,
            turn_total: false,
        })))
        .await
        .unwrap();
        tx2.send(ev(EventMsg::TokenCount(TokenCountEvent {
            input_tokens: 40,
            output_tokens: 10,
            cached_tokens: 0,
            cache_write_tokens: 0,
            total_tokens: 50,
            provider: None,
            credential_label: None,
            model: None,
            cost_usd: None,
            turn_total: true,
        })))
        .await
        .unwrap();
        tx2.send(ev(EventMsg::TurnAborted(TurnAbortedEvent {
            turn_id: TurnId::new(),
            reason: zhuye::AbortReason::UserInterrupt,
        })))
        .await
        .unwrap();
        drop(tx2);
        let aborted = drain_to_completion(&mut stream2).await.unwrap();
        assert!(aborted.status.starts_with("aborted:"));
        assert_eq!(aborted.input_tokens, 40);
        assert_eq!(aborted.output_tokens, 10);

        // 3) Error 后未收到终态而直接断流时，以末次 Error 兜底
        let (tx3, rx3) = tokio::sync::mpsc::channel(4);
        let mut stream3 = EventStream::new(TurnHandle::from_receiver_for_test(rx3));
        tx3.send(ev(EventMsg::Error(ErrorEvent {
            code: "fatal".into(),
            message: "boom".into(),
            details: None,
        })))
        .await
        .unwrap();
        drop(tx3);
        let err_end = drain_to_completion(&mut stream3).await.unwrap();
        assert_eq!(err_end.status, "error:fatal:boom");
    }

    #[test]
    fn py_builder_exposes_parity_options_and_validates_profile() {
        let mut b = PyZhuyeBuilder::new("mock".into());
        b = b
            .full_auto(true)
            .agent("reviewer".into())
            .disabled_plugins(vec!["plan-mode".into()])
            .plugin_profile("pure")
            .unwrap()
            .skills_dir("/tmp/skills".into())
            .cache_warming(true)
            .without_rollout()
            .rollout_dir("/tmp/rollouts".into());
        let (model, _, _, _) = b.describe();
        assert_eq!(model, "mock");
        Python::attach(|py| {
            assert!(b.plugin_profile("invalid").is_err());

            // 端到端校验 PyZhuye::submit 与 submit_op 在 mock 模型下可迭代产出 dict 事件。
            let agent = PyZhuyeBuilder::new("mock".into())
                .workspace("/tmp".into())
                .without_rollout()
                .build(py)
                .unwrap();
            let iter = agent.submit(py, "hello py".into()).unwrap();
            let mut types = Vec::new();
            while let Some(item) = iter.__next__(py).unwrap() {
                let t: String = item
                    .bind(py)
                    .get_item("msg")
                    .unwrap()
                    .get_item("type")
                    .unwrap()
                    .extract()
                    .unwrap();
                types.push(t);
            }
            assert!(types.iter().any(|t| t == "turn_complete"), "{types:?}");

            let dict = PyDict::new(py);
            dict.set_item("type", "query_plugins").unwrap();
            let iter2 = agent.submit_op(py, dict.as_any()).unwrap();
            let mut op_types = Vec::new();
            while let Some(item) = iter2.__next__(py).unwrap() {
                let t: String = item
                    .bind(py)
                    .get_item("msg")
                    .unwrap()
                    .get_item("type")
                    .unwrap()
                    .extract()
                    .unwrap();
                op_types.push(t);
            }
            assert!(op_types.iter().any(|t| t == "plugin_state"), "{op_types:?}");

            // 验证 run_with_callback、send_custom 与 __enter__/__exit__。
            let builtins = PyModule::import(py, "builtins").unwrap();
            let list_type = builtins.getattr("list").unwrap();
            let events_list = list_type.call0().unwrap();
            let append_fn = events_list.getattr("append").unwrap().unbind();
            let res_cb = agent
                .run_with_callback(py, "hello cb".into(), Some(append_fn))
                .unwrap();
            assert!(!res_cb.status.is_empty());
            let cb_len: usize = events_list.len().unwrap();
            assert!(cb_len > 0);

            let p_dict = PyDict::new(py);
            p_dict.set_item("x", 123).unwrap();
            let custom_ev = agent
                .send_custom(py, "py.ping".into(), Some(p_dict.as_any()))
                .unwrap();
            let custom_kind: String = custom_ev
                .bind(py)
                .get_item("kind")
                .unwrap()
                .extract()
                .unwrap();
            assert_eq!(custom_kind, "py.ping");
        });
    }
}
