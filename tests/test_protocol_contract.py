"""协议形状快照与冻结守卫自测（L2）。

沉淀背景：
- Protocol v0 约定「既有 `Op` / `EventMsg` / `RolloutRecord` 变体字段与 wire 名不可改动，
  新变体非破坏追加」，但此前只有 `EventMsg` 靠 `tests/contracts/events.json` 的 serde
  roundtrip 做到字段级守护；`Op`（客户端 → 引擎）与 `RolloutRecord`（JSONL 持久化，
  影响跨版本恢复）没有字段级守卫。
- `discriminant_covers_all_variants`（Rust 侧）曾名为「全变体穷举」却只构造 55 / 76 个
  变体：只断言「非空 + 无重复」的覆盖测试是假绿。

守卫面（`scripts/checks/protocol_shape.py`）：
1. 已提交快照与当前源码一致——任何协议形状变化都必须经 `--write` 留下可评审的 diff；
2. 破坏性变更（删变体 / 删改字段 / 改类型 / 可选变必填 / 新增必填）未在
   `approved_breaking` 登记即红；
3. 解析器自身可信：doc 注释与字符串里的括号不干扰配对，`rename_all` / `rename` /
   `default` / `skip` 等 serde 属性口径正确；
4. 快照里的 `EventMsg` wire 名与 serde 验证过的 `events.json` 样本表逐一对上。
"""

from __future__ import annotations

import copy
import importlib.util
import json
import pathlib
import subprocess
import sys
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "checks" / "protocol_shape.py"

_spec = importlib.util.spec_from_file_location("protocol_shape", SCRIPT)
assert _spec and _spec.loader
shape = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(shape)

SYNTHETIC = '''
/// 文档里有花括号 {"type": "x"} 与括号 ( ) 和逗号 , 不能干扰配对。
#[derive(Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    /// 单元变体。
    Shutdown,
    /// 结构体变体。
    UserInput {
        items: Vec<UserInputItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<
            String,
        >,
    },
    /// newtype 变体。
    Wrapped(Payload),
    /// 多行元组变体。
    Pair(
        String,
        u64,
    ),
    #[serde(skip)]
    Hidden,
}

#[serde(rename_all = "camelCase", default)]
pub struct Payload {
    pub field_one: String,
    #[serde(rename = "renamed_two")]
    pub field_two: Option<u8>,
    pub thread: ThreadId,
    pub unit: Unit,
}

pub struct ThreadId(pub Uuid);

pub struct Unit;
'''


def synthetic_shape() -> dict:
    return shape.build_shape({"src/op.rs": SYNTHETIC}, wire_enums=("Op",))


def base_shape() -> dict:
    """供差异判定使用的最小形状:1 个枚举 × 3 个变体 + 1 个载荷。"""
    return {
        "comment": "x",
        "approved_breaking": {},
        "enums": {
            name: {"tag": "type", "untagged": False, "variants": {}}
            for name in shape.WIRE_ENUMS
        },
        "payloads": {},
    }


def variant(shape_: str = "unit", **extra) -> dict:
    return {"rust": "X", "shape": shape_} | extra


class ParserGuards(unittest.TestCase):
    def test_mask_ignores_brackets_inside_comments_and_literals(self) -> None:
        source = (
            'let a = "{[()]}"; // 尾注释 , (\n'
            "let b = r#\"a,b(c)\"#; /* 块注释 { } */ let c = '{'; let d = '\"'\n"
            "let e = 1;"
        )
        masked = shape.mask_rust(source)
        self.assertEqual(masked.count("\n"), 2, "掩码必须保留换行以维持行号")
        self.assertEqual([ch for ch in masked if ch in "(){}[],"], [], masked)
        self.assertIn("let e = 1;", masked)
        # 生命周期不是字符字面量,不得被掩码吞掉后续文本。
        lifetime = "fn f<'a>(x: &'a str) {}"
        self.assertEqual(shape.mask_rust(lifetime), lifetime)

    def test_extracts_unit_struct_newtype_tuple_and_skipped_variants(self) -> None:
        built = synthetic_shape()
        op = built["enums"]["Op"]
        self.assertEqual(op["tag"], "type")
        self.assertEqual(list(op["variants"]), ["shutdown", "user_input", "wrapped", "pair"])
        self.assertEqual(op["variants"]["shutdown"], {"rust": "Shutdown", "shape": "unit"})
        self.assertEqual(
            op["variants"]["user_input"],
            {
                "rust": "UserInput",
                "shape": "struct",
                "fields": {
                    "items": {"type": "Vec<UserInputItem>", "optional": False},
                    "note": {"type": "Option<String>", "optional": True},
                },
            },
        )
        self.assertEqual(op["variants"]["wrapped"], {"rust": "Wrapped", "shape": "newtype", "types": ["Payload"]})
        self.assertEqual(op["variants"]["pair"]["types"], ["String", "u64"])

    def test_payload_attributes_follow_serde_semantics(self) -> None:
        payloads = synthetic_shape()["payloads"]
        self.assertEqual(
            payloads["Payload"],
            {
                "kind": "struct",
                "fields": {
                    "fieldOne": {"type": "String", "optional": True},
                    "renamed_two": {"type": "Option<u8>", "optional": True},
                    "thread": {"type": "ThreadId", "optional": True},
                    "unit": {"type": "Unit", "optional": True},
                },
            },
        )
        self.assertEqual(payloads["ThreadId"], {"kind": "tuple", "types": ["Uuid"]})
        self.assertEqual(payloads["Unit"], {"kind": "struct", "fields": {}})

    def test_snake_case_follows_serde_boundary_rule(self) -> None:
        self.assertEqual(shape.apply_rename_all("snake_case", "McpElicitationResponse"), "mcp_elicitation_response")
        self.assertEqual(shape.apply_rename_all("snake_case", "ToolCallEnd"), "tool_call_end")
        self.assertEqual(shape.apply_rename_all("snake_case", "already_snake"), "already_snake")
        self.assertEqual(shape.apply_rename_all(None, "Whatever"), "Whatever")


class ClassificationGuards(unittest.TestCase):
    """差异判定:以 `before → after` 的最小形状逐条核对级别与键。"""

    def setUp(self) -> None:
        self.before = base_shape()
        self.before["enums"]["Op"]["variants"] = {
            "unit_op": variant("unit"),
            "struct_op": variant("struct", fields={"keep": {"type": "String", "optional": False}, "opt": {"type": "Option<u8>", "optional": True}}),
            "newtype_op": variant("newtype", types=["Payload"]),
        }
        self.before["payloads"]["Payload"] = {"kind": "struct", "fields": {"a": {"type": "u32", "optional": False}}}
        self.after = copy.deepcopy(self.before)

    def keys(self, level: str | None = None) -> set[str]:
        return {key for lev, key, _ in shape.classify(self.before, self.after) if level in (None, lev)}

    def test_identical_shapes_have_no_differences(self) -> None:
        self.assertEqual(shape.classify(self.before, self.after), [])
        self.assertEqual(shape.evaluate(self.before, self.after)[0], 0)

    def test_removed_variant_is_breaking(self) -> None:
        del self.after["enums"]["Op"]["variants"]["unit_op"]
        self.assertEqual(self.keys("breaking"), {"Op/unit_op"})

    def test_wire_rename_is_reported_as_rename_not_plain_removal(self) -> None:
        variants = self.after["enums"]["Op"]["variants"]
        variants["unit_op_renamed"] = variants.pop("unit_op")
        notes = {key: note for _, key, note in shape.classify(self.before, self.after)}
        self.assertIn("wire 名变化:unit_op → unit_op_renamed", notes["Op/unit_op"])

    def test_field_removal_type_change_and_required_promotion_are_breaking(self) -> None:
        fields = self.after["enums"]["Op"]["variants"]["struct_op"]["fields"]
        del fields["keep"]
        fields["opt"]["type"] = "Option<u16>"
        fields["opt"]["optional"] = False
        differences = shape.classify(self.before, self.after)
        self.assertEqual(
            {key for level, key, _ in differences if level == "breaking"},
            {"Op/struct_op.keep", "Op/struct_op.opt"},
        )
        notes = [note for _, key, note in differences if key == "Op/struct_op.opt"]
        self.assertTrue(any("字段类型变化" in n for n in notes), notes)
        self.assertTrue(any("可选变为必填" in n for n in notes), notes)

    def test_new_field_classification_depends_on_optionality(self) -> None:
        fields = self.after["enums"]["Op"]["variants"]["struct_op"]["fields"]
        fields["added_opt"] = {"type": "Option<String>", "optional": True}
        self.assertEqual(self.keys("breaking"), set())
        self.assertEqual(self.keys("additive"), {"Op/struct_op.added_opt"})
        fields["added_required"] = {"type": "String", "optional": False}
        self.assertEqual(self.keys("breaking"), {"Op/struct_op.added_required"})

    def test_appended_variant_is_additive_and_mid_insertion_is_flagged(self) -> None:
        self.after["enums"]["Op"]["variants"]["appended"] = variant("unit")
        self.assertEqual(self.keys("breaking"), set())
        self.assertNotIn("Op", self.keys("additive"))
        rebuilt = {"unit_first": variant("unit")} | self.after["enums"]["Op"]["variants"]
        self.after["enums"]["Op"]["variants"] = rebuilt
        notes = {key: note for _, key, note in shape.classify(self.before, self.after)}
        self.assertIn("未追加在末尾", notes["Op"])

    def test_newtype_payload_change_and_payload_removal(self) -> None:
        self.after["enums"]["Op"]["variants"]["newtype_op"]["types"] = ["Other"]
        self.assertEqual(self.keys("breaking"), {"Op/newtype_op"})
        # 载荷类型不再被任何变体引用 = 清理,属增量;载荷本身的字段不变才算。
        self.before["enums"]["Op"]["variants"]["newtype_op"]["types"] = ["String"]
        self.after = copy.deepcopy(self.before)
        self.after["payloads"] = {}
        self.assertEqual(self.keys("breaking"), set())
        self.assertEqual(self.keys("additive"), {"payload/Payload"})

    def test_payload_field_changes_are_classified_like_variant_fields(self) -> None:
        self.after["payloads"]["Payload"]["fields"]["b"] = {"type": "String", "optional": False}
        self.assertEqual(self.keys("breaking"), {"payload/Payload.b"})
        self.after["payloads"]["Payload"]["fields"]["b"]["optional"] = True
        self.after["payloads"]["Payload"]["kind"] = "enum"
        self.assertEqual(self.keys("breaking"), {"payload/Payload"})

    def test_evaluate_exit_codes_cover_approved_additive_and_breaking(self) -> None:
        self.after["enums"]["Op"]["variants"]["struct_op"]["fields"]["extra"] = {"type": "Option<u8>", "optional": True}
        code, lines = shape.evaluate(self.before, self.after)
        self.assertEqual((code, lines[-1][:8]), (1, "协议形状有增量:"))
        del self.after["enums"]["Op"]["variants"]["unit_op"]
        code, lines = shape.evaluate(self.before, self.after)
        self.assertEqual(code, 1)
        self.assertTrue(any("协议冻结守卫失败" in line for line in lines), lines)
        self.before["approved_breaking"] = {"Op/unit_op": "评审通过:有意下线"}
        code, lines = shape.evaluate(self.before, self.after)
        self.assertEqual(code, 1, "已批准的破坏 + 未刷新的增量仍应提示刷新快照")
        self.assertTrue(any("已批准" in line for line in lines), lines)
        self.assertFalse(any("协议冻结守卫失败" in line for line in lines), lines)


class RepositoryGuards(unittest.TestCase):
    """对真实仓库的守卫:快照新鲜、与 serde 样本表一致、diff 管线可用。"""

    @classmethod
    def setUpClass(cls) -> None:
        cls.snapshot = json.loads(shape.SNAPSHOT.read_text(encoding="utf-8"))

    def test_committed_snapshot_passes_check(self) -> None:
        result = subprocess.run([sys.executable, str(SCRIPT), "--check"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr or result.stdout)

    def test_event_wire_names_match_serde_verified_sample_table(self) -> None:
        samples = json.loads((ROOT / "tests/contracts/events.json").read_text(encoding="utf-8"))["events"]
        names = list(self.snapshot["enums"]["EventMsg"]["variants"])
        # 样本表按键名字典序存放,与枚举声明顺序无关:只比集合。
        self.assertEqual(len(names), len(set(names)), "快照 EventMsg 存在重复 wire 名")
        self.assertEqual(set(names), set(samples), "快照 EventMsg 与 events.json 样本表的变体集合不一致")

    def test_coverage_md_events_json_count_matches_samples(self) -> None:
        import re

        samples = json.loads((ROOT / "tests/contracts/events.json").read_text(encoding="utf-8"))["events"]
        coverage = (ROOT / "tests/COVERAGE.md").read_text(encoding="utf-8")
        matches = re.findall(r"`tests/contracts/events\.json`\s+(\d+)\s*变体", coverage)
        self.assertTrue(matches, "tests/COVERAGE.md 未找到 `tests/contracts/events.json` N 变体 表述")
        for count in matches:
            self.assertEqual(
                int(count),
                len(samples),
                f"tests/COVERAGE.md 写作 events.json {count} 变体，实际样本表为 {len(samples)}",
            )

    def test_snapshot_invariants(self) -> None:
        enums = self.snapshot["enums"]
        self.assertEqual(list(enums), list(shape.WIRE_ENUMS))
        for name, enum in enums.items():
            self.assertEqual(enum["tag"], "type", name)
            self.assertGreater(len(enum["variants"]), 0, name)
            for wire in enum["variants"]:
                self.assertRegex(wire, r"^[a-z][a-z0-9_]*$", f"{name} 的 wire 名不是 snake_case:{wire}")
        for anchor in ("user_input", "compact", "interrupt", "rewind", "shutdown"):
            self.assertIn(anchor, enums["Op"]["variants"])
        # newtype 载荷要么解析成可达类型,要么是外部类型;绝不能残留括号。
        for enum in enums.values():
            for wire, entry in enum["variants"].items():
                for type_text in entry.get("types", []):
                    self.assertNotIn(")", type_text, f"{wire} 的载荷类型带残留括号")

    def test_only_hand_editable_key_is_approved_breaking(self) -> None:
        self.assertIn("勿手改", self.snapshot["comment"])
        self.assertIsInstance(self.snapshot["approved_breaking"], dict)
        self.assertEqual(
            {k: v for k, v in self.snapshot["approved_breaking"].items() if not (isinstance(v, str) and v.strip())},
            {},
            "approved_breaking 的每个键都必须附非空理由",
        )

    def test_diff_pipeline_reads_git_revisions(self) -> None:
        same = subprocess.run(
            [sys.executable, str(SCRIPT), "diff", "HEAD", "HEAD", "--json"], capture_output=True, text=True
        )
        self.assertEqual(same.returncode, 0, same.stderr)
        self.assertEqual(json.loads(same.stdout)["differences"], [])

    def test_diff_requires_a_start_revision(self) -> None:
        result = subprocess.run([sys.executable, str(SCRIPT), "diff"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("起点版本", result.stderr)


if __name__ == "__main__":
    unittest.main()
