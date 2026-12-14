//! 构建脚本:macOS 上启用 `local-llm`(llama-cpp-2)时,为链接器补挂 clang compiler-rt。
//!
//! 背景:llama.cpp 的 Metal 后端 Objective-C 源码(ggml-metal-device.m)在编译时
//! 会为 `@available(macOS xx, *)` 运行时检查生成对 `___isPlatformVersionAtLeast`
//! 符号的引用,该符号由 clang compiler-rt(libclang_rt.osx.a)提供,且 libSystem
//! 不导出 —— rustc 最终链接二进制时以 `-nodefaultlibs` 调用链接器,不会自动挂
//! 这份归档,导致链接失败。
//!
//! 修复依据:aarch64-apple-darwin + metal 打包构建时链接报
//! `Undefined symbols for architecture arm64: ___isPlatformVersionAtLeast
//! (referenced from ggml-metal-device.m.o)`,链接器直接 exit 1。
//! 现机制:定位 clang 的 resource-dir 并把 `lib/darwin/libclang_rt.osx.a` 以完整
//! 路径传给链接器。该归档是多架构 fat archive(x86_64/arm64),且为静态归档 ——
//! 链接器只按需拉取被引用到的成员对象,对产物体积与其它目标无副作用。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    // 修复原因/依据：声明触发条件，避免 Cargo 因无 rerun-if-changed 而在每次构建保守重跑 build.rs。
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_LOCAL_LLM");
    // 仅 macOS 目标且启用 local-llm(引入 llama-cpp-2 / ggml)时才需要补挂;
    // hook 二进制以 --no-default-features 构建,不会走到这里。
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("darwin") || std::env::var("CARGO_FEATURE_LOCAL_LLM").is_err() {
        return;
    }

    // 用宿主 clang 定位 compiler-rt:交叉编译场景(x86_64-apple-darwin)下
    // 同一份 Xcode resource-dir 里的 fat archive 同样覆盖目标架构。
    let output = match Command::new("clang").arg("-print-resource-dir").output() {
        Ok(out) if out.status.success() => out,
        _ => {
            println!(
                "cargo:warning=未能定位 clang(需要 Xcode Command Line Tools),跳过 compiler-rt 补挂;若链接报 ___isPlatformVersionAtLeast 未定义请安装 Xcode CLT"
            );
            return;
        }
    };
    let resource_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let archive = PathBuf::from(&resource_dir).join("lib/darwin/libclang_rt.osx.a");
    if archive.exists() {
        // 只对 bin 目标生效(rustc-link-arg-bins),不影响测试/示例构建
        println!("cargo:rustc-link-arg-bins={}", archive.display());
    } else {
        println!(
            "cargo:warning=未找到 {},若链接报 ___isPlatformVersionAtLeast 未定义请检查 Xcode 安装",
            archive.display()
        );
    }
}
