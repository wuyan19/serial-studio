"""Run in the SS workspace with Zig 0.13.0. Run the PTY smoke on Linux."""
import hashlib
import re
import subprocess
import sys
from pathlib import Path

tag = sys.argv[1]
if not re.fullmatch(r"v[0-9][0-9A-Za-z.+-]*", tag):
    raise ValueError("expected a release tag such as v0.26.2")
targets = {"x86_64-linux-musl": 62, "aarch64-linux-musl": 183,
           "arm-linux-musleabihf": 40, "riscv64-linux-musl": 243}
dist = Path("dist")
dist.mkdir(exist_ok=True)
sums = []
for target, machine in targets.items():
    arch = target.split("-")[0]
    if arch == "arm":
        arch = "armv7"
    out = dist / f"ss-board-bridge-{tag}-{arch}"
    subprocess.run(["zig", "cc", "-target", target, "-O2", "-static", "-s",
                    f'-DBRIDGE_VERSION="{tag}"', "-o", out, "examples/ss-board-bridge.c"], check=True)
    data = out.read_bytes()
    if data[:4] != bytes.fromhex("7f454c46") or int.from_bytes(data[18:20], "little") != machine or tag.encode() not in data:
        raise ValueError(out)
    sums.append(f"{hashlib.sha256(data).hexdigest()}  {out.name}\n")
Path("ss-board-bridge.sha256").write_text("".join(sums), encoding="ascii", newline="\n")
