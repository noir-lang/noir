#![cfg(test)]

use std::path::PathBuf;

use fm::{FileId, FileManager};
use noirc_errors::Location;

use super::errors::InterpreterError;
use super::value::Value;
use super::{ComptimeIo, Interpreter};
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

    let mut comptime_io = ComptimeIo::stdout();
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

/// Interprets `main`, which must return an array of `u32`s, and returns its elements.
fn interpret_u32_array(src: &str) -> Vec<u32> {
    match interpret(src) {
        Value::Array(elements, _) => elements
            .into_iter()
            .map(|element| match element {
                Value::Integer(super::Integer::U32(value)) => value,
                other => panic!("Expected a u32 array element, found {other:?}"),
            })
            .collect(),
        other => panic!("Expected an array, found {other:?}"),
    }
}

/// Prefixes `main` with the definitions shared by the aggregate value-semantics tests.
///
/// `flatten` lists every leaf of an `Outer` so a test can compare whole values.
fn aggregates_program(main: &str) -> String {
    let definitions = "
        struct Inner { v: u32 }
        struct Outer { a: u32, inner: Inner, arr: [Inner; 2], pair: (u32, Inner) }

        comptime fn outer() -> Outer {
            Outer {
                a: 1,
                inner: Inner { v: 2 },
                arr: [Inner { v: 3 }, Inner { v: 4 }],
                pair: (5, Inner { v: 6 }),
            }
        }

        comptime fn flatten(o: Outer) -> [u32; 6] {
            [o.a, o.inner.v, o.arr[0].v, o.arr[1].v, o.pair.0, o.pair.1.v]
        }

        comptime fn flatten2(x: Outer, y: Outer) -> [u32; 12] {
            let x = flatten(x);
            let y = flatten(y);
            let mut result = [0; 12];
            for i in 0..6 {
                result[i] = x[i];
                result[i + 6] = y[i];
            }
            result
        }
    ";
    format!("{definitions}\n{main}")
}

#[test]
fn mutating_copy_of_struct_does_not_affect_original() {
    let program = aggregates_program(
        "comptime fn main() -> pub [u32; 12] {
            let original = outer();
            let mut copy = original;
            copy.a = 10;
            copy.inner.v = 20;
            copy.arr[0].v = 30;
            copy.pair.0 = 50;
            copy.pair.1.v = 60;
            flatten2(original, copy)
        }",
    );
    assert_eq!(
        interpret_u32_array(&program),
        [1, 2, 3, 4, 5, 6, 10, 20, 30, 4, 50, 60],
        "the original's leaves, then the copy's"
    );
}

#[test]
fn mutating_struct_does_not_affect_earlier_copies() {
    let program = aggregates_program(
        "comptime fn main() -> pub [u32; 14] {
            let mut original = outer();
            let copy = original;
            let inner_copy = original.inner;
            let pair_copy = original.pair;
            original.inner.v = 20;
            original.pair.1.v = 60;
            original.arr[1].v = 40;
            let both = flatten2(original, copy);
            let mut result = [0; 14];
            for i in 0..12 {
                result[i] = both[i];
            }
            result[12] = inner_copy.v;
            result[13] = pair_copy.1.v;
            result
        }",
    );
    assert_eq!(
        interpret_u32_array(&program),
        [1, 20, 3, 40, 5, 60, 1, 2, 3, 4, 5, 6, 2, 6],
        "the original's leaves, then the copy's, then the copied `inner` and `pair`"
    );
}

#[test]
fn reassigning_whole_struct_updates_field_references_but_not_copies() {
    let program = aggregates_program(
        "comptime fn main() -> pub [u32; 4] {
            let mut original = outer();
            let copy = original;
            let reference = &mut original.inner.v;
            let mut replacement = outer();
            replacement.inner.v = 20;
            original = replacement;
            replacement.inner.v = 30;
            [*reference, original.inner.v, copy.inner.v, replacement.inner.v]
        }",
    );
    assert_eq!(interpret_u32_array(&program), [20, 20, 2, 30]);
}

#[test]
fn mutation_through_mutable_references_to_structs() {
    let program = aggregates_program(
        "comptime fn bump(o: &mut Outer) {
            o.inner.v += 100;
            o.pair.1.v += 100;
            o.arr[0].v += 100;
        }

        comptime fn bump_inner(inner: &mut Inner) {
            inner.v += 1000;
        }

        comptime fn main() -> pub [u32; 12] {
            let mut original = outer();
            let copy = original;
            bump(&mut original);
            bump_inner(&mut original.inner);
            let field = &mut original.pair.1;
            field.v += 1000;
            let leaf = &mut original.pair.0;
            *leaf = 7;
            let reference = &mut original;
            let deref_copy = *reference;
            reference.a = 9;
            let _ = deref_copy;
            flatten2(original, copy)
        }",
    );
    assert_eq!(
        interpret_u32_array(&program),
        [9, 1102, 103, 4, 7, 1106, 1, 2, 3, 4, 5, 6],
        "the mutated struct's leaves, then those of a copy taken before the mutations"
    );
}

#[test]
fn copy_of_dereferenced_struct_is_independent() {
    let program = aggregates_program(
        "comptime fn main() -> pub [u32; 12] {
            let mut original = outer();
            let reference = &mut original;
            let mut copy = *reference;
            copy.inner.v = 20;
            reference.pair.1.v = 60;
            flatten2(original, copy)
        }",
    );
    assert_eq!(interpret_u32_array(&program), [1, 2, 3, 4, 5, 60, 1, 20, 3, 4, 5, 6]);
}

#[test]
fn closure_captures_struct_by_value() {
    let program = aggregates_program(
        "comptime fn main() -> pub [u32; 5] {
            let mut original = outer();
            let read = || original.inner.v;
            let modify = || {
                let mut captured = original;
                captured.inner.v = 30;
                captured.inner.v
            };
            let take = |mut o: Outer| {
                o.inner.v = 40;
                o
            };
            original.inner.v = 20;
            let taken = take(original);
            [read(), modify(), original.inner.v, taken.inner.v, read()]
        }",
    );
    assert_eq!(interpret_u32_array(&program), [2, 30, 20, 40, 2]);
}

#[test]
fn arrays_of_structs_updated_in_a_loop() {
    let program = "
        struct Inner { v: u32 }

        comptime fn main() -> pub [u32; 9] {
            let mut array = [Inner { v: 0 }; 3];
            let copy = array;
            for i in 0..3 {
                array[i].v += i + 1;
                let mut element = array[i];
                element.v = 100;
                let _ = element;
            }
            let mut repeated = [array[0]; 3];
            for i in 0..3 {
                repeated[i].v *= (i + 2);
            }
            [
                array[0].v, array[1].v, array[2].v,
                copy[0].v, copy[1].v, copy[2].v,
                repeated[0].v, repeated[1].v, repeated[2].v,
            ]
        }";
    assert_eq!(interpret_u32_array(program), [1, 2, 3, 0, 0, 0, 2, 3, 4]);
}

#[test]
fn structs_passed_to_and_returned_from_functions() {
    let program = aggregates_program(
        "comptime fn modify(mut o: Outer) -> Outer {
            o.inner.v = 20;
            o.pair.1.v = 60;
            o
        }

        comptime fn identity(o: Outer) -> Outer {
            o
        }

        comptime fn main() -> pub [u32; 12] {
            let original = outer();
            let modified = modify(original);
            let mut returned = identity(original);
            returned.inner.v = 200;
            returned.arr[1].v = 400;
            let _ = modified;
            flatten2(original, returned)
        }",
    );
    assert_eq!(interpret_u32_array(&program), [1, 2, 3, 4, 5, 6, 1, 200, 3, 400, 5, 6]);
}

#[test]
fn struct_returned_from_function_keeps_callers_copy_independent() {
    let program = aggregates_program(
        "comptime fn modify(mut o: Outer) -> Outer {
            o.inner.v = 20;
            o
        }

        comptime fn main() -> pub [u32; 12] {
            let original = outer();
            let mut modified = modify(original);
            let alias = &mut modified.pair.1;
            alias.v = 60;
            flatten2(original, modified)
        }",
    );
    assert_eq!(interpret_u32_array(&program), [1, 2, 3, 4, 5, 6, 1, 20, 3, 4, 5, 60]);
}
