#![forbid(unsafe_code)]
#![warn(unused_crate_dependencies, unused_extern_crates)]

#[cfg(test)]
use insta as _;
#[cfg(test)]
use serde_json as _;

use std::hash::BuildHasher;
use std::sync::OnceLock;

use abi_gen::{abi_type_from_hir_type, value_to_abi_value};
use acvm::AcirField;
use acvm::acir::circuit::{ErrorSelector, Program, display_program};
use clap::{Args, Parser};
use fm::{FileId, FileManager};
use iter_extended::vecmap;
use noirc_abi::{AbiErrorType, AbiNamedValue, AbiParameter, AbiType};
use noirc_artifacts::contract::{CompiledContract, CompiledContractOutputs, ContractFunction};
use noirc_artifacts::debug::{DebugFile, DebugInfo, FunctionLocation};
use noirc_artifacts::program::CompiledProgram;
use noirc_artifacts::ssa::{InternalBug, InternalWarning, SsaReport};
use noirc_errors::{CustomDiagnostic, Location};
use noirc_evaluator::brillig::brillig_ir::{
    LayoutConfig, MAX_SCRATCH_SPACE, MAX_STACK_FRAME_SIZE, MIN_SCRATCH_SPACE, MIN_STACK_FRAME_SIZE,
    NUM_STACK_FRAMES,
};
use noirc_evaluator::brillig::{BrilligOptions, CopySiteRegistry};
use noirc_evaluator::create_program;
use noirc_evaluator::errors::RuntimeError;
use noirc_evaluator::ssa::checks;
use noirc_evaluator::ssa::opt::{
    CONSTANT_FOLDING_MAX_ITER, DEFAULT_MAX_SPECIALIZATIONS_PER_FN,
    DEFAULT_SPECIALIZATION_THRESHOLD, FORCE_UNROLL_THRESHOLD, INLINING_MAX_INSTRUCTIONS,
    MAX_UNROLL_ITERATIONS,
};
use noirc_evaluator::ssa::{
    SsaEvaluatorOptions, SsaLogging, SsaProgramArtifact, create_program_with_minimal_passes,
};
use noirc_frontend::elaborator::{FrontendOptions, UnstableFeature};
use noirc_frontend::error_reporting::function_locations_in_parsed_module;
use noirc_frontend::hir::comptime::ComptimeIo;
use noirc_frontend::hir::def_map::{ModuleDefId, ModuleId};
use noirc_frontend::hir::{CheckedContext, Context, ParsedFiles};
use noirc_frontend::monomorphization::{
    errors::MonomorphizationError, monomorphize, monomorphize_debug,
};
use noirc_frontend::node_interner::{FuncId, GlobalId, GlobalValue, NodeInterner, TypeId};
use noirc_frontend::token::SecondaryAttributeKind;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use tracing::info;

mod abi_gen;
mod crate_graph;
mod file_manager;

pub use abi_gen::gen_abi;
pub use crate_graph::{add_dep, link_to_debug_crate, prepare_crate, prepare_dependency};
pub use file_manager::{
    file_manager_with_stdlib, stdlib_disk_path, stdlib_nargo_toml_source, stdlib_paths_with_source,
};
pub use noirc_frontend::graph::{CrateId, CrateName};

pub const GIT_COMMIT: &str = env!("GIT_COMMIT");
pub const GIT_DIRTY: &str = env!("GIT_DIRTY");
pub const NOIRC_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Version string that gets placed in artifacts that Noir builds. This is semver compatible.
/// Note: You can't directly use the value of a constant produced with env! inside a concat! macro.
pub const NOIR_ARTIFACT_VERSION_STRING: &str =
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("GIT_COMMIT"));

fn parse_num_stack_frames(s: &str) -> Result<usize, String> {
    let n: usize = s.parse().map_err(|e| format!("'{s}' is not a valid unsigned integer: {e}"))?;
    if n == 0 {
        return Err("--num-stack-frames must be at least 1".to_string());
    }
    Ok(n)
}

fn parse_max_stack_frame_size(s: &str) -> Result<usize, String> {
    let n: usize = s.parse().map_err(|e| format!("'{s}' is not a valid unsigned integer: {e}"))?;
    if n < MIN_STACK_FRAME_SIZE {
        return Err(format!(
            "--max-stack-frame-size must be at least {MIN_STACK_FRAME_SIZE} (got {n})"
        ));
    }
    Ok(n)
}

fn parse_max_scratch_space(s: &str) -> Result<usize, String> {
    let n: usize = s.parse().map_err(|e| format!("'{s}' is not a valid unsigned integer: {e}"))?;
    if n < MIN_SCRATCH_SPACE {
        return Err(format!("--max-scratch-space must be at least {MIN_SCRATCH_SPACE} (got {n})"));
    }
    Ok(n)
}

#[derive(Args, Clone, Debug)]
pub struct CompileOptions {
    /// Force a full recompilation.
    #[arg(long = "force")]
    pub force_compile: bool,

    /// Emit debug information for the intermediate SSA IR to stdout
    #[arg(long, hide = true)]
    pub show_ssa: bool,

    /// Only show SSA passes whose name contains the provided string.
    /// This setting takes precedence over `show_ssa` if it's not empty.
    #[arg(long, hide = true)]
    pub show_ssa_pass: Vec<String>,

    /// Do not print an SSA pass if it didn't produce changes.
    #[arg(long, hide = true)]
    pub hide_unchanged_ssa: bool,

    /// Emit source file locations when emitting debug information for the SSA IR to stdout.
    /// By default, source file locations won't be shown.
    #[arg(long, hide = true)]
    pub with_ssa_locations: bool,

    /// Only show the SSA and ACIR for the contract function with a given name.
    #[arg(long, hide = true)]
    pub show_contract_fn: Option<String>,

    /// Skip SSA passes whose name contains the provided string(s).
    #[arg(long, hide = true)]
    pub skip_ssa_pass: Vec<String>,

    /// Emit the unoptimized SSA IR to file.
    /// The IR will be dumped into the workspace target directory,
    /// under `[compiled-package].ssa.json`.
    #[arg(long, hide = true)]
    pub emit_ssa: bool,

    /// Run the SSA validator after every optimization pass, to catch a pass that produces
    /// malformed SSA. Intended for debugging and minimizing fuzzing failures.
    #[arg(long, hide = true)]
    pub validate_between_passes: bool,

    /// Only perform the minimum number of SSA passes.
    ///
    /// The purpose of this is to be able to debug fuzzing failures.
    /// It implies `--force-brillig`.
    #[arg(long, hide = true)]
    pub minimal_ssa: bool,

    /// Display debug prints during Brillig generation.
    #[arg(long, hide = true)]
    pub show_brillig: bool,

    /// Display Brillig opcodes with advisories, if any.
    #[arg(long, hide = true)]
    pub show_brillig_opcode_advisories: bool,

    /// Display the ACIR for compiled circuit, including the Brillig bytecode.
    #[arg(long)]
    pub print_acir: bool,

    /// Pretty print benchmark times of each code generation pass
    #[arg(long, hide = true)]
    pub benchmark_codegen: bool,

    /// Treat all warnings as errors
    #[arg(long, conflicts_with = "silence_warnings")]
    pub deny_warnings: bool,

    /// Suppress warnings
    #[arg(long, conflicts_with = "deny_warnings")]
    pub silence_warnings: bool,

    /// Outputs the monomorphized IR to stdout for debugging
    #[arg(long, hide = true)]
    pub show_monomorphized: bool,

    /// Insert debug symbols to inspect variables
    #[arg(long, hide = true)]
    pub instrument_debug: bool,

    /// Force Brillig output (for step debugging)
    #[arg(long, hide = true)]
    pub force_brillig: bool,

    /// Enable printing results of comptime evaluation: provide a path suffix
    /// for the module to debug, e.g. "`package_name/src/main.nr`"
    #[arg(long)]
    pub debug_comptime_in_file: Option<String>,

    /// Outputs the paths to any modified artifacts
    #[arg(long, hide = true)]
    pub show_artifact_paths: bool,

    /// Flag to turn off the compiler check for under constrained values.
    /// Warning: This can improve compilation speed but can also lead to correctness errors.
    /// This check should always be run on production code.
    #[arg(long)]
    pub skip_underconstrained_check: bool,

    /// Flag to turn off the compiler check for missing Brillig call constraints.
    /// Warning: This can improve compilation speed but can also lead to correctness errors.
    /// This check should always be run on production code.
    #[arg(long)]
    pub skip_brillig_constraints_check: bool,

    /// Maximum size of arrays in Brillig call outputs to try to constrain on a per-item basis.
    #[arg(long, hide = true, default_value_t = checks::DEFAULT_MAX_ARRAY_OUTPUT_LENGTH)]
    pub brillig_constraints_check_max_array_output_length: u32,

    /// Maximum distance to travel looking for an intersect in the ancestors
    /// of constrained values with the inputs/outputs of Brillig calls.
    #[arg(long, hide = true, default_value_t = checks::DEFAULT_MAX_ANCESTOR_DISTANCE)]
    pub brillig_constraints_check_max_ancestor_distance: u32,

    /// Flag to turn on extra Brillig bytecode to be generated to guard against invalid states in testing.
    #[arg(long, hide = true)]
    pub enable_brillig_debug_assertions: bool,

    /// Setting to decide on an inlining strategy for Brillig functions.
    /// A more aggressive inliner should generate larger programs but more optimized
    /// A less aggressive inliner should generate smaller programs
    #[arg(long, allow_hyphen_values = true, default_value_t = i64::MAX)]
    pub inliner_aggressiveness: i64,

    /// Maximum number of iterations to do in constant folding, as long as new values are being hoisted.
    /// A value of 0 effectively disables constant folding.
    #[arg(long, hide = true, default_value_t = CONSTANT_FOLDING_MAX_ITER)]
    pub constant_folding_max_iter: usize,

    /// Setting to decide the maximum weight threshold at which we designate a function
    /// as "small" and thus to always be inlined.
    #[arg(long, hide = true, default_value_t = INLINING_MAX_INSTRUCTIONS)]
    pub small_function_max_instructions: usize,

    /// Setting the maximum acceptable increase in Brillig bytecode size due to
    /// unrolling small loops.
    /// When left empty, any change is accepted as long
    /// as it required fewer SSA instructions. A value of 100 allows up to 2× growth.
    /// A higher value results in fewer jumps but a larger program.
    /// A lower value keeps the original program if it was smaller, even if it has more jumps.
    #[arg(long, hide = true, allow_hyphen_values = true)]
    pub max_bytecode_increase_percent: Option<i32>,

    /// Maximum iterations for Brillig loop unrolling. Loops exceeding this
    /// will not be unrolled even if they pass the instruction threshold.
    #[arg(long, hide = true, default_value_t = MAX_UNROLL_ITERATIONS)]
    pub max_unroll_iterations: usize,

    /// Override the threshold for force-unrolling small loops.
    ///
    /// Loops with constant bounds and no breaks whose unrolled
    /// instruction count is at or below this threshold will always be unrolled.
    ///
    /// Set to 0 to disable force-unrolling.
    #[arg(long, hide = true, default_value_t = FORCE_UNROLL_THRESHOLD)]
    pub force_unroll_threshold: usize,

    /// Minimum percentage cost reduction required to keep a specialized
    /// Brillig function clone. Set to 0 to disable specialization.
    #[arg(long, hide = true, default_value_t = DEFAULT_SPECIALIZATION_THRESHOLD)]
    pub specialization_threshold: usize,

    /// Maximum number of specialized clones per original Brillig function.
    #[arg(long, hide = true, default_value_t = DEFAULT_MAX_SPECIALIZATIONS_PER_FN)]
    pub max_specializations_per_fn: usize,

    /// Maximum size of a single Brillig stack frame.
    #[arg(long, hide = true, default_value_t = MAX_STACK_FRAME_SIZE, value_parser = parse_max_stack_frame_size)]
    pub max_stack_frame_size: usize,

    /// Number of Brillig stack frames / call depth limit.
    #[arg(long, hide = true, default_value_t = NUM_STACK_FRAMES, value_parser = parse_num_stack_frames)]
    pub num_stack_frames: usize,

    /// Maximum Brillig scratch space size.
    #[arg(long, hide = true, default_value_t = MAX_SCRATCH_SPACE, value_parser = parse_max_scratch_space)]
    pub max_scratch_space: usize,

    /// Skip reading files/folders from the root directory and instead accept the
    /// contents of `main.nr` through STDIN.
    ///
    /// The implicit package structure is:
    /// ```
    /// src/main.nr // STDIN
    /// Nargo.toml // fixed "bin" Nargo.toml
    /// ```
    #[arg(long, hide = true)]
    pub debug_compile_stdin: bool,

    /// Unstable features to enable for this current build.
    ///
    /// If non-empty, it disables unstable features required in crate manifests.
    #[arg(value_parser = clap::value_parser!(UnstableFeature))]
    #[clap(long, short = 'Z', value_delimiter = ',', conflicts_with = "no_unstable_features")]
    pub unstable_features: Vec<UnstableFeature>,

    /// Disable any unstable features required in crate manifests.
    #[arg(long, conflicts_with = "unstable_features")]
    pub no_unstable_features: bool,

    /// Used internally to avoid comptime println from producing output
    #[arg(long, hide = true)]
    pub disable_comptime_printing: bool,
}

impl Default for CompileOptions {
    /// Derived from the `clap` attributes on the fields above rather than restated here, so
    /// that the defaults a user gets on the command line and the defaults a caller gets from
    /// `CompileOptions::default()` cannot drift apart. That matters because `default()` is a
    /// real compilation path, not just a test convenience: `noir_wasm` and the debug adapter
    /// both reach the compiler through it rather than through argument parsing.
    fn default() -> Self {
        /// Gives the flattened [`CompileOptions`] a [`Parser`] to be parsed through.
        #[derive(Parser)]
        struct DefaultCompileOptions {
            #[command(flatten)]
            options: CompileOptions,
        }

        // Building the `clap` command costs more than a struct literal, and `default()` is
        // called once per compilation (and once per iteration in the fuzzers), so build the
        // defaults once and hand out clones.
        static DEFAULTS: OnceLock<CompileOptions> = OnceLock::new();
        DEFAULTS
            .get_or_init(|| {
                DefaultCompileOptions::try_parse_from(["nargo"])
                    .expect(
                        "no field of CompileOptions is required, so parsing no arguments succeeds",
                    )
                    .options
            })
            .clone()
    }
}

impl CompileOptions {
    /// Whether compiling a function with [`compile_no_check`] prints or writes out its intermediate
    /// steps (SSA, Brillig, the monomorphized program, per-pass timings). Output from functions
    /// compiled at the same time interleaves, so [`compile_contract`] and `nargo export` compile
    /// them one at a time when this is set. An option added here also bypasses the cached
    /// artifact, through `CompileOptions::bypasses_cached_artifact`.
    pub fn prints_compilation_steps(&self) -> bool {
        self.show_ssa
            || !self.show_ssa_pass.is_empty()
            || self.show_brillig
            || self.show_brillig_opcode_advisories
            || self.show_monomorphized
            || self.emit_ssa
            || self.benchmark_codegen
    }

    /// Whether a program must be compiled again under these options even when it is monomorphized
    /// to the same program as a cached artifact.
    /// The options that decide which SSA soundness checks run and what they report.
    ///
    /// They change the warnings reported for a program without changing the monomorphized
    /// program, so they are part of the fingerprint that decides whether a cached artifact can be
    /// reused.
    fn soundness_check_options(&self) -> (bool, bool, u32, u32) {
        (
            self.skip_underconstrained_check,
            self.skip_brillig_constraints_check,
            self.brillig_constraints_check_max_array_output_length,
            self.brillig_constraints_check_max_ancestor_distance,
        )
    }

    fn bypasses_cached_artifact(&self) -> bool {
        // A cached artifact has no compilation steps or ACIR to print.
        self.prints_compilation_steps()
            || self.print_acir
            // These change the compiled program without changing the monomorphized program
            // that the cached artifact's hash is taken from.
            || self.force_brillig
            || self.minimal_ssa
    }

    /// Where comptime code prints to under these options.
    pub fn comptime_io(&self) -> ComptimeIo {
        if self.disable_comptime_printing { ComptimeIo::silent() } else { ComptimeIo::stdout() }
    }

    pub fn as_ssa_options(&self, package_build_path: PathBuf) -> SsaEvaluatorOptions {
        SsaEvaluatorOptions {
            ssa_logging: if !self.show_ssa_pass.is_empty() {
                SsaLogging::Contains(self.show_ssa_pass.clone())
            } else if self.show_ssa {
                SsaLogging::All
            } else {
                SsaLogging::None
            },
            brillig_options: BrilligOptions {
                enable_debug_trace: self.show_brillig,
                enable_debug_assertions: self.enable_brillig_debug_assertions,
                show_opcode_advisories: self.show_brillig_opcode_advisories,
                layout: LayoutConfig::new(
                    self.max_stack_frame_size,
                    self.num_stack_frames,
                    self.max_scratch_space,
                ),
                copy_site_registry: None,
            },
            print_codegen_timings: self.benchmark_codegen,
            emit_ssa: if self.emit_ssa { Some(package_build_path) } else { None },
            skip_underconstrained_check: self.skip_underconstrained_check,
            skip_brillig_constraints_check: self.skip_brillig_constraints_check,
            brillig_constraints_check_max_array_output_length: self
                .brillig_constraints_check_max_array_output_length,
            brillig_constraints_check_max_ancestor_distance: self
                .brillig_constraints_check_max_ancestor_distance,
            inliner_aggressiveness: self.inliner_aggressiveness,
            constant_folding_max_iter: self.constant_folding_max_iter,
            small_function_max_instruction: self.small_function_max_instructions,
            max_bytecode_increase_percent: self.max_bytecode_increase_percent,
            max_unroll_iterations: self.max_unroll_iterations,
            force_unroll_threshold: self.force_unroll_threshold,
            specialization_threshold: self.specialization_threshold,
            max_specializations_per_fn: self.max_specializations_per_fn,
            skip_passes: self.skip_ssa_pass.clone(),
            ssa_logging_hide_unchanged: self.hide_unchanged_ssa,
            validate_between_passes: self.validate_between_passes,
        }
    }
}

impl CompileOptions {
    pub(crate) fn frontend_options(&self) -> FrontendOptions {
        FrontendOptions {
            debug_comptime_in_file: self.debug_comptime_in_file.as_deref(),
            enabled_unstable_features: &self.unstable_features,
            disable_required_unstable_features: self.no_unstable_features,
        }
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum CompileError {
    MonomorphizationError(MonomorphizationError),
    RuntimeError(RuntimeError),
}

impl From<MonomorphizationError> for CompileError {
    fn from(error: MonomorphizationError) -> Self {
        Self::MonomorphizationError(error)
    }
}

impl From<RuntimeError> for CompileError {
    fn from(error: RuntimeError) -> Self {
        Self::RuntimeError(error)
    }
}

impl From<CompileError> for CustomDiagnostic {
    fn from(error: CompileError) -> CustomDiagnostic {
        match error {
            CompileError::RuntimeError(err) => err.into(),
            CompileError::MonomorphizationError(err) => err.into(),
        }
    }
}

/// Helper type used to signify where only warnings are expected in file diagnostics
pub type Warnings = Vec<CustomDiagnostic>;

/// Helper type used to signify where errors or warnings are expected in file diagnostics
pub type ErrorsAndWarnings = Vec<CustomDiagnostic>;

/// Helper type for connecting a compilation artifact to the errors or warnings which were produced during compilation.
pub type CompilationResult<T> = Result<(T, Warnings), ErrorsAndWarnings>;

/// Run the def collection, elaboration and type checking passes.
///
/// The checked context is returned whether or not there were errors, as its analysis remains
/// usable for tooling and its files are needed to report them. Alongside it:
///
/// On success, this returns () alongside any warnings found during checking.
///
/// On error, this returns a non-empty vector of warnings and error messages, with at least one error.
///
/// Comptime code prints to stdout, unless `options` disable comptime printing.
pub fn check_crate(
    context: Context,
    crate_id: CrateId,
    options: &CompileOptions,
) -> (CheckedContext, CompilationResult<()>) {
    check_crate_with_comptime_io(context, crate_id, options, &mut options.comptime_io())
}

/// Same as [`check_crate`], but comptime code writes to `comptime_io`, whatever `options` say
/// about comptime printing.
#[tracing::instrument(level = "trace", name = "check_crate", skip_all)]
pub fn check_crate_with_comptime_io(
    context: Context,
    crate_id: CrateId,
    options: &CompileOptions,
    comptime_io: &mut ComptimeIo,
) -> (CheckedContext, CompilationResult<()>) {
    let (context, diagnostics) =
        context.check_crate(crate_id, options.frontend_options(), comptime_io);
    let crate_files = context.crate_files(&crate_id);
    let warnings_and_errors: Vec<CustomDiagnostic> = diagnostics
        .iter()
        .map(CustomDiagnostic::from)
        .filter(|diagnostic| {
            // We filter out any warnings if they're going to be ignored later on to free up memory.
            !options.silence_warnings || !diagnostic.is_warning()
        })
        .filter(|error| {
            // Only keep warnings from the crate we are checking
            if error.is_warning() { crate_files.contains(&error.file) } else { true }
        })
        .collect();

    let result = if has_errors(&warnings_and_errors, options.deny_warnings) {
        Err(warnings_and_errors)
    } else {
        Ok(((), warnings_and_errors))
    };
    (context, result)
}

pub fn compute_function_abi(
    context: &CheckedContext,
    crate_id: &CrateId,
) -> Option<(Vec<AbiParameter>, Option<AbiType>)> {
    let main_function = context.get_main_function(crate_id)?;

    Some(abi_gen::compute_function_abi(context, &main_function))
}

/// Run the frontend to check the crate for errors then compile the main function if there were none
///
/// On success this returns the compiled program alongside any warnings that were found.
/// On error this returns the non-empty list of warnings and errors.
///
/// See [`compile_no_check`] for further information about the use of `package_build_path`,
/// `count_array_copies` and `cached_program`.
///
/// Unless the cached program is reused, the HIR is freed once the program has been
/// monomorphized, so it is not kept in memory during code generation.
pub fn compile_main(
    context: Context,
    crate_id: CrateId,
    options: &CompileOptions,
    package_build_path: &Path,
    count_array_copies: bool,
    cached_program: Option<CompiledProgram>,
) -> CompilationResult<CompiledProgram> {
    let mut comptime_io = options.comptime_io();
    compile_main_with_comptime_io(
        context,
        crate_id,
        options,
        package_build_path,
        count_array_copies,
        cached_program,
        &mut comptime_io,
    )
}

/// Same as [`compile_main`], but comptime code writes to `comptime_io`, whatever `options` say
/// about comptime printing.
#[tracing::instrument(level = "trace", name = "compile_main", skip_all)]
pub fn compile_main_with_comptime_io(
    context: Context,
    crate_id: CrateId,
    options: &CompileOptions,
    package_build_path: &Path,
    count_array_copies: bool,
    cached_program: Option<CompiledProgram>,
    comptime_io: &mut ComptimeIo,
) -> CompilationResult<CompiledProgram> {
    let (context, result) = check_crate_with_comptime_io(context, crate_id, options, comptime_io);
    let (_, mut warnings) = result?;

    let main = context.get_main_function(&crate_id).ok_or_else(|| {
        // TODO(#2155): This error might be a better to exist in Nargo
        let err = CustomDiagnostic::from_message(
            "cannot compile crate into a program as it does not contain a `main` function",
            FileId::default(),
        );
        vec![err]
    })?;

    let monomorphized = monomorphize_program(&context, options, main)
        .map_err(|error| vec![CustomDiagnostic::from(error)])?;
    let compiled_program = match reusable_cached_program(
        options,
        count_array_copies,
        &monomorphized,
        cached_program,
        options.force_compile,
    ) {
        Some(cached_program) => cached_program,
        None => {
            // Nothing past monomorphization reads the HIR, so free it rather than keep it alive
            // alongside the SSA, ACIR and Brillig for the rest of compilation.
            let mut context = context.into_context();
            context.def_interner = NodeInterner::default();
            compile_monomorphized(
                &context,
                options,
                package_build_path,
                count_array_copies,
                monomorphized,
            )
            .map_err(|error| vec![CustomDiagnostic::from(error)])?
        }
    };

    let compilation_warnings =
        vecmap(compiled_program.warnings.clone(), ssa_report_to_custom_diagnostic);

    if options.deny_warnings && !compilation_warnings.is_empty() {
        return Err(compilation_warnings);
    }

    warnings.extend(drop_silenced_warnings(compilation_warnings, options));

    if options.print_acir {
        noirc_errors::println_to_stdout!("Compiled ACIR for main:");
        noirc_errors::println_to_stdout!("{}", display_compiled_program(&compiled_program));
    }

    Ok((compiled_program, warnings))
}

/// Run the frontend to check the crate for errors then compile all contracts if there were none
///
/// The contract's entry points compile in parallel on the current rayon pool, which sets the
/// thread count and the stack size. Call this inside a pool sized for compilation, as nargo's
/// `compile_contracts` does; outside one, rayon's global pool runs them.
///
/// See [`compile_no_check`] for further information about the use of `package_build_path`.
#[tracing::instrument(level = "trace", skip_all)]
pub fn compile_contract(
    context: Context,
    crate_id: CrateId,
    options: &CompileOptions,
    package_build_path: &Path,
) -> CompilationResult<CompiledContract> {
    let (context, result) = check_crate(context, crate_id, options);
    let context = &context;
    let (_, mut warnings) = result?;

    let def_map = context.def_map(&crate_id).expect("The local crate should be analyzed already");
    let mut contracts = def_map.get_all_contracts();

    let Some((module_id, name)) = contracts.next() else {
        let err = CustomDiagnostic::from_message(
            "cannot compile crate into a contract as it does not contain any contracts",
            FileId::default(),
        );
        return Err(vec![err]);
    };

    if contracts.next().is_some() {
        let err = CustomDiagnostic::from_message(
            "Packages are limited to a single contract",
            FileId::default(),
        );
        return Err(vec![err]);
    }
    drop(contracts);

    let module_id = ModuleId { krate: crate_id, local_id: module_id };
    let contract = read_contract(context, module_id, name);

    let compiled_contract =
        match compile_contract_inner(context, contract, options, package_build_path) {
            Ok(contract) => contract,
            Err(mut more_errors) => {
                let mut errors = warnings;
                errors.append(&mut more_errors);
                return Err(errors);
            }
        };

    let compilation_warnings =
        vecmap(compiled_contract.warnings.clone(), ssa_report_to_custom_diagnostic);
    warnings.extend(drop_silenced_warnings(compilation_warnings, options));

    if options.deny_warnings && !warnings.is_empty() {
        Err(warnings)
    } else {
        if options.print_acir {
            for contract_function in &compiled_contract.functions {
                if let Some(ref name) = options.show_contract_fn
                    && name != &contract_function.name
                {
                    continue;
                }
                println!(
                    "Compiled ACIR for {}::{} (non-transformed):",
                    compiled_contract.name, contract_function.name
                );
                println!("{}", contract_function.bytecode);
            }
        }
        Ok((compiled_contract, warnings))
    }
}

/// Return a Vec of all `contract` declarations in the source code and the functions they contain
fn read_contract(context: &Context, module_id: ModuleId, name: String) -> Contract {
    let module = context.module(module_id);

    let functions: Vec<ContractFunctionMeta> = module
        .value_definitions()
        .filter_map(|id| {
            id.as_function().map(|function_id| {
                let attrs = context.def_interner.function_attributes(&function_id);
                let is_entry_point = attrs.is_contract_entry_point();
                ContractFunctionMeta { function_id, is_entry_point }
            })
        })
        .collect();

    let mut outputs = ContractOutputs { structs: HashMap::new(), globals: HashMap::new() };

    context.def_interner.get_all_globals().iter().for_each(|global_info| {
        context.def_interner.global_attributes(&global_info.id).iter().for_each(|attr| {
            if let SecondaryAttributeKind::Abi(tag) = &attr.kind {
                if let Some(tagged) = outputs.globals.get_mut(tag) {
                    tagged.push(global_info.id);
                } else {
                    outputs.globals.insert(tag.clone(), vec![global_info.id]);
                }
            }
        });
    });

    module.type_definitions().for_each(|id| {
        if let ModuleDefId::TypeId(struct_id) = id {
            context.def_interner.type_attributes(&struct_id).iter().for_each(|attr| {
                if let SecondaryAttributeKind::Abi(tag) = &attr.kind {
                    if let Some(tagged) = outputs.structs.get_mut(tag) {
                        tagged.push(struct_id);
                    } else {
                        outputs.structs.insert(tag.clone(), vec![struct_id]);
                    }
                }
            });
        }
    });

    Contract { name, functions, outputs }
}

/// True if there are (non-warning) errors present and we should halt compilation
fn has_errors(errors: &[CustomDiagnostic], deny_warnings: bool) -> bool {
    if deny_warnings { !errors.is_empty() } else { errors.iter().any(|error| error.is_error()) }
}

/// The options an entry point of a contract is compiled with.
fn contract_function_options(name: &str, options: &CompileOptions) -> CompileOptions {
    let mut options = options.clone();
    if name == "public_dispatch" {
        options.inliner_aggressiveness = 0;
    }

    if let Some(ref name_filter) = options.show_contract_fn {
        let show = name == *name_filter;
        options.show_ssa &= show;
        if !show {
            options.show_ssa_pass.clear();
        }
    }
    options
}

/// Compiles one entry point of a contract into its ABI function, with the warnings it produced.
fn compile_contract_function(
    context: &CheckedContext,
    function_id: FuncId,
    options: &CompileOptions,
    package_build_path: &Path,
) -> Result<(ContractFunction, Vec<SsaReport>), CompileError> {
    let name = context.function_name(&function_id).to_owned();
    let options = contract_function_options(&name, options);
    let function =
        compile_no_check(context, &options, package_build_path, false, function_id, None, true)?;

    let modifiers = context.def_interner.function_modifiers(&function_id);
    let is_unconstrained = context.def_interner.function_meta(&function_id).is_unconstrained();

    let custom_attributes = modifiers
        .attributes
        .secondary
        .iter()
        .filter_map(|attr| match &attr.kind {
            SecondaryAttributeKind::Tag(contents) => Some(contents.clone()),
            SecondaryAttributeKind::Meta(meta_attribute) => {
                context.def_interner.get_meta_attribute_name(meta_attribute)
            }
            _ => None,
        })
        .collect();

    let contract_function = ContractFunction {
        name,
        hash: function.hash,
        custom_attributes,
        abi: function.abi,
        bytecode: function.program,
        debug: function.debug,
        is_unconstrained,
    };
    Ok((contract_function, function.warnings))
}

/// Compile all of the functions associated with a Noir contract.
fn compile_contract_inner(
    context: &CheckedContext,
    contract: Contract,
    options: &CompileOptions,
    package_build_path: &Path,
) -> Result<CompiledContract, ErrorsAndWarnings> {
    // We assume that functions have already been type checked.
    // This is the exact same assumption that compile_no_check makes.
    // A function that is not an entry point is not compiled, and is not added to the ABI.
    let entry_points: Vec<FuncId> = contract
        .functions
        .iter()
        .filter(|contract_function| contract_function.is_entry_point)
        .map(|contract_function| contract_function.function_id)
        .collect();

    // Each entry point is monomorphized and compiled on its own, reading `context` without
    // writing to it, so they can be compiled in parallel. They run on the caller's rayon pool,
    // which decides the thread count and stack size; where threads aren't available, as on
    // wasm, rayon runs them on the current thread. When an option prints the compilation steps
    // they are compiled one at a time, so each function's output stays in one piece. The results
    // are collected in declaration order, so warnings, errors and the artifact come out the same
    // either way.
    let compile = |function_id: &FuncId| {
        compile_contract_function(context, *function_id, options, package_build_path)
    };
    let results: Vec<_> = if options.prints_compilation_steps() {
        entry_points.iter().map(compile).collect()
    } else {
        entry_points.par_iter().map(compile).collect()
    };

    let mut functions = Vec::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    for result in results {
        match result {
            Ok((function, function_warnings)) => {
                functions.push(function);
                warnings.extend(function_warnings);
            }
            Err(error) => errors.push(error.into()),
        }
    }

    if errors.is_empty() {
        let debug_infos: Vec<_> =
            functions.iter().flat_map(|function| function.debug.clone()).collect();
        let file_map =
            filter_relevant_files(&debug_infos, &context.file_manager, &context.parsed_files);

        let out_structs = contract
            .outputs
            .structs
            .into_iter()
            .map(|(tag, structs)| {
                let structs = structs
                    .into_iter()
                    .map(|struct_id| {
                        let typ = context.def_interner.get_type(struct_id);
                        let typ = typ.borrow();
                        let fields =
                            vecmap(typ.get_fields(&[]).unwrap_or_default(), |(name, typ, _)| {
                                (name, abi_type_from_hir_type(context, &typ))
                            });
                        let path =
                            context.fully_qualified_struct_path(context.root_crate_id(), typ.id);
                        AbiType::Struct { path, fields }
                    })
                    .collect();
                (tag, structs)
            })
            .collect();

        let out_globals = contract
            .outputs
            .globals
            .iter()
            .map(|(tag, globals)| {
                let globals: Vec<AbiNamedValue> = globals
                    .iter()
                    .map(|global_id| {
                        let GlobalValue::Resolved(value) =
                            &context.def_interner.get_global(*global_id).value
                        else {
                            unreachable!(
                                "Global with #[abi(tag)] must be resolved at comptime before ABI emission"
                            );
                        };
                        let global_info = context.def_interner.get_global(*global_id);
                        let name = global_info.ident.to_string();
                        let value = value_to_abi_value(value);
                        AbiNamedValue { name, value }
                    })
                    .collect();
                (tag.clone(), globals)
            })
            .collect();

        Ok(CompiledContract {
            name: contract.name,
            functions,
            outputs: CompiledContractOutputs { structs: out_structs, globals: out_globals },
            file_map,
            noir_version: NOIR_ARTIFACT_VERSION_STRING.to_string(),
            warnings,
        })
    } else {
        Err(errors)
    }
}

pub fn filter_relevant_files(
    debug_symbols: &[DebugInfo],
    file_manager: &FileManager,
    parsed_files: &ParsedFiles,
) -> BTreeMap<FileId, DebugFile> {
    let mut files_with_debug_symbols: BTreeSet<FileId> = debug_symbols
        .iter()
        .flat_map(|function_symbols| {
            function_symbols.acir_locations.values().flat_map(|call_stack_id| {
                function_symbols
                    .location_tree
                    .get_call_stack(*call_stack_id)
                    .into_iter()
                    .map(|location| location.file)
            })
        })
        .collect();

    let files_with_brillig_debug_symbols: BTreeSet<FileId> = debug_symbols
        .iter()
        .flat_map(|function_symbols| {
            function_symbols.brillig_locations.values().flat_map(|brillig_location_map| {
                brillig_location_map.values().flat_map(|call_stack_id| {
                    function_symbols
                        .location_tree
                        .get_call_stack(*call_stack_id)
                        .into_iter()
                        .map(|location| location.file)
                })
            })
        })
        .collect();

    files_with_debug_symbols.extend(files_with_brillig_debug_symbols);

    let mut file_map = BTreeMap::new();

    for file_id in files_with_debug_symbols {
        let file_path = file_manager.path(file_id).expect("file should exist");
        let file_source = file_manager.fetch_file(file_id).expect("file should exist");
        let (parsed_module, _errors) = parsed_files.get(&file_id).expect("file should exist");
        let include_comptime_items = false;
        let mut function_locations =
            function_locations_in_parsed_module(parsed_module, file_id, include_comptime_items);
        let function_locations = function_locations
            .all_in_file(file_id)
            .map(|(name, span)| FunctionLocation { name: name.to_string(), start: span.start() })
            .collect::<BTreeSet<_>>();

        file_map.insert(
            file_id,
            DebugFile {
                source: file_source.to_string(),
                path: file_path.to_path_buf(),
                function_locations,
            },
        );
    }
    file_map
}

/// Compile the current crate using `main_function` as the entrypoint.
///
/// This function assumes [`check_crate`] is called beforehand.
///
/// `package_build_path` is the path of the package's artifact, which `--emit-ssa` derives the
/// location of the SSA it writes from. It is not read otherwise.
///
/// `count_array_copies` instruments the compiled Brillig to count array/vector copies per source
/// location. It is set only by `nargo execute --count-array-copies`, which compiles in memory so
/// the instrumented artifact is never persisted.
///
/// Whether returned from cache or freshly compiled, the program has already been fully optimized and
/// transformed for the proving backend (the width-bounding CSAT pass and intermediate-variable
/// elimination, using the assembled program's Brillig side-effect information) as part of
/// SSA-to-ACIR generation, so it is ready for proof generation with no further optimization pass.
///
/// Note that the optimized ACIR is _not_ covered by the check that decides whether we can use the cached
/// artifact. That comparison is based on [`CompiledProgram::hash`] which is a persisted version of the hash
/// of the input [`ast::Program`][noirc_frontend::monomorphization::ast::Program], whereas the output
/// [`circuit::Program`][acvm::acir::circuit::Program] contains the final optimized ACIR opcodes.
#[tracing::instrument(level = "trace", skip_all, fields(function_name = context.function_name(&main_function)))]
#[allow(clippy::result_large_err)]
pub fn compile_no_check(
    context: &CheckedContext,
    options: &CompileOptions,
    package_build_path: &Path,
    count_array_copies: bool,
    main_function: FuncId,
    cached_program: Option<CompiledProgram>,
    force_compile: bool,
) -> Result<CompiledProgram, CompileError> {
    let monomorphized = monomorphize_program(context, options, main_function)?;
    if let Some(cached_program) = reusable_cached_program(
        options,
        count_array_copies,
        &monomorphized,
        cached_program,
        force_compile,
    ) {
        return Ok(cached_program);
    }
    compile_monomorphized(context, options, package_build_path, count_array_copies, monomorphized)
}

/// A monomorphized program, together with everything compiling it needs from the
/// [`NodeInterner`].
///
/// [`compile_monomorphized`] reads nothing else from the interner, so the interner can be
/// freed once this has been built.
struct MonomorphizedProgram {
    program: noirc_frontend::monomorphization::ast::Program,
    /// Fingerprint of `program` and the soundness check options, stored as
    /// [`CompiledProgram::hash`].
    hash: u64,
    abi_parameters: Vec<AbiParameter>,
    abi_return_type: Option<AbiType>,
    /// Location reported if a type in the ABI fails to evaluate.
    main_location: Location,
}

/// Monomorphizes the program with `main_function` as its entry point and computes the parts of
/// its ABI which depend on the HIR.
#[allow(clippy::result_large_err)]
fn monomorphize_program(
    context: &CheckedContext,
    options: &CompileOptions,
    main_function: FuncId,
) -> Result<MonomorphizedProgram, CompileError> {
    let force_unconstrained = options.force_brillig || options.minimal_ssa;

    let program = if options.instrument_debug {
        monomorphize_debug(
            main_function,
            &context.def_interner,
            &context.debug_instrumenter,
            context.debug_crate_id,
            force_unconstrained,
        )?
    } else {
        monomorphize(main_function, &context.def_interner, force_unconstrained)?
    };

    if options.show_monomorphized {
        println!("{program}");
    }

    // Hash the AST program, which is going to be used to fingerprint the compilation artifact.
    // The soundness check options are hashed with it: they decide which warnings the artifact
    // carries, so an artifact compiled with other checks must not be reused.
    let hash = rustc_hash::FxBuildHasher.hash_one((&program, options.soundness_check_options()));

    let (abi_parameters, abi_return_type) = abi_gen::compute_function_abi(context, &main_function);
    let main_location = abi_gen::get_main_function_location(context);

    Ok(MonomorphizedProgram { program, hash, abi_parameters, abi_return_type, main_location })
}

/// Returns `cached_program` if it was compiled from the same monomorphized program and nothing
/// requires compiling it again.
fn reusable_cached_program(
    options: &CompileOptions,
    count_array_copies: bool,
    monomorphized: &MonomorphizedProgram,
    cached_program: Option<CompiledProgram>,
    force_compile: bool,
) -> Option<CompiledProgram> {
    let force_compile = force_compile || options.bypasses_cached_artifact() || count_array_copies;

    let cached_program = cached_program?;
    if force_compile || cached_program.hash != monomorphized.hash {
        return None;
    }
    info!("Program matches existing artifact, returning early");
    Some(cached_program)
}

/// Compiles a monomorphized program into ACIR and Brillig.
///
/// This reads the file manager, parsed files, crate graph and def maps from `context`, but not
/// its [`NodeInterner`].
#[allow(clippy::result_large_err)]
fn compile_monomorphized(
    context: &Context,
    options: &CompileOptions,
    package_build_path: &Path,
    count_array_copies: bool,
    monomorphized: MonomorphizedProgram,
) -> Result<CompiledProgram, CompileError> {
    let MonomorphizedProgram { program, hash, abi_parameters, abi_return_type, main_location } =
        monomorphized;

    let return_visibility = program.return_visibility();
    let mut ssa_evaluator_options = options.as_ssa_options(package_build_path.to_path_buf());

    // The copy-site registry is what turns on the `--count-array-copies` instrumentation.
    if count_array_copies {
        ssa_evaluator_options.brillig_options.copy_site_registry =
            Some(CopySiteRegistry::default());
    }

    let SsaProgramArtifact { program, debug, warnings, error_types, .. } = if options.minimal_ssa {
        create_program_with_minimal_passes(program, &ssa_evaluator_options, &context.file_manager)?
    } else {
        create_program(
            program,
            &ssa_evaluator_options,
            // The registry resolves copy sites to source locations, which needs the file manager.
            if options.with_ssa_locations || count_array_copies {
                Some(&context.file_manager)
            } else {
                None
            },
        )?
    };

    let abi = abi_gen::assemble_abi(
        context,
        main_location,
        abi_parameters,
        abi_return_type,
        return_visibility,
        error_types,
    );
    let file_map = filter_relevant_files(&debug, &context.file_manager, &context.parsed_files);

    Ok(CompiledProgram {
        hash,
        program,
        debug,
        abi,
        file_map,
        noir_version: NOIR_ARTIFACT_VERSION_STRING.to_string(),
        warnings,
    })
}

/// Specifies a contract function and extra metadata that
/// one can use when processing a contract function.
///
/// One of these is whether the contract function is an entry point.
/// The caller should only type-check these functions and not attempt
/// to create a circuit for them.
struct ContractFunctionMeta {
    function_id: FuncId,
    /// Indicates whether the function is an entry point
    is_entry_point: bool,
}

struct ContractOutputs {
    structs: HashMap<String, Vec<TypeId>>,
    globals: HashMap<String, Vec<GlobalId>>,
}

/// A 'contract' in Noir source code with a given name, functions and events.
/// This is not an AST node, it is just a convenient form to return for `CrateDefMap::get_all_contracts`.
struct Contract {
    /// To keep `name` semi-unique, it is prefixed with the names of parent modules via `CrateDefMap::get_module_path`
    name: String,
    functions: Vec<ContractFunctionMeta>,
    outputs: ContractOutputs,
}

/// Removes warning diagnostics when `silence_warnings` is set, while always retaining bugs
/// so that a `silence_warnings` flag cannot hide them.
fn drop_silenced_warnings(
    diagnostics: Vec<CustomDiagnostic>,
    options: &CompileOptions,
) -> Vec<CustomDiagnostic> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| !options.silence_warnings || !diagnostic.is_warning())
        .collect()
}

fn ssa_report_to_custom_diagnostic(error: SsaReport) -> CustomDiagnostic {
    match error {
        SsaReport::Warning(warning) => {
            let message = warning.to_string();
            let (secondary_message, call_stack) = match warning {
                    InternalWarning::ConstantReturn { call_stack } => {
                        ("This variable contains a value which is constrained to be a constant. Consider removing this value as additional return values increase proving/verification time".to_string(), call_stack)
                    },
                };
            let location = call_stack.last_or_dummy();
            if location.is_dummy() {
                tracing::warn!("expected SsaReport::Warning to have a location");
            }
            let diagnostic = CustomDiagnostic::simple_warning(message, secondary_message, location);
            diagnostic.with_call_stack(call_stack)
        }
        SsaReport::Bug(bug) => {
            let mut message = bug.to_string();
            let (secondary_message, call_stack) = match bug {
                    InternalBug::IndependentSubgraph { call_stack } => {
                        ("There is no path from the output of this Brillig call to either return values or inputs of the circuit, which creates an independent subgraph. This is quite likely a soundness vulnerability".to_string(), call_stack)
                    }
                    InternalBug::UncheckedBrilligCall { call_stack } => {
                        ("This Brillig call's inputs and its return values haven't been sufficiently constrained. This should be done to prevent potential soundness vulnerabilities".to_string(), call_stack)
                    }
                    InternalBug::AssertFailed { call_stack, message: assertion_failure_message } => {
                        if let Some(assertion_failure_message) = assertion_failure_message {
                            message.push_str(&format!(": {assertion_failure_message}"));
                        }
                        ("As a result, the compiled circuit is ensured to fail. Other assertions may also fail during execution".to_string(), call_stack)
                    }
                };
            let location = call_stack.last_or_dummy();
            if location.is_dummy() {
                tracing::warn!("expected SsaReport::Bug to have a location");
            }
            let diagnostic = CustomDiagnostic::simple_bug(message, secondary_message, location);
            diagnostic.with_call_stack(call_stack)
        }
    }
}

pub fn display_compiled_program(program: &CompiledProgram) -> String {
    ProgramDisplay { program: &program.program, error_types: &program.abi.error_types }.to_string()
}

/// Formats an ACIR [Program] together with its ABI error types so that any static
/// assertion payloads embedded in the program are rendered as a `// message` comment
/// next to the relevant ACIR/Brillig opcode. This is the same display used by
/// `nargo compile --print-acir`.
struct ProgramDisplay<'a, F: AcirField> {
    program: &'a Program<F>,
    error_types: &'a BTreeMap<ErrorSelector, AbiErrorType>,
}

impl<F: AcirField> std::fmt::Display for ProgramDisplay<'_, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let error_types = self
            .error_types
            .iter()
            .filter_map(|(selector, abi_error_type)| {
                if let AbiErrorType::String { string } = abi_error_type {
                    Some((*selector, string.clone()))
                } else {
                    None
                }
            })
            .collect::<HashMap<_, _>>();
        display_program(self.program, Some(&error_types), f)
    }
}
