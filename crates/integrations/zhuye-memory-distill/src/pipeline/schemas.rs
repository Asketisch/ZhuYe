//! GBNF 语法约束用的 JSON Schema 定义与强类型反序列化结构。
//!
//! 针对 350M 小模型刻意保持结构扁平、字段简短、不使用联合类型（如 `["string", "null"]`），
//! 以确保 `llama.cpp` 的 `json_schema_to_grammar` 100% 稳定生成 GBNF 并避免无效分支。

use serde::{Deserialize, Serialize};
use zhuye_memory::MemoryScope;

/// 单轮/会话事实抽取 JSON Schema（GBNF 输入）。
pub const DISTILL_TURN_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "facts": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "key": { "type": "string" },
          "content": { "type": "string" },
          "layer": { "type": "string", "enum": ["episodic", "semantic", "procedural"] },
          "scope": { "type": "string", "enum": ["project", "user"] },
          "keywords": { "type": "array", "items": { "type": "string" } },
          "topic": { "type": "string" },
          "confidence": { "type": "number" }
        },
        "required": ["key", "content", "layer", "scope", "keywords", "topic", "confidence"]
      }
    }
  },
  "required": ["facts"]
}"#;

/// 单簇语义整理 JSON Schema（GBNF 输入）。
pub const CONSOLIDATE_CLUSTER_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "merges": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "keep_key": { "type": "string" },
          "drop_keys": { "type": "array", "items": { "type": "string" } },
          "merged_content": { "type": "string" },
          "keywords": { "type": "array", "items": { "type": "string" } },
          "reason": { "type": "string" }
        },
        "required": ["keep_key", "drop_keys", "merged_content", "keywords", "reason"]
      }
    },
    "conflicts": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "key_a": { "type": "string" },
          "key_b": { "type": "string" },
          "note": { "type": "string" }
        },
        "required": ["key_a", "key_b", "note"]
      }
    },
    "enrichments": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "key": { "type": "string" },
          "keywords": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["key", "keywords"]
      }
    }
  },
  "required": ["merges", "conflicts", "enrichments"]
}"#;

/// 模型输出的原始抽取响应。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DistillExtractionOutput {
    #[serde(default)]
    pub facts: Vec<RawExtractedFact>,
}

/// 单条原始抽取事实。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawExtractedFact {
    pub key: String,
    pub content: String,
    #[serde(default = "default_layer")]
    pub layer: String,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub confidence: f32,
}

fn default_layer() -> String {
    "semantic".to_string()
}

fn default_scope() -> String {
    "project".to_string()
}

impl RawExtractedFact {
    /// 解析目标记忆作用域（`project` / `user`，非法值保守回落 `Project`）。
    pub fn parsed_scope(&self) -> MemoryScope {
        match self.scope.trim().to_ascii_lowercase().as_str() {
            "user" | "global" => MemoryScope::User,
            _ => MemoryScope::Project,
        }
    }

    /// 归一化记忆层级名称（`episodic` / `semantic` / `procedural`）。
    pub fn normalized_layer(&self) -> &'static str {
        match self.layer.trim().to_ascii_lowercase().as_str() {
            "episodic" => "episodic",
            "procedural" => "procedural",
            _ => "semantic",
        }
    }
}

/// 模型输出的单簇语义整理方案。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterConsolidateOutput {
    #[serde(default)]
    pub merges: Vec<MergeProposal>,
    #[serde(default)]
    pub conflicts: Vec<ConflictNote>,
    #[serde(default)]
    pub enrichments: Vec<KeywordEnrichment>,
}

/// 合并/取代提案：`keep_key` 保留并更新为 `merged_content`，`drop_keys` 软删除/清理。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeProposal {
    pub keep_key: String,
    #[serde(default)]
    pub drop_keys: Vec<String>,
    pub merged_content: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

/// 检测到的矛盾条目对（交由人工确认，绝不武断删改）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictNote {
    pub key_a: String,
    pub key_b: String,
    pub note: String,
}

/// 对既有但缺少检索锚点的条目的关键词补充。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeywordEnrichment {
    pub key: String,
    #[serde(default)]
    pub keywords: Vec<String>,
}
