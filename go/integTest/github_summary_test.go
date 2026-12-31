// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

package integTest

import (
	"fmt"
	"html"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strings"

	"github.com/stretchr/testify/suite"
)

// Cap the list so a run where every test fails stays readable; a step summary holds at most 1 MiB.
const maxListedFailures = 50

// writeFailedTestSummary lists a suite's failed tests in the GitHub Actions job summary, each linked to
// the line that declares the test method. Go does not expose a test's failure messages; the job log has them.
// It runs from HandleStats, which testify calls once after the suite with every test's result, including tests
// that panic. testify skips HandleStats when SetupSuite fails, for example when the servers do not start, and a
// crash or a go test timeout ends the process first, so those runs write nothing.
func writeFailedTestSummary(testSuite any, stats *suite.SuiteInformation) {
	summary := os.Getenv("GITHUB_STEP_SUMMARY")
	if summary == "" {
		return
	}
	var failed []*suite.TestInformation
	for _, test := range stats.TestStats {
		if !test.Passed {
			failed = append(failed, test)
		}
	}
	if len(failed) == 0 {
		return
	}
	sort.Slice(failed, func(i, j int) bool { return failed[i].Start.Before(failed[j].Start) })

	lines := []string{fmt.Sprintf("### %d failed Go tests\n", len(failed))}
	for i, test := range failed {
		if i == maxListedFailures {
			lines = append(lines, fmt.Sprintf("...and %d more, see the job log.\n", len(failed)-i))
			break
		}
		title := html.EscapeString(test.TestName)
		if url := testSourceLink(testSuite, test.TestName); url != "" {
			title = fmt.Sprintf(`<a href="%s">%s</a>`, html.EscapeString(url), title)
		}
		lines = append(lines, fmt.Sprintf("<h4>%s</h4>\n", title))
	}

	f, err := os.OpenFile(summary, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		fmt.Fprintf(os.Stderr, "cannot write the job summary: %v\n", err)
		return
	}
	defer f.Close()
	if _, err := f.WriteString(strings.Join(lines, "\n") + "\n"); err != nil {
		fmt.Fprintf(os.Stderr, "cannot write the job summary: %v\n", err)
	}
}

func testSourceLink(testSuite any, method string) string {
	repo, sha, workspace := os.Getenv("GITHUB_REPOSITORY"), os.Getenv("GITHUB_SHA"), os.Getenv("GITHUB_WORKSPACE")
	m, ok := reflect.TypeOf(testSuite).MethodByName(method)
	if repo == "" || sha == "" || workspace == "" || !ok {
		return ""
	}
	fn := runtime.FuncForPC(m.Func.Pointer())
	file, line := fn.FileLine(fn.Entry())
	path, err := filepath.Rel(workspace, file)
	if err != nil || strings.HasPrefix(path, "..") {
		return ""
	}
	server := os.Getenv("GITHUB_SERVER_URL")
	if server == "" {
		server = "https://github.com"
	}
	return fmt.Sprintf("%s/%s/blob/%s/%s#L%d", server, repo, sha, filepath.ToSlash(path), line)
}
