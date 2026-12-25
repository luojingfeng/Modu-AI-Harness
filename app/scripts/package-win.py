#!/usr/bin/env python3
"""Package the Windows x64 app + harness into a portable zip and NSIS installer.

Expects the Windows release builds to exist:
  app:     app/target/x86_64-pc-windows-gnu/release/modu-app.exe
  harness: ../target/x86_64-pc-windows-gnu/release/{modu,modu-server,modu-tui}.exe
Set WIN_HARNESS_TARGET_DIR or MAKENSIS to override discovery.
"""
from __future__ import annotations

import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
APP_EXE = ROOT / "target" / "x86_64-pc-windows-gnu" / "release" / "modu-app.exe"
HARNESS_RELEASE = Path(
    os.environ.get(
        "WIN_HARNESS_TARGET_DIR",
        ROOT.parent / "target" / "x86_64-pc-windows-gnu" / "release",
    )
)
DIST = ROOT / "dist" / "windows"
ICON = ROOT / "assets" / "brand" / "Modu.ico"
ARCH = "x64"


def run(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
    print("+", " ".join(cmd), flush=True)
    return subprocess.run(cmd, check=True, **kwargs)


def harness_version() -> str:
    text = (ROOT.parent / "Cargo.toml").read_text(encoding="utf-8")
    section = text.split("[workspace.package]", 1)[1].split("[", 1)[0]
    match = re.search(r'^version\s*=\s*"([^"]+)"', section, re.M)
    if not match:
        raise SystemExit("cannot read harness workspace.package.version")
    return match.group(1)


def app_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
    return match.group(1) if match else "0.0.0"


def ensure_icon() -> Path:
    if ICON.is_file():
        return ICON
    # Render from the same transparent vector source as the macOS icon.
    from PIL import Image

    svg = ROOT / "assets" / "brand" / "logo.svg"
    sizes = [16, 24, 32, 48, 64, 128, 256]
    images = []
    with tempfile.TemporaryDirectory() as tmp:
        for size in sizes:
            png = Path(tmp) / f"{size}.png"
            run(["rsvg-convert", "-w", str(size), "-h", str(size), str(svg), "-o", str(png)])
            images.append(Image.open(png).convert("RGBA").copy())
    images[-1].save(ICON, format="ICO", sizes=[(s, s) for s in sizes], append_images=images[:-1])
    return ICON


def install_notes(version: str, app: str) -> str:
    return f"""MODU AI Harness 安装说明（Windows x64）

安装包内容
- Modu.exe：MODU AI 桌面客户端 {app}
- modu-server.exe：同版本 Modu AI Harness {version} 服务端
- tools\\modu.exe、tools\\modu-tui.exe：命令行工具

安装步骤
1. 双击 Modu-AI-Harness-{version}-Setup-{ARCH}.exe，按向导安装（默认安装到当前用户目录，无需管理员权限）。
2. 安装完成后，从桌面快捷方式或开始菜单打开“MODU AI Harness”。
3. 首次使用请在 App 内“设置 → 模型与服务”新增模型，填写 API 地址、模型 ID 与 API Key；
   然后在左侧选择或打开项目文件夹。
4. 无需安装 Rust、Cargo，也无需手动启动服务；App 会自动启动同目录的 modu-server.exe。
   如需使用命令行工具，可在 cmd 中先执行 `set HOME=%USERPROFILE%`，再运行 tools\\modu.exe 等。

说明
- 本安装包未做代码签名，Windows SmartScreen 可能提示“Windows 已保护你的电脑”；请点击“更多信息 → 仍要运行”。
- 命令执行优先使用 Git for Windows 自带的 bash（若已安装）；未安装时使用 cmd.exe。
  建议安装 Git for Windows 以获得更好的 POSIX 命令兼容性；也可设置环境变量 MODU_SHELL 指定 shell。
- 本安装包不包含任何用户凭据、会话或个人配置；卸载不会删除 %USERPROFILE%\\.modu 中的用户数据。
"""


NSIS_TEMPLATE = r"""Unicode True
SetCompressor /SOLID lzma
!include "MUI2.nsh"
!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\Modu.exe"
!define MUI_FINISHPAGE_RUN_TEXT "运行 MODU AI Harness"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"

Name "MODU AI Harness ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\Modu AI Harness"
InstallDirRegKey HKCU "Software\ModuAIHarness" "InstallDir"
RequestExecutionLevel user

Section "Install"
  SetOutPath "$INSTDIR"
  File "Modu.exe"
  File "modu-server.exe"
  File "Modu.ico"
  File "安装说明.txt"
  SetOutPath "$INSTDIR\tools"
  File "tools\modu.exe"
  File "tools\modu-tui.exe"
  SetOutPath "$INSTDIR"

  CreateDirectory "$SMPROGRAMS\MODU AI Harness"
  CreateShortcut "$SMPROGRAMS\MODU AI Harness\MODU AI Harness.lnk" "$INSTDIR\Modu.exe" "" "$INSTDIR\Modu.ico"
  CreateShortcut "$SMPROGRAMS\MODU AI Harness\卸载 MODU AI Harness.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortcut "$DESKTOP\MODU AI Harness.lnk" "$INSTDIR\Modu.exe" "" "$INSTDIR\Modu.ico"

  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\ModuAIHarness" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "DisplayName" "MODU AI Harness"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "Publisher" "MODU AI"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness" "NoRepair" 1
SectionEnd

Section "Uninstall"
  Delete "$DESKTOP\MODU AI Harness.lnk"
  Delete "$SMPROGRAMS\MODU AI Harness\MODU AI Harness.lnk"
  Delete "$SMPROGRAMS\MODU AI Harness\卸载 MODU AI Harness.lnk"
  RMDir "$SMPROGRAMS\MODU AI Harness"
  Delete "$INSTDIR\tools\modu.exe"
  Delete "$INSTDIR\tools\modu-tui.exe"
  RMDir "$INSTDIR\tools"
  Delete "$INSTDIR\Modu.exe"
  Delete "$INSTDIR\modu-server.exe"
  Delete "$INSTDIR\Modu.ico"
  Delete "$INSTDIR\安装说明.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ModuAIHarness"
  DeleteRegKey HKCU "Software\ModuAIHarness"
SectionEnd
"""


def find_makensis() -> tuple[Path, Path]:
    override = os.environ.get("MAKENSIS")
    if override:
        path = Path(override).expanduser().resolve()
        return path, path.parents[2] if path.parent.name == "mac" else path.parent
    cache = Path.home() / "Library" / "Caches" / "electron-builder"
    for candidate in sorted(cache.glob("nsis-*/nsis-*")) + sorted(cache.glob("nsis-*")):
        makensis = candidate / "mac" / "makensis"
        if makensis.is_file():
            return makensis, candidate
    found = shutil.which("makensis")
    if found:
        path = Path(found).resolve()
        return path, path.parent
    raise SystemExit("makensis not found; set MAKENSIS=/path/to/makensis")


def main() -> None:
    if not APP_EXE.is_file():
        raise SystemExit(f"missing Windows app binary: {APP_EXE}")
    tools: dict[str, Path] = {}
    for name in ("modu-server.exe", "modu.exe", "modu-tui.exe"):
        source = HARNESS_RELEASE / name
        if not source.is_file():
            raise SystemExit(f"missing Windows harness binary: {source}")
        tools[name] = source

    version = harness_version()
    app = app_version()
    icon = ensure_icon()
    DIST.mkdir(parents=True, exist_ok=True)
    folder_name = f"Modu-AI-Harness-{version}-windows-{ARCH}"
    staging_out = DIST / folder_name
    zip_path = DIST / f"{folder_name}-portable.zip"
    setup_path = DIST / f"Modu-AI-Harness-{version}-Setup-{ARCH}.exe"

    if staging_out.exists():
        shutil.rmtree(staging_out)
    staging_out.mkdir(parents=True)
    (staging_out / "tools").mkdir()
    shutil.copy2(APP_EXE, staging_out / "Modu.exe")
    shutil.copy2(tools["modu-server.exe"], staging_out / "modu-server.exe")
    shutil.copy2(tools["modu.exe"], staging_out / "tools" / "modu.exe")
    shutil.copy2(tools["modu-tui.exe"], staging_out / "tools" / "modu-tui.exe")
    shutil.copy2(icon, staging_out / "Modu.ico")
    (staging_out / "安装说明.txt").write_text(install_notes(version, app), encoding="utf-8")

    if zip_path.exists():
        zip_path.unlink()
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for path in sorted(staging_out.rglob("*")):
            if path.is_file():
                archive.write(path, Path(folder_name) / path.relative_to(staging_out))
    print(zip_path)

    makensis, nsis_dir = find_makensis()
    with tempfile.TemporaryDirectory(prefix="modu-win-nsis-") as tmp:
        tmp_dir = Path(tmp)
        work = tmp_dir / "payload"
        shutil.copytree(staging_out, work)
        nsi = work / "installer.nsi"
        outfile = tmp_dir / "ModuInstaller.exe"
        content = (
            NSIS_TEMPLATE.replace("${ICON}", str(work / "Modu.ico").replace("\\", "/"))
            .replace("${VERSION}", version)
            .replace("${OUTFILE}", str(outfile).replace("\\", "/"))
        )
        nsi.write_text(content, encoding="utf-8-sig")
        env = os.environ.copy()
        env["NSISDIR"] = str(nsis_dir)
        run([str(makensis), str(nsi)], cwd=work, env=env)
        if setup_path.exists():
            setup_path.unlink()
        shutil.move(str(outfile), setup_path)
    print(setup_path)


if __name__ == "__main__":
    main()
