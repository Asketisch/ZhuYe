//! # 用户画像与 Persona(F19)
//!
//! 两件事:
//!
//! 1. **用户建模** —— 从使用信号学习偏好(「他喜欢简短回答」「这个项目
//!    用 pnpm 不用 npm」),并带**审批门**:学到的偏好默认 pending,
//!    用户确认后才生效(防止模型把偶然行为当稳定偏好)。
//! 2. **Persona / SOUL** —— 给 agent 配人格档案(语气、价值观、边界),
//!    注入 system prompt。
//!
//! ## 为什么偏好要过审批门
//!
//! 自动学偏好最容易翻车的地方:**一次性的临时选择被当成长期偏好**。
//! 用户这次要「详细解释」,不代表以后都要。所以:
//!
//! - 观察到的偏好先进 [`PreferenceStore`] 的 `pending` 区;
//! - 累计出现次数达阈值才「建议确认」;
//! - 用户接受后才进 `active`,参与注入。
//!
//! 这与 F18 的技能 review 门同构 —— 自动学习的东西必须有确认环节。
//!
//! ## Persona 与偏好的关系
//!
//! Persona 是**用户写给 agent 的**;偏好是**agent 从行为里学的**。
//! 两者都进 system prompt,但来源与权威性不同:persona 优先级更高,
//! 冲突时 persona 胜(用户显式声明 > 模型推断)。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 偏好状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceStatus {
    /// 观察到但未确认。
    #[default]
    Pending,
    /// 用户已确认,参与注入。
    Active,
    /// 用户已拒绝。
    Rejected,
}

impl PreferenceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PreferenceStatus::Pending => "pending",
            PreferenceStatus::Active => "active",
            PreferenceStatus::Rejected => "rejected",
        }
    }
}

/// 一条用户偏好。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preference {
    /// 偏好键(`verbosity` / `package_manager` / `test_command` …)。
    pub key: String,
    /// 偏好值。
    pub value: String,
    /// 观察到的次数。
    pub observations: usize,
    pub status: PreferenceStatus,
    /// 证据(观察来源,便于用户判断是否接受)。
    pub evidence: Vec<String>,
}

impl Preference {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Preference {
        Preference {
            key: key.into(),
            value: value.into(),
            observations: 1,
            status: PreferenceStatus::Pending,
            evidence: Vec::new(),
        }
    }

    pub fn with_evidence(mut self, evidence: impl Into<String>) -> Preference {
        self.evidence.push(evidence.into());
        self
    }

    /// 是否达到「建议确认」阈值。
    pub fn is_ready(&self, min_observations: usize) -> bool {
        self.status == PreferenceStatus::Pending && self.observations >= min_observations
    }
}

/// 偏好库。
///
/// 序列化形态是 `{key: Preference}` 映射 —— `$ZHUYE_HOME/preferences.json`
/// 直接落这个结构:运行时(preference 工具观察)、注入(pre_loop)与用户
/// 管理面(`zhuye preference …` CLI)读写同一份文件,不需要中间格式。
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PreferenceStore {
    prefs: HashMap<String, Preference>,
    /// 加载时的文件摘要；仅作进程内乐观锁，不写入 JSON。
    #[serde(skip)]
    snapshot: parking_lot::Mutex<Option<[u8; 32]>>,
}

impl PreferenceStore {
    pub fn new() -> PreferenceStore {
        PreferenceStore::default()
    }

    /// 观察到一个偏好。同 key 同值累加次数;同 key 不同值 → 以新值为准
    /// 重置计数(偏好变了,旧证据不再适用)。
    pub fn observe(&mut self, pref: Preference) {
        match self.prefs.get_mut(&pref.key) {
            Some(existing) => {
                if existing.status == PreferenceStatus::Rejected {
                    return; // 拒绝过的不再学习
                }
                if existing.value == pref.value {
                    existing.observations += pref.observations;
                    existing.evidence.extend(pref.evidence);
                    // 证据封顶,防无界增长。
                    if existing.evidence.len() > 20 {
                        let excess = existing.evidence.len() - 20;
                        existing.evidence.drain(0..excess);
                    }
                } else {
                    // 值变了:重置为新的 pending 观察。
                    existing.value = pref.value;
                    existing.observations = pref.observations;
                    existing.evidence = pref.evidence;
                    existing.status = PreferenceStatus::Pending;
                }
            }
            None => {
                self.prefs.insert(pref.key.clone(), pref);
            }
        }
    }

    /// 待确认列表(按观察次数降序)。
    pub fn pending(&self) -> Vec<&Preference> {
        let mut out: Vec<&Preference> = self
            .prefs
            .values()
            .filter(|p| p.status == PreferenceStatus::Pending)
            .collect();
        out.sort_by(|a, b| {
            b.observations
                .cmp(&a.observations)
                .then_with(|| a.key.cmp(&b.key))
        });
        out
    }

    /// 达到阈值的待确认项。
    pub fn ready(&self, min_observations: usize) -> Vec<&Preference> {
        self.pending()
            .into_iter()
            .filter(|p| p.is_ready(min_observations))
            .collect()
    }

    /// 生效中的偏好(参与注入)。
    pub fn active(&self) -> Vec<&Preference> {
        let mut out: Vec<&Preference> = self
            .prefs
            .values()
            .filter(|p| p.status == PreferenceStatus::Active)
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }

    /// 用户确认。
    pub fn accept(&mut self, key: &str) -> bool {
        if let Some(p) = self.prefs.get_mut(key) {
            p.status = PreferenceStatus::Active;
            return true;
        }
        false
    }

    /// 用户拒绝(不再学习)。
    pub fn reject(&mut self, key: &str) -> bool {
        if let Some(p) = self.prefs.get_mut(key) {
            p.status = PreferenceStatus::Rejected;
            return true;
        }
        false
    }

    /// 删除(用户「忘掉这条」)。
    pub fn forget(&mut self, key: &str) -> bool {
        self.prefs.remove(key).is_some()
    }

    pub fn get(&self, key: &str) -> Option<&Preference> {
        self.prefs.get(key)
    }

    /// 全部偏好(按 key 排序,含 pending / active / rejected)。
    ///
    /// 供 `preference list` 工具与 CLI `zhuye preference ls` 渲染完整
    /// 状态视图 —— 审批门要求用户能看到 pending 与 rejected,不能只列
    /// active(那是注入视角的子集)。
    pub fn all(&self) -> Vec<&Preference> {
        let mut out: Vec<&Preference> = self.prefs.values().collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out
    }

    pub fn len(&self) -> usize {
        self.prefs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.prefs.is_empty()
    }

    /// 渲染成注入 system prompt 的段落(仅 active)。
    ///
    /// 空库返回 `None`(不注入空段落,避免污染提示词)。
    pub fn render_prompt_section(&self) -> Option<String> {
        let active = self.active();
        if active.is_empty() {
            return None;
        }
        let mut out = String::from("## 用户偏好(从使用中学习,已确认)\n");
        for p in active {
            out.push_str(&format!("- {}: {}\n", p.key, p.value));
        }
        Some(out)
    }
}

/// Persona / SOUL 档案。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Persona {
    /// 名字。
    pub name: String,
    /// 语气 / 风格描述。
    pub voice: String,
    /// 价值观 / 边界(不可逾越的原则)。
    #[serde(default)]
    pub principles: Vec<String>,
    /// 自由格式的补充(SOUL 正文)。
    #[serde(default)]
    pub soul: String,
}

impl Persona {
    pub fn new(name: impl Into<String>, voice: impl Into<String>) -> Persona {
        Persona {
            name: name.into(),
            voice: voice.into(),
            principles: Vec::new(),
            soul: String::new(),
        }
    }

    pub fn with_principles(mut self, principles: Vec<String>) -> Persona {
        self.principles = principles;
        self
    }

    pub fn with_soul(mut self, soul: impl Into<String>) -> Persona {
        self.soul = soul.into();
        self
    }

    /// 是否有实质内容(全空则不注入)。
    pub fn is_empty(&self) -> bool {
        self.name.trim().is_empty()
            && self.voice.trim().is_empty()
            && self.principles.is_empty()
            && self.soul.trim().is_empty()
    }

    /// 渲染成 system prompt 段落。
    pub fn render_prompt_section(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut out = String::from("## Persona\n");
        if !self.name.trim().is_empty() {
            out.push_str(&format!("名字:{}\n", self.name.trim()));
        }
        if !self.voice.trim().is_empty() {
            out.push_str(&format!("语气:{}\n", self.voice.trim()));
        }
        if !self.principles.is_empty() {
            out.push_str("原则:\n");
            for p in &self.principles {
                out.push_str(&format!("- {}\n", p.trim()));
            }
        }
        if !self.soul.trim().is_empty() {
            out.push('\n');
            out.push_str(self.soul.trim());
            out.push('\n');
        }
        Some(out)
    }
}

/// 组装最终注入段:persona 优先(在前),偏好其次。
///
/// 冲突时的权威顺序由**位置**表达:persona 在前,模型读到冲突时会以
/// 更靠前、更明确的用户显式声明为准。
pub fn compose_prompt_sections(persona: &Persona, prefs: &PreferenceStore) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(p) = persona.render_prompt_section() {
        parts.push(p);
    }
    if let Some(p) = prefs.render_prompt_section() {
        parts.push(p);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// persona 文件缺席时的便捷组装:`persona` 为 `None` 视为空档案
/// (`render_prompt_section` 对空档案返回 `None`,不影响偏好段)。
/// 两者皆空返回 `None` —— 调用方不注入空段,默认部署零变化。
pub fn compose_optional_prompt_sections(
    persona: Option<&Persona>,
    prefs: &PreferenceStore,
) -> Option<String> {
    let empty = Persona::default();
    compose_prompt_sections(persona.unwrap_or(&empty), prefs)
}

// ── 文件加载与持久化 ────────────────────────────────────────────────────────

/// Persona / 偏好文件读写错误。
#[derive(Debug, thiserror::Error)]
pub enum PersonaFileError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse {path}: {message}")]
    Parse {
        path: std::path::PathBuf,
        message: String,
    },
}

/// 从 TOML 文件加载 Persona 档案(用户写给 agent 的人格声明)。
///
/// 文件不存在返回 `Ok(None)`(默认部署没有 persona 文件,零变化);
/// 文件存在但解析失败返回 `Err` —— 档案是用户手写的显式声明,格式
/// 错了应当报出来而不是静默吞掉(静默吞掉会让用户以为写了生效了)。
pub fn load_persona_from_toml(path: &std::path::Path) -> Result<Option<Persona>, PersonaFileError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PersonaFileError::Io {
                path: path.to_path_buf(),
                source: error,
            });
        }
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|error| PersonaFileError::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
}

/// 从 JSON 文件加载偏好库(缺文件 = 空库)。
///
/// 与 [`load_persona_from_toml`] 的容错口径刻意不同:偏好是**运行时
/// 写入的状态**(工具 observe / CLI accept 共同维护),文件损坏时由
/// 调用方决定降级(注入侧 warn + 空库继续跑;CLI 侧报错让用户看到),
/// 本函数不擅自吞错。
pub fn load_preferences(path: &std::path::Path) -> Result<PreferenceStore, PersonaFileError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PreferenceStore::new());
        }
        Err(error) => {
            return Err(PersonaFileError::Io {
                path: path.to_path_buf(),
                source: error,
            });
        }
    };
    let store: PreferenceStore =
        serde_json::from_str(&text).map_err(|error| PersonaFileError::Parse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    *store.snapshot.lock() = Some(Sha256::digest(text.as_bytes()).into());
    Ok(store)
}

/// 原子写偏好库；文件自加载后发生变化时拒绝覆盖旧快照。
pub fn save_preferences(
    path: &std::path::Path,
    store: &PreferenceStore,
) -> Result<(), PersonaFileError> {
    with_preferences_lock(path, || save_preferences_locked(path, store))
}

/// 持有跨进程锁完成读取、修改和写入，避免并发观察撤销用户的确认或拒绝。
pub fn update_preferences<T>(
    path: &std::path::Path,
    update: impl FnOnce(&mut PreferenceStore) -> T,
) -> Result<T, PersonaFileError> {
    with_preferences_lock(path, || {
        let mut store = load_preferences(path)?;
        let previous = store.prefs.clone();
        let result = update(&mut store);
        if previous != store.prefs {
            save_preferences_locked(path, &store)?;
        }
        Ok(result)
    })
}

fn with_preferences_lock<T>(
    path: &std::path::Path,
    action: impl FnOnce() -> Result<T, PersonaFileError>,
) -> Result<T, PersonaFileError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| PersonaFileError::Io {
            path: path.to_path_buf(),
            source: error,
        })?;
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let lock_path = std::path::PathBuf::from(name);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| PersonaFileError::Io {
            path: lock_path.clone(),
            source: error,
        })?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|error| PersonaFileError::Io {
        path: lock_path,
        source: error,
    })?;
    // 锁文件独立于被原子替换的 JSON，句柄在 action 结束后自动释放。
    let result = action();
    drop(lock);
    result
}

fn save_preferences_locked(
    path: &std::path::Path,
    store: &PreferenceStore,
) -> Result<(), PersonaFileError> {
    let current = match std::fs::read(path) {
        Ok(bytes) => Some(Sha256::digest(&bytes).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(PersonaFileError::Io {
                path: path.to_path_buf(),
                source: error,
            });
        }
    };
    let mut snapshot = store.snapshot.lock();
    // 修复原因：模型侧旧快照在用户拒绝后写回会复活已拒绝的偏好。
    if *snapshot != current {
        return Err(PersonaFileError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::other("preferences changed since load; reload before saving"),
        });
    }
    let text = serde_json::to_string_pretty(store).map_err(|error| PersonaFileError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| PersonaFileError::Io {
            path: path.to_path_buf(),
            source: error,
        })?;
    }
    zhuye_fs::write_atomic(path, text.as_bytes()).map_err(|error| PersonaFileError::Io {
        path: path.to_path_buf(),
        source: error,
    })?;
    *snapshot = Some(Sha256::digest(text.as_bytes()).into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_accumulates_same_value() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("verbosity", "concise"));
        s.observe(Preference::new("verbosity", "concise"));
        let p = s.get("verbosity").expect("pref");
        assert_eq!(p.observations, 2);
        assert_eq!(p.status, PreferenceStatus::Pending);
    }

    #[test]
    fn changing_value_resets_to_pending() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("verbosity", "concise"));
        s.accept("verbosity");
        assert_eq!(s.get("verbosity").unwrap().status, PreferenceStatus::Active);
        // 值变了 → 重新变 pending。
        s.observe(Preference::new("verbosity", "detailed"));
        let p = s.get("verbosity").unwrap();
        assert_eq!(p.value, "detailed");
        assert_eq!(p.status, PreferenceStatus::Pending, "偏好变化应重新确认");
        assert_eq!(p.observations, 1);
    }

    #[test]
    fn rejected_not_relearned() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("verbosity", "concise"));
        s.reject("verbosity");
        s.observe(Preference::new("verbosity", "concise"));
        assert_eq!(
            s.get("verbosity").unwrap().observations,
            1,
            "拒绝后不再累加"
        );
        assert_eq!(
            s.get("verbosity").unwrap().status,
            PreferenceStatus::Rejected
        );
    }

    #[test]
    fn ready_threshold() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("a", "x"));
        s.observe(Preference::new("b", "y"));
        s.observe(Preference::new("b", "y"));
        s.observe(Preference::new("b", "y"));
        let ready = s.ready(3);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].key, "b");
    }

    #[test]
    fn active_only_injected() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("verbosity", "concise"));
        s.observe(Preference::new("pm", "pnpm"));
        assert!(s.render_prompt_section().is_none(), "无 active 不注入");
        s.accept("verbosity");
        let section = s.render_prompt_section().expect("section");
        assert!(section.contains("verbosity"), "{section}");
        assert!(!section.contains("pnpm"), "pending 不该注入:{section}");
    }

    #[test]
    fn forget_removes() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("k", "v"));
        assert!(s.forget("k"));
        assert!(!s.forget("k"));
        assert!(s.is_empty());
    }

    #[test]
    fn accept_reject_unknown_returns_false() {
        let mut s = PreferenceStore::new();
        assert!(!s.accept("ghost"));
        assert!(!s.reject("ghost"));
    }

    #[test]
    fn evidence_capped() {
        let mut s = PreferenceStore::new();
        for i in 0..30 {
            s.observe(Preference::new("k", "v").with_evidence(format!("e{i}")));
        }
        assert!(s.get("k").unwrap().evidence.len() <= 20, "证据应封顶");
    }

    #[test]
    fn persona_empty_not_injected() {
        let p = Persona::default();
        assert!(p.is_empty());
        assert!(p.render_prompt_section().is_none());
    }

    #[test]
    fn persona_renders_all_parts() {
        let p = Persona::new("烛夜", "简洁直接")
            .with_principles(vec!["不编造事实".into()])
            .with_soul("你是本地 coding agent。");
        let section = p.render_prompt_section().expect("section");
        assert!(section.contains("烛夜"), "{section}");
        assert!(section.contains("简洁直接"), "{section}");
        assert!(section.contains("不编造事实"), "{section}");
        assert!(section.contains("本地 coding agent"), "{section}");
    }

    #[test]
    fn compose_persona_before_prefs() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("verbosity", "concise"));
        s.accept("verbosity");
        let persona = Persona::new("烛夜", "简洁");
        let composed = compose_prompt_sections(&persona, &s).expect("composed");
        let persona_idx = composed.find("Persona").expect("persona");
        let pref_idx = composed.find("用户偏好").expect("prefs");
        assert!(persona_idx < pref_idx, "persona 应在偏好之前(权威顺序)");
    }

    #[test]
    fn compose_empty_returns_none() {
        assert!(compose_prompt_sections(&Persona::default(), &PreferenceStore::new()).is_none());
    }

    #[test]
    fn persona_serializes() {
        let p = Persona::new("x", "y").with_principles(vec!["p".into()]);
        let json = serde_json::to_string(&p).expect("serialize");
        let back: Persona = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, p);
    }

    #[test]
    fn persona_toml_roundtrip() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("persona.toml");
        // 文件不存在 = None(默认部署零变化)。
        assert!(load_persona_from_toml(&path).expect("missing").is_none());
        std::fs::write(
            &path,
            "name = \"烛夜\"\nvoice = \"简洁直接\"\nprinciples = [\"不编造事实\"]\n",
        )
        .expect("write");
        let persona = load_persona_from_toml(&path)
            .expect("load")
            .expect("present");
        assert_eq!(persona.name, "烛夜");
        assert_eq!(persona.voice, "简洁直接");
        assert_eq!(persona.principles, vec!["不编造事实".to_string()]);
        // 格式坏了必须报错(用户显式声明不能静默吞)。
        std::fs::write(&path, "name = [broken").expect("write");
        assert!(load_persona_from_toml(&path).is_err(), "坏 TOML 应报错");
    }

    #[test]
    fn preferences_json_roundtrip() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("preferences.json");
        // 缺文件 = 空库。
        assert!(load_preferences(&path).expect("missing").is_empty());
        let mut store = PreferenceStore::new();
        store.observe(Preference::new("verbosity", "concise").with_evidence("用户说「简短点」"));
        store.observe(Preference::new("verbosity", "concise"));
        store.accept("verbosity");
        save_preferences(&path, &store).expect("save");
        let back = load_preferences(&path).expect("load");
        let pref = back.get("verbosity").expect("pref");
        assert_eq!(pref.status, PreferenceStatus::Active);
        assert_eq!(pref.observations, 2);
        assert_eq!(pref.evidence, vec!["用户说「简短点」".to_string()]);
        // 损坏文件报错(降级策略由调用方定:注入侧 warn+空库,CLI 报错)。
        std::fs::write(&path, "{oops").expect("write");
        assert!(load_preferences(&path).is_err(), "坏 JSON 应报错");
    }

    #[test]
    fn stale_preference_snapshot_cannot_undo_user_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut initial = PreferenceStore::new();
        initial.observe(Preference::new("verbosity", "concise"));
        initial.accept("verbosity");
        save_preferences(&path, &initial).unwrap();

        let mut stale = load_preferences(&path).unwrap();
        let mut user = load_preferences(&path).unwrap();
        user.reject("verbosity");
        save_preferences(&path, &user).unwrap();
        stale.observe(Preference::new("theme", "dark"));
        assert!(save_preferences(&path, &stale).is_err());
        let actual = load_preferences(&path).unwrap();
        assert_eq!(
            actual.get("verbosity").unwrap().status,
            PreferenceStatus::Rejected
        );
        assert!(actual.get("theme").is_none());
    }

    #[test]
    fn concurrent_preference_updates_preserve_all_observations() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::sync::Arc::new(dir.path().join("preferences.json"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(12));
        let threads: Vec<_> = (0..12)
            .map(|_| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    update_preferences(&path, |store| {
                        store.observe(Preference::new("theme", "dark"))
                    })
                    .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            load_preferences(&path)
                .unwrap()
                .get("theme")
                .unwrap()
                .observations,
            12
        );
    }

    #[test]
    fn compose_optional_handles_missing_persona() {
        let mut s = PreferenceStore::new();
        s.observe(Preference::new("verbosity", "concise"));
        s.accept("verbosity");
        // persona 缺席时只有偏好段;两者皆空返回 None。
        let only_prefs = compose_optional_prompt_sections(None, &s).expect("prefs section");
        assert!(only_prefs.contains("用户偏好"), "{only_prefs}");
        assert!(!only_prefs.contains("## Persona"), "{only_prefs}");
        assert!(compose_optional_prompt_sections(None, &PreferenceStore::new()).is_none());
    }
}
