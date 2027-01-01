"""Offline Windows rehearsal. Run from the staged SS root after packaging."""
import copy
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(".github/scripts").resolve()))
from updater_manifests import write_manifests

repo = "wuyan19/serial-studio"
config = json.loads(Path("crates/tauri-app/tauri.conf.json").read_bytes())
version = config["version"]
tag = "v" + version
release = Path("target/release")
output = release / "rehearsal"
output.mkdir(exist_ok=True)
base = f"https://github.com/{repo}/releases/download/{tag}/"
mirror = "https://ghproxy.net/"
latest = f"https://github.com/{repo}/releases/latest/download/"
verify = release / "examples/verify_asset.exe"
env = {k: v for k, v in os.environ.items() if not k.startswith("TAURI_SIGNING_")}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check(source, assets):
    write_manifests(output, source, repo, tag, assets)
    direct, proxied = [json.loads((output / name).read_bytes())
                       for name in ("latest.json", "latest-mirror.json")]
    require(direct["version"] == proxied["version"] == version, "version")
    require(direct["platforms"].keys() == proxied["platforms"].keys() == files.keys(), "platform")
    for platform, path in files.items():
        entry = direct["platforms"][platform]
        require(entry["url"] == base + path.name, "asset mismatch")
        require(proxied["platforms"][platform] == dict(entry, url=mirror + entry["url"]), "mirror")
        require(digest(path) == hashes[platform], "hash")
        sig = output / (platform + ".sig")
        sig.write_text(entry["signature"], encoding="ascii")
        subprocess.run([verify, public, sig, path], check=True, stderr=subprocess.PIPE)
    return direct, proxied


def reject(case, source, assets, error):
    try:
        check(source, assets)
    except error:
        print("blocked", case)
        return
    raise RuntimeError("accepted " + case)


require(config["plugins"]["updater"]["endpoints"] ==
        [latest + "latest.json", mirror + latest + "latest-mirror.json"], "endpoint order")
portable = release / f"serial-studio-portable-x64_{tag.removeprefix('v')}.exe"
shutil.copyfile(release / "serial-studio.exe", portable)
require(digest(portable) == digest(release / "serial-studio.exe"), "portable")
installer, = (release / "bundle/nsis").glob(f"*_{version}_x64-setup.exe")
files = {"windows-x86_64": output / installer.name.replace(" ", "."),
         "linux-x86_64": output / "test.AppImage",
         "darwin-x86_64": output / "test-x64.app.tar.gz",
         "darwin-aarch64": output / "test-arm64.app.tar.gz"}
shutil.copyfile(installer, files["windows-x86_64"])
assets = {}
source = {"version": version, "platforms": {}}
public = output / "test.pub"
with tempfile.TemporaryDirectory() as tmp:
    private = Path(tmp) / "test.key"
    signer = ["cargo", "tauri", "signer"]
    subprocess.run(signer + ["generate", "--ci", "-p", "fixture", "-w", private],
                   stdout=subprocess.DEVNULL, env=env, check=True)
    shutil.copyfile(str(private) + ".pub", public)
    for i, (platform, path) in enumerate(files.items(), 1):
        if i != 1:
            path.write_bytes(("sample " + platform).encode())
        subprocess.run(signer + ["sign", "-f", private, "-p", "fixture", path],
                       stdout=subprocess.DEVNULL, env=env, check=True)
        assets[str(i)] = path.name
        url = f"https://api.github.com/repos/{repo}/releases/assets/{i}" if i % 2 else base + path.name
        source["platforms"][platform] = {"url": url, "signature": Path(str(path) + ".sig").read_text().strip()}

hashes = {k: digest(v) for k, v in files.items()}
(output / "fixtures.json").write_text(json.dumps(dict(assets=assets, hashes=hashes, source=source), indent=2))
direct, proxy = check(source, assets)
require(check(direct, assets) == (direct, proxy), "idempotence")
reject("missing asset", source, {k: v for k, v in assets.items() if k != "1"}, ValueError)
sample = files["linux-x86_64"]
original = sample.read_bytes()
sample.write_bytes(b"replaced")
reject("replaced file", source, assets, ValueError)
sample.write_bytes(original)
bad = copy.deepcopy(source)
bad["platforms"]["linux-x86_64"]["signature"] = source["platforms"]["darwin-x86_64"]["signature"]
reject("wrong signature", bad, assets, subprocess.CalledProcessError)
check(source, assets)
print(portable.name, digest(portable), "R3 passed")
