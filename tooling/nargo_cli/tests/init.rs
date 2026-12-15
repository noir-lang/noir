use assert_cmd::prelude::*;
use assert_fs::prelude::{FileWriteStr, PathAssert, PathChild, PathCreateDir};
use predicates::prelude::*;
use std::process::Command;
use test_case::test_case;

#[test_case(&[], ".", "current_project"; "current directory")]
#[test_case(&["--name", "custom"], ".", "custom"; "current directory with custom name")]
#[test_case(&["foo"], "foo", "foo"; "new directory")]
#[test_case(&["foo/bar"], "foo/bar", "bar"; "nested directory")]
#[test_case(&["foo", "--name", "bar"], "foo", "bar"; "path and custom name")]
#[test_case(&["my-project", "--name", "my_project"], "my-project", "my_project"; "invalid directory name with override")]
fn init_creates_project(args: &[&str], path: &str, name: &str) {
    let test_dir = assert_fs::TempDir::new().unwrap();
    let cwd = test_dir.child("current_project");
    cwd.create_dir_all().unwrap();

    Command::new(assert_cmd::cargo::cargo_bin!("nargo"))
        .current_dir(&cwd)
        .arg("init")
        .args(args)
        .assert()
        .success();

    let project_dir = cwd.child(path);
    project_dir.child("src/main.nr").assert(predicate::path::is_file());
    project_dir.child("Nargo.toml").assert(predicate::str::contains(format!(r#"name = "{name}""#)));
    if path != "." {
        cwd.child("Nargo.toml").assert(predicate::path::missing());
    }
}

#[test]
fn init_preserves_existing_source_and_manifest() {
    let test_dir = assert_fs::TempDir::new().unwrap();
    let project_dir = test_dir.child("existing");
    let source = project_dir.child("src/main.nr");
    source.write_str("fn main() -> pub Field { 42 }").unwrap();

    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("nargo"));
    command.current_dir(&test_dir).args(["init", "existing", "--name", "original"]);
    command.assert().success();
    source.assert("fn main() -> pub Field { 42 }");

    Command::new(assert_cmd::cargo::cargo_bin!("nargo"))
        .current_dir(&test_dir)
        .args(["init", "existing", "--name", "replacement"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Nargo.toml` already exists"));
    project_dir.child("Nargo.toml").assert(predicate::str::contains(r#"name = "original""#));
}
