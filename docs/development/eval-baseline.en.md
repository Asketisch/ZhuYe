# Real-Task Evaluation: Baseline and Before/After Comparison

<p align="center">  <a href="eval-baseline.md">中文</a> · <b>English</b>  </p>

This document explains how to use the repository's evaluation harness
("fixed task set + objective verification + scoring + quality gate")
to establish a **reproducible** baseline and compare success rate,
latency, and cost before and after changes.

## Components

| Component | Location | Role |
|---|---|---|
| Fixed task set | `tests/eval/cases.json` | 18 tasks covering fixes, merges, long-context recovery, untrusted files, batched read/write, isolation failures, interrupt recovery, and concurrent turns; writes `sha256` into the report |
| Runner | `tests/eval/run.py` | Runs baseline vs. candidate binaries under the same model and prompt profile in interleaved adjacent pairs, recording outcomes, latency, tokens, tool calls, and traces |
| Verifier | `tests/eval/run.py` (`verify`) | **Never trusts model self-reports**: runs independent external programs to verify artifacts and protected files |
| Scorer | `crates/abilities/zhuye-eval` (`zhuye-eval-score`) | Library supports both `EvalRunner::deterministic_only()` and `EvalRunner::with_judge(LlmJudge)`; the `zhuye-eval-score` binary runs `deterministic_only()` assertions |
| Quality gate | `tests/eval/policy.json` + `tests/eval/eval_policy.py` | Pure-function verdict covering success-rate regression, per-case regression, latency/token regression, and sample count |

## Offline & Gateway Self-Checks (No Credentials, Zero Cost, CI-Ready)

```bash
bash tests/eval/run_offline.sh          # or ./tests/run_all.sh eval-offline (ZHUYE_EVAL_OFFLINE_OUTPUT overrides output dir)
./tests/run_all.sh e2e-gateway          # local ScriptedGateway real HTTP/SSE wire gate (or pass --gateway directly to run.py)
```

Uses the `mock` provider or local `ScriptedGateway` (`--gateway`, real HTTP/SSE wire inside the test process) to verify that sandboxing, external verification, scoring, and gating all work end-to-end. **Self-check pass rates validate the harness pipeline, not real model quality** — real baselines must come from `tests/eval/run_quality.sh`.

## Real Quality Baseline (Requires Model Credentials)

```bash
export ZHUYE_EVAL_BASELINE=/path/to/baseline-zhuye
export ZHUYE_EVAL_CANDIDATE=/path/to/candidate-zhuye
export ZHUYE_EVAL_MODEL=<fixed-model-id>
export ZHUYE_EVAL_BASE_URL=<provider-base-url>
export ZHUYE_EVAL_API_KEY=<credential>
export ZHUYE_EVAL_REPETITIONS=3
# Optional: ZHUYE_EVAL_POLICY / ZHUYE_EVAL_BASELINE_PROFILE / ZHUYE_EVAL_CANDIDATE_PROFILE
bash tests/eval/run_quality.sh
```

Artifacts are written to `target/eval-quality/report.json` and
`target/eval-quality/gate.json` (override with `ZHUYE_EVAL_OUTPUT`):

- `gate.json` — standalone quality-gate decision (`mode`, `policy_path`,
  `policy_sha256`, `verdict`, `would_block`, `violations`,
  `insufficient`);
- `versions.<role>.cases.<case>` — per-case `pass`/`fail`/`infra_error`,
  `mean_elapsed_s`, `input_tokens` / `output_tokens`, `cost_usd` (when
  prices are given), `tool_calls` / `tool_errors`;
- `versions.<role>.categories.<kind>` — category rollups including
  `success_rate`, `cache_hit_rate`, cache read/write tokens, and separate
  cache-warming statistics;
- `versions.<role>.results[]` — per-run failure reasons and sanitized
  event traces (`events.json`);
- `comparison.<case>` and `category_comparison.<kind>` — deltas including
  `pass_delta`, `mean_elapsed_delta_s`, `input_tokens_delta` /
  `output_tokens_delta`, `tool_calls_delta`, and `tool_errors_delta`
  (when either side hits `infra_error`, result count deltas are kept
  while quality/usage deltas become `null`).

`ZHUYE_EVAL_MODE` controls enforcement: `observe` (default) only records
`would_block`, while `enforce` returns exit `1` on `regression` or
`incomplete`. Per `tests/eval/policy.json`, collect at least 10 paired
real runs before calibrating thresholds and switching to `enforce`.
`tests/eval/run.py` exit codes:
`0` = pass (or `observe` without `infra_error`); `1` = `regression` or
`incomplete` under `enforce`; `2` = any `infra_error` (**always returns
`2` even under `observe`**, as do CLI argument errors).

The harness answers plan interactions with `manual_approve` in isolated
synthetic tasks, retains per-tool approval policies afterward, explicitly
denies standalone tool approval requests, and only processes newly
submitted requests after resume.

Long-context tasks pin a 1000-token compaction trigger threshold,
require observing a compaction summary event before resume, and expect
the target artifact to be written after resume; retained recent messages
still consume context, so inspect report token deltas alongside the
summary event.

## Baseline Recording Requirements

1. Keep `ZHUYE_EVAL_MODEL`, `ZHUYE_EVAL_BASE_URL`, prompt profiles
   (`--baseline-profile` / `--candidate-profile`), and repetition count
   fixed across comparisons;
2. Archive `report.json` alongside both binary `sha256` digests
   recorded inside the report;
3. Eliminate any `infra_error` before interpreting quality deltas;
4. Supply USD per-1M-token rates via `ZHUYE_EVAL_INPUT_PRICE` and
   `ZHUYE_EVAL_OUTPUT_PRICE` (`--input-price` / `--output-price`). Missing
   pricing or usage leaves `cost_usd` as `null`. Token pricing uses the
   input price uniformly, with cache read/write tracked separately and
   grounded in session turn usage events (interrupted turns fall back to
   pre-exit receipts); unrecorded activity or independent cache-warming /
   summarization calls may incur additional provider cost.
