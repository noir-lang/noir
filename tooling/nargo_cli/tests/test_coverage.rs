//! Integration tests for `nargo test --coverage`, which runs tests in the comptime interpreter
//! and writes an lcov report of the code they evaluated.

use std::process::Command;

use assert_cmd::prelude::*;
use assert_fs::TempDir;
use assert_fs::prelude::{FileWriteStr, PathChild};
use predicates::prelude::*;

const SOURCE: &str = r#"
fn double(x: Field) -> Field {
    x * 2
}

fn triple(x: Field) -> Field {
    x * 3
}

#[test]
fn test_double() {
    println("printed by test_double");
    assert_eq(double(2), 4);
}

#[test]
fn test_triple() {
    assert_eq(triple(2), 6);
}
"#;

/// Several tests share one elaborated package, so this covers each of them getting its own
/// output and its own coverage record.
#[test]
fn coverage_run_passes_shows_output_and_writes_a_record_per_test() {
    let test_dir = TempDir::new().unwrap();
    let project_dir = new_project(&test_dir, SOURCE);

    let mut cmd = Command::cargo_bin("nargo").unwrap();
    // A single thread runs both tests against the same context.
    cmd.current_dir(&project_dir).args(["test", "--coverage", "--show-output", "--test-threads=1"]);
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("printed by test_double"))
        .stdout(predicate::str::contains("2 tests passed"));

    let report = project_dir.child("target").child("coverage").child("lcov.info");
    let report = std::fs::read_to_string(report.path()).expect("coverage report should exist");
    assert!(report.contains("TN:test_double"), "missing test_double record:\n{report}");
    assert!(report.contains("TN:test_triple"), "missing test_triple record:\n{report}");
}

const ORACLE_SOURCE: &str = r#"
use std::test::OracleMock;

#[oracle(get_value)]
unconstrained fn get_value_oracle() -> Field {}

unconstrained fn get_value() -> Field {
    get_value_oracle()
}

fn double(x: Field) -> Field {
    x * 2
}

#[test]
fn uses_mocked_oracle() {
    // Safety: test
    let v = unsafe {
        let _mock = OracleMock::mock("get_value").returns(21);
        get_value()
    };
    assert_eq(v, 21);
    assert_eq(double(v), 42);
}

#[test]
fn uses_unresolved_oracle() {
    // Safety: test
    let v = unsafe { get_value() };
    assert_eq(double(v), 2 * v);
}

#[test]
fn no_oracle() {
    assert_eq(double(3), 6);
}
"#;

fn new_project(test_dir: &TempDir, source: &str) -> assert_fs::fixture::ChildPath {
    let mut cmd = Command::cargo_bin("nargo").unwrap();
    cmd.current_dir(test_dir).arg("new").arg("--lib").arg("coverage");
    cmd.assert().success();

    let project_dir = test_dir.child("coverage");
    project_dir.child("src").child("lib.nr").write_str(source).unwrap();
    project_dir
}

/// Interpreted tests reach the same oracle mocks as executed tests, and an oracle call nothing
/// answers fails the test, as it does when the test is executed.
#[test]
fn coverage_run_resolves_oracles_like_an_executed_run() {
    let test_dir = TempDir::new().unwrap();
    let project_dir = new_project(&test_dir, ORACLE_SOURCE);

    let mut cmd = Command::cargo_bin("nargo").unwrap();
    cmd.current_dir(&project_dir).args(["test", "--coverage", "--test-threads=1"]);
    cmd.assert()
        .failure()
        .stdout(predicate::str::is_match(r"Testing uses_mocked_oracle \.\.\. \S*ok").unwrap())
        .stdout(predicate::str::contains("skipped").not())
        .stdout(predicate::str::is_match(r"Testing uses_unresolved_oracle \.\.\. \S*FAIL").unwrap())
        .stdout(predicate::str::contains("Failures:\n     uses_unresolved_oracle\n"))
        .stdout(predicate::str::contains("2 tests passed"))
        .stdout(predicate::str::contains("1 test failed"))
        .stderr(predicate::str::contains(
            "Oracle call to `get_value` failed: 0 output values were provided as a foreign call \
             result for 1 destination slots",
        ));

    let report = project_dir.child("target").child("coverage").child("lcov.info");
    let report = std::fs::read_to_string(report.path()).expect("coverage report should exist");
    let record = report
        .split("end_of_record")
        .find(|record| record.contains("TN:uses_mocked_oracle"))
        .unwrap_or_else(|| panic!("missing uses_mocked_oracle record:\n{report}"));
    // `x * 2`, in `double`, is reached only after the oracle call returns.
    let double_body_line = ORACLE_SOURCE.lines().position(|line| line == "    x * 2").unwrap() + 1;
    let hits = record
        .lines()
        .find_map(|line| line.strip_prefix(&format!("DA:{double_body_line},")))
        .and_then(|hits| hits.parse::<u64>().ok());
    assert!(
        hits.is_some_and(|hits| hits > 0),
        "`double` not covered by uses_mocked_oracle:\n{record}"
    );
}

/// A test which did not run is reported as skipped, not as passed.
#[test]
fn skipped_tests_are_not_counted_as_passed() {
    let test_dir = TempDir::new().unwrap();
    let project_dir = new_project(&test_dir, SOURCE);

    let mut cmd = Command::cargo_bin("nargo").unwrap();
    // `--only-fuzz` skips the tests which take no arguments.
    cmd.current_dir(&project_dir).args(["test", "--only-fuzz"]);
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("2 tests skipped"))
        .stdout(predicate::str::contains("passed").not());
}

/// The environment variables which control how executed tests treat foreign calls apply to
/// interpreted tests too: a failure right after an oracle nothing answers is a skip, and every
/// answered foreign call is logged.
#[test]
fn coverage_run_honours_test_foreign_call_env_vars_like_an_executed_run() {
    let test_dir = TempDir::new().unwrap();
    let project_dir = new_project(&test_dir, ORACLE_SOURCE);

    let mut logs = Vec::new();
    for mode in [None, Some("--coverage"), Some("--force-comptime")] {
        let log = test_dir.child(format!("foreign_calls_{}.log", mode.unwrap_or("execute")));
        let mut cmd = Command::cargo_bin("nargo").unwrap();
        cmd.current_dir(&project_dir)
            .args(["test", "--test-threads=1", "--exact", "uses_unresolved_oracle"])
            .args(mode)
            .env("NARGO_IGNORE_TEST_FAILURES_FROM_FOREIGN_CALLS", "true")
            .env("NARGO_TEST_FOREIGN_CALL_LOG", log.path());
        cmd.assert()
            .success()
            .stdout(predicate::str::contains("1 test skipped"))
            .stdout(predicate::str::contains("failed").not());
        logs.push(std::fs::read_to_string(log.path()).expect("foreign call log should exist"));
    }

    assert!(logs[0].contains(r#""function":"get_value""#), "unexpected log:\n{}", logs[0]);
    assert_eq!(logs[1], logs[0], "--coverage log differs from the executed run's");
    assert_eq!(logs[2], logs[0], "--force-comptime log differs from the executed run's");
}
