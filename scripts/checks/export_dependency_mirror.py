#!/usr/bin/env python3
"""workspace 依赖镜像导出与下游奇偶校验。

背景(修复原因/依据):Cargo 不支持嵌套 workspace。下游(CLI / Desktop / Flow)
经 path 消费 `zhuye-agent` 时,引擎 crate 里的 `dep.workspace = true`、
`version.workspace = true`、`[lints] workspace = true` 一律解析到**下游根**
Cargo.toml。于是上游每新增 / 升级一项 workspace 依赖,下游根清单必须同步镜像,
否则轻则 `cargo metadata` 对整个工作区报错,重则版本 / features 静默漂移
(下游只比对键名时尤其如此)。此前三个下游各自维护一份校验脚本,口径不一。

本脚本把「上游清单即真源」固化成一个入口:

  导出   python3 scripts/checks/export_dependency_mirror.py [--prefix zhuye-agent/] [--exclude pyo3]
         → 打印可直接粘贴到下游根 Cargo.toml 的镜像块(workspace.dependencies + workspace.lints)
  校验   python3 scripts/checks/export_dependency_mirror.py --check <下游根 Cargo.toml> [同上选项]
         → 语义级奇偶:缺键 / 版本或 features 漂移 / path 前缀 / 别名指向 / lints /
           被引擎 crate 继承的 workspace.package 字段

判定口径:
  - 上游 workspace.dependencies 的每一项(扣除 --exclude)必须在下游存在且规格一致;
  path 依赖改写到 `--prefix` 之下,其余键(default-features / package)逐项相等。
  下游在 path 依赖上追加 features 属漂移(workspace 级 features 经依赖图并集作用到全部引擎 crate),
  确属有意的用 --allow-path-features 登记后降为告警。
  - 下游独有的 `zhuye-* = { path = "<prefix>crates/...", package = "..." }` 别名合法,
    但 `package` 必须等于该成员的真实包名。
  - 上游 `[workspace.lints.<表>]` 的每个键必须在下游同名同值(下游可另有追加)。
  - 引擎 crate 继承的 edition / rust-version / license 必须与下游一致(否则编译口径漂移);
    version / repository 不一致只告警:引擎 crate 会以**下游**的版本号编译,
    `CARGO_PKG_VERSION` 派生的上报信息(LSP initialize、shell / kms server)随之变样。

退出码:0 = 通过;1 = 存在错误;2 = 用法或文件错误。
"""

from __future__ import annotations

import argparse
import json
import re
import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
IDENTITY_FIELDS = ("version", "repository")


def load_manifest(path: pathlib.Path) -> dict:
    return tomllib.loads(path.read_text(encoding="utf-8"))


def workspace_member_manifests(root: pathlib.Path, data: dict) -> list[pathlib.Path]:
    """解析 `[workspace] members` 的 glob,返回各成员的 Cargo.toml 路径。"""
    manifests: list[pathlib.Path] = []
    for member in data.get("workspace", {}).get("members", []):
        for candidate in sorted(root.glob(member)):
            manifest = candidate / "Cargo.toml" if candidate.is_dir() else candidate
            if manifest.is_file():
                manifests.append(manifest)
    return manifests


_PACKAGE_FIELD = re.compile(r"^\s*([a-z-]+)\s*\.\s*workspace\s*=\s*true\b", re.MULTILINE)


def inherited_package_fields(root: pathlib.Path, data: dict) -> dict[str, object]:
    """引擎 crate 以 `field.workspace = true` 继承的 workspace.package 字段 → 上游值。"""
    upstream_package = data.get("workspace", {}).get("package", {})
    inherited: dict[str, object] = {}
    for manifest in workspace_member_manifests(root, data):
        # 只看 [package] 段:依赖段的 `xxx.workspace = true` 是依赖继承,不是包字段。
        section = manifest.read_text(encoding="utf-8").split("[package]", 1)[-1].split("\n[", 1)[0]
        for field in _PACKAGE_FIELD.findall(section):
            inherited.setdefault(field, upstream_package.get(field))
    return inherited


def toml_key(key: str) -> str:
    return key if key.replace("-", "").replace("_", "").isalnum() else json.dumps(key)


def toml_value(value: object, path_prefix: str = "") -> str:
    """把 tomllib 解析出的值写回 TOML 文本(JSON 字符串转义与 TOML 基本字符串兼容)。"""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(item, path_prefix) for item in value) + "]"
    if isinstance(value, dict):
        items = []
        for key, item in value.items():
            if key == "path" and path_prefix:
                item = path_prefix + str(item)
            items.append(f"{toml_key(key)} = {toml_value(item, path_prefix)}")
        return "{ " + ", ".join(items) + " }"
    raise TypeError(f"不支持的 TOML 值:{value!r}")


def mirror_tables(data: dict, prefix: str, exclude: set[str]) -> dict[str, dict]:
    workspace = data.get("workspace", {})
    dependencies = {k: v for k, v in workspace.get("dependencies", {}).items() if k not in exclude}
    return {"dependencies": dependencies, "lints": workspace.get("lints", {})}


def render_mirror(data: dict, prefix: str, exclude: set[str]) -> str:
    tables = mirror_tables(data, prefix, exclude)
    lines = [
        "# ── 镜像自 ZhuYe 引擎 workspace(Cargo 不支持嵌套 workspace:引擎 crate 的",
        "#    `workspace = true` 继承一律解析到本根清单,缺键即整个工作区无法解析)──",
        f"# 生成:python3 {prefix}scripts/checks/export_dependency_mirror.py --prefix {prefix}",
        "# 校验:同脚本加 --check Cargo.toml",
        "[workspace.dependencies]",
    ]
    for name, spec in tables["dependencies"].items():
        lines.append(f"{toml_key(name)} = {toml_value(spec, prefix)}")
    for table, lints in tables["lints"].items():
        lines.append("")
        lines.append(f"[workspace.lints.{table}]")
        for key, value in lints.items():
            lines.append(f"{toml_key(key)} = {toml_value(value)}")
    return "\n".join(lines) + "\n"


def normalize(spec: object) -> dict:
    """去掉 path,字符串规格视作 `{version = ...}`,便于比对版本 / features。"""
    if isinstance(spec, str):
        return {"version": spec}
    if isinstance(spec, dict):
        return {k: v for k, v in spec.items() if k != "path"}
    return {"value": spec}


def check_mirror(
    upstream_root: pathlib.Path,
    consumer_root: pathlib.Path,
    upstream: dict,
    consumer: dict,
    prefix: str,
    exclude: set[str],
    allow_extra: set[str],
    strict_extra: bool,
    require_version: bool,
    allow_path_features: set[str],
) -> tuple[list[str], list[str]]:
    """返回(错误, 告警)。"""
    errors: list[str] = []
    warnings: list[str] = []
    tables = mirror_tables(upstream, prefix, exclude)
    upstream_members = {m.parent.relative_to(upstream_root).as_posix() for m in workspace_member_manifests(upstream_root, upstream)}
    consumer_deps: dict[str, object] = consumer.get("workspace", {}).get("dependencies", {})

    for name, spec in tables["dependencies"].items():
        if name not in consumer_deps:
            errors.append(f"缺少上游 workspace 依赖镜像:{name} = {toml_value(spec, prefix)}")
            continue
        mine = consumer_deps[name]
        if isinstance(spec, dict) and "path" in spec:
            expected_path = prefix + str(spec["path"])
            if not (isinstance(mine, dict) and mine.get("path") == expected_path):
                errors.append(f"path 依赖镜像不一致({name}):下游 = {mine!r},应为 path = {expected_path!r}")
            else:
                mine_norm, upstream_norm = normalize(mine), normalize(spec)
                mine_features, upstream_features = mine_norm.pop("features", []) or [], upstream_norm.pop("features", []) or []
                extra_features = sorted(set(mine_features) - set(upstream_features))
                missing_features = sorted(set(upstream_features) - set(mine_features))
                if mine_norm != upstream_norm:
                    errors.append(f"path 依赖的 package / default-features 等漂移({name}):下游 = {mine_norm!r},上游 = {upstream_norm!r}")
                elif missing_features:
                    errors.append(f"path 依赖缺少上游声明的 features({name}):{missing_features}")
                not_allowed = [feature for feature in extra_features if feature not in allow_path_features]
                if not_allowed:
                    errors.append(
                        f"path 依赖追加了上游未声明的 features({name}):{not_allowed};workspace 级 features 会经依赖图并集作用到全部引擎 crate。"
                        "确属有意请用 --allow-path-features 登记为告警"
                    )
                elif extra_features:
                    warnings.append(f"path 依赖追加 features(已登记):{name} + {extra_features}")
        else:
            # 外部依赖:版本与其余键必须一致;features 缺失即引擎能力缺口(错误),
            # 追加只影响下游自身并经并集带入引擎(告警)。
            mine_norm, upstream_norm = normalize(mine), normalize(spec)
            missing_features = sorted(set(upstream_norm.pop("features", []) or []) - set(mine_norm.pop("features", []) or []))
            extra_features = sorted(
                set(normalize(mine).get("features", []) or []) - set(normalize(spec).get("features", []) or [])
            )
            if mine_norm != upstream_norm:
                errors.append(f"外部依赖版本 / 特性漂移({name}):下游 = {mine!r},上游 = {spec!r}")
            elif missing_features:
                errors.append(f"外部依赖缺少上游声明的 features({name}):{missing_features}")
            elif extra_features:
                warnings.append(f"外部依赖追加 features:{name} + {extra_features}")

    for name, spec in consumer_deps.items():
        if name in tables["dependencies"] or name in exclude or name in allow_extra:
            continue
        if isinstance(spec, dict) and "path" in spec and str(spec["path"]).startswith(prefix):
            relative = str(spec["path"])[len(prefix) :]
            member_manifest = consumer_root / str(spec["path"]) / "Cargo.toml"
            if relative not in upstream_members:
                errors.append(f"别名依赖不指向上游 workspace 成员({name}):{spec['path']!r}")
            elif not member_manifest.is_file():
                errors.append(f"别名依赖路径不存在({name}):{spec['path']!r}")
            else:
                real_name = load_manifest(member_manifest).get("package", {}).get("name")
                # `package` 可省略:省略即要求依赖键名等于成员真实包名。
                if spec.get("package", name) != real_name:
                    errors.append(f"别名依赖 package 字段不一致({name}):声明 {spec.get('package', name)!r},成员真实包名 {real_name!r}")
            continue
        if isinstance(spec, dict) and "path" in spec:
            # 前缀之外的 path 依赖是下游自己的本地 crate,不属于「外部依赖镜像」范畴。
            continue
        message = f"下游独有的外部依赖声明(未在 --allow-extra 白名单):{name} = {spec!r}"
        (errors if strict_extra else warnings).append(message)

    upstream_lints, consumer_lints = tables["lints"], consumer.get("workspace", {}).get("lints", {})
    for table, lints in upstream_lints.items():
        mine = consumer_lints.get(table)
        if mine is None:
            errors.append(f"缺少 [workspace.lints.{table}]:引擎 crate 的 `[lints] workspace = true` 会回落到 cargo 默认级别")
            continue
        for key, value in lints.items():
            if key not in mine:
                errors.append(f"[workspace.lints.{table}] 缺少上游声明的 `{key}` = {toml_value(value)}")
            elif mine[key] != value:
                errors.append(f"[workspace.lints.{table}] 级别漂移({key}):下游 = {toml_value(mine[key])},上游 = {toml_value(value)}")

    inherited = inherited_package_fields(upstream_root, upstream)
    consumer_package = consumer.get("workspace", {}).get("package", {})
    for field, value in inherited.items():
        if field not in consumer_package:
            errors.append(f"[workspace.package] 缺少引擎 crate 继承的 `{field}`(上游 = {value!r})")
        elif consumer_package[field] != value:
            level = errors if (require_version or field not in IDENTITY_FIELDS) else warnings
            level.append(
                f"[workspace.package] {field} 不一致:下游 = {consumer_package[field]!r},上游 = {value!r}"
                + (";引擎 crate 将以下游版本号编译,CARGO_PKG_VERSION 派生的上报信息随之变化" if field == "version" else "")
            )
    return errors, warnings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="workspace 依赖镜像导出与下游奇偶校验")
    parser.add_argument("--upstream", type=pathlib.Path, default=ROOT / "Cargo.toml", help="上游根 Cargo.toml(缺省为本仓库)")
    parser.add_argument("--check", type=pathlib.Path, metavar="CONSUMER", help="校验下游根 Cargo.toml 而不是导出")
    parser.add_argument("--prefix", default="zhuye-agent/", help="下游根下引擎子模块的路径前缀(以 / 结尾)")
    parser.add_argument("--exclude", default="", help="逗号分隔:上游独有、下游无需镜像的依赖键(如 pyo3)")
    parser.add_argument("--allow-extra", default="", help="逗号分隔:下游独有、允许保留的依赖键(如 ratatui)")
    parser.add_argument("--allow-path-features", default="", help="逗号分隔:允许下游在引擎 path 依赖上追加的 feature 名(其余视为漂移)")
    parser.add_argument("--strict-extra", action="store_true", help="下游独有的依赖声明视为错误而非告警")
    parser.add_argument("--require-version", action="store_true", help="workspace.package.version 不一致视为错误")
    parser.add_argument("--json", action="store_true", help="导出为 JSON(供下游脚本消费)")
    args = parser.parse_args(argv)
    prefix = args.prefix if args.prefix.endswith("/") or not args.prefix else args.prefix + "/"
    exclude = {item for item in args.exclude.split(",") if item}
    allow_extra = {item for item in args.allow_extra.split(",") if item}

    try:
        upstream = load_manifest(args.upstream)
    except (OSError, tomllib.TOMLDecodeError) as error:
        print(f"读取上游清单失败:{error}", file=sys.stderr)
        return 2
    if args.check is None:
        if args.json:
            tables = mirror_tables(upstream, prefix, exclude)
            print(json.dumps(tables, ensure_ascii=False, indent=2))
        else:
            print(render_mirror(upstream, prefix, exclude), end="")
        return 0
    try:
        consumer = load_manifest(args.check)
    except (OSError, tomllib.TOMLDecodeError) as error:
        print(f"读取下游清单失败:{error}", file=sys.stderr)
        return 2
    errors, warnings = check_mirror(
        args.upstream.resolve().parent,
        args.check.resolve().parent,
        upstream,
        consumer,
        prefix,
        exclude,
        allow_extra,
        args.strict_extra,
        args.require_version,
        {item for item in args.allow_path_features.split(",") if item},
    )
    for warning in warnings:
        print(f"  [告警] {warning}", file=sys.stderr)
    for error in errors:
        print(f"  [错误] {error}", file=sys.stderr)
    if errors:
        print(f"workspace 镜像校验失败:{len(errors)} 处错误,{len(warnings)} 处告警", file=sys.stderr)
        return 1
    print(
        f"workspace 镜像校验通过:同步上游 {len(mirror_tables(upstream, prefix, exclude)['dependencies'])} 项依赖与 "
        f"{len(upstream.get('workspace', {}).get('lints', {}))} 张 lints 表"
        + (f";{len(warnings)} 处告警" if warnings else "")
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
