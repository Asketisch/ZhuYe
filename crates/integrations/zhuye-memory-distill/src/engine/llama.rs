//! 基于 `llama-cpp-2` 的真实端侧 GGUF 推理引擎（仅 `local-llm` feature 下编译）。
//!
//! 关键工程契约：
//! 1. **日志隔离**：构造引擎前调用 `send_logs_to_tracing`，杜绝 C++/ggml 输出污染 MCP stdio；
//! 2. **专用推理线程 + 懒加载 + 空闲卸载**：`LlamaContext` 非 `Sync`，模型与上下文全部滞留在单一
//!    后台工作线程栈内，首次推理时才加载权重，超过 `idle_unload_secs` 自动释放；
//! 3. **LFM2 混合架构状态清理**：每次生成前调用 `ctx.clear_kv_cache()`（底层调用
//!    `llama_memory_clear(mem, true)`）彻底清空卷积与注意力历史，防止跨请求串扰；
//! 4. **GBNF 语法约束采样**：通过 `json_schema_to_grammar` 锁定输出为合法 JSON。

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::{LogOptions, json_schema_to_grammar, send_logs_to_tracing};
use parking_lot::Mutex;
use serde_json::Value;

use crate::DistillError;
use crate::config::MemoryDistillConfig;
use crate::engine::{DistillEngine, EngineStatus};

struct GenerateRequest {
    system_prompt: String,
    user_prompt: String,
    json_schema: String,
    max_tokens: u32,
    reply: mpsc::SyncSender<Result<Value, DistillError>>,
}

enum WorkerCmd {
    Generate(GenerateRequest),
    Unload,
    Shutdown,
}

#[derive(Debug)]
struct SharedTelemetry {
    loaded: AtomicBool,
    hybrid_arch: Mutex<Option<bool>>,
    last_error: Mutex<Option<String>>,
    inference_count: AtomicU64,
    last_latency_ms: Mutex<Option<u64>>,
}

/// `llama-cpp-2` 端侧推理引擎封装。
pub struct LlamaDistillEngine {
    cfg: MemoryDistillConfig,
    tx: mpsc::Sender<WorkerCmd>,
    telemetry: Arc<SharedTelemetry>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LlamaDistillEngine {
    /// 创建引擎并拉起专用推理工作线程（模型本身延迟到首次推理时加载）。
    pub fn new(cfg: MemoryDistillConfig) -> Self {
        static LOG_REDIRECTED: std::sync::Once = std::sync::Once::new();
        LOG_REDIRECTED.call_once(|| {
            // 修复原因/依据：llama.cpp 默认向 stderr/stdout 打日志，在 MCP stdio 模式下会撕裂
            // JSON-RPC 帧；必须在任何模型加载前重定向到 tracing（tracing 仅写 stderr）。
            send_logs_to_tracing(LogOptions::default().with_logs_enabled(true));
        });

        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let telemetry = Arc::new(SharedTelemetry {
            loaded: AtomicBool::new(false),
            hybrid_arch: Mutex::new(None),
            last_error: Mutex::new(None),
            inference_count: AtomicU64::new(0),
            last_latency_ms: Mutex::new(None),
        });

        let worker_cfg = cfg.clone();
        let worker_tel = Arc::clone(&telemetry);
        let handle = std::thread::Builder::new()
            .name("zhuye-lfm-worker".to_string())
            .spawn(move || run_worker(worker_cfg, rx, worker_tel))
            .ok();

        Self {
            cfg,
            tx,
            telemetry,
            worker: Mutex::new(handle),
        }
    }
}

impl Drop for LlamaDistillEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCmd::Shutdown);
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
    }
}

impl DistillEngine for LlamaDistillEngine {
    fn generate_json(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        json_schema: &str,
        max_tokens: u32,
    ) -> Result<Value, DistillError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::Generate(GenerateRequest {
                system_prompt: system_prompt.to_string(),
                user_prompt: user_prompt.to_string(),
                json_schema: json_schema.to_string(),
                max_tokens,
                reply: reply_tx,
            }))
            .map_err(|_| DistillError::Inference("推理工作线程已退出".into()))?;
        reply_rx
            .recv()
            .map_err(|_| DistillError::Inference("等待推理响应失败：通道已关闭".into()))?
    }

    fn status(&self) -> EngineStatus {
        let accel = if cfg!(feature = "metal") {
            "metal"
        } else if cfg!(feature = "cuda") {
            "cuda"
        } else if cfg!(feature = "vulkan") {
            "vulkan"
        } else {
            "cpu"
        };
        let last_err = self.telemetry.last_error.lock().clone();
        EngineStatus {
            compiled_local_llm: true,
            ready: last_err.is_none()
                && self
                    .cfg
                    .model_path
                    .as_ref()
                    .is_some_and(|path| path.is_file()),
            model_loaded: self.telemetry.loaded.load(Ordering::Relaxed),
            backend: format!("llama-cpp-2({accel})"),
            model_path: self.cfg.model_path.clone(),
            unavailable_reason: last_err,
            inference_count: self.telemetry.inference_count.load(Ordering::Relaxed),
            last_latency_ms: *self.telemetry.last_latency_ms.lock(),
            hybrid_arch: *self.telemetry.hybrid_arch.lock(),
        }
    }

    fn unload(&self) {
        let _ = self.tx.send(WorkerCmd::Unload);
    }
}

fn run_worker(
    cfg: MemoryDistillConfig,
    rx: mpsc::Receiver<WorkerCmd>,
    telemetry: Arc<SharedTelemetry>,
) {
    let backend = match LlamaBackend::init() {
        Ok(b) => b,
        Err(e) => {
            *telemetry.last_error.lock() = Some(format!("初始化 llama.cpp backend 失败: {e}"));
            return;
        }
    };

    loop {
        let first_req = match rx.recv() {
            Ok(WorkerCmd::Generate(req)) => req,
            Ok(WorkerCmd::Unload) => continue,
            Ok(WorkerCmd::Shutdown) | Err(_) => break,
        };

        let Some(model_path) = cfg.model_path.as_ref() else {
            let _ = first_req.reply.send(Err(DistillError::ModelUnavailable(
                "未配置 model_path".into(),
            )));
            continue;
        };

        let model_params = LlamaModelParams::default().with_n_gpu_layers(cfg.n_gpu_layers);
        let model = match LlamaModel::load_from_file(&backend, model_path, &model_params) {
            Ok(m) => m,
            Err(e) => {
                let msg = format!("加载 GGUF 模型失败 ({}): {e}", model_path.display());
                *telemetry.last_error.lock() = Some(msg.clone());
                let _ = first_req
                    .reply
                    .send(Err(DistillError::ModelUnavailable(msg)));
                continue;
            }
        };

        let n_batch = 512u32.min(cfg.ctx_size);
        let threads = cfg.effective_threads();
        let ctx_params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(cfg.ctx_size))
            .with_n_batch(n_batch)
            .with_n_ubatch(n_batch)
            .with_n_threads(threads)
            .with_n_threads_batch(threads);

        let mut ctx = match model.new_context(&backend, ctx_params) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("创建 llama_context 失败: {e}");
                *telemetry.last_error.lock() = Some(msg.clone());
                let _ = first_req.reply.send(Err(DistillError::Inference(msg)));
                continue;
            }
        };

        *telemetry.last_error.lock() = None;
        *telemetry.hybrid_arch.lock() = Some(model.is_hybrid() || model.is_recurrent());
        telemetry.loaded.store(true, Ordering::Relaxed);
        tracing::info!(
            model = %model_path.display(),
            hybrid = model.is_hybrid(),
            n_ctx = ctx.n_ctx(),
            "已加载本地 GGUF 记忆沉淀模型"
        );

        // 先处理唤醒本次加载的首个请求。
        handle_generate(&cfg, &model, &mut ctx, first_req, &telemetry);

        // 模型常驻内循环：超过 idle_unload_secs 自动跳出以释放权重与 KV/递推状态。
        let idle_timeout =
            (cfg.idle_unload_secs > 0).then(|| Duration::from_secs(cfg.idle_unload_secs));
        loop {
            let next_cmd = match idle_timeout {
                Some(wait) => match rx.recv_timeout(wait) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        tracing::info!("本地记忆沉淀模型空闲超时，释放内存");
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        telemetry.loaded.store(false, Ordering::Relaxed);
                        return;
                    }
                },
                None => match rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => {
                        telemetry.loaded.store(false, Ordering::Relaxed);
                        return;
                    }
                },
            };

            match next_cmd {
                WorkerCmd::Generate(req) => {
                    handle_generate(&cfg, &model, &mut ctx, req, &telemetry);
                }
                WorkerCmd::Unload => {
                    tracing::info!("收到显式卸载指令，释放本地 GGUF 模型内存");
                    break;
                }
                WorkerCmd::Shutdown => {
                    telemetry.loaded.store(false, Ordering::Relaxed);
                    return;
                }
            }
        }

        drop(ctx);
        drop(model);
        telemetry.loaded.store(false, Ordering::Relaxed);
    }
}

fn handle_generate(
    cfg: &MemoryDistillConfig,
    model: &LlamaModel,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    req: GenerateRequest,
    telemetry: &Arc<SharedTelemetry>,
) {
    let started = Instant::now();
    let res = run_constrained_generation(
        cfg,
        model,
        ctx,
        &req.system_prompt,
        &req.user_prompt,
        &req.json_schema,
        req.max_tokens,
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if res.is_ok() {
        telemetry.inference_count.fetch_add(1, Ordering::Relaxed);
        *telemetry.last_latency_ms.lock() = Some(elapsed_ms);
    }
    let _ = req.reply.send(res);
}

fn run_constrained_generation(
    cfg: &MemoryDistillConfig,
    model: &LlamaModel,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    system_prompt: &str,
    user_prompt: &str,
    json_schema: &str,
    max_tokens: u32,
) -> Result<Value, DistillError> {
    // 修复原因/依据：LFM2/LFM2.5 含 10 层卷积递推状态与 6 层注意力块；每次独立沉淀前
    // 必须调用 clear_kv_cache（底层调用 llama_memory_clear(mem, true)）清零全量状态。
    ctx.clear_kv_cache();

    let tmpl = model
        .chat_template(None)
        .or_else(|_| LlamaChatTemplate::new("chatml"))
        .map_err(|e| DistillError::Inference(format!("获取 ChatML 模板失败: {e}")))?;

    let messages = vec![
        LlamaChatMessage::new("system".to_string(), system_prompt.to_string())
            .map_err(|e| DistillError::Inference(format!("构造 system 消息失败: {e}")))?,
        LlamaChatMessage::new("user".to_string(), user_prompt.to_string())
            .map_err(|e| DistillError::Inference(format!("构造 user 消息失败: {e}")))?,
    ];
    let formatted = model
        .apply_chat_template(&tmpl, &messages, true)
        .map_err(|e| DistillError::Inference(format!("渲染对话模板失败: {e}")))?;

    let vocab = model.vocab();
    let mut tokens = vocab.tokenize(formatted.as_bytes(), true, true);
    if tokens.is_empty() {
        return Err(DistillError::Inference("分词结果为空".into()));
    }

    let n_ctx = ctx.n_ctx() as usize;
    let gen_budget = (max_tokens as usize).min(n_ctx / 2).max(64);
    let max_prompt_tokens = n_ctx.saturating_sub(gen_budget);
    if max_prompt_tokens == 0 {
        return Err(DistillError::Inference(
            "上下文窗口过小，无法容纳推理".into(),
        ));
    }
    if tokens.len() > max_prompt_tokens {
        // 截断超长前置输入并保留提示词尾部（通常包含任务指令与闭合标签）。
        let keep_head = max_prompt_tokens / 3;
        let keep_tail = max_prompt_tokens - keep_head;
        let tail_start = tokens.len() - keep_tail;
        let mut trimmed = Vec::with_capacity(max_prompt_tokens);
        trimmed.extend_from_slice(&tokens[..keep_head]);
        trimmed.extend_from_slice(&tokens[tail_start..]);
        tokens = trimmed;
    }

    let n_batch = ctx.n_batch().max(1) as usize;
    let mut batch = LlamaBatch::new(n_batch, 1);
    let last_prompt_idx = tokens.len() - 1;
    let mut pos = 0_i32;

    for chunk in tokens.chunks(n_batch) {
        batch.clear();
        for token in chunk {
            let need_logits = (pos as usize) == last_prompt_idx;
            batch
                .add(*token, pos, &[0], need_logits)
                .map_err(|e| DistillError::Inference(format!("填充 batch 失败: {e}")))?;
            pos += 1;
        }
        ctx.decode(&mut batch)
            .map_err(|e| DistillError::Inference(format!("prompt decode 失败: {e}")))?;
    }

    let grammar_str = json_schema_to_grammar(json_schema)
        .map_err(|e| DistillError::Inference(format!("JSON Schema 转 GBNF 失败: {e}")))?;
    let grammar_sampler = LlamaSampler::grammar(model, &grammar_str, "root")
        .map_err(|e| DistillError::Inference(format!("初始化 GBNF 采样器失败: {e}")))?;

    let mut sampler = if cfg.temperature <= 0.01 {
        LlamaSampler::chain_simple([
            LlamaSampler::penalties(vocab.n_tokens(), 64, cfg.repeat_penalty, 0.0, 0.0),
            grammar_sampler,
            LlamaSampler::greedy(),
        ])
    } else {
        LlamaSampler::chain_simple([
            LlamaSampler::penalties(vocab.n_tokens(), 64, cfg.repeat_penalty, 0.0, 0.0),
            grammar_sampler,
            LlamaSampler::top_k(cfg.top_k),
            LlamaSampler::temp(cfg.temperature),
            LlamaSampler::dist(42),
        ])
    };

    let mut raw_bytes: Vec<u8> = Vec::with_capacity(512);
    for _ in 0..gen_budget {
        let token = sampler.sample(ctx, batch.n_tokens() - 1);
        sampler.accept(token);
        if vocab.is_eog(token) {
            break;
        }
        let piece = vocab.token_to_piece(token, false, None);
        raw_bytes.extend_from_slice(&piece);

        batch.clear();
        batch
            .add(token, pos, &[0], true)
            .map_err(|e| DistillError::Inference(format!("生成步 batch 失败: {e}")))?;
        pos += 1;
        ctx.decode(&mut batch)
            .map_err(|e| DistillError::Inference(format!("生成步 decode 失败: {e}")))?;
    }

    let output_text = String::from_utf8_lossy(&raw_bytes).trim().to_string();
    serde_json::from_str::<Value>(&output_text).map_err(|e| {
        DistillError::Inference(format!("GBNF 输出反序列化 JSON 失败 ({e}): {output_text}"))
    })
}
