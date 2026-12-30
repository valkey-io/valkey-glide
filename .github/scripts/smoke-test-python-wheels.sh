#!/usr/bin/env bash
# Installs the just-built async and sync wheels into fresh venvs and imports them.
# Usage: smoke-test-python-wheels.sh <python> <release version> <async wheels dir> <sync wheels dir>
# <python> needs a wheel for its own version in both dirs; the script fails if it has none.
set -euo pipefail
PYTHON=$1
RELEASE_VERSION=$2
ASYNC_WHEELS=$3
SYNC_WHEELS=$4

# Create venvs with --without-pip since ensurepip is broken on the
# self-hosted runner, then bootstrap pip via get-pip.py.
curl -sS https://bootstrap.pypa.io/get-pip.py -o /tmp/get-pip.py
bootstrap_pip() {
  # get-pip.py refuses interpreters older than its minimum; pip keeps a copy per old version.
  "$1" /tmp/get-pip.py && return
  curl -sSf "https://bootstrap.pypa.io/pip/$("$1" -c 'import sys; print("%d.%d" % sys.version_info[:2])')/get-pip.py" \
    -o /tmp/get-pip-versioned.py
  "$1" /tmp/get-pip-versioned.py
}

# --no-index makes the first install take the local wheel or fail, never a published one from
# PyPI (a re-run of a released version would otherwise pass without it); the second adds the
# dependencies.
install_local() {
  local pip=$1
  shift
  "$pip" install --no-index --no-deps "$@"
  "$pip" install "$@"
}

rm -rf /tmp/smoke-async /tmp/smoke-sync /tmp/smoke-both
"$PYTHON" -m venv --without-pip /tmp/smoke-async
bootstrap_pip /tmp/smoke-async/bin/python
install_local /tmp/smoke-async/bin/pip --find-links "$ASYNC_WHEELS" "valkey-glide==${RELEASE_VERSION}"
/tmp/smoke-async/bin/python -c "from glide import GlideClient; print('Async smoke test passed')"

"$PYTHON" -m venv --without-pip /tmp/smoke-sync
bootstrap_pip /tmp/smoke-sync/bin/python
install_local /tmp/smoke-sync/bin/pip --find-links "$SYNC_WHEELS" "valkey-glide-sync==${RELEASE_VERSION}"
/tmp/smoke-sync/bin/python -c "from glide_sync import GlideClient; print('Sync smoke test passed')"

/tmp/smoke-sync/bin/python - <<'PYEOF'
from glide_sync import GlideClient

assert GlideClient.rdma_available(), "wheel was built without RDMA support"
print("RDMA usable:", GlideClient.rdma_usable())
PYEOF

# With both clients installed, the sync client loads the FFI library
# from the async wheel, so that one needs RDMA too.
"$PYTHON" -m venv --without-pip /tmp/smoke-both
bootstrap_pip /tmp/smoke-both/bin/python
install_local /tmp/smoke-both/bin/pip --find-links "$ASYNC_WHEELS" --find-links "$SYNC_WHEELS" \
  "valkey-glide==${RELEASE_VERSION}" "valkey-glide-sync==${RELEASE_VERSION}"
/tmp/smoke-both/bin/python - <<'PYEOF'
import glide  # noqa: F401 (both clients import side by side)
from glide_shared._glide_ffi import LIB_FILE
from glide_sync import GlideClient

assert LIB_FILE.parent.name == "glide_shared", f"expected the async wheel's FFI library, loaded {LIB_FILE}"
assert GlideClient.rdma_available(), "the FFI library loaded with both wheels installed has no RDMA support"
print("Async and sync smoke test passed")
PYEOF
