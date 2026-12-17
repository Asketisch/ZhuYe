"""能力覆盖层 · 插件 Release 直装(`zhuye plugin install-release`)。

本地 HTTP 桩模拟 GitHub Releases API(`/repos/<owner>/<repo>/releases/latest|tags/<tag>`)
与附件直链,对「选包 → 下载 → 按 `SHA256SUMS.txt` 强制校验 → `install_local` →
摘要入账」做字段级闭环:

- R1 默认宿主 triple:直装成功、`installed_plugins.json` 记录完整 sha256、缓存内容落地;
- R2 显式 triple + tag:请求打到 `/releases/tags/<tag>`,只下载指定平台的包;
- R3 校验不一致:拒绝且不留任何痕迹(无记账、无缓存目录);
- R4 Release 缺 `SHA256SUMS.txt`:拒绝(远程插件是可执行代码,不做无校验安装);
- R5 可行动报文:平台不匹配列出已有平台、插件未发布列出可用插件,且不发起下载;
- R6 参数面:缺 `--repo`、仓库形态非法。

运行:tests/run_all.sh functional,或
  ZHUYE_BIN=... python3 -m pytest tests/functional/runtime/test_plugin_release.py -v
"""

from __future__ import annotations

import hashlib
import io
import json
import pathlib
import platform
import sys
import tarfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from wire import Sandbox, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")

CHECKSUM_FILE = "SHA256SUMS.txt"
# 发布矩阵(release.yml)的全部 triple:桩对五个平台都发包,宿主在哪个 CI 上都有包。
TRIPLES = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
)
# 桩走 127.0.0.1:显式绕开宿主可能配置的系统代理(reqwest 读取 NO_PROXY)。
STUB_ENV = {"NO_PROXY": "127.0.0.1,localhost"}


def asset_name(version: str, triple: str) -> str:
    return f"zhuye-plugin-demo-{version}-{triple}.tar.gz"


def plugin_tar_gz(name: str = "demo", version: str = "0.1.0") -> bytes:
    """与 `scripts/plugins/package_plugin.sh` 同形的插件归档:`<name>/plugin.toml` + 一个负载文件。"""
    buffer = io.BytesIO()
    members = (
        (f"{name}/plugin.toml", f'name = "{name}"\nversion = "{version}"\n'.encode()),
        (f"{name}/payload.txt", b"release-payload"),
    )
    with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
        for rel, body in members:
            info = tarfile.TarInfo(rel)
            info.size = len(body)
            info.mode = 0o644
            tar.addfile(info, io.BytesIO(body))
    return buffer.getvalue()


class _ReleaseStub(BaseHTTPRequestHandler):
    """最小 GitHub Releases 桩:路由表与请求记录挂在 server 实例上,用例各自发布各自的 Release。"""

    def do_GET(self) -> None:  # noqa: N802(http.server 约定的方法名)
        server = self.server
        assert isinstance(server, ReleaseStubServer)
        server.hits.append(self.path)
        body = server.routes.get(self.path)
        if body is None:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args: object) -> None:
        pass


class ReleaseStubServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), _ReleaseStub)
        self.routes: dict[str, bytes] = {}
        self.hits: list[str] = []


@pytest.fixture()
def release_stub():
    server = ReleaseStubServer()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def publish(server: ReleaseStubServer, assets: dict[str, bytes], *, sums: bool = True, tag: str | None = None) -> str:
    """发布一个 Release:元数据 + 附件直链 + 汇总校验和;返回 API 根。"""
    base = f"http://127.0.0.1:{server.server_port}"
    release = f"tags/{tag}" if tag else "latest"
    names = [*assets, *([CHECKSUM_FILE] if sums else [])]
    listing = [
        {"name": name, "size": len(assets.get(name, b"")), "browser_download_url": f"{base}/dl/{name}"}
        for name in names
    ]
    server.routes[f"/repos/acme/widgets/releases/{release}"] = json.dumps(
        {"tag_name": tag or "v9.9.9", "assets": listing}
    ).encode()
    server.routes.update({f"/dl/{name}": body for name, body in assets.items()})
    if sums:
        server.routes[f"/dl/{CHECKSUM_FILE}"] = "".join(
            f"{hashlib.sha256(body).hexdigest()}  {name}\n" for name, body in assets.items()
        ).encode()
    return base


def host_triple() -> str | None:
    """与 `zhuye_plugin::host_target_triple` 同口径的宿主 triple(未知平台返回 None)。"""
    machine = platform.machine().lower()
    if sys.platform == "darwin":
        return "aarch64-apple-darwin" if machine == "arm64" else "x86_64-apple-darwin"
    if sys.platform.startswith("linux"):
        return {"x86_64": "x86_64-unknown-linux-gnu", "aarch64": "aarch64-unknown-linux-gnu"}.get(machine)
    if sys.platform == "win32":
        return {"amd64": "x86_64-pc-windows-msvc", "arm64": "aarch64-pc-windows-msvc"}.get(machine)
    return None


def installed_state(sandbox: Sandbox) -> dict:
    files = sorted(sandbox.home.rglob("installed_plugins.json"))
    assert len(files) <= 1, f"安装状态文件应唯一:{files}"
    return json.loads(files[0].read_text(encoding="utf-8")) if files else {}


def install(sandbox: Sandbox, base: str, *extra: str):
    return run_cli(
        sandbox,
        "plugin",
        "install-release",
        *extra,
        "--repo",
        "acme/widgets",
        "--api-base",
        base,
        env=STUB_ENV,
        timeout=60,
    )


def test_R1_宿主triple直装_校验通过且摘要入账(sandbox: Sandbox, release_stub: ReleaseStubServer) -> None:
    """不指定 triple 时按宿主选包;摘要记入 `installed_plugins.json` 的 `checksum_sha256`。"""
    require_binary()
    triple = host_triple()
    assert triple in TRIPLES, f"宿主 {sys.platform}/{platform.machine()} 不在发布矩阵内,无法用桩验证默认 triple"
    assets = {asset_name("0.1.0", t): plugin_tar_gz() for t in TRIPLES}
    base = publish(release_stub, assets)

    done = install(sandbox, base, "demo")
    assert done.returncode == 0, done.stderr
    asset = asset_name("0.1.0", triple)
    digest = hashlib.sha256(assets[asset]).hexdigest()
    assert "installed demo@inline 0.1.0" in done.stdout, done.stdout
    assert f"asset: {asset} (" in done.stdout, done.stdout
    assert f"sha256 verified {digest[:16]}…" in done.stdout, done.stdout

    entries = installed_state(sandbox)["plugins"]["demo@inline"]
    assert [entry["scope"] for entry in entries] == ["user"]
    assert entries[0]["version"] == "0.1.0"
    assert entries[0]["checksum_sha256"] == digest, "入账摘要必须是归档的完整 sha256"
    payload = pathlib.Path(entries[0]["install_path"]) / "payload.txt"
    assert payload.read_bytes() == b"release-payload"

    assert release_stub.hits.count("/repos/acme/widgets/releases/latest") == 1
    assert release_stub.hits.count(f"/dl/{asset}") == 1, release_stub.hits
    assert release_stub.hits.count(f"/dl/{CHECKSUM_FILE}") == 1
    listing = run_cli(sandbox, "plugin", "list", timeout=30)
    assert listing.returncode == 0 and "demo@inline" in listing.stdout, listing.stdout


def test_R2_显式triple与tag_只下载指定平台的包(sandbox: Sandbox, release_stub: ReleaseStubServer) -> None:
    require_binary()
    wanted = TRIPLES[2]
    assets = {
        asset_name("0.1.0", TRIPLES[0]): plugin_tar_gz(),
        asset_name("0.2.0", wanted): plugin_tar_gz(version="0.2.0"),
    }
    base = publish(release_stub, assets, tag="v0.2.0")

    done = install(
        sandbox,
        base,
        "demo",
        "--tag",
        "v0.2.0",
        "--triple",
        wanted,
    )
    assert done.returncode == 0, done.stderr
    assert "/repos/acme/widgets/releases/tags/v0.2.0" in release_stub.hits
    assert release_stub.hits.count(f"/dl/{asset_name('0.2.0', wanted)}") == 1
    assert f"/dl/{asset_name('0.1.0', TRIPLES[0])}" not in release_stub.hits, "不得下载别的平台的包"
    assert "installed demo@inline 0.2.0" in done.stdout, done.stdout


def test_R3_校验不一致_拒绝且不留痕(sandbox: Sandbox, release_stub: ReleaseStubServer) -> None:
    require_binary()
    wanted = TRIPLES[2]
    assets = {asset_name("0.1.0", t): plugin_tar_gz() for t in TRIPLES}
    base = publish(release_stub, assets)
    # 篡改清单:目标平台的包被换成全零摘要,模拟下载损坏或附件被替换。
    lines = release_stub.routes[f"/dl/{CHECKSUM_FILE}"].decode().splitlines()
    target = asset_name("0.1.0", wanted)
    release_stub.routes[f"/dl/{CHECKSUM_FILE}"] = "".join(
        (f"{'0' * 64}  {target}" if line.endswith(target) else line) + "\n" for line in lines
    ).encode()

    rejected = install(sandbox, base, "demo", "--triple", wanted)
    assert rejected.returncode != 0, "校验不一致必须以非零退出"
    assert "checksum 不匹配" in rejected.stderr, rejected.stderr
    assert "可能是下载损坏或附件被替换" in rejected.stderr, "摘要不一致必须给出可行动指引"
    assert installed_state(sandbox) == {}, "校验失败不得留下安装记录"
    assert not (sandbox.home / ".zhuye" / "plugins" / "cache" / "inline" / "demo").exists(), (
        "校验失败不得触碰插件缓存"
    )


def test_R4_缺校验和清单_拒绝(sandbox: Sandbox, release_stub: ReleaseStubServer) -> None:
    require_binary()
    wanted = TRIPLES[2]
    base = publish(release_stub, {asset_name("0.1.0", wanted): plugin_tar_gz()}, sums=False)

    rejected = install(sandbox, base, "demo", "--triple", wanted)
    assert rejected.returncode != 0
    assert f"缺少 {CHECKSUM_FILE}" in rejected.stderr, rejected.stderr
    assert installed_state(sandbox) == {}
    assert f"/dl/{asset_name('0.1.0', wanted)}" not in release_stub.hits, "缺清单时不得先下载附件"


def test_R5_可行动报文_不发起下载(sandbox: Sandbox, release_stub: ReleaseStubServer) -> None:
    require_binary()
    base = publish(release_stub, {asset_name("0.1.0", TRIPLES[0]): plugin_tar_gz()})

    mismatch = install(sandbox, base, "demo", "--triple", "riscv64gc-unknown-linux-gnu")
    assert mismatch.returncode != 0
    assert "仅有 aarch64-apple-darwin" in mismatch.stderr, mismatch.stderr

    unknown = install(sandbox, base, "nope", "--triple", TRIPLES[0])
    assert unknown.returncode != 0
    assert "可用插件:demo" in unknown.stderr, unknown.stderr
    assert not [hit for hit in release_stub.hits if hit.startswith("/dl/")], release_stub.hits
    assert installed_state(sandbox) == {}


def test_R6_参数面(sandbox: Sandbox, release_stub: ReleaseStubServer) -> None:
    require_binary()
    base = publish(release_stub, {})
    default_repo_attempt = run_cli(
        sandbox,
        "plugin",
        "install-release",
        "demo",
        "--api-base",
        base,
        env=STUB_ENV,
        timeout=30,
    )
    assert default_repo_attempt.returncode != 0
    assert any(
        "/repos/Asketisch/ZhuYe-Plugins/" in hit for hit in release_stub.hits
    ), f"缺省 --repo 应默认请求 Asketisch/ZhuYe-Plugins: {release_stub.hits}"

    release_stub.hits.clear()
    malformed = run_cli(
        sandbox,
        "plugin",
        "install-release",
        "demo",
        "--repo",
        "noseparator",
        "--api-base",
        base,
        env=STUB_ENV,
        timeout=30,
    )
    assert malformed.returncode != 0
    assert "owner/repo" in malformed.stderr, malformed.stderr
    assert release_stub.hits == [], "仓库形态非法时不得发起网络请求"
