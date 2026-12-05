//! 运行时配置构造器:tracing 初始化（其余共享装配逻辑收敛至 `zhuye_session`）。

use std::io::IsTerminal;

use tracing_subscriber::{EnvFilter, fmt, prelude::*};

pub(crate) use zhuye_session::{
    apply_coordinator_from_config, build_sanitizer, build_telemetry_sink,
};

static OTEL_GUARD: std::sync::OnceLock<zhuye_config::ExporterGuard> = std::sync::OnceLock::new();

/// v1.3: 若 `[analytics] enabled = true`,先 `init_exporter` 设置全局
/// TracerProvider,再把 `OpenTelemetryLayer` 加入 registry,这样业务侧
/// `#[tracing::instrument]` / `tracing::info_span!` 自动转 OTLP span。
pub(crate) fn init_tracing(analytics: Option<&zhuye_config::AnalyticsSection>) {
    // 启动 OTLP exporter;失败则降级(仅 init_tracing 内 warn,agent 不阻塞)。
    let otel_guard = analytics.and_then(zhuye_config::init_exporter);

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn,zhuye=info"));
    // stderr 非 tty(被 SDK / scheduler 管道捕获)时不输出 ANSI
    // 颜色码 —— 此前常驻服务进程每次 spawn serve 都收到带色码的日志,
    // 混入日志聚合后不可读。tty 交互场景保持彩色。
    let ansi = std::io::stderr().is_terminal();
    let fmt_layer = fmt::layer().with_writer(std::io::stderr).with_ansi(ansi);
    // 仅在 OTLP 启用时挂 OpenTelemetryLayer,避免空 subscriber 增加开销。
    let otel_layer = otel_guard
        .as_ref()
        .map(|g| tracing_opentelemetry::layer().with_tracer(g.tracer("zhuye")));

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .with(otel_layer)
        .try_init();

    // 把 guard 泄漏到进程全局,确保 agent 主循环退出前不会 drop。
    if let Some(g) = otel_guard {
        let _ = OTEL_GUARD.set(g);
    }
}
