"""macOS/Linux RSS sampling for the deterministic 5-second UI smoke scenario."""
from pathlib import Path
import json
import platform
import subprocess
import time

if platform.system() not in ("Darwin", "Linux"):
    raise SystemExit("Use Windows Process Explorer for native working-set measurements")
binary = Path(__file__).resolve().parents[1] / "target/release/modu-app"
started = time.monotonic()
process = subprocess.Popen([str(binary), "--smoke", "--theme", "light"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
peak_kib = 0
samples = 0
try:
    while process.poll() is None:
        if time.monotonic() - started > 15:
            raise TimeoutError("Smoke did not finish within 15 seconds")
        result = subprocess.run(["ps", "-p", str(process.pid), "-o", "rss="], capture_output=True, text=True)
        if result.stdout.strip():
            peak_kib = max(peak_kib, int(result.stdout.strip()))
            samples += 1
        time.sleep(0.1)
    stdout, stderr = process.communicate()
finally:
    if process.poll() is None:
        process.terminate()
        process.wait(timeout=5)
print(json.dumps({"platform": platform.platform(), "exit_code": process.returncode, "elapsed_seconds": round(time.monotonic() - started, 3), "sampled_peak_rss_mib": round(peak_kib / 1024, 2), "samples": samples, "stderr": stderr, "stdout": stdout, "scope": "UI process only; warm/uncontrolled filesystem cache; RSS excludes separately reported GPU allocation; not first-paint timing"}, ensure_ascii=False, indent=2))
if process.returncode:
    raise SystemExit(process.returncode)
