"""Pack the installed CI debug clients as wheels for retries of this run."""

import subprocess
import sys
from importlib.metadata import distribution
from pathlib import Path
from shutil import copytree, ignore_patterns
from tempfile import TemporaryDirectory

# Maturin's editable installs put their native extensions in the checkout.
# The sync client is installed into site-packages by setuptools.
clients = {
    "valkey-glide": Path("python/glide-async/python/glide"),
    "valkey-glide-shared": Path("python/glide-shared/glide_shared"),
    "valkey-glide-sync": distribution("valkey-glide-sync").locate_file("glide_sync"),
}
output = Path(sys.argv[1]).resolve()
output.mkdir(parents=True, exist_ok=True)
for name, package in clients.items():
    dist = distribution(name)
    metadata = next(path.parent for path in dist.files if path.name == "WHEEL")
    with TemporaryDirectory() as directory:
        stage = Path(directory)
        copytree(package, stage / package.name, ignore=ignore_patterns("__pycache__"))
        copytree(
            dist.locate_file(metadata),
            stage / metadata.name,
            ignore=ignore_patterns(
                "RECORD", "INSTALLER", "REQUESTED", "direct_url.json"
            ),
        )
        subprocess.run(
            [sys.executable, "-m", "wheel", "pack", str(stage), "-d", str(output)],
            check=True,
        )
