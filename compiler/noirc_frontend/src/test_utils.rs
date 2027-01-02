//! This crate represents utility methods which can be useful for testing in other crates
//! which also desire to compile the frontend.
//!
//! This module is split out from the `tests` module and has an additional `test_utils` feature
//! as a module configured only for tests will not be accessible in other crates.
//! A crate that needs to use the methods in this module should add the `noirc_frontend`
//! crate as a dev dependency with the `test_utils` feature activated.
#![cfg(any(test, feature = "test_utils"))]

use std::path::Path;

use crate::elaborator::FrontendOptions;
use crate::error_reporting::report_all;

use iter_extended::vecmap;
use noirc_errors::CustomDiagnostic;
use noirc_errors::Location;

use crate::graph::CrateId;
use crate::hir::ParsedFiles;
use crate::hir::comptime::ComptimeIo;
use crate::hir::def_collector::dc_crate::CompilationError;
use crate::hir::def_collector::dc_crate::DefCollector;
use crate::hir::def_map::CrateDefMap;
use crate::hir::def_map::ModuleData;
use crate::hir::{CheckState, CheckedContext, Context};
use crate::parser::{ItemKind, ParserErrorReason};
use crate::token::SecondaryAttribute;
use crate::{ParsedModule, parse_program};
use fm::{FileId, FileManager};

use crate::monomorphization::{ast::Program, errors::MonomorphizationError, monomorphize};

#[derive(Copy, Clone, Debug)]
pub struct GetProgramOptions<'a> {
    pub allow_parser_errors: bool,
    pub allow_elaborator_errors: bool,
    /// Treats the program snippet as if it was stdlib, which allows the definition of
    /// low-level (builtin) functions, and standard traits used by prefix/infix operators.
    pub root_and_stdlib: bool,
    pub frontend_options: FrontendOptions<'a>,
}

impl Default for GetProgramOptions<'_> {
    fn default() -> Self {
        Self {
            allow_parser_errors: false,
            allow_elaborator_errors: false,
            root_and_stdlib: false,
            frontend_options: FrontendOptions::test_default(),
        }
    }
}

/// Compile and monomorphize a program.
pub fn get_monomorphized(src: &str) -> Result<Program, MonomorphizationError> {
    get_monomorphized_with_options(src, GetProgramOptions::default())
}

/// Helper to monomorphize code which needs some parts of the stdlib repeated for the test.
pub fn get_monomorphized_with_stdlib(
    user_src: &str,
    stdlib_src: &[&str],
) -> Result<Program, MonomorphizationError> {
    let mut src = String::new();
    for s in stdlib_src {
        src.push_str(s);
        src.push_str("\n\n");
    }
    src.push_str(user_src);
    get_monomorphized_with_options(
        &src,
        GetProgramOptions { root_and_stdlib: true, ..Default::default() },
    )
}

/// Compile and monomorphize a program.
pub fn get_monomorphized_with_options(
    src: &str,
    options: GetProgramOptions,
) -> Result<Program, MonomorphizationError> {
    let (_parsed_module, context, errors) = get_program_with_options(src, options);

    let only_warnings = errors.iter().all(|err| !err.is_error());
    let has_defs = !context.def_maps.is_empty();
    if !options.allow_elaborator_errors && !only_warnings || !has_defs && !errors.is_empty() {
        let diagnostics = errors.iter().map(CustomDiagnostic::from).collect::<Vec<_>>();
        report_all(&context.file_manager, &context.parsed_files, &diagnostics, false, false);
        panic!(
            "Expected monomorphized program to have no errors before monomorphization, but found: {errors:?}"
        )
    }

    let main = context
        .get_main_function(context.root_crate_id())
        .unwrap_or_else(|| panic!("get_monomorphized: test program contains no 'main' function"));

    monomorphize(main, &context.def_interner, false)
}

pub(crate) fn has_parser_error(errors: &[CompilationError]) -> bool {
    errors.iter().any(|e| matches!(e, CompilationError::ParseError(_)))
}

pub(crate) fn remove_experimental_warnings(errors: &mut Vec<CompilationError>) {
    errors.retain(|error| match error {
        CompilationError::ParseError(error) => {
            !matches!(error.reason(), Some(ParserErrorReason::ExperimentalFeature(..)))
        }
        _ => true,
    });
}

/// Compile a program.
///
/// The stdlib is not available for these snippets.
pub fn get_program(src: &str) -> (ParsedModule, CheckedContext, Vec<CompilationError>) {
    get_program_with_options(src, GetProgramOptions::default())
}

pub enum Expect {
    Bug,
    Success,
    Error,
}

/// Compile a program.
///
/// The stdlib is not available for these snippets, but using the `root_and_stdlib`
/// option allows the inclusion of trait definitions that are considered for prefix/infix
/// operators by the compiler, as well as defining low-level builtin functions.
pub(crate) fn get_program_with_options(
    src: &str,
    options: GetProgramOptions,
) -> (ParsedModule, CheckedContext, Vec<CompilationError>) {
    let root = Path::new("/");
    let mut fm = FileManager::new(root);
    let root_file_id = fm.add_file_with_source(Path::new("test_file"), src.to_string()).unwrap();
    let mut context = Context::new(fm, ParsedFiles::default());

    context.def_interner.populate_dummy_operator_traits();
    let root_crate_id = if options.root_and_stdlib {
        context.crate_graph.add_crate_root_and_stdlib(root_file_id)
    } else {
        context.crate_graph.add_crate_root(root_file_id)
    };

    let (program, parser_errors) = parse_program(src, root_file_id);
    let mut errors = vecmap(parser_errors, |e| e.into());
    remove_experimental_warnings(&mut errors);

    if options.allow_parser_errors || !has_parser_error(&errors) {
        errors.extend(collect_root_crate(
            &mut context,
            program.clone(),
            root_file_id,
            root_crate_id,
            options.frontend_options,
        ));
    }

    (program, CheckedContext::assume_checked(context), errors)
}

/// Collects the definitions of the root crate parsed into `program`, along with its dependencies,
/// returning any errors found.
fn collect_root_crate(
    context: &mut Context,
    program: ParsedModule,
    root_file_id: FileId,
    root_crate_id: CrateId,
    frontend_options: FrontendOptions,
) -> Vec<CompilationError> {
    let inner_attributes: Vec<SecondaryAttribute> = program
        .items
        .iter()
        .filter_map(|item| {
            if let ItemKind::InnerAttribute(attribute) = &item.kind {
                Some(attribute.clone())
            } else {
                None
            }
        })
        .collect();

    let location = Location::new(Default::default(), root_file_id);
    let root_module = ModuleData::new(
        None,
        None,
        location,
        Vec::new(),
        inner_attributes,
        false, // is contract
        false, // is struct
    );

    let def_map = CrateDefMap::new(root_crate_id, root_module);

    DefCollector::collect_crate_and_dependencies(
        def_map,
        context,
        program.into_sorted(),
        root_file_id,
        frontend_options,
        &mut ComptimeIo::stdout(),
        &mut CheckState::default(),
    )
}

/// Compile a root crate that depends on a *separate* crate whose source is `stdlib_src`.
///
/// The dependency is registered as the stdlib crate (named `std`) so that it is allowed to
/// define inherent `impl`s on primitive/composite types such as `[T; N]` — something only the
/// standard library may do. This lets tests exercise *cross-crate* visibility of composite
/// primitive receiver methods, which a single-crate snippet (or the `root_and_stdlib` option)
/// cannot express.
///
/// Returns the compilation errors of the whole crate graph.
pub fn get_program_with_stdlib_dependency(
    stdlib_src: &str,
    root_src: &str,
) -> Vec<CompilationError> {
    let root = Path::new("/");
    let mut fm = FileManager::new(root);
    let stdlib_file_id =
        fm.add_file_with_source(Path::new("std_lib"), stdlib_src.to_string()).unwrap();
    let root_file_id =
        fm.add_file_with_source(Path::new("test_file"), root_src.to_string()).unwrap();

    // Both crates must be parsed up front: dependency crates are collected via
    // `Context::parsed_file_results`, which expects their parse results to already be present.
    let (stdlib_program, stdlib_parser_errors) = parse_program(stdlib_src, stdlib_file_id);
    let (root_program, root_parser_errors) = parse_program(root_src, root_file_id);

    let mut parsed_files = ParsedFiles::default();
    parsed_files.insert(stdlib_file_id, (stdlib_program, stdlib_parser_errors));
    parsed_files.insert(root_file_id, (root_program.clone(), root_parser_errors.clone()));

    let mut context = Context::new(fm, parsed_files);
    context.def_interner.populate_dummy_operator_traits();

    let stdlib_crate_id = context.crate_graph.add_stdlib(stdlib_file_id);
    let root_crate_id = context.crate_graph.add_crate_root(root_file_id);
    context
        .crate_graph
        .add_dep(root_crate_id, "std".parse().unwrap(), stdlib_crate_id)
        .expect("std dependency should not be cyclic");

    let mut errors = vecmap(root_parser_errors, |e| e.into());
    remove_experimental_warnings(&mut errors);

    if !has_parser_error(&errors) {
        // Collecting the root crate transitively collects its `std` dependency.
        errors.extend(collect_root_crate(
            &mut context,
            root_program,
            root_file_id,
            root_crate_id,
            GetProgramOptions::default().frontend_options,
        ));
    }

    errors
}

/// These snippets can be used in conjunction with `get_program_with_stdlib`.
pub mod stdlib_src {
    pub const ZEROED: &str = "
        #[builtin(zeroed)]
        pub fn zeroed<T>() -> T {}
    ";

    pub const EQ: &str = "
        pub trait Eq {
            fn eq(self, other: Self) -> bool;
        }
    ";

    pub const ORD: &str = "
        mod cmp {
            use super::Eq;

            // Noir doesn't have enums yet so we emulate (Lt | Eq | Gt) with a struct
            // that has 3 public functions for constructing the struct.
            pub struct Ordering {
                result: Field,
            }

            impl Ordering {
                // Implementation note: 0, 1, and 2 for Lt, Eq, and Gt are built
                // into the compiler, do not change these without also updating
                // the compiler itself!
                pub fn less() -> Ordering {
                    Ordering { result: 0 }
                }

                pub fn equal() -> Ordering {
                    Ordering { result: 1 }
                }

                pub fn greater() -> Ordering {
                    Ordering { result: 2 }
                }
            }

            pub trait Ord {
                fn cmp(self, other: Self) -> Ordering;
            }

            impl Eq for Ordering {
                fn eq(self, other: Ordering) -> bool {
                    self.result == other.result
                }
            }
        }
    ";

    pub const NEG: &str = "
        pub trait Neg {
            fn neg(self) -> Self;
        }
    ";

    pub const ARRAY_LEN: &str = "
        impl<T, let N: u32> [T; N] {
            #[builtin(array_len)]
            pub fn len(self) -> u32 {}
        }
    ";

    pub const AS_VECTOR: &str = "
        impl<T, let N: u32> [T; N] {
            #[builtin(as_vector)]
            pub fn as_vector(self) -> [T] {}
        }
    ";

    /// Requires [`EQ`] to be included alongside this snippet.
    pub const AS_CTSTRING: &str = "
        pub trait AsCtString {
            comptime fn as_ctstring(self) -> CtString;
        }

        impl<let N: u32> AsCtString for str<N> {
            #[builtin(str_as_ctstring)]
            comptime fn as_ctstring(self) -> CtString {}
        }

        impl Eq for CtString {
            #[builtin(ctstring_eq)]
            comptime fn eq(self, other: Self) -> bool {}
        }
    ";

    pub const CHECKED_TRANSMUTE: &str = "
        #[builtin(checked_transmute)]
        pub fn checked_transmute<T, U>(value: T) -> U {}
    ";

    // Note that in the stdlib these are all comptime functions, which I thought meant
    // that the comptime interpreter was used to evaluate them, however they do seem to
    // hit the `try_evaluate_call::try_evaluate_call`.
    // To make sure they are handled here, I removed the `comptime` for these tests.
    pub const MODULUS: &str = "
        #[builtin(modulus_num_bits)]
        pub fn modulus_num_bits() -> u64 {}

        #[builtin(modulus_be_bits)]
        pub fn modulus_be_bits() -> [bool] {}

        #[builtin(modulus_le_bits)]
        pub fn modulus_le_bits() -> [bool] {}

        #[builtin(modulus_be_bytes)]
        pub fn modulus_be_bytes() -> [u8] {}

        #[builtin(modulus_le_bytes)]
        pub fn modulus_le_bytes() -> [u8] {}
    ";

    // This is also a `comptime` function in stdlib.
    pub const POSEIDON2: &str = "
        #[foreign(poseidon2_config_state_size)]
        pub fn poseidon2_config_state_size() -> u32 {}
    ";

    pub const PRINT: &str = "
        #[oracle(print)]
        unconstrained fn print_oracle<T>(with_newline: bool, input: T) {}

        unconstrained fn println<T>(input: T) {
            print_unconstrained(true, input);
        }

        unconstrained fn print_unconstrained<T>(with_newline: bool, input: T) {
            print_oracle(with_newline, input);
        }
    ";
}
