# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import sys
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import Mock

import pytest

BACKEND_PATH = (
    Path(__file__).resolve().parent.parent / "build_backend" / "glide_build_backend.py"
)
PROTOS = ("command_request", "connection_request", "response")


@pytest.fixture
def backend(monkeypatch, tmp_path):
    """The backend, pointed at a checkout laid out under tmp_path."""
    spec = spec_from_file_location("glide_build_backend", BACKEND_PATH)
    assert spec is not None and spec.loader is not None
    module = module_from_spec(spec)
    monkeypatch.setitem(sys.modules, spec.name, module)
    spec.loader.exec_module(module)
    root = tmp_path / "python" / "glide-async"
    for name, path in {
        "ROOT": root,
        "REPO": tmp_path,
        "SHARED_DIR": root / "python" / "glide_shared",
        "FFI_SRC": root / "ffi-src",
        "FFI_SBOM": root / "ffi-src" / "glide-ffi.cyclonedx.json",
        "PROTO_DIR": tmp_path / "glide-core" / "src" / "protobuf",
    }.items():
        monkeypatch.setattr(module, name, path)
    monkeypatch.setattr(module, "FROM_SDIST", False)
    for proto in PROTOS:
        touch(module.PROTO_DIR / f"{proto}.proto")
    monkeypatch.setattr(module.maturin, "build_sdist", Mock())
    monkeypatch.setattr(module.maturin, "build_wheel", Mock())
    return module


def touch(path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.touch()


def files_under(path: Path) -> set:
    return {p.relative_to(path).as_posix() for p in path.rglob("*") if p.is_file()}


def test_build_sdist_stages_glide_shared_and_the_ffi_sources(
    backend, monkeypatch, tmp_path
):
    shared_sources = ["__init__.py"] + [f"protobuf/{p}_pb2.py" for p in PROTOS]
    for name in shared_sources + ["libglide_ffi.so", "_fast_response.abi3.so"]:
        touch(tmp_path / "python" / "glide-shared" / "glide_shared" / name)
    crate_sources = []
    for crate in backend.FFI_CRATES:
        crate_sources += [f"{crate}/Cargo.toml", f"{crate}/src/lib.rs"]
        for left_out in ("target/debug/lib.so", "tests/test.rs", "benches/b.rs"):
            touch(tmp_path / crate / left_out)
    for source in crate_sources:
        touch(tmp_path / source)
    sbom = tmp_path / "ffi.cyclonedx.json"
    sbom.touch()
    monkeypatch.setenv("GLIDE_FFI_SBOM", str(sbom))
    staged = {}
    backend.maturin.build_sdist.side_effect = lambda *_: staged.update(
        shared=files_under(backend.SHARED_DIR), ffi=files_under(backend.FFI_SRC)
    )

    backend.build_sdist("dist")

    assert staged == {
        "shared": set(shared_sources),
        "ffi": set(crate_sources)
        | {f"glide-core/src/protobuf/{p}.proto" for p in PROTOS}
        | {"glide-ffi.cyclonedx.json"},
    }
    assert not backend.SHARED_DIR.exists() and not backend.FFI_SRC.exists()


@pytest.mark.parametrize(
    "interrupted, dev_build",
    [
        (False, {"_fast_response.abi3.so", "removed_module.py"}),
        (True, {"_fast_response.abi3.so", "removed_module.py"}),
        # `dev.py build --client async --wheel` copies the whole package.
        (False, {"__init__.py", "libglide_ffi.so", "removed_module.py"}),
    ],
)
def test_build_sdist_sets_a_development_build_aside(
    backend, tmp_path, interrupted, dev_build
):
    shared_sources = ["__init__.py"] + [f"protobuf/{p}_pb2.py" for p in PROTOS]
    for name in shared_sources:
        touch(tmp_path / "python" / "glide-shared" / "glide_shared" / name)
    for crate in backend.FFI_CRATES:
        touch(tmp_path / crate / "Cargo.toml")
    where = backend.SHARED_DIR
    if interrupted:
        # A killed build leaves the development build set aside, with the
        # sources copy in its place.
        where = backend.ROOT / "target" / "glide_shared.dev-build"
        touch(backend.SHARED_DIR / "__init__.py")
    for name in dev_build:
        touch(where / name)
    staged = {}
    backend.maturin.build_sdist.side_effect = lambda *_: staged.update(
        shared=files_under(backend.SHARED_DIR)
    )

    backend.build_sdist("dist")

    assert staged["shared"] == set(shared_sources)
    assert files_under(backend.SHARED_DIR) == dev_build


def test_build_sdist_removes_the_sources_copy_a_killed_build_left(backend, tmp_path):
    for name in ["__init__.py"] + [f"protobuf/{p}_pb2.py" for p in PROTOS]:
        touch(tmp_path / "python" / "glide-shared" / "glide_shared" / name)
    for crate in backend.FFI_CRATES:
        touch(tmp_path / crate / "Cargo.toml")
    touch(backend.SHARED_DIR / "__init__.py")

    backend.build_sdist("dist")

    assert not backend.SHARED_DIR.exists()


def test_build_sdist_refuses_without_the_generated_protobuf_modules(backend, tmp_path):
    touch(tmp_path / "python/glide-shared/glide_shared/protobuf/response_pb2.py")

    with pytest.raises(
        RuntimeError,
        match="lacks command_request_pb2.py, connection_request_pb2.py; generate them",
    ):
        backend.build_sdist("dist")
    backend.maturin.build_sdist.assert_not_called()


@pytest.fixture
def sdist_build(backend, monkeypatch):
    """A wheel build from an sdist, with cargo and its outputs stubbed out."""
    monkeypatch.setattr(backend, "FROM_SDIST", True)
    backend.FFI_SRC.joinpath("ffi").mkdir(parents=True)
    backend.SHARED_DIR.mkdir(parents=True)
    for name in (
        "GLIDE_ASYNC_RDMA",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "MATURIN_PEP517_ARGS",
    ):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(backend.shutil, "which", lambda tool, path=None: tool)
    monkeypatch.setattr(
        backend.subprocess, "run", Mock(return_value=CompletedProcess([], 0))
    )
    monkeypatch.setattr(backend.shutil, "copy2", Mock())
    return backend


@pytest.mark.parametrize(
    ("rdma", "features"), [(None, ["--features", "rdma"]), ("0", [])]
)
@pytest.mark.parametrize("build_target", [None, "x86_64-apple-darwin"])
@pytest.mark.parametrize("target_override", [None, "relative", "absolute"])
def test_build_wheel_from_sdist_builds_the_ffi_library_first(
    sdist_build, monkeypatch, tmp_path, rdma, features, build_target, target_override
):
    monkeypatch.setattr(sdist_build, "RDMA_BY_DEFAULT", True)
    if rdma is not None:
        monkeypatch.setenv("GLIDE_ASYNC_RDMA", rdma)
    target = sdist_build.FFI_SRC / "ffi" / "target"
    if target_override == "relative":
        monkeypatch.setenv("CARGO_TARGET_DIR", "shared-target")
        target = sdist_build.FFI_SRC / "ffi" / "shared-target"
    elif target_override == "absolute":
        target = tmp_path / "shared-target"
        monkeypatch.setenv("CARGO_TARGET_DIR", str(target))
    if build_target is not None:
        monkeypatch.setenv("CARGO_BUILD_TARGET", build_target)
        target /= build_target
    lib = sdist_build._lib_name()

    sdist_build.build_wheel("dist")

    cargo = ["cargo", "rustc", "--lib", "--crate-type", "cdylib", "--locked"]
    assert sdist_build.subprocess.run.call_args.args[0] == [
        *cargo,
        "--release",
        *features,
    ]
    sdist_build.shutil.copy2.assert_called_once_with(
        target / "release" / lib, sdist_build.SHARED_DIR / lib
    )
    sdist_build.maturin.build_wheel.assert_called_once()


def test_build_wheel_from_sdist_uses_the_release_wheel_flags(sdist_build, monkeypatch):
    sdist_build.FFI_SBOM.touch()
    # What python-windows.yml passes; the backend must not repeat it.
    monkeypatch.setenv("MATURIN_PEP517_ARGS", "--locked")

    sdist_build.build_wheel("dist")

    assert sdist_build.maturin.build_wheel.call_args.args[1] == {
        "maturin.build-args": [
            "--locked",
            "--strip",
            "--sbom-include",
            str(Path("ffi-src") / "glide-ffi.cyclonedx.json"),
        ]
    }


def test_build_wheel_from_a_checkout_needs_the_ffi_library(backend):
    with pytest.raises(RuntimeError, match="is missing. Build the client with"):
        backend.build_wheel("dist")
    backend.maturin.build_wheel.assert_not_called()
