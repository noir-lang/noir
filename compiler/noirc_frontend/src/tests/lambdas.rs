use crate::{
    hir_def::{expr::HirExpression, stmt::HirStatement},
    node_interner::{NodeInterner, StmtId},
    test_utils::get_program,
    tests::{assert_no_errors, check_errors, check_monomorphization_error},
};

#[test]
fn infers_lambda_argument_from_method_call_function_type() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    impl Foo {
        fn foo(self) -> Field {
            self.value
        }
    }

    struct Box<T> {
        value: T,
    }

    impl<T> Box<T> {
        fn map<U>(self, f: fn(T) -> U) -> Box<U> {
            Box { value: f(self.value) }
        }
    }

    fn main() {
        let box = Box { value: Foo { value: 1 } };
        let _ = box.map(|foo| foo.foo());
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_call_function_type() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    fn call(f: fn(Foo) -> Field) -> Field {
        f(Foo { value: 1 })
    }

    fn main() {
        let _ = call(|foo| foo.value);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_call_function_tuple_type() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    fn call(f: (fn(Foo) -> Field, fn(Foo) -> Field)) -> (Field, Field) {
        let v = Foo { value: 1 };
        let (fa, fb) = f;
        let a = fa(v);
        let b = fb(v);
        (a, b)
    }

    fn main() {
        let _ = call((|foo| foo.value - 1, |foo| foo.value + 1));
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_call_function_type_in_generic_call() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    fn call<T>(t: T, f: fn(T) -> Field) -> Field {
        f(t)
    }

    fn main() {
        let _ = call(Foo { value: 1 }, |foo| foo.value);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_call_function_type_as_alias() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    type MyFn = fn(Foo) -> Field;

    fn call(f: MyFn) -> Field {
        f(Foo { value: 1 })
    }

    fn main() {
        let _ = call(|foo| foo.value);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_function_return_type() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    pub fn func() -> fn(Foo) -> Field {
        |foo| foo.value
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_function_return_type_multiple_statements() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    pub fn func() -> fn(Foo) -> Field {
        let _ = 1;
        |foo| foo.value
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_function_return_type_when_inside_if() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    pub fn func() -> fn(Foo) -> Field {
        if true {
            |foo| foo.value
        } else {
            |foo| foo.value
        }
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_variable_type() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    fn main() {
      let _: fn(Foo) -> Field = |foo| foo.value;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_variable_alias_type() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    type FooFn = fn(Foo) -> Field;

    fn main() {
      let _: FooFn = |foo| foo.value;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_variable_double_alias_type() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    type FooFn = fn(Foo) -> Field;
    type FooFn2 = FooFn;

    fn main() {
      let _: FooFn2 = |foo| foo.value;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_variable_tuple_type() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    fn main() {
      let _: (fn(Foo) -> Field, _) = (|foo| foo.value, 1);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn infers_lambda_argument_from_variable_tuple_type_aliased() {
    let src = r#"
    pub struct Foo {
        value: Field,
    }

    type Alias = (fn(Foo) -> Field, Field);

    fn main() {
      let _: Alias = (|foo| foo.value, 1);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn regression_7088() {
    // A test for code that initially broke when implementing inferring
    // lambda parameter types from the function type related to the call
    // the lambda is in (PR #7088).
    let src = r#"
    struct U60Repr<let N: u32, let NumSegments: u32> {}

    impl<let N: u32, let NumSegments: u32> U60Repr<N, NumSegments> {
        fn new<let NumFieldSegments: u32>(_: [Field; N * NumFieldSegments]) -> Self {
            U60Repr {}
        }
    }

    fn main() {
        let input: [Field; 6] = [0; 6];
        let _: U60Repr<3, 6> = U60Repr::new(input);
    }
    "#;
    assert_no_errors(src);
}

fn get_program_captures(src: &str) -> Vec<Vec<String>> {
    let (program, context, _errors) = get_program(src);
    let interner = &context.def_interner;
    let mut all_captures: Vec<Vec<String>> = Vec::new();
    for func in program.into_sorted().functions {
        let func_id = interner.find_function(func.item.name()).unwrap();
        let hir_func = interner.function(&func_id);
        // Iterate over function statements and apply filtering function
        find_lambda_captures(hir_func.block(interner).statements(), interner, &mut all_captures);
    }
    all_captures
}

fn find_lambda_captures(stmts: &[StmtId], interner: &NodeInterner, result: &mut Vec<Vec<String>>) {
    for stmt_id in stmts {
        let hir_stmt = interner.statement(stmt_id);
        let expr_id = match hir_stmt {
            HirStatement::Expression(expr_id) => expr_id,
            HirStatement::Let(let_stmt) => let_stmt.expression,
            HirStatement::Assign(assign_stmt) => assign_stmt.expression,
            HirStatement::Semi(semi_expr) => semi_expr,
            HirStatement::For(for_loop) => for_loop.block,
            HirStatement::Loop(block) => block,
            HirStatement::While(_, block) => block,
            HirStatement::Error => panic!("Invalid HirStatement!"),
            HirStatement::TraitAssociatedConstant => {
                panic!("Unexpected trait associated constant placeholder")
            }
            HirStatement::Break => panic!("Unexpected break"),
            HirStatement::Continue => panic!("Unexpected continue"),
            HirStatement::Comptime(_) => panic!("Unexpected comptime"),
        };
        let expr = interner.expression(&expr_id);

        get_lambda_captures(expr, interner, result); // TODO: dyn filter function as parameter
    }
}

fn get_lambda_captures(
    expr: HirExpression,
    interner: &NodeInterner,
    result: &mut Vec<Vec<String>>,
) {
    if let HirExpression::Lambda(lambda_expr) = expr {
        let mut cur_capture = Vec::new();

        for capture in &lambda_expr.captures {
            cur_capture.push(interner.definition(capture.ident.id).name.clone());
        }
        result.push(cur_capture);

        // Check for other captures recursively within the lambda body
        let hir_body_expr = interner.expression(&lambda_expr.body);
        if let HirExpression::Block(block_expr) = hir_body_expr {
            find_lambda_captures(block_expr.statements(), interner, result);
        }
    }
}

#[test]
fn resolve_basic_closure() {
    let src = r#"
        fn main(x : Field) -> pub Field {
            let closure = |y| y + x;
            closure(x)
        }
    "#;
    assert_no_errors(src);
}

#[test]
fn resolve_simplified_closure() {
    // based on bug https://github.com/noir-lang/noir/issues/1088
    let src = r#"
      fn do_closure(x: Field) -> Field {
        let y = x;
        let ret_capture = || {
          y
        };
        ret_capture()
      }

      fn main(x: Field) {
          assert(do_closure(x) == 100);
      }

      "#;
    let parsed_captures = get_program_captures(src);
    let expected_captures = vec![vec!["y".to_string()]];
    assert_eq!(expected_captures, parsed_captures);
}

#[test]
fn resolve_complex_closures() {
    let src = r#"
        fn main(x: Field) -> pub Field {
            let closure_without_captures = |x: Field| -> Field { x + x };
            let a = closure_without_captures(1);

            let closure_capturing_a_param = |y: Field| -> Field { y + x };
            let b = closure_capturing_a_param(2);

            let closure_capturing_a_local_var = |y: Field| -> Field { y + b };
            let c = closure_capturing_a_local_var(3);

            let closure_with_transitive_captures = |y: Field| -> Field {
                let d = 5;
                let nested_closure = |z: Field| -> Field {
                    let doubly_nested_closure = |w: Field| -> Field { w + x + b };
                    a + z + y + d + x + doubly_nested_closure(4) + x + y
                };
                let res = nested_closure(5);
                res
            };

            a + b + c + closure_with_transitive_captures(6)
        }
    "#;
    assert_no_errors(src);

    let expected_captures = vec![
        vec![],
        vec!["x".to_string()],
        vec!["b".to_string()],
        vec!["x".to_string(), "b".to_string(), "a".to_string()],
        vec!["x".to_string(), "b".to_string(), "a".to_string(), "y".to_string(), "d".to_string()],
        vec!["x".to_string(), "b".to_string()],
    ];

    let parsed_captures = get_program_captures(src);

    assert_eq!(expected_captures, parsed_captures);
}

#[test]
fn mutate_with_reference_in_lambda() {
    let src = r#"
    fn main() {
        let x = &mut 3;
        let f = || {
            *x += 2;
        };
        f();
        assert(*x == 5);
    }
    "#;

    assert_no_errors(src);
}

#[test]
fn mutate_with_mut_reference_in_lambda() {
    // `x` itself is a `mut` binding holding a `&mut`; the lambda only writes through the
    // reference, so capturing it is allowed. The reassignment afterwards is what makes the
    // `mut` on `x` necessary.
    let src = r#"
    fn main() {
        let mut x = &mut 3;
        let f = || {
            *x += 2;
        };
        f();
        assert(*x == 5);
        x = &mut 10;
        assert(*x == 10);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn deny_capturing_mut_variable_without_reference_in_lambda() {
    let src = r#"
    fn main() {
        let mut x = 3;
        let f = || {
            x += 2;
            ^ Mutable variable x captured in lambda must be a mutable reference
            ~ Use '&mut' instead of 'mut' to capture a mutable variable.
        };
        f();
        assert(x == 5);
    }
    "#;
    check_errors(src);
}

#[test]
fn deny_capturing_mut_variable_without_reference_in_nested_lambda() {
    let src = r#"
    fn main() {
        let mut x = 3;
        let f = || {
            let inner = || {
                x += 2;
                ^ Mutable variable x captured in lambda must be a mutable reference
                ~ Use '&mut' instead of 'mut' to capture a mutable variable.
            };
            inner();
        };
        f();
        assert(x == 5);
    }
    "#;
    check_errors(src);
}

#[test]
fn allow_capturing_mut_variable_only_used_immutably() {
    let src = r#"
    fn main() {
        let mut x = 3;
                ^ variable does not need to be mutable
        let f = || x;
        let _x2 = f();
        assert(x == 3);
    }
    "#;
    check_errors(src);
}

#[test]
fn deny_capturing_mut_var_as_param_to_function() {
    let src = r#"
    fn main() {
        let mut x = 3;
        let f = || mutate(&mut x);
                               ^ Mutable variable x captured in lambda must be a mutable reference
                               ~ Use '&mut' instead of 'mut' to capture a mutable variable.
        f();
        assert(x == 3);
    }

    fn mutate(x: &mut Field) {
        *x = 5;
    }
    "#;
    check_errors(src);
}

#[test]
fn deny_capturing_mut_var_as_param_to_function_in_nested_lambda() {
    let src = r#"
    fn main() {
        let mut x = 3;
        let f = || {
            let inner = || mutate(&mut x);
                                       ^ Mutable variable x captured in lambda must be a mutable reference
                                       ~ Use '&mut' instead of 'mut' to capture a mutable variable.
            inner();
        };
        f();
        assert(x == 3);
    }

    fn mutate(x: &mut Field) {
        *x = 5;
    }
    "#;
    check_errors(src);
}

#[test]
fn deny_capturing_mut_var_as_param_to_impl_method() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    impl Foo {
        fn mutate(&mut self) {
            self.value = 2;
        }
    }

    fn main() {
        let mut foo = Foo { value: 1 };
        let f = || foo.mutate();
                   ^^^ Mutable variable foo captured in lambda must be a mutable reference
                   ~~~ Use '&mut' instead of 'mut' to capture a mutable variable.
        f();
        assert(foo.value == 2);
    }
    "#;
    check_errors(src);
}

#[test]
fn deny_attaching_mut_ref_to_immutable_object() {
    let src = r#"
    struct Foo {
        value: Field,
    }

    impl Foo {
        fn mutate(&mut self) {
            self.value = 2;
        }
    }

    fn main() {
        let foo = Foo { value: 1 };
        let f = || foo.mutate();
                   ^^^ Cannot mutate immutable variable `foo`
        f();
        assert(foo.value == 2);
    }
    "#;
    check_errors(src);
}

#[test]
fn errors_on_duplicate_lambda_parameter_name() {
    let src = r#"
    fn main() {
        let _ = |x, x| { x + 1 };
                    ^ duplicate definitions of x found
                    ~ second definition found here
                 ~ first definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn lambda_refers_to_numeric_generic() {
    let src = r#"
    fn main() -> pub bool {
        foo::<10>()
    }

    fn foo<let N: u32>() -> bool {
        (|x| x == N)(10)
    }
    "#;
    check_monomorphization_error(src);
}

#[test]
fn nested_lambda_does_not_underflow_on_comptime_local_capture() {
    let src = r#"
    fn main() {
        comptime let x = 1;

        let f = || {
            let g = || x;
            g()
        };

        let _ = f();
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn global_captured_closure_cannot_be_inlined() {
    let src = r#"
    global ADD_ONE: fn[(Field,)](Field) -> Field = {
           ^^^^^^^ Cannot inline values of type `fn[(Field,)](Field) -> Field` into this position
           ~~~~~~~ Cannot inline value `(closure)`
        let offset = 1;
        |x: Field| x + offset
    };

    fn main(x: Field) -> pub Field {
        ADD_ONE(x)
    }
    "#;
    check_monomorphization_error(src);
}

#[test]
fn unused_global_captured_closure_is_not_an_error() {
    // A global's value is lowered to runtime HIR when it is resolved, but a value that cannot be
    // inlined is only an error at a runtime use of the global.
    let src = r#"
    global ADD_ONE: fn[(Field,)](Field) -> Field = {
        let offset = 1;
        |x: Field| x + offset
    };

    fn main(x: Field) -> pub Field {
        x
    }
    "#;
    crate::test_utils::get_monomorphized(src).expect("an unused global should not fail to compile");
}

#[test]
fn macro_unquote_captured_closure_cannot_be_inlined() {
    let src = r#"
    comptime fn make_adder() -> Quoted {
        let offset = 1;
        let f = |x: Field| x + offset;
        quote { $f }
                 ^ Cannot inline values of type `fn[(Field,)](Field) -> Field` into this position
                 ~ Cannot inline value `(closure)`
    }

    fn main(x: Field) -> pub Field {
        let f = make_adder!();
        f(x)
    }
    "#;
    check_errors(src);
}

/// Assigning `(p, q, 1)` into an array of `(q, r, p)` makes `p`, `q` and `r` one numeric type, so
/// passing a `Field` as `q` and a `u8` as `r` is a type error, whichever tuple is assigned to the
/// other.
#[test_case::test_case("(q, r, p)", "(p, q, 1)" ; "rotation_in_array")]
#[test_case::test_case("(p, q, 1)", "(q, r, p)" ; "rotation_in_assignment")]
fn numeric_rotation_in_array_assignment_relates_every_closure_parameter(
    array_element: &str,
    assigned: &str,
) {
    let src = format!(
        r#"
    fn main(a: Field, b: u8) -> pub u8 {{
                                    ^^ expected type u8, found type Field
                                    ~~ expected u8 because of return type
        let g = |p, q, r| {{
            let mut arr = [{array_element}];
            arr[0] = {assigned};
            let (_, x, _) = arr[0];
            x
        }};
        g(7, a, b)
        ~~~~~~~~~~ Field returned here
                ^ Expected type Field, found type u8
    }}
    "#
    );
    check_errors(&src);
}
