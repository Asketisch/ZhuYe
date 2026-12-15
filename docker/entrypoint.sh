#!/usr/bin/env bash
set -euo pipefail

# 仅修正挂载点顶层所有权，避免递归遍历庞大缓存卷拖慢启动。
for dir in \
    /cache \
    /cache/sccache \
    "${CEF_PATH:-/cache/cef}" \
    /usr/local/cargo/registry \
    /usr/local/cargo/git \
    /workspace/target \
    /workspace/.test-results \
    /workspace/zhuye-agent/target \
    /workspace/sdks/typescript/node_modules
do
    if [ -d "$dir" ] && [ "$(stat -c '%u' "$dir")" = "0" ]; then
        chown runner:runner "$dir"
    fi
done

# 若容器内存小于 10 GiB，自动将默认 CARGO_BUILD_JOBS 限流到 6，防 18 核并发链接 OOM。
if [ -z "${CARGO_BUILD_JOBS:-}" ] && [ -r /proc/meminfo ]; then
    mem_kb="$(awk '/^MemTotal:/ { print $2; exit }' /proc/meminfo || echo 0)"
    if [ "${mem_kb:-0}" -gt 0 ] && [ "${mem_kb:-0}" -lt 10485760 ]; then
        export CARGO_BUILD_JOBS=6
    fi
fi

export HOME=/home/runner
export USER=runner
export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
export SCCACHE_DIR="${SCCACHE_DIR:-/cache/sccache}"
export XWIN_CACHE_DIR="${XWIN_CACHE_DIR:-/opt/xwin}"

# 确保 CARGO_HOME/config.toml 始终指向 rsproxy.cn 与 sccache（兼容已构建镜像）
if [ ! -f "$CARGO_HOME/config.toml" ]; then
    printf '%s\n' \
        '[source.crates-io]' \
        'replace-with = "rsproxy"' \
        '' \
        '[source.rsproxy]' \
        'registry = "sparse+https://rsproxy.cn/index/"' \
        '' \
        '[build]' \
        'rustc-wrapper = "sccache"' \
        '' \
        '[env]' \
        'SCCACHE_CACHE_SIZE = "15G"' \
        > "$CARGO_HOME/config.toml"
    chown runner:runner "$CARGO_HOME/config.toml"
fi

if [ "$(id -u)" = "0" ]; then
    exec gosu runner "$@"
fi
exec "$@"
