# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""List failed tests in the GitHub Actions job summary, each linked to its source line."""

from __future__ import annotations

import html
import os
from pathlib import Path

# Cap the list so a run where every test fails stays readable; a step summary holds at most 1 MiB.
MAX_LISTED = 50
MAX_MESSAGE_CHARS = 2000


def _blob_url() -> str | None:
    env = os.environ
    if not all(env.get(k) for k in ("GITHUB_REPOSITORY", "GITHUB_SHA")):
        return None
    server = env.get("GITHUB_SERVER_URL", "https://github.com")
    return f"{server}/{env['GITHUB_REPOSITORY']}/blob/{env['GITHUB_SHA']}"


def _link(report, rootpath: Path, blob: str | None) -> str | None:
    workspace = os.environ.get("GITHUB_WORKSPACE")
    location = getattr(report, "location", None)
    if not blob or not workspace or not location:
        return None
    try:
        path = (rootpath / location[0]).resolve().relative_to(Path(workspace).resolve())
    except ValueError:
        return None
    line = f"#L{location[1] + 1}" if location[1] is not None else ""
    return f"{blob}/{path.as_posix()}{line}"


def _message(report) -> str:
    crash = getattr(report.longrepr, "reprcrash", None)
    text = getattr(crash, "message", None) or report.longreprtext
    return text[:MAX_MESSAGE_CHARS]


def _entries(terminalreporter) -> list[str]:
    stats = terminalreporter.stats
    reports = stats.get("failed", []) + stats.get("error", [])
    if not reports:
        return []
    blob = _blob_url()
    rootpath = terminalreporter.config.rootpath
    lines = [f"### {len(reports)} failed Python tests\n"]
    for report in reports[:MAX_LISTED]:
        name = html.escape(report.nodeid)
        when = getattr(report, "when", "call")
        if when != "call":
            name += f" ({when} error)"
        link = _link(report, rootpath, blob)
        title = f'<a href="{html.escape(link)}">{name}</a>' if link else name
        # The blank line ends the <h4> HTML block, so a blank line in the message cannot end the <pre>.
        lines.append(
            f"<h4>{title}</h4>\n\n<pre>{html.escape(_message(report))}</pre>\n"
        )
    if len(reports) > MAX_LISTED:
        lines.append(f"...and {len(reports) - MAX_LISTED} more, see the job log.\n")
    return lines


def write_failed_tests_summary(terminalreporter) -> None:
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    # Under pytest-xdist only the controller writes, after it has every worker's reports.
    if not summary or hasattr(terminalreporter.config, "workerinput"):
        return
    # A summary problem must never change the session's outcome or hide its failures.
    try:
        lines = _entries(terminalreporter)
        if lines:
            with open(summary, "a", encoding="utf-8") as f:
                f.write("\n".join(lines) + "\n")
    except Exception as error:
        terminalreporter.write_line(f"cannot write the GitHub job summary: {error!r}")
