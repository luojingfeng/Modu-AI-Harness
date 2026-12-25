"""Package an already-built native executable. No signing credentials required."""
from pathlib import Path
import os
import platform
import plistlib
import shutil
import subprocess

root = Path(__file__).resolve().parents[1]
target = Path(os.environ.get("CARGO_TARGET_DIR", root / "target"))
system = platform.system()
exe = "modu-app.exe" if system == "Windows" else "modu-app"
binary = target / "release" / exe
if not binary.is_file():
    raise SystemExit("Run cargo build --release --locked first")
server_exe = "modu-server.exe" if system == "Windows" else "modu-server"
server = Path(os.environ.get("MODU_SERVER_BINARY", root.parent / "target" / "release" / server_exe))
if system != "Windows" and not server.is_file():
    raise SystemExit("Build harness: cargo build --release -p modu-server; or set MODU_SERVER_BINARY")
dist = root / "dist"
dist.mkdir(exist_ok=True)
if system == "Darwin":
    subprocess.run(["sh", str(root / "scripts" / "build-icon.sh")], check=True)
    bundle = dist / "Modu.app" / "Contents"
    (bundle / "MacOS").mkdir(parents=True, exist_ok=True)
    (bundle / "Resources").mkdir(parents=True, exist_ok=True)
    shutil.copy2(root / "assets" / "brand" / "Modu.icns", bundle / "Resources" / "Modu.icns")
    shutil.copy2(binary, bundle / "MacOS" / "modu-app")
    shutil.copy2(server, bundle / "MacOS" / server_exe)
    with (bundle / "Info.plist").open("wb") as stream:
        plistlib.dump({
            "CFBundleName": "Modu AI Harness", "CFBundleDisplayName": "Modu AI Harness",
            "CFBundleIdentifier": "com.jflquant.modu.desktop",
            "CFBundleExecutable": "modu-app", "CFBundlePackageType": "APPL",
            "CFBundleIconFile": "Modu.icns",
            "CFBundleShortVersionString": "0.2.0", "CFBundleVersion": "2",
            "NSHighResolutionCapable": True, "LSMinimumSystemVersion": "12.0",
        }, stream)
    subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(dist / "Modu.app")], check=True)
    print(dist / "Modu.app")
else:
    folder = dist / f"Modu-{system}-{platform.machine()}"
    folder.mkdir(exist_ok=True)
    shutil.copy2(binary, folder / exe)
    if server.is_file():
        shutil.copy2(server, folder / server_exe)
    shutil.copy2(root / "README.md", folder / "README.md")
    print(shutil.make_archive(str(folder), "zip", root_dir=folder))
