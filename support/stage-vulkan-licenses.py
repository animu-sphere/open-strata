#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Stage the shaderc closure used by the Vulkan runtime producers."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.request import Request, urlopen


def fetch(url):
    request = Request(url, headers={"User-Agent": "OpenStrata/runtime-producer"})
    with urlopen(request, timeout=60) as response:
        return response.read()


def revision(value):
    if not re.fullmatch("[0-9a-f]{40}", value):
        raise ValueError(f"Expected a pinned SDK source revision, got {value!r}")
    return value


def windows_sources(version):
    if not re.fullmatch(r"\d+\.\d+\.\d+\.\d+", version):
        raise ValueError(f"Expected a versioned VULKAN_SDK directory, got {version!r}")
    config = json.loads(fetch(f"https://sdk.lunarg.com/sdk/download/{version}/windows/config.json"))
    if config["version"] != version:
        raise ValueError("Vulkan SDK config does not match the installed version")
    # shaderc's SDK branch pins its own compiler sources. The standalone
    # glslang and SPIRV-Tools entries in config.json can differ.
    wrapper = revision(config["repos"]["shaderc"]["commit"])
    base = "https://raw.githubusercontent.com"
    pins = json.loads(fetch(f"{base}/google/shaderc/{wrapper}/known_good.json"))
    by_repo = {item["subrepo"]: item for item in pins["commits"]}
    for repo, filename in (
        ("google/shaderc", "LICENSE"),
        ("KhronosGroup/glslang", "LICENSE.txt"),
        ("KhronosGroup/SPIRV-Tools", "LICENSE"),
        ("KhronosGroup/SPIRV-Headers", "LICENSE"),
    ):
        commit = revision(by_repo[repo]["commit"])
        yield repo.split("/")[1], f"https://github.com/{repo}", commit, fetch(
            f"{base}/{repo}/{commit}/{filename}"
        )


def ubuntu_sources():
    for package in ("libshaderc-dev", "glslang-dev", "spirv-tools", "spirv-headers"):
        source, version = subprocess.check_output(
            ["dpkg-query", "-W", "-f=${source:Package} ${source:Version}", package],
            text=True,
        ).split()
        text = (Path("/usr/share/doc") / package / "copyright").read_bytes()
        yield source, f"https://launchpad.net/ubuntu/+source/{source}", version, text


def stage(root, metadata_path, sources):
    metadata = json.loads(metadata_path.read_text(encoding="utf-8-sig"))
    dependencies = []
    for name, repository, version, text in sources:
        if not text.decode("utf-8").strip():
            raise ValueError(f"Empty license for {name}")
        directory = root / "share" / "licenses" / name
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "LICENSE").write_bytes(text)
        dependencies.append({
            "name": name,
            "version": version,
            "source": {"repository": repository, "revision": version},
        })
    metadata["sdk_dependencies"] = dependencies
    metadata_path.write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    sources = (windows_sources(Path(os.environ["VULKAN_SDK"]).name)
               if sys.platform == "win32" else ubuntu_sources())
    stage(Path(sys.argv[1]), Path(sys.argv[2]), sources)
