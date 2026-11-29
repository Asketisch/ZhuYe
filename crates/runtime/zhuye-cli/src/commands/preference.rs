//! `zhuye preference` —— 用户偏好的确认与查看(个性化审批门的用户侧)。
//!
//! 模型经 `preference` 工具观察到的偏好默认 pending:不注入、不生效。
//! 本命令是唯一的确认入口 —— 模型不能自我确认,审批门的意义就在
//! 「自动学的东西必须过用户」。与运行时共用
//! `$ZHUYE_HOME/preferences.json`,accept / reject 的改动在**下一 turn**
//! 即对 pre_loop 注入侧可见(注入侧每 turn 重读,不养进程内副本)。
//!
//! 状态机(`zhuye_memory::PreferenceStore`):
//! pending →(accept)→ active;pending →(reject)→ rejected(不再
//! 学习);forget 任意状态直接删除;active 偏好在值变化时自动退回
//! pending(偏好变了,旧确认不再适用)。

use anyhow::{Context, Result};
use zhuye_memory::{PreferenceStore, load_preferences, save_preferences};

/// `$ZHUYE_HOME/preferences.json`(与 bootstrap / preference 工具同源,
/// 经 `data_path_or_relative` 统一走 ZHUYE_HOME 口径)。
fn preferences_path() -> std::path::PathBuf {
    zhuye_config::data_path_or_relative(&["preferences.json"])
}

/// `zhuye preference ls` —— 列全部偏好与状态(审批门的待办视图)。
///
/// 必须能列出 pending 与 rejected:pending 是用户的待确认事项,
/// rejected 让用户看到「哪些观察已被永久忽略」。只列 active 会把
/// 审批门藏起来。
pub fn ls() -> Result<()> {
    let path = preferences_path();
    let store =
        load_preferences(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let prefs = store.all();
    if prefs.is_empty() {
        println!("(no preferences recorded)");
        return Ok(());
    }
    println!(
        "{key:<24}  {state:<8}  {obs:<6}  value",
        key = "key",
        state = "state",
        obs = "obs"
    );
    for p in prefs {
        println!(
            "{key:<24}  {state:<8}  {obs:<6}  {value}",
            key = p.key,
            state = p.status.as_str(),
            obs = p.observations,
            value = p.value,
        );
    }
    Ok(())
}

/// `zhuye preference accept <key>` —— 确认偏好(pending → active,生效注入)。
pub fn accept(key: &str) -> Result<()> {
    change(key, "accepted", |store| store.accept(key))
}

/// `zhuye preference reject <key>` —— 拒绝偏好(不再学习该 key)。
pub fn reject(key: &str) -> Result<()> {
    change(key, "rejected", |store| store.reject(key))
}

/// `zhuye preference forget <key>` —— 删除偏好(「忘掉这条」)。
pub fn forget(key: &str) -> Result<()> {
    change(key, "forgotten", |store| store.forget(key))
}

/// load → 变更 → save 的小事务。变更返回 false(无此 key / 状态已到位)
/// 时不写盘,打印 no-op 提示。
fn change(key: &str, label: &str, op: impl FnOnce(&mut PreferenceStore) -> bool) -> Result<()> {
    let path = preferences_path();
    let mut store =
        load_preferences(&path).with_context(|| format!("cannot read {}", path.display()))?;
    if !op(&mut store) {
        println!("preference `{key}`: no-op (not found or already in target state)");
        return Ok(());
    }
    save_preferences(&path, &store).with_context(|| format!("cannot write {}", path.display()))?;
    println!("{label} preference `{key}` ({})", path.display());
    Ok(())
}
