# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import sys
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

import pytest
import setuptools

SETUP_PATH = Path(__file__).resolve().parent.parent / "setup.py"


@pytest.fixture
def setup_module(monkeypatch):
    spec = spec_from_file_location("glide_sync_setup", SETUP_PATH)
    assert spec is not None and spec.loader is not None
    module = module_from_spec(spec)
    monkeypatch.setitem(sys.modules, spec.name, module)
    monkeypatch.syspath_prepend(str(SETUP_PATH.parent))
    monkeypatch.setattr(setuptools, "setup", Mock())
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize("build_target", [None, "x86_64-apple-darwin"])
@pytest.mark.parametrize("target_override", [None, "relative", "absolute"])
def test_build_ext_reads_cargo_outputs_from_cargo_target_dir(
    monkeypatch, tmp_path, setup_module, target_override, build_target
):
    if target_override is None:
        monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
        target = Path("target")
    else:
        target = tmp_path / "cache" if target_override == "absolute" else Path("cache")
        monkeypatch.setenv("CARGO_TARGET_DIR", str(target))
    if build_target is None:
        monkeypatch.delenv("CARGO_BUILD_TARGET", raising=False)
    else:
        # A cross build: cargo nests the outputs under the target triple.
        monkeypatch.setenv("CARGO_BUILD_TARGET", build_target)
        target = target / build_target
    monkeypatch.setenv("RELEASE_MODE", "1")
    ffi_path = tmp_path / "ffi"
    monkeypatch.setitem(
        setup_module.VENDORED_DEPENDENCIES,
        "ffi",
        setup_module.VendorFolder(source=ffi_path, dist=ffi_path),
    )
    shared_path = tmp_path / "glide-shared"
    shared_path.mkdir()
    monkeypatch.setattr(setup_module, "GLIDE_SHARED_RS_DIST", shared_path)
    monkeypatch.setattr(
        setup_module.sysconfig, "get_config_var", Mock(return_value=".ext")
    )
    monkeypatch.setattr(
        setup_module,
        "sys",
        SimpleNamespace(platform="linux", executable=sys.executable),
    )
    monkeypatch.setattr(setup_module.subprocess, "run", Mock())
    copy = Mock()
    monkeypatch.setattr(setup_module.shutil, "copy2", copy)
    monkeypatch.setattr(setup_module.build_ext_orig, "run", Mock())
    monkeypatch.setattr(setup_module, "cleanup_vendored", Mock())
    command = setup_module.build_ext(setup_module.BinaryDistribution())
    command.build_lib = str(tmp_path / "build")

    command.run()

    assert [c.args[0] for c in copy.call_args_list] == [
        ffi_path / target / "release" / "libglide_ffi.so",
        shared_path / target / "release" / "lib_fast_response.so",
    ]
