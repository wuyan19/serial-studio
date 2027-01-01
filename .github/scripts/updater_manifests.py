"""Shared by release.yml and the local rehearsal. Draft assets are indexed by ID."""
import copy
import json
import os
from pathlib import Path
import subprocess
from urllib.parse import quote, unquote

MIRROR = "https://ghproxy.net/"


def convert(source, repo, tag, assets):
    direct = copy.deepcopy(source)
    if not direct["platforms"] or direct["version"].removeprefix("v") != tag.removeprefix("v"):
        raise ValueError("invalid platforms or release version")
    api = f"https://api.github.com/repos/{repo}/releases/assets/"
    base = f"https://github.com/{repo}/releases/download/{tag}/"
    for platform, entry in direct["platforms"].items():
        url = entry["url"]
        if url.startswith(api):
            name = assets.get(url[len(api):])
        elif url.startswith(base):
            name = unquote(url[len(base):])
        else:
            raise ValueError(f"{platform}: unexpected repository or tag")
        if not name or name not in assets.values() or "/" in name or name in (".", ".."):
            raise ValueError(f"{platform}: missing release asset")
        if not entry.get("signature"):
            raise ValueError(f"{platform}: missing signature")
        entry["url"] = base + quote(name, safe="-._~+")
    mirror = copy.deepcopy(direct)
    for entry in mirror["platforms"].values():
        entry["url"] = MIRROR + entry["url"]
    return direct, mirror


def write_manifests(directory, source, repo, tag, assets):
    outputs = convert(source, repo, tag, assets)
    for name, data in zip(("latest.json", "latest-mirror.json"), outputs):
        (directory / name).write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding="utf8")


if __name__ == "__main__":
    tag = os.environ["TAG"]
    repo = os.environ["GITHUB_REPOSITORY"]
    # The release is still a draft. The public releases/tags endpoint cannot see it.
    rows = subprocess.check_output([
        "gh", "api", f"repos/{repo}/releases", "--paginate", "--jq",
        f'.[] | select(.tag_name=={json.dumps(tag)}) | .assets[] | [.id,.name] | @tsv',
    ]).decode()
    assets = dict(row.split("\t", 1) for row in rows.splitlines())
    write_manifests(Path.cwd(), json.loads(Path("latest.json").read_bytes()), repo, tag, assets)
