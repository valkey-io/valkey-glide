# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""pytester coverage for the failed-tests GitHub job summary."""

from pathlib import Path

pytest_plugins = ["pytester"]

_SUMMARY_SRC = (
    Path(__file__).resolve().parent / "utils" / "github_summary.py"
).read_text()

_CONFTEST = """
from github_summary import write_failed_tests_summary


def pytest_terminal_summary(terminalreporter):
    write_failed_tests_summary(terminalreporter)
"""


def test_failed_test_is_listed_once_under_xdist(pytester, monkeypatch):
    summary = pytester.path / "summary.md"
    # Replaces CI's own values, so this deliberate failure stays out of the real job summary.
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    monkeypatch.setenv("GITHUB_SERVER_URL", "https://github.com")
    monkeypatch.setenv("GITHUB_REPOSITORY", "owner/repo")
    monkeypatch.setenv("GITHUB_SHA", "abc123")
    monkeypatch.setenv("GITHUB_WORKSPACE", str(pytester.path))
    pytester.makepyfile(github_summary=_SUMMARY_SRC)
    pytester.makeconftest(_CONFTEST)
    pytester.makepyfile(
        test_sample="""
def test_passes():
    pass


def test_fails():
    assert "<a>" == "b"
"""
    )

    result = pytester.runpytest_subprocess("-n", "2")

    assert result.ret == 1
    text = summary.read_text()
    assert text.count("### 1 failed Python tests") == 1
    assert (
        '<h4><a href="https://github.com/owner/repo/blob/abc123/test_sample.py#L5">'
        "test_sample.py::test_fails</a></h4>\n\n<pre>"
    ) in text
    assert "&#x27;&lt;a&gt;&#x27; == &#x27;b&#x27;" in text
