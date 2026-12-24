#![cfg(test)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use acvm::{FieldElement, acir::brillig::ForeignCallParam};
use fm::{FileId, FileManager};
use noirc_errors::Location;

use super::errors::InterpreterError;
use super::value::Value;
use super::{ComptimeIo, ComptimeOracleExecutor, Interpreter};
use crate::elaborator::{Elaborator, ElaboratorOptions};
use crate::hir::CheckState;
use crate::hir::def_collector::dc_crate::{CompilationError, DefCollector};
use crate::hir::def_collector::dc_mod::collect_defs;
use crate::hir::def_map::{CrateDefMap, ModuleData, ModuleId};
use crate::hir::type_check::TypeCheckError;
use crate::hir::{Context, ParsedFiles};
use crate::node_interner::FuncId;
use crate::parse_program;

/// Create an interpreter for a code snippet and pass it to a test function.
///
/// The given source is considered the root crate and also the stdlib, in case
/// builtins need to be tested.
pub(crate) fn with_interpreter<T>(
    src: &str,
    f: impl FnOnce(&mut Interpreter, FuncId, &[CompilationError]) -> T,
) -> T {
    with_interpreter_and_io(src, ComptimeIo::stdout(), f)
}

/// Like [`with_interpreter`], with the interpreter writing to and calling oracles through
/// `comptime_io`.
fn with_interpreter_and_io<T>(
    src: &str,
    mut comptime_io: ComptimeIo,
    f: impl FnOnce(&mut Interpreter, FuncId, &[CompilationError]) -> T,
) -> T {
    let file = FileId::default();

    let location = Location::new(Default::default(), file);
    let root_module = ModuleData::new(
        None,
        None,
        location,
        Vec::new(),
        Vec::new(),
        false, // is contract
        false, // is struct
    );

    let file_manager = FileManager::new(&PathBuf::new());
    let parsed_files = ParsedFiles::new();
    let mut context = Context::new(file_manager, parsed_files);
    context.def_interner.populate_dummy_operator_traits();

    let krate = context.crate_graph.add_crate_root_and_stdlib(FileId::dummy());

    let (module, errors) = parse_program(src, file);
    assert_eq!(errors.len(), 0);
    let ast = module.into_sorted();

    let def_map = CrateDefMap::new(krate, root_module);
    let root_module_id = def_map.root();
    let mut collector = DefCollector::new(def_map);

    let reuse_existing_module_declarations = false;
    let mut state = CheckState::default();
    collect_defs(
        &mut collector,
        ast,
        FileId::dummy(),
        root_module_id,
        krate,
        &mut context,
        &mut state,
        reuse_existing_module_declarations,
    );
    context.def_maps.insert(krate, collector.def_map);

    let main = context.def_maps[&krate].main_function().expect("Expected 'main' function");

    let mut elaborator = Elaborator::elaborate_and_return_self(
        &mut context,
        krate,
        collector.items,
        ElaboratorOptions::test_default(),
        &mut comptime_io,
        &mut state,
    );

    let errors = elaborator.errors.clone();

    // Mirror `Context::interpret_function`: the interpreter is entered with the module
    // of the function being run, rather than relying on whatever module the elaborator
    // happened to leave set after elaborating the program.
    let source_module = elaborator.interner.function_meta(&main).source_module;
    let module = ModuleId { krate, local_id: source_module };

    elaborator.setup_interpreter_for(module, |interpreter| f(interpreter, main, errors.as_ref()))
}

/// Evaluate a code snippet by calling the `main` function.
fn interpret_helper(src: &str) -> Result<Value, InterpreterError> {
    with_interpreter(src, |interpreter, main, errors| {
        assert_eq!(errors.len(), 0);
        let no_location = Location::dummy();
        interpreter.call_function(main, Vec::new(), Default::default(), no_location)
    })
}

pub(super) fn interpret(src: &str) -> Value {
    interpret_helper(src).unwrap_or_else(|error| {
        panic!("Expected interpreter to exit successfully, but found {error:?}")
    })
}

pub(super) fn interpret_expect_error(src: &str) -> InterpreterError {
    interpret_helper(src).expect_err("Expected interpreter to error")
}

#[test]
fn interpreter_works() {
    let program = "comptime fn main() -> pub Field { 3 }";
    let result = interpret(program);
    assert_eq!(result, Value::field(3u128.into()));
}

#[test]
fn interpreter_type_checking_works() {
    let program = "comptime fn main() -> pub u8 { 3 }";
    let result = interpret(program);
    assert_eq!(result, Value::u8(3u8));
}

#[test]
fn let_statement_works() {
    let program = "comptime fn main() -> pub i8 {
        let x = 4;
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::i8(4));
}

#[test]
fn mutation_works() {
    let program = "comptime fn main() -> pub i8 {
        let mut x = 3;
        x = 4;
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::i8(4));
}

#[test]
fn mutating_references() {
    let program = "comptime fn main() -> pub i32 {
        let x = &mut 3;
        *x = 4;
        *x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::i32(4));
}

#[test]
fn mutating_mutable_references() {
    let program = "comptime fn main() -> pub i64 {
        let x = &mut 3;
        *x = 4;
        *x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::i64(4));
}

#[test]
fn mutation_leaks() {
    let program = "comptime fn main() -> pub i8 {
        let mut x = 3;
        let y = &mut x;
        *y = 5;
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::i8(5));
}

#[test]
fn mutating_arrays() {
    let program = "comptime fn main() -> pub u8 {
        let mut a1 = [1, 2, 3, 4];
        a1[1] = 22;
        a1[1]
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u8(22));
}

#[test]
fn mutate_in_new_scope() {
    let program = "comptime fn main() -> pub u8 {
        let mut x = 0;
        x += 1;
        {
            x += 1;
        }
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u8(2));
}

#[test]
fn for_loop() {
    let program = "comptime fn main() -> pub u8 {
        let mut x = 0;
        for i in 0 .. 6 {
            x += i;
        }
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u8(15));
}

#[test]
fn for_loop_inclusive() {
    let program = "comptime fn main() -> pub u8 {
        let mut x = 0;
        for i in 0 ..= 6 {
            x += i;
        }
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u8(21));
}

#[test]
fn for_loop_u16() {
    let program = "comptime fn main() -> pub u16 {
        let mut x = 0;
        for i in 0 .. 6 {
            x += i;
        }
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u16(15));
}

#[test]
fn for_loop_with_break() {
    let program = "unconstrained comptime fn main() -> pub u32 {
        let mut x = 0;
        for i in 0 .. 6 {
            if i == 4 {
                break;
            }
            x += i;
        }
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u32(6));
}

#[test]
fn for_loop_with_continue() {
    let program = "unconstrained comptime fn main() -> pub u64 {
        let mut x = 0;
        for i in 0 .. 6 {
            if i == 4 {
                continue;
            }
            x += i;
        }
        x
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u64(11));
}

#[test]
fn assert() {
    let program = "comptime fn main() {
        assert(1 == 1);
    }";
    let result = interpret(program);
    assert_eq!(result, Value::Unit);
}

#[test]
fn assert_fail() {
    let program = "comptime fn main() {
        assert(1 == 2);
    }";
    let result = interpret_expect_error(program);
    assert!(matches!(result, InterpreterError::FailingConstraint { .. }));
}

/// The assertion message is evaluated even when the assertion holds, matching ACIR and Brillig.
#[test]
fn assert_message_side_effects_apply_when_assertion_holds() {
    let program = "comptime fn bump(c: &mut u32) -> u32 {
        *c += 1;
        *c
    }

    comptime fn main() -> pub u32 {
        let mut c = 3;
        assert(c > 0, bump(&mut c));
        c
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u32(4));
}

/// A message that fails to evaluate makes the assertion fail, even when its condition holds,
/// matching ACIR and Brillig.
#[test]
fn assert_message_failure_fails_assertion_that_holds() {
    let program = "comptime fn message() -> u32 {
        assert(1 == 2, \"message evaluated\");
        0
    }

    comptime fn main() {
        assert(1 == 1, message());
    }";
    let result = interpret_expect_error(program);
    let InterpreterError::FailingConstraint { message, .. } = result else {
        panic!("Expected a failing constraint, found {result:?}");
    };
    assert_eq!(message.as_deref(), Some("message evaluated"));
}

#[test]
fn lambda() {
    let program = "comptime fn main() -> pub u8 {
        let f = |x: u8| x + 1;
        f(1)
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u8(2));
}

#[test]
fn non_deterministic_recursion() {
    let program = "
    comptime fn main() -> pub u64 {
        fib(10)
    }

    comptime fn fib(x: u64) -> u64 {
        if x <= 1 {
            x
        } else {
            fib(x - 1) + fib(x - 2)
        }
    }";
    let result = interpret(program);
    assert_eq!(result, Value::u64(55));
}

#[test]
fn generic_functions() {
    let program = "
    comptime fn main() -> pub u8 {
        apply(1, |x| x + 1)
    }

    comptime fn apply<T, Env, U>(x: T, f: fn[Env](T) -> U) -> U {
        f(x)
    }
    ";
    let result = interpret(program);
    assert_eq!(result, Value::u8(2));
}

#[test]
fn capture_variables_by_copy() {
    let program = "
    fn main() {
        comptime {
            let mut x = 4;
            let closure_capturing_mutable = |y| y + x;
            assert(closure_capturing_mutable(1) == 5);
            x += 1;
            assert(closure_capturing_mutable(1) == 5);
        }
    }
    ";
    let result = interpret(program);
    assert_eq!(result, Value::Unit);
}

#[test]
// Regression for issue https://github.com/noir-lang/noir/issues/10896
fn regression_10896() {
    let program = "
    fn main() -> pub Field {
        comptime {
            let i: i8 = -1;
            let xs = [1, 2, 3];
            xs[i]
        }
    }
    ";
    // This program produces a type mismatch error because the index is i8 but should be u32
    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch = errors.iter().any(|e| {
            matches!(e, CompilationError::TypeError(TypeCheckError::TypeMismatchWithSource { .. }))
        });
        assert!(has_type_mismatch, "Expected a TypeMismatchWithSource error for negative index");
    });
}

#[test]
fn regression_10896_with_valid_index() {
    let program = "
    fn main() -> pub Field {
        comptime {
            let i: u8 = 1;
            let xs = [1, 2, 3];
            xs[i]
        }
    }
    ";
    // Even if the index is valid (1), the program should still produce a type mismatch error
    // because the index is not u32
    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch = errors.iter().any(|e| {
            matches!(e, CompilationError::TypeError(TypeCheckError::TypeMismatchWithSource { .. }))
        });
        assert!(has_type_mismatch, "Expected a TypeMismatchWithSource error for negative index");
    });
}

#[test]
// Regression for issue https://github.com/noir-lang/noir/issues/10684
fn regression_10684() {
    let program = "
    fn main() {
        comptime {
            let array = [1, 2, 3];
            let _ = array[-1_i32];
        }
    }
    ";
    // Even if the index is valid (1), the program should still produce a type mismatch error
    // because the index is not u32
    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch = errors.iter().any(|e| {
            matches!(e, CompilationError::TypeError(TypeCheckError::TypeMismatchWithSource { .. }))
        });
        assert!(has_type_mismatch, "Expected a TypeMismatchWithSource error for negative index");
    });
}

#[test]
// Regression for issue https://github.com/noir-lang/noir/issues/10863
fn regression_10863() {
    let program = "
    fn main() {
        comptime {
            let x: i8 = -1;
            let array = [1, 2, 3];
            assert_eq(array[x], 1);
        }
    }
    ";
    // The type error is detected during elaboration, so comptime evaluation is skipped.
    // We only get the TypeMismatchWithSource error (not the interpreter error).
    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch_with_source = errors.iter().any(|e| {
            matches!(e, CompilationError::TypeError(TypeCheckError::TypeMismatchWithSource { .. }))
        });
        assert!(has_type_mismatch_with_source, "Expected a TypeMismatchWithSource error");
        assert_eq!(errors.len(), 1, "Expected exactly one error");
    });
}

#[test]
// Regression for issue https://github.com/noir-lang/noir/issues/10861
fn regression_10861() {
    let program = "
    fn main() {
        comptime {
            // u32::MAX + 1
            let x: Field = 4294967296;
            let array = [1, 2, 3];
            assert_eq(array[x], 1);
        }
    }
    ";
    // The type error is detected during elaboration, so comptime evaluation is skipped.
    // We only get the TypeMismatchWithSource error (not the interpreter error).
    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch_with_source = errors.iter().any(|e| {
            matches!(e, CompilationError::TypeError(TypeCheckError::TypeMismatchWithSource { .. }))
        });
        assert!(has_type_mismatch_with_source, "Expected a TypeMismatchWithSource error");
        assert_eq!(errors.len(), 1, "Expected exactly one error");
    });
}

#[test]
// This test demonstrate the limitation of the current approach
// x is not inferred to be a u32, it is defaulted to Field.
fn token_conversion_for_literal() {
    let program = "
fn add_one(x: u32) -> u32 {
    x + 1
}

fn main() {
    let result = comptime {
        let x = 42;
        let q = quote { add_one($x) };
        q
    };
    assert(result == 43);
}
    ";
    // into_tokens() on Integer::Field produces Some(IntegerTypeSuffix::Field),
    // so the spliced literal is locked to Field and can't unify with u32.
    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch = errors.iter().any(|e| {
            matches!(
                e,
                CompilationError::TypeError(TypeCheckError::TypeMismatch {
                    expected_typ,
                    expr_typ,
                    ..
                }) if expected_typ == "u32" && expr_typ == "Field"
            )
        });
        assert!(has_type_mismatch, "Expected a TypeMismatch error (expected u32, found Field)");
        assert_eq!(errors.len(), 1, "Expected exactly one error");
    });
}

#[test]

fn token_conversion_for_field() {
    let program = "
comptime fn divide_field_by_two() -> Quoted {
    let x: Field = 7;
    quote { $x / 2 }
}

fn main() {
    // if $x is Token::Int(7, None), no suffix.
    // Combined with `2` that has no suffix either, type inference picks the
    // type from context and this becomes a problem.
    // Instead, $x is set to Token::Int(7, Field), triggering
    // a type mismatch error.

    // Context forces u32:
    let result_u32: u32 = divide_field_by_two!();
    // Both 7 and 2 become u32. Integer division: 7 / 2 = 3

    // Context forces Field:
    let result_field: Field = divide_field_by_two!();
    // Both 7 and 2 become Field. Field division: 7 / 2 != 3

    // Different results depending on call-site context.
    // The developer intended Field semantics but gets whichever
    // type the caller's context happens to demand.
    let _ = result_u32;
    let _ = result_field;
}
    ";

    with_interpreter(program, |_interpreter, _main, errors| {
        let has_type_mismatch = errors.iter().any(|e| {
            matches!(
                e,
                CompilationError::TypeError(TypeCheckError::TypeMismatch {
                    expected_typ,
                    expr_typ,
                    ..
                }) if expected_typ == "u32" && expr_typ == "Field"
            )
        });
        assert!(has_type_mismatch, "Expected a TypeMismatch error (expected u32, found Field)");
        assert_eq!(errors.len(), 1, "Expected exactly one error");
    });
}

type OracleCalls = Vec<(String, Vec<ForeignCallParam<FieldElement>>)>;

/// An oracle executor which records each call and answers every one with `outputs`.
struct RecordingOracleExecutor {
    calls: Rc<RefCell<OracleCalls>>,
    outputs: Result<Vec<ForeignCallParam<FieldElement>>, String>,
}

impl ComptimeOracleExecutor for RecordingOracleExecutor {
    fn execute(
        &mut self,
        name: &str,
        inputs: Vec<ForeignCallParam<FieldElement>>,
    ) -> Result<Vec<ForeignCallParam<FieldElement>>, String> {
        self.calls.borrow_mut().push((name.to_string(), inputs));
        self.outputs.clone()
    }
}

/// Runs `main` with an oracle executor answering every oracle call with `outputs`, returning
/// the result and the calls the executor received.
fn interpret_with_oracle(
    src: &str,
    outputs: Result<Vec<ForeignCallParam<FieldElement>>, String>,
) -> (Result<Value, InterpreterError>, OracleCalls) {
    let calls = Rc::new(RefCell::new(Vec::new()));
    let executor = RecordingOracleExecutor { calls: calls.clone(), outputs };
    let comptime_io =
        ComptimeIo { oracle_executor: Some(Box::new(executor)), ..ComptimeIo::stdout() };
    let result = with_interpreter_and_io(src, comptime_io, |interpreter, main, errors| {
        assert_eq!(errors.len(), 0, "{errors:?}");
        interpreter.call_function(main, Vec::new(), Default::default(), Location::dummy())
    });
    let calls = calls.borrow().clone();
    (result, calls)
}

fn single(value: i128) -> ForeignCallParam<FieldElement> {
    ForeignCallParam::Single(FieldElement::from(value))
}

fn array(values: &[i128]) -> ForeignCallParam<FieldElement> {
    ForeignCallParam::Array(values.iter().map(|value| FieldElement::from(*value)).collect())
}

#[test]
fn oracle_arguments_are_flattened_like_in_brillig() {
    let program = r#"
    struct Point { x: Field, y: u8 }

    #[oracle(record)]
    unconstrained fn record(
        a: bool,
        b: i8,
        s: str<2>,
        points: [Point; 2],
        v: [u32],
        t: (Field, Point),
        u: (),
    ) {}

    comptime fn main() {
        record(
                true,
                -1,
                "hi",
                [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }],
                @[5, 6],
                (7, Point { x: 8, y: 9 }),
                (),
            )
    }
    "#;
    let (result, calls) = interpret_with_oracle(program, Ok(Vec::new()));
    assert_eq!(result.unwrap(), Value::Unit);
    let expected = vec![
        single(1),
        // Signed integers are passed in two's complement form.
        single(255),
        array(&[104, 105]),
        array(&[1, 2, 3, 4]),
        single(2),
        array(&[5, 6]),
        single(7),
        single(8),
        single(9),
    ];
    assert_eq!(calls, vec![("record".to_string(), expected)]);
}

#[test]
fn oracle_outputs_are_unflattened_like_in_brillig() {
    let program = r#"
    struct Point { x: Field, y: i8 }

    #[oracle(get)]
    unconstrained fn get() -> (Point, [Point; 2], [u32], str<2>, bool) {}

    comptime fn main() -> pub (Point, [Point; 2], u32, u32, str<2>, bool) {
        let (point, points, vector, string, boolean) = get();
        (point, points, vector[0], vector[1], string, boolean)
    }
    "#;
    let outputs = vec![
        single(1),
        single(255),
        array(&[2, 3, 4, 5]),
        single(2),
        array(&[6, 7]),
        array(&[104, 105]),
        single(1),
    ];
    let (result, _) = interpret_with_oracle(program, Ok(outputs));
    let Value::Tuple(elements) = result.unwrap() else { panic!("expected a tuple") };
    let elements: Vec<Value> = elements.iter().map(|element| element.borrow().clone()).collect();

    let Value::Struct(point, _) = &elements[0] else { panic!("expected a struct") };
    assert_eq!(*point[&"x".to_string()].borrow(), Value::field(1u128.into()));
    assert_eq!(*point[&"y".to_string()].borrow(), Value::i8(-1));

    let Value::Array(points, _) = &elements[1] else { panic!("expected an array") };
    let Value::Struct(second, _) = &points[1] else { panic!("expected a struct") };
    assert_eq!(*second[&"x".to_string()].borrow(), Value::field(4u128.into()));
    assert_eq!(*second[&"y".to_string()].borrow(), Value::i8(5));

    assert_eq!(elements[2], Value::u32(6));
    assert_eq!(elements[3], Value::u32(7));
    assert_eq!(elements[4], Value::String(b"hi".to_vec().into()));
    assert_eq!(elements[5], Value::Bool(true));
}

#[test]
fn oracle_executor_error_fails_the_call() {
    let program = r#"
    #[oracle(missing)]
    unconstrained fn missing() -> Field {}

    comptime fn main() -> pub Field {
        missing()
    }
    "#;
    let (result, _) = interpret_with_oracle(program, Err("no handler".to_string()));
    let error = result.unwrap_err();
    assert!(
        matches!(&error, InterpreterError::OracleCallFailed { oracle, message, .. }
            if oracle == "missing" && message == "no handler"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn oracle_returning_too_few_values_fails_the_call() {
    let program = r#"
    #[oracle(pair)]
    unconstrained fn pair() -> (Field, Field) {}

    comptime fn main() -> pub (Field, Field) {
        pair()
    }
    "#;
    let (result, _) = interpret_with_oracle(program, Ok(vec![single(1)]));
    let error = result.unwrap_err();
    assert!(
        matches!(&error, InterpreterError::OracleCallFailed { oracle, .. } if oracle == "pair"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn oracle_returning_out_of_range_integer_fails_the_call() {
    let program = r#"
    #[oracle(byte)]
    unconstrained fn byte() -> u8 {}

    comptime fn main() -> pub u8 {
        byte()
    }
    "#;
    let (result, _) = interpret_with_oracle(program, Ok(vec![single(256)]));
    let error = result.unwrap_err();
    assert!(
        matches!(&error, InterpreterError::OracleCallFailed { oracle, .. } if oracle == "byte"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn oracle_without_executor_is_unimplemented() {
    let program = r#"
    #[oracle(missing)]
    unconstrained fn missing() -> Field {}

    comptime fn main() -> pub Field {
        missing()
    }
    "#;
    let error = interpret_expect_error(program);
    assert!(matches!(error, InterpreterError::Unimplemented { .. }), "unexpected error: {error:?}");
}

#[test]
fn oracle_returning_max_u128_succeeds() {
    let program = r#"
    #[oracle(max)]
    unconstrained fn max() -> u128 {}

    comptime fn main() -> pub u128 {
        max()
    }
    "#;
    let (result, _) = interpret_with_oracle(
        program,
        Ok(vec![ForeignCallParam::Single(FieldElement::from(u128::MAX))]),
    );
    assert_eq!(result.unwrap(), Value::u128(u128::MAX));
}

#[test]
fn oracle_returning_partial_vector_element_fails_the_call() {
    let program = r#"
    #[oracle(pairs)]
    unconstrained fn pairs() -> [(Field, Field)] {}

    comptime fn main() {
        let _ = pairs();
    }
    "#;
    for semantic_length in [0, 2] {
        let outputs = vec![single(semantic_length), array(&[1, 2, 3, 4, 5])];
        let (result, _) = interpret_with_oracle(program, Ok(outputs));
        let error = result.unwrap_err();
        assert!(
            matches!(&error, InterpreterError::OracleCallFailed { oracle, message, .. }
                if oracle == "pairs" && message == "Returned data does not match vector element size"),
            "unexpected error with semantic length {semantic_length}: {error:?}"
        );
    }
}
