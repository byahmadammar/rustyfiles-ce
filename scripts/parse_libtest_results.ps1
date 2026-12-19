<#
.SYNOPSIS
  Outermost-only Rust libtest output parser and multi-run deduplicator (Checkpoint A-v3 / A03).
.DESCRIPTION
  Parses raw libtest stdout logs so nested child-process `test result:` summaries
  (such as `shell_cache_reader_child`) NEVER inflate suite totals. Deduplicates full
  and targeted reruns by `(binary, fully_qualified_test_name)` and keeps Passed, Failed,
  Ignored, Explicitly Skipped, Missing Fixtures, Environment-Dependent Coverage, and
  Retried counts strictly separated.
#>

function Parse-LibtestLog {
    param(
        [Parameter(Mandatory)][string]$BinaryName,
        [Parameter(Mandatory)][string]$LogText,
        [string]$RunKind = "full"
    )
    $lines = $LogText -split "`r?`n"
    $passedTests = New-Object System.Collections.Generic.List[string]
    $failedTests = New-Object System.Collections.Generic.List[string]
    $ignoredTests = New-Object System.Collections.Generic.List[string]
    $skippedMarkers = New-Object System.Collections.Generic.List[string]
    $missingFixtures = New-Object System.Collections.Generic.List[string]
    $envDependent = New-Object System.Collections.Generic.List[string]

    $outerSummary = $null
    $runningDepth = 0
    $pendingTestName = $null
    foreach ($line in $lines) {
        if ($line -match '^running\s+\d+\s+tests?$') {
            $runningDepth++
            continue
        }
        # Match ONLY outermost suite `test result:` lines (`runningDepth == 1`).
        if ($line -match '^test result:\s+(ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;\s+(\d+)\s+measured;\s+(\d+)\s+filtered out') {
            if ($runningDepth -le 1) {
                $outerSummary = [ordered]@{
                    outcome  = $Matches[1]
                    passed   = [int]$Matches[2]
                    failed   = [int]$Matches[3]
                    ignored  = [int]$Matches[4]
                    measured = [int]$Matches[5]
                    filtered = [int]$Matches[6]
                }
                $runningDepth = 0
                $pendingTestName = $null
            } else {
                $runningDepth--
            }
            continue
        }
        # Track ONLY outermost test outcomes (`runningDepth <= 1`); nested child lines are ignored
        # until `runningDepth` decrements back to 1, when the parent's `ok`/`FAILED` line finishes `$pendingTestName`.
        if ($runningDepth -le 1) {
            if ($line -match '^test\s+(\S+)\s+\.\.\.\s+(ok|FAILED|ignored)(?:\s|,|$)') {
                $name = $Matches[1]
                $status = $Matches[2]
                $pendingTestName = $null
                switch ($status) {
                    'ok'      { $passedTests.Add($name) }
                    'FAILED'  { $failedTests.Add($name) }
                    'ignored' { $ignoredTests.Add($name) }
                }
                continue
            }
            if ($line -match '^test\s+(\S+)\s+\.\.\.') {
                $pendingTestName = $Matches[1]
                continue
            }
            if ($null -ne $pendingTestName -and $line -match '^(ok|FAILED|ignored)(?:\s|,|$)') {
                $status = $Matches[1]
                switch ($status) {
                    'ok'      { $passedTests.Add($pendingTestName) }
                    'FAILED'  { $failedTests.Add($pendingTestName) }
                    'ignored' { $ignoredTests.Add($pendingTestName) }
                }
                $pendingTestName = $null
                continue
            }
        }
        # Track explicit skip / fixture / environment markers emitted by tests.
        if ($line -match '\[SKIPPED_MISSING_FIXTURE[^\]]*\]|\[SKIPPED_TRACKED_FIXTURE[^\]]*\]') {
            $missingFixtures.Add($line.Trim())
        } elseif ($line -match '\[SKIPPED_OS_SANDBOX[^\]]*\]|\[SKIPPED_ENV[^\]]*\]') {
            $envDependent.Add($line.Trim())
        } elseif ($line -match '\[SKIPPED[^\]]*\]') {
            $skippedMarkers.Add($line.Trim())
        }
    }

    return [ordered]@{
        binary               = $BinaryName
        run_kind             = $RunKind
        outer_summary        = $outerSummary
        passed_tests         = @($passedTests)
        failed_tests         = @($failedTests)
        ignored_tests        = @($ignoredTests)
        explicitly_skipped   = @($skippedMarkers)
        missing_fixtures     = @($missingFixtures)
        env_dependent        = @($envDependent)
    }
}

function Aggregate-LibtestRuns {
    param(
        [Parameter(Mandatory)][array]$ParsedRuns
    )
    $fullPassed = 0
    $fullFailed = 0
    $fullIgnored = 0
    $targetedPassed = 0
    $targetedFailed = 0
    $targetedIgnored = 0

    $uniquePassed = New-Object 'System.Collections.Generic.HashSet[string]'
    $uniqueFailed = New-Object 'System.Collections.Generic.HashSet[string]'
    $uniqueIgnored = New-Object 'System.Collections.Generic.HashSet[string]'
    $seenCount = @{}
    $retriedCount = 0

    $allSkipped = New-Object System.Collections.Generic.List[string]
    $allMissing = New-Object System.Collections.Generic.List[string]
    $allEnv = New-Object System.Collections.Generic.List[string]

    foreach ($run in $ParsedRuns) {
        $bin = $run.binary
        if ($run.outer_summary) {
            if ($run.run_kind -eq 'full') {
                $fullPassed += $run.outer_summary.passed
                $fullFailed += $run.outer_summary.failed
                $fullIgnored += $run.outer_summary.ignored
            } else {
                $targetedPassed += $run.outer_summary.passed
                $targetedFailed += $run.outer_summary.failed
                $targetedIgnored += $run.outer_summary.ignored
            }
        }
        foreach ($t in $run.passed_tests) {
            $k = "$bin::$t"
            if ($seenCount.ContainsKey($k)) { $retriedCount++ }
            $seenCount[$k] = 1
            [void]$uniquePassed.Add($k)
        }
        foreach ($t in $run.failed_tests) {
            $k = "$bin::$t"
            if ($seenCount.ContainsKey($k)) { $retriedCount++ }
            $seenCount[$k] = 1
            [void]$uniqueFailed.Add($k)
        }
        foreach ($t in $run.ignored_tests) {
            $k = "$bin::$t"
            [void]$uniqueIgnored.Add($k)
        }
        foreach ($m in $run.explicitly_skipped) { $allSkipped.Add($m) }
        foreach ($m in $run.missing_fixtures) { $allMissing.Add($m) }
        foreach ($m in $run.env_dependent) { $allEnv.Add($m) }
    }

    # Remaining ignored without a later successful run of the exact same (binary, fq_name).
    $remainingIgnored = 0
    foreach ($k in $uniqueIgnored) {
        if (-not $uniquePassed.Contains($k)) {
            $remainingIgnored++
        }
    }

    # Net failed (excluding tests that later passed only if reported separately).
    $unresolvedFailed = New-Object System.Collections.Generic.List[string]
    foreach ($k in $uniqueFailed) {
        if (-not $uniquePassed.Contains($k)) {
            $unresolvedFailed.Add($k)
        }
    }

    return [ordered]@{
        full_suite_outermost_passed           = $fullPassed
        full_suite_outermost_failed           = $fullFailed
        full_suite_outermost_ignored          = $fullIgnored
        targeted_rerun_outermost_passed       = $targetedPassed
        targeted_rerun_outermost_failed       = $targetedFailed
        targeted_rerun_outermost_ignored      = $targetedIgnored
        retried_or_duplicate_runs             = $retriedCount
        unique_successful_test_names          = $uniquePassed.Count
        unique_failed_test_names              = $uniqueFailed.Count
        unresolved_failed_test_names          = $unresolvedFailed.Count
        remaining_ignored_without_later_pass  = $remainingIgnored
        explicitly_skipped_marker_count       = $allSkipped.Count
        missing_fixture_marker_count          = $allMissing.Count
        environment_dependent_marker_count    = $allEnv.Count
        a_v2_historical_reference             = [ordered]@{
            full_passed       = 6060
            full_ignored      = 80
            targeted_new_pass = 1
            unique_successful = 6061
            remaining_ignored = 79
        }
    }
}

# Built-in self-test when invoked with -SelfTest (verifies nested child-test output does NOT inflate counts!).
if ($args -contains '-SelfTest') {
    $nestedSample = @"
running 2 tests
test alpha::normal_test ... ok
test shell_cache::parent_spawning_child ... 
running 1 test
test shell_cache::child_worker ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

test shell_cache::parent_spawning_child ... ok
test gamma::env_gated ... ignored

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.05s
"@
    $r1 = Parse-LibtestLog -BinaryName "rf_win" -LogText $nestedSample -RunKind "full"
    $rerunSample = @"
running 1 test
test gamma::env_gated ... ok
[SKIPPED_MISSING_FIXTURE: sample.rar]
[SKIPPED_OS_SANDBOX: physical_disk]

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"@
    $r2 = Parse-LibtestLog -BinaryName "rf_win" -LogText $rerunSample -RunKind "targeted"
    $agg = Aggregate-LibtestRuns -ParsedRuns @($r1, $r2)
    if ($r1.outer_summary.passed -ne 2) { throw "Nested child inflated outer_summary.passed: $($r1.outer_summary.passed)" }
    if ($agg.full_suite_outermost_passed -ne 2) { throw "Expected full=2, got $($agg.full_suite_outermost_passed)" }
    if ($agg.unique_successful_test_names -ne 3) { throw "Expected unique=3 (outermost only: alpha, parent, gamma), got $($agg.unique_successful_test_names)" }
    if ($agg.remaining_ignored_without_later_pass -ne 0) { throw "Expected remaining_ignored=0, got $($agg.remaining_ignored_without_later_pass)" }
    if ($agg.missing_fixture_marker_count -ne 1) { throw "Expected missing_fixtures=1" }
    if ($agg.environment_dependent_marker_count -ne 1) { throw "Expected env_dependent=1" }
    Write-Output "SELF_TEST_PASS"
    $agg | ConvertTo-Json -Depth 4
}
