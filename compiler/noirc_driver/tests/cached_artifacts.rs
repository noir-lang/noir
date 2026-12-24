//! Integration tests for reusing a cached program artifact instead of compiling again.
//!
//! A cached artifact must report the same SSA warnings and bugs as a fresh compilation, and
//! must not be reused when the soundness check options differ from the ones it was compiled
//! with, since those options decide which warnings it carries.

use std::path::Path;

use noirc_artifacts::program::{CompiledProgram, ProgramArtifact};
use noirc_driver::{CompileOptions, file_manager_with_stdlib, prepare_crate};
use noirc_errors::{CustomDiagnostic, DiagnosticKind};
use noirc_frontend::hir::{Context, ParsedFiles, def_map::parse_file};

/// The Brillig call's outputs are never constrained back into the circuit, so a fresh
/// compilation reports soundness bugs for it.
const UNDERCONSTRAINED: &str = r#"
unconstrained fn f(x: u32) -> (u32, u32) {
    (x, x)
}
fn main(x: u32) {
    // Safety: trigger test
    let (a, b) = unsafe { f(x) };
    assert(a == b);
}
"#;

fn compile(
    options: &CompileOptions,
    cached_program: Option<CompiledProgram>,
) -> (CompiledProgram, Vec<CustomDiagnostic>) {
    let root = Path::new("");
    let file_name = Path::new("main.nr");
    let mut file_manager = file_manager_with_stdlib(root);
    file_manager.add_file_with_source(file_name, UNDERCONSTRAINED.to_owned()).expect(
        "Adding source buffer to file manager should never fail when file manager is empty",
    );
    let parsed_files: ParsedFiles = file_manager
        .as_file_map()
        .all_file_ids()
        .map(|&file_id| (file_id, parse_file(&file_manager, file_id)))
        .collect();

    let mut context = Context::new(file_manager, parsed_files);
    let root_crate_id = prepare_crate(&mut context, file_name);

    noirc_driver::compile_main(context, root_crate_id, options, root, false, cached_program)
        .expect("program should compile successfully")
}

/// Saves `program` as an artifact and loads it back, as `nargo` does between two runs.
fn through_artifact(program: CompiledProgram) -> CompiledProgram {
    let json = serde_json::to_string(&ProgramArtifact::from(program)).unwrap();
    serde_json::from_str::<ProgramArtifact>(&json).unwrap().into()
}

fn bug_count(warnings: &[CustomDiagnostic]) -> usize {
    warnings.iter().filter(|warning| matches!(warning.kind, DiagnosticKind::Bug)).count()
}

fn skipping_checks() -> CompileOptions {
    CompileOptions {
        skip_underconstrained_check: true,
        skip_brillig_constraints_check: true,
        ..CompileOptions::default()
    }
}

#[test]
fn reused_artifact_reports_the_same_bugs_as_a_fresh_compilation() {
    let options = CompileOptions::default();
    let (program, warnings) = compile(&options, None);
    let bugs = bug_count(&warnings);
    assert!(bugs > 0, "expected soundness bugs, got {warnings:?}");

    let cached = through_artifact(program.clone());
    let (reused, warnings) = compile(&options, Some(cached));
    assert_eq!(reused.hash, program.hash, "the artifact should be reused");
    assert_eq!(bug_count(&warnings), bugs, "got {warnings:?}");
}

#[test]
fn artifact_is_not_reused_when_checks_are_skipped() {
    let (program, _) = compile(&CompileOptions::default(), None);

    let cached = through_artifact(program.clone());
    let (recompiled, warnings) = compile(&skipping_checks(), Some(cached));
    assert_ne!(recompiled.hash, program.hash, "the artifact should not be reused");
    assert_eq!(bug_count(&warnings), 0, "got {warnings:?}");
}

#[test]
fn artifact_compiled_without_checks_is_not_reused_by_a_checked_compilation() {
    let (program, warnings) = compile(&skipping_checks(), None);
    assert_eq!(bug_count(&warnings), 0, "got {warnings:?}");

    let cached = through_artifact(program.clone());
    let (recompiled, warnings) = compile(&CompileOptions::default(), Some(cached));
    assert_ne!(recompiled.hash, program.hash, "the artifact should not be reused");
    assert!(bug_count(&warnings) > 0, "expected soundness bugs, got {warnings:?}");
}
