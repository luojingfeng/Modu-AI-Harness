#!/usr/bin/env python3
"""Build a drag-to-install macOS DMG for Modu.app with the bundled harness.

Expects `cargo build --release --locked` to have completed in both the app
directory and the harness workspace (default: the repository root next to
`app/`). Set HARNESS_DIR or MODU_SERVER_BINARY to override the harness
location.
"""
from __future__ import annotations

import json
import os
import platform
import plistlib
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
HARNESS_DIR = Path(os.environ.get("HARNESS_DIR", ROOT.parent)).expanduser()
RELEASE = HARNESS_DIR / "target" / "release"
DEFAULT_SERVER = RELEASE / "modu-server"
SERVER = Path(os.environ.get("MODU_SERVER_BINARY", DEFAULT_SERVER)).expanduser()
DIST = ROOT / "dist"
APP = DIST / "Modu.app"


def run(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(cmd, check=True, **kwargs)


def harness_version(server: Path) -> str:
    out = subprocess.check_output([str(server), "--job-protocol"], text=True)
    version = json.loads(out).get("binary_version")
    if not version:
        raise SystemExit(f"missing binary_version from {server} --job-protocol")
    return version


def app_version() -> str:
    with (APP / "Contents" / "Info.plist").open("rb") as stream:
        return plistlib.load(stream)["CFBundleShortVersionString"]


def install_notes(harness: str, app: str) -> str:
    return f"""MODU AI Harness 安装说明（macOS / Apple Silicon）

安装包内容
- Modu.app：MODU AI 桌面客户端 {app}
- 内置同版本 Modu AI Harness {harness} 服务端 modu-server
- 完整命令行工具位于 Modu.app/Contents/Resources/harness/：modu、modu-tui、modu-server

安装步骤
1. 将 Modu.app 拖入右侧的 Applications（应用程序）文件夹。
2. 打开“应用程序”，双击 Modu.app。
3. 首次在其他 Mac 上打开时，如果系统提示“无法验证开发者”或阻止打开：
   - 右键点击 Modu.app → 打开 → 再次点击“打开”；或
   - 打开“系统设置 → 隐私与安全性”，在安全性区域点击“仍要打开”。
   - 仍然无法打开时，在“终端”执行：
     sudo xattr -dr com.apple.quarantine "/Applications/Modu.app"
4. 打开 App 后，在“设置 → 模型与服务”新增模型，填写 API 地址、模型 ID 与 API Key；
   然后在左侧选择或打开本地项目文件夹即可开始使用。

无需安装 Rust、Cargo，也无需手动启动服务；App 会自动启动包内同版本的 modu-server。
本安装包不包含任何用户凭据、会话或个人配置。

签名说明：本安装包为本地 ad-hoc 签名，未做 Apple Developer ID 签名及 Apple 公证。
"""


def main() -> None:
    if not SERVER.is_file():
        raise SystemExit(f"missing built modu-server: {SERVER}")
    if not (ROOT / "target" / "release" / "modu-app").is_file():
        raise SystemExit("run `cargo build --release --locked` in the app directory first")

    version = harness_version(SERVER)
    env = os.environ.copy()
    env["MODU_SERVER_BINARY"] = str(SERVER)

    # package.py creates/refreshes dist/Modu.app, Info.plist, icon and signs it.
    run([sys.executable, str(ROOT / "scripts" / "package.py")], cwd=ROOT, env=env)

    bundle = APP / "Contents"
    # Ship the full harness CLI set inside the bundle for optional terminal use.
    tools = bundle / "Resources" / "harness"
    tools.mkdir(parents=True, exist_ok=True)
    for name in ("modu", "modu-tui", "modu-server"):
        source = SERVER.with_name(name)
        if not source.is_file():
            raise SystemExit(f"missing built harness tool: {source}")
        shutil.copy2(source, tools / name)

    # Re-sign the bundle after adding the bundled tools.
    run(["codesign", "--force", "--deep", "--sign", "-", str(APP)])
    run(["codesign", "--verify", "--deep", "--strict", "--verbose=2", str(APP)])

    app = app_version()
    arch = platform.machine()
    dmg_name = f"Modu-AI-Harness-{version}-macOS-{arch}.dmg"
    dmg_path = DIST / dmg_name
    if dmg_path.exists():
        dmg_path.unlink()

    with tempfile.TemporaryDirectory(prefix="modu-dmg-") as tmp:
        staging = Path(tmp)
        shutil.copytree(APP, staging / "Modu.app", symlinks=True)
        (staging / "Applications").symlink_to("/Applications")
        (staging / "安装说明.txt").write_text(
            install_notes(version, app), encoding="utf-8"
        )
        run(
            [
                "hdiutil",
                "create",
                "-volname",
                f"Modu AI Harness {version}",
                "-srcfolder",
                str(staging),
                "-fs",
                "HFS+",
                "-format",
                "UDZO",
                "-imagekey",
                "zlib-level=9",
                "-ov",
                str(dmg_path),
            ]
        )

    run(["hdiutil", "verify", str(dmg_path)])
    print(dmg_path)


if __name__ == "__main__":
    main()
