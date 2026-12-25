"""Run native checks; use the same entry point on macOS, Windows and Linux."""
from pathlib import Path
import subprocess

root = Path(__file__).resolve().parents[1]
for command in (
    ["cargo", "fmt", "--all", "--check"],
    ["cargo", "test", "--locked", "--no-default-features"],
    ["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"],
    ["cargo", "build", "--locked", "--release"],
):
    print("+", " ".join(command), flush=True)
    subprocess.run(command, cwd=root, check=True)

