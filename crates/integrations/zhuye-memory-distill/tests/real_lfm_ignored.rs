//! 真实 `LFM2.5-350M-GGUF` 端侧推理回归测试（需启用 `local-llm` feature 并提供 `ZHUYE_TEST_LFM_GGUF`）。
//!
//! 运行示例（macOS Apple Silicon）：
//! `ZHUYE_TEST_LFM_GGUF=~/.zhuye/models/LFM2.5-350M-QAD-Q4_0.gguf cargo test -p zhuye-memory-distill --features local-llm,metal -- --ignored`

#![cfg(feature = "local-llm")]

use std::path::PathBuf;

use zhuye_memory::{MemoryScope, MemoryStore};
use zhuye_memory_distill::config::{MemoryDistillConfig, WriteMode};
use zhuye_memory_distill::engine::build_engine;
use zhuye_memory_distill::pipeline::consolidate::consolidate_scope;
use zhuye_memory_distill::pipeline::distill::distill_text;
use zhuye_memory_distill::staging::StagingStore;
use zhuye_memory_distill::store_bridge::MemoryStoreBridge;

#[test]
#[ignore = "需要本机 CMake 编译 local-llm 与 ZHUYE_TEST_LFM_GGUF 模型文件"]
fn real_lfm25_distill_consolidate_and_bm25_enrichment() {
    let model_path = std::env::var("ZHUYE_TEST_LFM_GGUF")
        .map(PathBuf::from)
        .expect("请设置 ZHUYE_TEST_LFM_GGUF 指向本地 GGUF 权重");
    assert!(
        model_path.is_file(),
        "模型文件不存在: {}",
        model_path.display()
    );

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let data = tmp.path().join("home");
    std::fs::create_dir_all(&ws).unwrap();

    let cfg = MemoryDistillConfig {
        model_path: Some(model_path),
        write_mode: WriteMode::Auto,
        min_confidence: 0.65,
        ..Default::default()
    };
    let engine = build_engine(&cfg);
    assert!(engine.status().ready);

    let bridge = MemoryStoreBridge::open_with_data_dir(&ws, &data);
    let staging = StagingStore::for_workspace(&ws, &data);

    let conversation = "\
[User] 我们这个 Rust 仓库以后运行功能测试不要直接 cargo test，容易漏掉二进制门禁，统一用 ./tests/run_all.sh functional，然后提交前必须跑 python3 scripts/check_brand_names.py。\n\
[Assistant] 收到，已核实：运行功能覆盖门禁使用 `./tests/run_all.sh functional`，提交前运行 `python3 scripts/check_brand_names.py` 扫描工作树与提交历史。";

    let report = distill_text(
        engine.as_ref(),
        &cfg,
        &bridge,
        &staging,
        conversation,
        Some(MemoryScope::Project),
        Some("sess-real"),
        Some("turn-1"),
        false,
    )
    .unwrap();
    assert!(
        report.extracted >= 1,
        "真实 LFM2.5 应抽取至少 1 条事实: {report:?}"
    );

    // 验证状态清理后连续执行第二次沉淀与整理不串扰。
    let cons = consolidate_scope(
        engine.as_ref(),
        &cfg,
        &bridge,
        &staging,
        MemoryScope::Project,
        true,
        false,
    )
    .unwrap();
    assert_eq!(cons.scope, "project");

    // 验证写时富化后，既有 BM25 能凭中文查询召回。
    let file_store = zhuye_memory::FileMemoryStore::with_user_data_dir(&ws, &data);
    let recalled = file_store
        .retrieve(
            &[MemoryScope::Project],
            "default",
            "怎么跑功能测试门禁",
            2000,
        )
        .unwrap();
    assert!(
        recalled.contains("run_all.sh") || recalled.contains("check_brand_names"),
        "BM25 应召回沉淀内容: {recalled}"
    );

    engine.unload();
}
