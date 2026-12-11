//! 共享可观测性与脱敏装配：`Sanitizer`、`TelemetrySink` 与 `ActivityLogger`。

use std::path::Path;
use std::sync::Arc;

use zhuye_config::{SanitizeSection, TelemetrySection, ZhuyeConfig};
use zhuye_core::AgentThread;
use zhuye_telemetry::{
    ActivityLogger, LangfuseConfig, LangfuseExporter, TelemetrySink, TelemetryWriteConfig,
    pump_events,
};
use zhuye_tools::{SanitizeConfig, Sanitizer};

/// `[sanitize]` 配置段 → `Sanitizer`（正则解析失败时 warn 并回退默认规则，不阻塞启动）。
pub fn build_sanitizer(section: Option<&SanitizeSection>) -> Arc<Sanitizer> {
    let cfg = SanitizeConfig {
        enabled: section.and_then(|s| s.enabled),
        marker: section.and_then(|s| s.marker.clone()),
        disable_default_patterns: section.and_then(|s| s.disable_default_patterns),
        extra_patterns: section.and_then(|s| s.extra_patterns.clone()),
        pii: section.and_then(|s| s.pii.clone()),
    };
    match Sanitizer::from_config(&cfg) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "[sanitize] 配置解析失败,fallback 到默认 10-pattern"
            );
            Arc::new(Sanitizer::with_defaults())
        }
    }
}

/// `[telemetry]` 配置段 → 本地 `TelemetrySink`（可选挂载 Langfuse 云导出器）。
///
/// `traces_dir_override` 优先级高于 `[telemetry].dir` 与默认 `~/.zhuye/traces`。
pub fn build_telemetry_sink(
    cfg: &ZhuyeConfig,
    traces_dir_override: Option<&Path>,
) -> Option<Arc<TelemetrySink>> {
    let default_section = TelemetrySection::default();
    let section = cfg.telemetry.as_ref().unwrap_or(&default_section);
    if !section.is_enabled() {
        return None;
    }
    let base_dir = traces_dir_override
        .map(Path::to_path_buf)
        .or_else(|| section.dir.clone())
        .unwrap_or_else(|| zhuye_telemetry::resolve_traces_dir(None));
    let session_id = uuid::Uuid::new_v4().to_string();
    let write_cfg = TelemetryWriteConfig {
        redact: section.should_redact(),
        max_bytes: section
            .max_bytes
            .map_or(zhuye_telemetry::model::MAX_FIELD_CHARS, |n| n as usize),
    };
    let sink = TelemetrySink::new_with_config(
        base_dir,
        session_id,
        write_cfg,
        section.should_record_tool_schemas(),
    );

    if let Some(lf) = cfg.hooks.langfuse_tracker.as_ref()
        && lf.enabled.unwrap_or(false)
        && let (Some(endpoint), Some(pk), Some(sk)) = (
            lf.endpoint.as_ref(),
            lf.public_key.as_ref(),
            lf.secret_key.as_ref(),
        )
        && !endpoint.is_empty()
        && !pk.is_empty()
        && !sk.is_empty()
    {
        let lf_cfg = LangfuseConfig {
            endpoint: endpoint.clone(),
            public_key: pk.clone(),
            secret_key: sk.clone(),
            batch_size: 64,
        };
        let exporter = LangfuseExporter::start(Some(lf_cfg));
        sink.set_langfuse(exporter);
        tracing::info!(endpoint = %endpoint, "langfuse cloud exporter 已启用");
    }

    Some(sink)
}

/// `[telemetry].activity`（默认开启）启用时构建进程内 `ActivityLogger` 实例。
pub fn maybe_build_activity_logger(cfg: &ZhuyeConfig) -> Option<Arc<ActivityLogger>> {
    let enabled = cfg.telemetry.as_ref().is_none_or(|t| t.activity_enabled());
    if !enabled {
        tracing::info!("[telemetry].activity=false: audit logger disabled");
        return None;
    }
    Some(ActivityLogger::with_default_home())
}

/// `[telemetry].activity`（默认开启）启用时启动后台审计日志写入任务。
///
/// 供不经过 `SessionEventBus` 的库门面路径按需消费会话订阅事件；
/// 若未处于 Tokio 运行时内则返回 `None`。
pub fn maybe_spawn_activity_logger(
    thread: &Arc<AgentThread>,
    cfg: &ZhuyeConfig,
) -> Option<tokio::task::JoinHandle<()>> {
    let logger = maybe_build_activity_logger(cfg)?;
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("Tokio runtime absent; skipping background activity logger");
        return None;
    };
    let rx = thread.subscribe_session();
    Some(handle.spawn(pump_events(logger, rx)))
}
