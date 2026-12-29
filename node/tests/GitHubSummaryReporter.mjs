// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

// Lists failed tests in the GitHub Actions job summary, each linked to the line that failed.
// A plain .mjs file because Jest loads reporters without the ts-jest transform.
import { appendFileSync } from "node:fs";
import { join, relative, sep } from "node:path";
import process from "node:process";

// Cap the list so a run where every test fails stays readable; a step summary holds at most 1 MiB.
const MAX_LISTED = 50;
const MAX_MESSAGE_CHARS = 2000;

const escape = (text) =>
    text
        .replaceAll("&", "&amp;")
        .replaceAll("<", "&lt;")
        .replaceAll(">", "&gt;")
        .replaceAll('"', "&quot;");
// eslint-disable-next-line no-control-regex
const stripAnsi = (text) => text.replace(/\u001b\[[0-9;]*m/g, "");

// The line in a test file (`*.test.ts`, or a shared file such as `SharedTests.ts`) where the failure happened,
// skipping helpers such as `TestUtilities.ts`; any frame under tests/ when no test file is on the stack.
function failingLine(failure, testsDir) {
    const frames = failure
        .split("\n")
        .map((line) => line.match(/([^\s()]+\.[cm]?[jt]s):(\d+):\d+/))
        .filter((match) => match && match[1].startsWith(testsDir));
    const inTestFile = frames.find((match) =>
        /(\.test|Tests)\.[cm]?[jt]s$/.test(match[1]),
    );
    const frame = inTestFile ?? frames[0];
    return frame ? { path: frame[1], line: frame[2] } : null;
}

function link(path, line) {
    const env = process.env;

    if (!env.GITHUB_REPOSITORY || !env.GITHUB_SHA || !env.GITHUB_WORKSPACE) {
        return null;
    }

    const file = relative(env.GITHUB_WORKSPACE, path).split(sep).join("/");
    const server = env.GITHUB_SERVER_URL ?? "https://github.com";
    return file.startsWith("..")
        ? null
        : `${server}/${env.GITHUB_REPOSITORY}/blob/${env.GITHUB_SHA}/${file}${line ? `#L${line}` : ""}`;
}

function entries(results, testsDir) {
    const failures = [];

    for (const file of results.testResults) {
        if (file.testExecError) {
            // A suite that failed to run, or an error outside any test such as a throwing afterAll.
            const error = file.testExecError;
            failures.push({
                name: relative(process.cwd(), file.testFilePath),
                failure: error.stack || error.message || "unknown error",
                path: file.testFilePath,
            });
        }

        for (const test of file.testResults) {
            if (test.status === "failed") {
                failures.push({
                    name: test.fullName,
                    failure: test.failureMessages.join("\n"),
                });
            }
        }
    }

    if (failures.length === 0) {
        return [];
    }

    const lines = [`### ${failures.length} failed Node tests\n`];

    for (const entry of failures.slice(0, MAX_LISTED)) {
        const failure = stripAnsi(entry.failure);
        const at = failingLine(failure, testsDir);
        const url = at
            ? link(at.path, at.line)
            : entry.path && link(entry.path);
        const title = url
            ? `<a href="${escape(url)}">${escape(entry.name)}</a>`
            : escape(entry.name);
        // Keep the error and drop the stack, which the job log still has.
        const message = failure
            .split(/\n\s+at /)[0]
            .slice(0, MAX_MESSAGE_CHARS);
        // The blank line ends the <h4> HTML block, so a blank line in the message cannot end the <pre>.
        lines.push(`<h4>${title}</h4>\n\n<pre>${escape(message)}</pre>\n`);
    }

    if (failures.length > MAX_LISTED) {
        lines.push(
            `...and ${failures.length - MAX_LISTED} more, see the job log.\n`,
        );
    }

    return lines;
}

export default class GitHubSummaryReporter {
    constructor(globalConfig) {
        this.testsDir = join(globalConfig.rootDir, "tests") + sep;
    }

    onRunComplete(_contexts, results) {
        const summary = process.env.GITHUB_STEP_SUMMARY;

        if (!summary) {
            return;
        }

        // A summary problem must never stop the reporters after this one, such as the failure summary in the log.
        try {
            const lines = entries(results, this.testsDir);

            if (lines.length > 0) {
                appendFileSync(summary, lines.join("\n") + "\n");
            }
        } catch (error) {
            process.stderr.write(
                `cannot write the GitHub job summary: ${error}\n`,
            );
        }
    }
}
