# syntax=docker/dockerfile:1.7
# ZhuYe-Family 统一跨平台 CI / 编译基础镜像（Ubuntu 24.04）
# 覆盖：ZhuYe（核心 + CLI + 双 SDK）/ ZhuYe-CLI / ZhuYe-Desktop（GPUI + CEF + Xvfb + AppImage）
#       以及 Windows MSVC 交叉检查（cargo-xwin: x86_64-pc-windows-msvc / aarch64-pc-windows-msvc）

FROM ubuntu:24.04

ARG TARGETARCH
ARG DEBIAN_FRONTEND=noninteractive

# 1. 切换清华大学 Ubuntu 24.04 镜像源（兼容 amd64 与 arm64/ports）并安装全部系统依赖
RUN set -eux; \
    if [ "${TARGETARCH}" = "arm64" ]; then \
        sed -i 's|http://ports.ubuntu.com/ubuntu-ports|http://mirrors.tuna.tsinghua.edu.cn/ubuntu-ports|g' /etc/apt/sources.list.d/ubuntu.sources; \
    else \
        sed -i 's|http://archive.ubuntu.com/ubuntu|http://mirrors.tuna.tsinghua.edu.cn/ubuntu|g; s|http://security.ubuntu.com/ubuntu|http://mirrors.tuna.tsinghua.edu.cn/ubuntu|g' /etc/apt/sources.list.d/ubuntu.sources; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
        build-essential cmake ninja-build clang lld llvm libclang-dev pkg-config \
        jq git curl wget ca-certificates xz-utils unzip zip dpkg file gosu tar gzip openssh-client time \
        python3 python3-dev python3-pip python3-venv python3-pil python3-pytest python3-yaml \
        libssl-dev patchelf libpipewire-0.3-dev libasound2-dev libgbm-dev libdrm-dev \
        libegl-dev libwayland-dev libx11-dev libxcb-shape0-dev libxcb-xfixes0-dev \
        libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev libvulkan-dev \
        libgl1-mesa-dri mesa-vulkan-drivers xvfb xauth desktop-file-utils \
        libnss3-dev libatk1.0-dev libatk-bridge2.0-dev libcups2-dev \
        libxcomposite-dev libxdamage-dev libxfixes-dev libxrandr-dev \
        libpango1.0-dev libcairo2-dev libxshmfence-dev; \
    rm -rf /var/lib/apt/lists/*

# 2. 安装 Node.js 24 LTS（从 npmmirror 下载预编译包，对齐 docs-gate / SDK 门禁）
RUN set -eux; \
    case "${TARGETARCH}" in \
        amd64) node_arch="linux-x64" ;; \
        arm64) node_arch="linux-arm64" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    tarball="$(curl -fsSL https://npmmirror.com/mirrors/node/latest-v24.x/SHASUMS256.txt | awk -v pat="${node_arch}.tar.xz" '$2 ~ pat"$" { print $2; exit }')"; \
    test -n "${tarball}"; \
    curl -fsSL "https://npmmirror.com/mirrors/node/latest-v24.x/${tarball}" -o /tmp/node.tar.xz; \
    tar -xJf /tmp/node.tar.xz --strip-components=1 -C /usr/local; \
    rm -f /tmp/node.tar.xz; \
    npm config set registry https://registry.npmmirror.com --global; \
    node --version; npm --version

# 3. 安装 Python 工具包（pyte 供 ZhuYe-CLI 终端仿真测试，maturin 供 ZhuYe 原生 Python 绑定）
RUN set -eux; \
    pip3 install --no-cache-dir --break-system-packages \
        -i https://pypi.tuna.tsinghua.edu.cn/simple \
        pyte maturin

# 4. 预解压 FUSE-free appimagetool（按 ELF 节表末尾定位真实 SquashFS 偏移后 unsquashfs 解包，兼容无 /dev/fuse 与 Rosetta 2 容器）
RUN set -eux; \
    apt-get update && apt-get install -y --no-install-recommends squashfs-tools && rm -rf /var/lib/apt/lists/*

RUN set -eux; \
    case "${TARGETARCH}" in \
        amd64) tool_arch="x86_64" ;; \
        arm64) tool_arch="aarch64" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${tool_arch}.AppImage" -o /tmp/appimagetool.AppImage; \
    offset="$(python3 -c 'import struct; d = open("/tmp/appimagetool.AppImage", "rb").read(); shoff, = struct.unpack_from("<Q", d, 40); shent, shnum = struct.unpack_from("<HH", d, 58); idx = d.find(b"hsqs", shoff + shent * shnum); assert idx >= 0; print(idx)')"; \
    unsquashfs -o "${offset}" -d /opt/appimagetool /tmp/appimagetool.AppImage >/dev/null; \
    printf '#!/usr/bin/env sh\nexec /opt/appimagetool/AppRun "$@"\n' > /usr/local/bin/appimagetool; \
    chmod 0755 /usr/local/bin/appimagetool; \
    rm -f /tmp/appimagetool.AppImage; \
    appimagetool --version

# 5. 创建非 root 用户 runner（UID/GID 1000，确保 0o444 / readonly 权限测试不被 root 绕过）
RUN set -eux; \
    if id -u 1000 >/dev/null 2>&1; then \
        old_user="$(id -nu 1000)"; \
        if [ "${old_user}" != "runner" ]; then \
            usermod -l runner -d /home/runner -m "${old_user}"; \
            groupmod -n runner "${old_user}"; \
        fi; \
    else \
        groupadd -g 1000 runner; \
        useradd -m -u 1000 -g 1000 -s /bin/bash runner; \
    fi; \
    mkdir -p /workspace /cache/sccache /opt/xwin /usr/local/cargo /usr/local/rustup /home/runner/.cargo; \
    chown -R runner:runner /workspace /cache /opt/xwin /usr/local/cargo /usr/local/rustup /home/runner

# 6. 安装 Rust stable 工具链、跨平台目标与预编译扩展工具（不留源码编译缓存）
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_DIST_SERVER=https://rsproxy.cn \
    RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN set -eux; \
    curl --proto '=https' --tlsv1.2 -sSf https://rsproxy.cn/rustup-init.sh \
      | sh -s -- -y --default-toolchain stable --profile minimal --no-modify-path; \
    rustup component add rustfmt clippy; \
    rustup target add \
        x86_64-unknown-linux-gnu \
        aarch64-unknown-linux-gnu \
        x86_64-pc-windows-msvc \
        aarch64-pc-windows-msvc; \
    curl -L --proto '=https' --tlsv1.2 -sSf \
      https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh | bash; \
    cargo binstall -y \
        sccache \
        cargo-nextest \
        cargo-audit@0.22.0 \
        cargo-xwin; \
    rm -rf /usr/local/cargo/registry/* /usr/local/cargo/git/* /tmp/*

# 7. 预缓存 Windows x64 / arm64 MSVC CRT 与 WinSDK 到 /opt/xwin（并立刻清理临时工程，零构建缓存残留）
ENV XWIN_CACHE_DIR=/opt/xwin
RUN set -eux; \
    mkdir -p /tmp/xwin-warmup/src; \
    printf '[package]\nname = "xwin-warmup"\nversion = "0.1.0"\nedition = "2021"\n' > /tmp/xwin-warmup/Cargo.toml; \
    printf 'fn main() {}\n' > /tmp/xwin-warmup/src/main.rs; \
    (cd /tmp/xwin-warmup && cargo xwin check --target x86_64-pc-windows-msvc); \
    (cd /tmp/xwin-warmup && cargo xwin check --target aarch64-pc-windows-msvc); \
    rm -rf /tmp/xwin-warmup /usr/local/cargo/registry/* /usr/local/cargo/git/* /tmp/*; \
    chown -R runner:runner /opt/xwin /usr/local/cargo /usr/local/rustup

# 8. Git safe.directory、Clang/LLVM 20（满足最新 WinSDK CRT STL1000 >= Clang 19 要求）与 runner Cargo 配置
RUN set -eux; \
    apt-get update && apt-get install -y --no-install-recommends \
        clang-20 lld-20 llvm-20 libclang-20-dev; \
    rm -rf /var/lib/apt/lists/*; \
    ln -sf /usr/bin/clang-20 /usr/bin/clang; \
    ln -sf /usr/bin/clang++-20 /usr/bin/clang++; \
    ln -sf /usr/bin/clang-20 /usr/bin/clang-cl; \
    ln -sf /usr/bin/lld-20 /usr/bin/lld; \
    ln -sf /usr/bin/lld-link-20 /usr/bin/lld-link; \
    ln -sf /usr/bin/llvm-ar-20 /usr/bin/llvm-ar; \
    ln -sf /usr/bin/llvm-lib-20 /usr/bin/llvm-lib; \
    ln -sf /usr/bin/llvm-rc-20 /usr/bin/llvm-rc; \
    ln -sf /usr/bin/llvm-mt-20 /usr/bin/llvm-mt; \
    ln -sf /usr/bin/clang-20 /opt/xwin/clang-cl; \
    clang --version; lld-link --version; \
    git config --system --add safe.directory '*'; \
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
        | tee /usr/local/cargo/config.toml /home/runner/.cargo/config.toml >/dev/null; \
    chown -R runner:runner /usr/local/cargo /home/runner/.cargo

COPY entrypoint.sh /usr/local/bin/zhuye-entrypoint.sh
RUN chmod 0755 /usr/local/bin/zhuye-entrypoint.sh

WORKDIR /workspace
ENTRYPOINT ["/usr/local/bin/zhuye-entrypoint.sh"]
CMD ["sleep", "infinity"]
