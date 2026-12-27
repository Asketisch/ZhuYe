#!/usr/bin/env python3
"""品牌名扫描(手动工具):仓库内不得残留其他产品的品牌名(归属表述 / 功能性引用)。

2026-12-13 起本脚本不再是提交门禁,也不进 CI / e2e 冒烟 —— 仓库存量命中
(历史提交与厂商协议注释)使强制门禁不可落地,保留为手动扫描工具;何时
运行见根 [AGENTS.md](../AGENTS.md) 开发流程检查表「品牌名规范」。

修复背景(修复原因):本仓库早期从多个同类 agent 项目借鉴实现,源码注释、
文档与提交信息里残留了它们的品牌名(例如「借鉴某产品的某机制」)。这类
表述既暴露实现来源,也会让读者误以为本项目与那些产品有隶属关系;更严重
的是,若某项能力整体依赖别家产品的私有存储格式(外部 harness 会话与
凭据导入),对方一次格式迭代即断裂。故本脚本把「其他产品品牌名」登记成
清单,命中即红,并同时扫描**提交信息** —— 品牌名一旦进入历史,后续 clone
即永久可见,只能靠改写历史清除,成本远高于当下拦住。

扫描范围:
1. 工作树 —— git 跟踪的全部文本文件(本脚本自身豁免:它必须写出违禁
   字面量才能匹配);
2. 提交信息 —— 全部可达提交(subject + body)。

豁免(EXEMPT_PATTERNS)只有一类:外部生态的**格式标识符**(目录名 /
环境变量 / 上游公开数据集路径)与**厂商 API 名 / 模型 id**。这些是互操作
所需的字面量(读第三方插件、校验上游提示词摘要、按模型名匹配提示词层),
不是品牌归属表述;厂商 API 名(provider vendor)与模型名由用户在
[AGENTS.md](../AGENTS.md) 的「开发流程检查表」中显式划为不处理范围。

豁免还有第二类:**路径限定的豁免**(EXEMPT_SCOPED_PATTERNS)—— 同一批
字面量只在登记的路径前缀内不作数。用于「上游公开提示词数据集的工具目录
名 / 展示名 / 策展正文」这类情形:提示词目录(sources.json 的 tools 段 +
prompts/tools/** 的英文策展正文)按上游目录布局登记工具 id,并原样保留
上游提示词的第一人称正文 —— 那是**发给模型的内容**,不是对来源的归属
表述。路径限定使同名品牌在其它位置(源码注释 / 提交信息等)仍被拦下。

用法:
    python3 scripts/checks/check_brand_names.py            # 扫描工作树 + 提交信息
    python3 scripts/checks/check_brand_names.py --list     # 只打印登记表
    python3 scripts/checks/check_brand_names.py --worktree # 只扫工作树

提交信息扫描需要完整克隆(`git fetch --unshallow`);浅克隆下 `git log --all`
只覆盖已取回的提交,扫描结论不完整。
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SELF_REL = "scripts/checks/check_brand_names.py"

# 品牌名登记表(pattern, 登记原因)。
# 维护约定:新增其它产品品牌名时向本表追加;若某处确属「格式标识符」而非
# 品牌归属表述,登记到 EXEMPT_PATTERNS 并写明依据 —— 豁免必须窄到具体
# 字面量,不得放宽成整类。
BRAND_PATTERNS: list[tuple[str, str]] = [
    (r"(?i)\bzcode\b", "ZCode —— 其他产品品牌名（加词边界防误报 rustc -Zcodegen-backend）"),
    (r"(?i)claude[-_ ]code", "Claude Code —— 其他产品品牌名"),
    (r"(?i)\bcodex\b", "Codex —— 其他产品品牌名"),
    (r"\bCursor\b", "Cursor —— 其他产品品牌名(小写 cursor 是 tree-sitter 游标术语,不受影响)"),
    (r"\bCopilot\b", "Copilot —— 其他产品品牌名"),
    (r"\bWindsurf\b", "Windsurf —— 其他产品品牌名"),
    (r"(?i)\baider\b", "Aider —— 其他产品品牌名"),
]
# 豁免字面量(pattern, 依据)。仅限「互操作必需的格式标识符」与
# 「厂商 API 名 / 模型 id」两类,不得用于掩盖品牌归属表述。
EXEMPT_PATTERNS: list[tuple[str, str]] = [
    (
        r"\.claude-plugin/",
        "外部插件生态的目录名 —— 读取该生态的第三方插件必需(格式标识符)",
    ),
    (
        r"CLAUDE_PLUGIN_ROOT",
        "外部插件生态的环境变量约定 —— 展开该生态插件内的相对路径必需(格式标识符)",
    ),
    (
        r"Anthropic/claude-code/",
        "上游公开提示词数据集内的目录名 —— 按路径取文件校验 sha256 必需(格式标识符)",
    ),
    (
        r"claude-code-(?:sonnet|opus|haiku)",
        "上游公开提示词数据集内的文件名 —— 按名核对同代文件必需(格式标识符)",
    ),
    (
        r"OpenAI/Codex/",
        "上游公开提示词数据集内的目录名 —— 按路径取文件校验 sha256 必需(格式标识符)",
    ),
    (
        r"claude-code/codex/kimi/qwen/",
        "提示词目录登记的一级工具 id 清单字面量 —— 目录清单本身(格式标识符)",
    ),
    (
        r"anthropic/claude-[\w.\-]+",
        "Anthropic 模型 id —— 厂商 API 名 / 模型名,非产品品牌名",
    ),
    (
        r"\bclaude-(?:sonnet|opus|haiku|3)[\w.\-]*",
        "Anthropic 模型 id —— 厂商 API 名 / 模型名,非产品品牌名",
    ),
    (r"\bgpt-[\w.\-]+", "OpenAI 模型 id —— 厂商 API 名 / 模型名,非产品品牌名"),
    (r"\bo[134]\b", "OpenAI 模型 id —— 厂商 API 名 / 模型名,非产品品牌名"),
    (r"\bchatgpt\b", "OpenAI 模型 id —— 厂商 API 名 / 模型名,非产品品牌名"),
    (
        r"io::Cursor",
        "Rust 标准库的 io::Cursor —— 标准库类型名,与 Cursor 产品无关",
    ),
    (
        r"Copilot-Integration-Id|GitHub Copilot|Copilot [Ss]ession|Copilot (?:会话|授权|凭据|服务)|读取 Copilot 凭据",
        "GitHub Copilot API 互操作请求头 / 认证画像 / 面向用户错误文案 —— 厂商 API 接入必需,非归属表述",
    ),
    (
        r"OAuthSecretKind::Cursor|CursorClient|Cursor (?:Connect|Agent API|AgentRunRequest|OAuth|HTTP|登录令牌)|读取 Cursor 凭据|Hello Cursor",
        "Cursor Connect+Protobuf 客户端 / OAuth 枚举变体 / 错误文案 / 测试夹具 —— 厂商 API 接入必需,非归属表述",
    ),
]

# 路径限定的豁免(路径前缀, pattern, 依据)。仅当被扫文件落在该前缀下
# 且该行命中登记的字面量时才不作数 —— 比全局豁免更窄:同名品牌在其它
# 位置仍应被拦下。目录路径以 "/" 结尾,文件路径写全。
#
# 依据:提示词两级目录(catalog)按上游公开数据集的目录布局登记工具 id
# (`claude-code` / `codex`)与展示名,并原样策展上游提示词的英文正文。
# 两者都是**格式标识符 / 发给模型的内容**,不是对本项目来源的归属表述。
EXEMPT_SCOPED_PATTERNS: list[tuple[str, str, str]] = [
    (
        "crates/abilities/prompt/",
        r"(?i)claude[-_ ]code|\bcodex\b",
        "提示词目录子树 —— 上游数据集的工具 id / 展示名与英文策展正文"
        "(格式标识符 + 发给模型的内容)",
    ),
    (
        "crates/protocol/protocol/src/event_msg/config.rs",
        r"(?i)claude[-_ ]code|\bcodex\b",
        "协议文档注释里的提示词目录标识符(与目录登记同源)",
    ),
    (
        "docs/specs/prompts.md",
        r"(?i)claude[-_ ]code|\bcodex\b",
        "提示词目录文档里的工具 id / 展示名(与目录登记同源)",
    ),
    (
        "docs/specs/prompts.en.md",
        r"(?i)claude[-_ ]code|\bcodex\b",
        "提示词目录英文文档里的工具 id / 展示名(与目录登记同源)",
    ),
    (
        "crates/resources/secrets/src/oauth.rs",
        r"^\s*Cursor,\s*$",
        "OAuthSecretKind::Cursor 枚举变体定义 —— 持久化枚举标签，与序列化值 cursor 绑定",
    ),
]

# 不扫描的路径片段(构建产物 / 第三方目录)。
EXEMPT_DIR_PARTS = ("target", "node_modules", ".venv", "__pycache__")


def tracked_files() -> list[Path]:
    """git 跟踪的文件(排除本脚本自身与构建产物)。"""
    out = subprocess.check_output(
        ["git", "-C", str(ROOT), "ls-files", "-z"], text=False
    )
    files: list[Path] = []
    for raw in out.split(b"\0"):
        if not raw:
            continue
        rel = raw.decode("utf-8", "replace")
        if rel == SELF_REL:
            continue
        if any(part in EXEMPT_DIR_PARTS for part in rel.split("/")):
            continue
        path = ROOT / rel
        if path.is_file():
            files.append(path)
    return sorted(files)


def commit_messages() -> list[tuple[str, str]]:
    """全部可达提交的 (短 sha, 完整提交信息)。"""
    # 扫描范围用 --branches/--tags/--remotes 而非 --all:--all 连本地工具的
    # 会话检查点引用(如 refs/codex/turn-diffs/*)也扫,那些引用钉着改写前的
    # 旧历史对象,会让历史清理后的门禁永远红;而它们不是可发布的项目历史。
    out = subprocess.check_output(
        [
            "git", "-C", str(ROOT), "log",
            "--branches", "--tags", "--remotes",
            "--format=%H%x00%B%x00",
        ],
        text=False,
    )
    # 修复字条:此前按单个 \0 切分后步进 3 取 (hash, body) 对 —— 但 git 在
    # 每条记录末尾还有 \n 分隔符,块序列实为 [hash, body, "\nhash", body,
    # ...],步进 3 从第二条起 hash/body 全部错位,约 2/3 的提交信息从未被
    # 扫描(历史提交信息里的品牌名残留因此长期漏报)。改为按记录终止符
    # "\0\n" 整体切分,记录内按首个 \0 拆 hash 与 body。
    pairs: list[tuple[str, str]] = []
    for record in out.split(b"\0\n"):
        if not record:
            continue
        sha, _, body = record.partition(b"\0")
        if sha:
            pairs.append(
                (
                    sha.decode("utf-8", "replace").strip()[:12],
                    body.decode("utf-8", "replace"),
                )
            )
    return pairs


def scan_text(
    text: str, label: str, violations: list[str], path: str | None = None
) -> None:
    brand = [(re.compile(p), r) for p, r in BRAND_PATTERNS]
    exempt = [(re.compile(p), r) for p, r in EXEMPT_PATTERNS]
    # 路径限定的豁免:只有被扫文件落在登记前缀下才参与判定(提交信息无
    # 路径,只吃全局豁免)。
    scoped = [
        (re.compile(p), r)
        for prefix, p, r in EXEMPT_SCOPED_PATTERNS
        if path is not None and (path == prefix.rstrip("/") or path.startswith(prefix))
    ]
    for line_no, line in enumerate(text.splitlines(), start=1):
        hits = [(rx, why) for rx, why in brand if rx.search(line)]
        if not hits:
            continue
        # 同一行若命中豁免字面量,则该行的违禁命中不作数 —— 豁免必须窄到
        # 具体字面量,故按「整行豁免」处理(登记表里的豁免项都是完整路径或
        # 完整 id,不会掩盖同行的其它品牌名)。
        if any(rx.search(line) for rx, _ in exempt) or any(
            rx.search(line) for rx, _ in scoped
        ):
            continue
        for rx, why in hits:
            violations.append(
                f"{label}:{line_no}: 命中品牌名 /{rx.pattern}/\n"
                f"    内容: {line.strip()[:160]}\n    原因: {why}"
            )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--list", action="store_true", help="只打印登记表")
    parser.add_argument("--worktree", action="store_true", help="只扫工作树")
    args = parser.parse_args()

    if args.list:
        print("品牌名登记表:")
        for pattern, reason in BRAND_PATTERNS:
            print(f"- /{pattern}/\n    原因: {reason}")
        print("\n豁免字面量:")
        for pattern, reason in EXEMPT_PATTERNS:
            print(f"- /{pattern}/\n    依据: {reason}")
        print("\n路径限定的豁免(仅在该路径下不作数):")
        for prefix, pattern, reason in EXEMPT_SCOPED_PATTERNS:
            print(f"- {prefix} :: /{pattern}/\n    依据: {reason}")
        return 0

    violations: list[str] = []
    scanned = 0
    for path in tracked_files():
        rel = path.relative_to(ROOT).as_posix()
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue  # 二进制产物不扫
        scanned += 1
        scan_text(text, rel, violations, rel)

    if not args.worktree:
        for sha, body in commit_messages():
            scan_text(body, f"commit {sha}", violations)

    print(f"已扫描 {scanned} 个跟踪文件 + 全部可达提交信息。")
    if violations:
        print(f"\n发现 {len(violations)} 处品牌名残留:\n")
        for v in violations:
            print(f"  - {v}")
        print(
            "\n处理方式:改写为中性表述(「同类 agent」等);若该处确属互操作必需的"
            "格式标识符或厂商 API 名 / 模型 id,把具体字面量登记到 "
            "scripts/checks/check_brand_names.py 的 EXEMPT_PATTERNS 并写明依据。"
        )
        return 1
    print("门禁通过:无其他产品品牌名残留。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
