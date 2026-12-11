//! 浏览器控制抽象接口（纯 Rust trait + 无后端兜底实现）。
//!
//! 修复原因：移除 `third_party/agent-browser` submodule 后，`zhuye-browser`
//! 不再绑定具体浏览器自动化实现，而是对外保留统一的 Rust 控制接口与状态类型；
//! 宿主或第三方插件可实现 [`BrowserBackend`]（或通过 MCP stdio shim 对接
//! `ZhuYe-Desktop` CEF 扩展 / 自研后端）。

use serde::{Deserialize, Serialize};

use crate::BrowserError;

/// 浏览器控制后端能力等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserCapability {
    /// 未接入后端（降级态；所有控制操作返回 `BrowserError::Unavailable`）。
    None,
    /// 通过外部 MCP stdio 服务接入（如 `ZHUYE_BROWSER_MCP_BIN` 或桌面端扩展）。
    ExternalMcp,
    /// 自定义宿主内嵌实现（如桌面端 CEF 控制器直接实现 [`BrowserBackend`]）。
    Custom,
}

/// 浏览器当前页面状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserStatus {
    /// 当前页面 URL（未连接时为 `None`）。
    pub url: Option<String>,
    /// 当前页面标题（未连接时为 `None`）。
    pub title: Option<String>,
    /// 受控浏览器实例是否正在运行。
    pub running: bool,
    /// 可选的调试 / attach 端点（如 `ws://127.0.0.1:9222/...`）。
    pub cdp_endpoint: Option<String>,
}

/// 浏览器控制抽象接口。
///
/// 保持纯同步、零重依赖，供外部扩展或宿主桌面端（如 CEF 实现）直接接入；
/// 页面元素定位约定由具体后端通过 `snapshot()` 返回的引用格式自行承载。
pub trait BrowserBackend: Send + Sync {
    /// 返回当前后端能力等级。
    fn capability(&self) -> BrowserCapability;
    /// 查询浏览器运行状态。
    fn status(&self) -> Result<BrowserStatus, BrowserError>;
    /// 导航到指定 URL。
    fn open(&self, url: &str) -> Result<(), BrowserError>;
    /// 获取当前页面可及性或结构化快照文本。
    fn snapshot(&self) -> Result<String, BrowserError>;
    /// 点击指定元素引用或选择器。
    fn click(&self, selector: &str) -> Result<(), BrowserError>;
    /// 向指定输入框填写文本。
    fn fill(&self, selector: &str, text: &str) -> Result<(), BrowserError>;
    /// 发送按键或组合键（如 `"enter"` / `"ctrl+a"`）。
    fn press(&self, keys: &str) -> Result<(), BrowserError>;
    /// 按偏移量滚动页面（正 `dy` 表示向下滚动）。
    fn scroll(&self, dx: i32, dy: i32) -> Result<(), BrowserError>;
    /// 截取当前页面图像字节。
    fn screenshot(&self) -> Result<Vec<u8>, BrowserError>;
    /// 关闭当前受控标签页或会话。
    fn close(&self) -> Result<(), BrowserError>;
}

/// 未接入具体浏览器后端时的默认降级实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableBrowserBackend;

impl UnavailableBrowserBackend {
    fn err(&self, capability: &str) -> BrowserError {
        BrowserError::unavailable(
            capability,
            "未配置浏览器控制后端；请接入 ZhuYe-Desktop CEF 扩展、设置 ZHUYE_BROWSER_MCP_BIN，或自行实现 BrowserBackend 接口",
        )
    }
}

impl BrowserBackend for UnavailableBrowserBackend {
    fn capability(&self) -> BrowserCapability {
        BrowserCapability::None
    }

    fn status(&self) -> Result<BrowserStatus, BrowserError> {
        Err(self.err("status"))
    }

    fn open(&self, _url: &str) -> Result<(), BrowserError> {
        Err(self.err("open"))
    }

    fn snapshot(&self) -> Result<String, BrowserError> {
        Err(self.err("snapshot"))
    }

    fn click(&self, _selector: &str) -> Result<(), BrowserError> {
        Err(self.err("click"))
    }

    fn fill(&self, _selector: &str, _text: &str) -> Result<(), BrowserError> {
        Err(self.err("fill"))
    }

    fn press(&self, _keys: &str) -> Result<(), BrowserError> {
        Err(self.err("press"))
    }

    fn scroll(&self, _dx: i32, _dy: i32) -> Result<(), BrowserError> {
        Err(self.err("scroll"))
    }

    fn screenshot(&self) -> Result<Vec<u8>, BrowserError> {
        Err(self.err("screenshot"))
    }

    fn close(&self) -> Result<(), BrowserError> {
        Err(self.err("close"))
    }
}

/// 返回默认的降级浏览器后端实例（供未挂载外部后端时统一兜底）。
pub fn default_backend() -> std::sync::Arc<dyn BrowserBackend> {
    std::sync::Arc::new(UnavailableBrowserBackend)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_backend_reports_none_and_actionable_error() {
        let backend = default_backend();
        assert_eq!(backend.capability(), BrowserCapability::None);
        let err = backend.open("https://example.com").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("open"), "{msg}");
        assert!(msg.contains("ZhuYe-Desktop"), "{msg}");
        assert!(msg.contains("BrowserBackend"), "{msg}");
    }
}
