/**
 * Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
 */

import { describe, expect, it } from "@jest/globals";
import { execFileSync } from "child_process";
import { mkdtempSync, readFileSync, rmSync } from "fs";
import { tmpdir } from "os";
import * as path from "path";
import { pathToFileURL } from "url";

describe("GitHubSummaryReporter", () => {
    it("links a failure to its test-file line and keeps a multi-line message in one <pre>", () => {
        const rootDir = path.resolve(__dirname, "..");
        const dir = mkdtempSync(path.join(tmpdir(), "github-summary-"));
        const summary = path.join(dir, "summary.md");
        const failure = [
            "Error: expect(received).toEqual(expected)",
            "",
            "- Expected  - 1",
            "+ Received  + 1",
            `    at check (${path.join(__dirname, "TestUtilities.ts")}:10:5)`,
            `    at Object.<anonymous> (${path.join(__dirname, "SharedTests.ts")}:42:9)`,
        ].join("\n");
        const results = {
            testResults: [
                {
                    testFilePath: path.join(__dirname, "GlideClient.test.ts"),
                    testResults: [
                        { status: "passed", fullName: "passes" },
                        {
                            status: "failed",
                            fullName: "get <key>",
                            failureMessages: [failure],
                        },
                    ],
                },
            ],
        };
        const reporter = pathToFileURL(
            path.join(__dirname, "GitHubSummaryReporter.mjs"),
        ).href;
        // The reporter is ESM, which these CommonJS tests cannot import, so a child node process runs it.
        const script = `import Reporter from ${JSON.stringify(reporter)};
new Reporter({ rootDir: ${JSON.stringify(rootDir)} }).onRunComplete([], ${JSON.stringify(results)});`;

        try {
            execFileSync(
                process.execPath,
                ["--input-type=module", "-e", script],
                {
                    // Replaces CI's own values, so this sample failure stays out of the real job summary.
                    env: {
                        ...process.env,
                        GITHUB_STEP_SUMMARY: summary,
                        GITHUB_SERVER_URL: "https://github.com",
                        GITHUB_REPOSITORY: "owner/repo",
                        GITHUB_SHA: "abc123",
                        GITHUB_WORKSPACE: path.resolve(rootDir, ".."),
                    },
                },
            );

            expect(readFileSync(summary, "utf8")).toBe(
                "### 1 failed Node tests\n\n" +
                    '<h4><a href="https://github.com/owner/repo/blob/abc123/node/tests/SharedTests.ts#L42">get &lt;key&gt;</a></h4>\n\n' +
                    "<pre>Error: expect(received).toEqual(expected)\n\n- Expected  - 1\n+ Received  + 1</pre>\n\n",
            );
        } finally {
            rmSync(dir, { recursive: true, force: true });
        }
    });

    it("gets TypeScript line numbers from stack frames", () => {
        // The links use stack-frame lines, which match the source only with "sourceMap": true in tests/tsconfig.json.
        const frame = new Error().stack?.split("\n")[1] ?? "";
        const line =
            readFileSync(__filename, "utf8")
                .split("\n")
                .findIndex((text) => text.includes("new Error().stack")) + 1;

        expect(frame).toContain(`${__filename}:${line}:`);
    });
});
