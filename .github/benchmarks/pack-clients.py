"""Package the exact CI debug build, including generated protobuf and native modules."""
import importlib.metadata as metadata
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

root = Path("python")
output = Path("wrapper-wheels").resolve()
output.mkdir()
for dist, package in (("valkey-glide", "glide"), ("valkey-glide-shared", "glide_shared"), ("valkey-glide-sync", "glide_sync")):
    installed = metadata.distribution(dist)
    wheel_meta = next(p for p in installed.files if p.name == "WHEEL")
    distinfo = installed.locate_file(wheel_meta).parent
    source = {
        "glide": root / "glide-async/python/glide",
        "glide_shared": root / "glide-shared/glide_shared",
        "glide_sync": installed.locate_file("glide_sync"),
    }[package]
    with tempfile.TemporaryDirectory() as directory:
        stage = Path(directory)
        shutil.copytree(source, stage/package, ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copytree(distinfo, stage/distinfo.name, ignore=shutil.ignore_patterns("RECORD", "direct_url.json", "INSTALLER", "REQUESTED"))
        subprocess.run([sys.executable, "-m", "wheel", "pack", str(stage), "-d", str(output)], check=True)
