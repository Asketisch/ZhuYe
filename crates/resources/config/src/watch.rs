//! 热重载:基于 `notify` 监听配置文件变更,debounce 后重新加载,
//! 通过 `tokio::sync::watch` 通知订阅者。
//!
//! ## 使用方式
//! ```ignore
//! let initial = ZhuyeConfig::load_default();   // 初始加载
//! let watcher = ConfigWatcher::spawn(path, initial)?;  // 启动监听
//! let mut rx = watcher.subscribe();              // 订阅变更
//! // 在另一个 task 里:
//! while rx.changed().await.is_ok() {             // 等待变更通知
//!     let new_cfg = rx.borrow().clone();         // 取新配置
//!     // ... 用 new_cfg 重建 provider client
//! }
//! ```
//!
//! ## 生命周期
//! `ConfigWatcher` 持有 `notify::RecommendedWatcher` + 后台 tokio task。
//! `Drop` 时 fs sender 关闭 → 桥接 thread 退出 → 异步 channel 关闭 → task 自然结束。
//!
//! ## Polling 兜底(v0.2.1)
//! macOS FSEvents 在快速连续 save 场景下偶发漏事件,250ms debounce 无法挽救。
//! 后台 `tokio::time::interval` 每 60s 主动 `load_from_file` 一次,与上次
//! 内容 hash 不同才推 watch channel —— 避免无变更时的无意义广播。
//! 生产用 `ConfigWatcher::spawn`(60s),测试用 `spawn_with_poll` 短间隔。

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher, event::EventKind};
use tokio::sync::watch;

use crate::error::ConfigError;
use crate::schema::ZhuyeConfig;

/// debounce 窗口 —— 编辑器保存通常触发多次 fs 事件(先 truncate 再 write)。
const DEBOUNCE: Duration = Duration::from_millis(250);

/// 重载后叠加在磁盘配置之上的覆盖层(CLI 启动参数等运行时覆盖)。
///
/// 修复原因/依据:`--disable-plugin` / `--plugin-profile` 只在启动时写进内存里的
/// `initial` 配置,磁盘上并没有。watcher 的 `try_reload` 拿「磁盘配置」与
/// 「含 CLI 覆盖的 initial」做 `!=` 比较,二者必然不等,于是 60s polling tick
/// 或 `.zhuye/` 目录内任意 fs 事件都会广播一次「伪变更」,热重载随后用不含 CLI
/// 覆盖的磁盘配置把被 `--disable-plugin` 禁用的插件重新挂回来(表现为运行
/// 一分钟后 `/prompt list` 在 smart-prompt 已禁用时仍正常应答)。重载时先套
/// 同一份覆盖层再比较,CLI 覆盖就不会被磁盘配置冲掉。
pub type ConfigOverlay = std::sync::Arc<dyn Fn(&mut ZhuyeConfig) + Send + Sync>;

/// polling 兜底周期 —— FSEvents 漏事件时仍能检测配置变更(v0.2.1 引入)。
const POLL_FALLBACK: Duration = Duration::from_secs(60);

/// 文件变更时通过 `watch` channel 派发新配置。
/// 解析失败时保持上一个有效值并 `tracing::warn`。
pub struct ConfigWatcher {
    rx: watch::Receiver<ZhuyeConfig>,
    /// 持有 watcher + 后台 task;Drop 后整个链路关闭。字段本身不直接读。
    #[allow(dead_code)]
    handle: WatcherHandle,
}

/// 持有底层 watcher + tokio task;`Drop` 后整个热重载链路关闭。
pub struct WatcherHandle {
    _watcher: RecommendedWatcher,
    _task: tokio::task::JoinHandle<()>,
}

impl ConfigWatcher {
    /// 启动一个 watcher,监听 `path` 所在目录(非递归),默认 60s polling 兜底。
    /// 初始值由调用者提供 (通常 `ZhuyeConfig::load_default()`)。
    pub fn spawn(path: PathBuf, initial: ZhuyeConfig) -> Result<Self, ConfigError> {
        Self::spawn_with_poll(path, initial, POLL_FALLBACK)
    }

    /// 同 `spawn`,但显式指定 polling 周期(测试用短间隔验证兜底路径)。
    pub fn spawn_with_poll(
        path: PathBuf,
        initial: ZhuyeConfig,
        poll_interval: Duration,
    ) -> Result<Self, ConfigError> {
        Self::spawn_with_overlay(path, initial, poll_interval, None)
    }

    /// 同 `spawn`,并在每次重载后把 `overlay` 叠加到磁盘配置上再比较 / 广播,
    /// 使 CLI 启动参数等运行时覆盖在热重载后依旧生效(见 [`ConfigOverlay`])。
    pub fn spawn_with_overlay(
        path: PathBuf,
        initial: ZhuyeConfig,
        poll_interval: Duration,
        overlay: Option<ConfigOverlay>,
    ) -> Result<Self, ConfigError> {
        let (cfg_tx, cfg_rx) = watch::channel(initial);
        let (fs_tx, fs_rx) = mpsc::channel::<()>();

        let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |_res| {
            // 不关心事件类型,只关心「文件变更过」。
            let _ = fs_tx.send(());
        })
        .map_err(|e| ConfigError::Watch(e.to_string()))?;

        let parent: PathBuf = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        // 监听父目录(非递归) —— 这样 vim 等"rename+create"保存风格也能捕获。
        watcher
            .watch(&parent, RecursiveMode::NonRecursive)
            .map_err(|e| ConfigError::Watch(e.to_string()))?;

        let task = tokio::spawn(run_debounce_loop(
            fs_rx,
            path,
            cfg_tx,
            poll_interval,
            overlay,
        ));

        Ok(Self {
            rx: cfg_rx,
            handle: WatcherHandle {
                _watcher: watcher,
                _task: task,
            },
        })
    }

    /// 当前配置快照(便宜)。
    pub fn current(&self) -> ZhuyeConfig {
        self.rx.borrow().clone()
    }

    /// 拿一个新的订阅 receiver;每次调用独立。
    pub fn subscribe(&self) -> watch::Receiver<ZhuyeConfig> {
        self.rx.clone()
    }
}

async fn run_debounce_loop(
    fs_rx: mpsc::Receiver<()>,
    path: PathBuf,
    cfg_tx: watch::Sender<ZhuyeConfig>,
    poll_interval: Duration,
    overlay: Option<ConfigOverlay>,
) {
    // std mpsc -> tokio mpsc 桥接,放在 blocking thread 避免阻塞 reactor。
    let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    std::thread::spawn(move || {
        // 收到事件就转发;fs_tx drop 后这里 recv() 返回 Err,thread 退出。
        while fs_rx.recv().is_ok() {
            if async_tx.send(()).is_err() {
                break;
            }
        }
    });

    // 后台 polling 兜底 FSEvents 漏事件;`Skip` 行为避免 load 阻塞时堆积。
    let mut poll = tokio::time::interval(poll_interval);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // 跳过第一次立即 tick,只在稳定后才开始比较。
    poll.tick().await;

    loop {
        tokio::select! {
            // 优先 fs 事件路径 —— `biased` 确保 polling 不抢 debounce 时机。
            biased;
            // fs 事件:debounce 后 reload;`None` 表示 fs channel 关闭 → 退出。
            fs_ev = async_rx.recv() => {
                if fs_ev.is_none() {
                    tracing::debug!("config watcher loop exited (fs channel closed)");
                    return;
                }
                tokio::time::sleep(DEBOUNCE).await;
                while async_rx.try_recv().is_ok() {}
                try_reload(&path, &cfg_tx, "fs", overlay.as_ref()).await;
            }
            // polling 兜底:周期 reload;结构变化才广播。
            _ = poll.tick() => {
                try_reload(&path, &cfg_tx, "poll", overlay.as_ref()).await;
            }
        }
    }
}

/// 尝试 reload 配置并在内容变化时广播。`source` 仅用于 log 区分 fs/poll 路径。
async fn try_reload(
    path: &Path,
    cfg_tx: &watch::Sender<ZhuyeConfig>,
    source: &str,
    overlay: Option<&ConfigOverlay>,
) {
    match crate::load::load_from_file(path) {
        Ok(mut new_cfg) => {
            if let Some(apply) = overlay {
                apply(&mut new_cfg);
            }
            // 修复原因/依据:此前用 `format!("{cfg:?}")` 算 hash 去重。`ZhuyeConfig`
            // 含 `HashMap` 字段(如 `[mcp_servers.<name>.env]`),每次重新解析都会分配
            // 新随机 seed 的 `HashMap`,2 个以上 key 时约 50% 概率输出不同遍历序;
            // `.zhuye/` 目录内任何运行时文件变动都会经父目录 watcher 触发 `try_reload`,
            // 导致等价配置被误判变化并广播空 diff reload,进而重建 ModelRegistry 里的
            // `MockClient`(脚本游标归零、单轮重复执行工具调用)。改为直接用
            // `PartialEq` 对比结构相等性(并在作用域结束立即释放 borrow Ref 再 send),
            // 彻底消除哈希随机序引起的虚假热重载。
            let changed = {
                let prev = cfg_tx.borrow();
                *prev != new_cfg
            };
            if changed {
                tracing::info!(path = %path.display(), "config reloaded ({source})");
                // 发送失败 = 所有 receiver 都 drop 了,主 loop 会在下次 fs/poll 退出。
                let _ = cfg_tx.send(new_cfg);
            } else {
                tracing::debug!(path = %path.display(), "config reload no-op (unchanged)");
            }
        }
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "config reload failed (keeping previous)"
            );
        }
    }
}

/// 用于测试:只探测一个事件(无需真 watcher)。
#[cfg(test)]
async fn drain_once(fs_rx: mpsc::Receiver<()>, cfg_tx: watch::Sender<ZhuyeConfig>, path: PathBuf) {
    let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    std::thread::spawn(move || {
        while fs_rx.recv().is_ok() {
            if async_tx.send(()).is_err() {
                break;
            }
        }
    });
    if async_rx.recv().await.is_some() {
        tokio::time::sleep(DEBOUNCE).await;
        while async_rx.try_recv().is_ok() {}
        if let Ok(new_cfg) = crate::load::load_from_file(&path) {
            let _ = cfg_tx.send(new_cfg);
        }
    }
}

/// 事件过滤器(供未来想精修 hot-reload 触发条件时复用)。
#[allow(dead_code)]
fn is_relevant(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn watcher_detects_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[active]\ngroup = \"anthropic\"\n").unwrap();

        let initial = ZhuyeConfig::default();
        let watcher = ConfigWatcher::spawn(path.clone(), initial).unwrap();

        // 改文件。
        fs::write(
            &path,
            "[active]\ngroup = \"openai\"\n\n[[model_group]]\nid = \"openai\"\nendpoint = \"openai\"\napi_key = \"sk-new\"\n",
        )
        .unwrap();

        // 等待 debounce + 处理。
        tokio::time::sleep(Duration::from_millis(600)).await;

        let cfg = watcher.current();
        assert_eq!(cfg.active.group.as_deref(), Some("openai"));
        assert_eq!(cfg.model_group[0].api_key.as_deref(), Some("sk-new"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_reload_keeps_previous_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[active]\ngroup = \"anthropic\"\n").unwrap();

        let initial = ZhuyeConfig::default();
        let watcher = ConfigWatcher::spawn(path.clone(), initial).unwrap();

        // 写入无效 TOML。
        fs::write(&path, "this is = = invalid = toml @@").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;

        // 默认初始值应当保留(因为 reload 失败)。
        let cfg = watcher.current();
        assert!(cfg.active.group.is_none());
    }

    #[tokio::test]
    async fn drain_once_helper_loads_new_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[active]\ngroup = \"anthropic\"\n").unwrap();

        let (fs_tx, fs_rx) = mpsc::channel::<()>();
        let (cfg_tx, mut cfg_rx) = watch::channel(ZhuyeConfig::default());

        let path_for_task = path.clone();
        let task = tokio::spawn(drain_once(fs_rx, cfg_tx, path_for_task));

        // 写文件 + 触发事件。
        fs::write(
            &path,
            "[active]\nprovider = \"openai\"\n[openai]\napi_key = \"sk-x\"\n",
        )
        .unwrap();
        fs_tx.send(()).unwrap();
        drop(fs_tx);

        // 等待 drain_once 完成(它收到 fs_rx 关闭后退出)。
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;

        let cfg = cfg_rx.borrow_and_update().clone();
        assert_eq!(cfg.active.group.as_deref(), Some("openai"));
        drop(cfg_rx); // suppress unused warning
    }

    #[test]
    fn is_relevant_classifier() {
        use notify::event::{CreateKind, ModifyKind, RemoveKind};
        assert!(is_relevant(&EventKind::Create(CreateKind::File)));
        assert!(is_relevant(&EventKind::Modify(ModifyKind::Any)));
        assert!(is_relevant(&EventKind::Remove(RemoveKind::File)));
        assert!(!is_relevant(&EventKind::Access(
            notify::event::AccessKind::Read
        )));
    }

    /// Polling 兜底路径在 fs 事件被忽略时仍能检测到配置变更。
    ///
    /// 在测试中我们无法模拟「FSEvents 漏事件」(macOS specific),改用短 poll
    /// 间隔验证 polling 路径自身能 load + send;fs 路径可能也会 fire,但本
    /// 测试**只断言 cfg 最终一致**,两条路径任一成功即可。
    #[tokio::test(flavor = "current_thread")]
    async fn poll_fallback_catches_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[active]\ngroup = \"anthropic\"\n").unwrap();

        let initial = ZhuyeConfig::default();
        // 50ms poll 间隔 —— 走 spawn_with_poll 显式 override。
        let watcher =
            ConfigWatcher::spawn_with_poll(path.clone(), initial, Duration::from_millis(50))
                .unwrap();

        // 改文件(模拟 reload 触发场景)。
        fs::write(
            &path,
            "[active]\ngroup = \"openai\"\n\n[[model_group]]\nid = \"openai\"\nendpoint = \"openai\"\napi_key = \"sk-poll\"\n",
        )
        .unwrap();

        // 等 500ms > 250ms debounce + 余量,任一路径(fs 或 poll)触发 reload 即可。
        tokio::time::sleep(Duration::from_millis(500)).await;

        let cfg = watcher.current();
        assert_eq!(cfg.active.group.as_deref(), Some("openai"));
        assert_eq!(cfg.model_group[0].api_key.as_deref(), Some("sk-poll"));
    }

    /// Polling 路径检测到变更时不会重复 send 同一配置(hash dedup)。
    ///
    /// 多个 poll tick 内若无文件变更,`try_reload` 应通过 hash 短路,避免
    /// 重复污染 watch channel 订阅者。
    #[tokio::test(flavor = "current_thread")]
    async fn poll_path_dedupes_unchanged_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // 初始文件 = openai;但 channel initial = default —— 第一次 poll 必触发 send。
        fs::write(&path, "[active]\ngroup = \"openai\"\n").unwrap();

        let initial = ZhuyeConfig::default();
        // 关键:把 watcher 绑到变量,否则 `.subscribe()` 后临时 drop,后台 task 被取消。
        let watcher =
            ConfigWatcher::spawn_with_poll(path.clone(), initial, Duration::from_millis(50))
                .unwrap();
        let mut rx = watcher.subscribe();

        // `watch::Receiver::clone()` 出来的 receiver 初始 `has_changed=true`,
        // 第一次 `changed().await` 立即返回(不是真等 send)。先 mark seen。
        let _ = rx.borrow_and_update();

        // 等 3 个 poll tick(150ms),让第一次 polling 把 file → openai cfg 推上来。
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 此时应有 1 个 unread send(openai cfg);drain 掉。
        let _ = rx.changed().await;
        assert_eq!(rx.borrow().active.group.as_deref(), Some("openai"));
        let _ = rx.borrow_and_update();

        // 再等几个 poll tick(文件未改),`changed()` 应一直等待(结构相等去重生效)。
        let no_change = tokio::time::timeout(Duration::from_millis(200), rx.changed()).await;
        assert!(
            no_change.is_err(),
            "polling should NOT re-send unchanged config (equality dedup broken)"
        );
    }

    /// 含多键 HashMap 的未修改配置反复 `try_reload` 不得产生虚假变更通知。
    ///
    /// 回归保护:`[mcp_servers.<name>.env]` 含 >=2 个 key 时,每次 `load_from_file`
    /// 都会新建不同随机 seed 的 `HashMap`;此前用 `format!("{cfg:?}")` 算 hash,
    /// 等价配置有 50%+ 概率被误判为变化。
    #[tokio::test(flavor = "current_thread")]
    async fn unchanged_config_with_hashmap_fields_never_false_triggers_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[mcp_servers.res]\ncommand = \"mock_mcp_server\"\n\n[mcp_servers.res.env]\nK1 = \"v1\"\nK2 = \"v2\"\nK3 = \"v3\"\nK4 = \"v4\"\n",
        )
        .unwrap();

        let initial = crate::load::load_from_file(&path).unwrap();
        let (cfg_tx, mut rx) = watch::channel(initial);
        let _ = rx.borrow_and_update();

        for i in 0..20 {
            try_reload(&path, &cfg_tx, "test", None).await;
            assert!(
                !rx.has_changed().unwrap(),
                "第 {i} 次 reload 等价配置不应触发变更通知"
            );
        }
    }

    /// 回归保护:initial 含 CLI 覆盖(磁盘没有)时,套同一份 overlay 的重载
    /// 不得产生虚假变更通知,也不得把 CLI 覆盖冲掉。
    #[tokio::test(flavor = "current_thread")]
    async fn overlay_keeps_cli_overrides_across_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "").unwrap();

        let overlay: ConfigOverlay = std::sync::Arc::new(|cfg: &mut ZhuyeConfig| {
            cfg.plugins.disabled_plugins.push("smart-prompt".into());
        });
        let mut initial = crate::load::load_from_file(&path).unwrap();
        overlay(&mut initial);
        let (cfg_tx, mut rx) = watch::channel(initial);
        let _ = rx.borrow_and_update();

        // 无 overlay:磁盘配置缺 CLI 覆盖 → 误判变更(旧缺陷的复现)。
        try_reload(&path, &cfg_tx, "test", None).await;
        assert!(rx.has_changed().unwrap(), "无 overlay 时应复现虚假变更");
        let _ = rx.borrow_and_update();

        // 有 overlay:不变更,且 CLI 禁用项仍在。
        let (cfg_tx, mut rx) = watch::channel({
            let mut c = crate::load::load_from_file(&path).unwrap();
            overlay(&mut c);
            c
        });
        let _ = rx.borrow_and_update();
        try_reload(&path, &cfg_tx, "test", Some(&overlay)).await;
        assert!(!rx.has_changed().unwrap(), "套 overlay 后不应有虚假变更");
        assert!(
            rx.borrow()
                .plugins
                .disabled_plugins
                .contains(&"smart-prompt".to_string())
        );
    }
}
