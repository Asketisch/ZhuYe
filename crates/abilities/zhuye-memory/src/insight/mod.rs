//! 记忆的认知面 —— 用户画像、长尾数据结构与多文件知识组织。
//!
//! - [`persona`]：用户画像与 Persona/SOUL 注入（F19）。
//! - [`longtail`]：记忆长尾 —— 时态边、证据接地、命名槽与 MemFS 导出（F59）。
//! - [`topics`]：多文件记忆目录（wiki 知识库）。

#[cfg(feature = "experimental")]
pub mod longtail;
pub mod persona;
pub mod topics;
