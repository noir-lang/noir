#![cfg(test)]
use noirc_errors::Location;

use crate::{
    elaborator::UnstableFeature,
    hir::comptime::Integer,
    hir_def::types::{BinaryTypeOperator, Kind, Type, TypeVariable, TypeVariableId},
    monomorphization::{Monomorphizer, errors::MonomorphizationError},
    test_utils::{
        GetProgramOptions, get_monomorphized, get_monomorphized_with_options,
        get_monomorphized_with_stdlib, stdlib_src,
    },
    tests::check_monomorphization_error_using_features,
};

/// Monomorphize `src` with the `enums` unstable feature enabled.
fn get_monomorphized_with_enums(
    src: &str,
) -> Result<crate::monomorphization::ast::Program, MonomorphizationError> {
    let features = vec![UnstableFeature::Enums];
    let options = GetProgramOptions {
        frontend_options: crate::elaborator::FrontendOptions {
            enabled_unstable_features: &features,
            ..crate::elaborator::FrontendOptions::test_default()
        },
        ..Default::default()
    };
    get_monomorphized_with_options(src, options)
}

#[test]
fn bounded_recursive_type_monomorphizes() {
    // `Tree<Tree<Tree<()>>>` nests `Tree` inside itself, but only to a fixed depth, so each
    // level converts to a differently-sized tuple.
    let src = "
        fn main() {
            let _tree: Tree<Tree<Tree<()>>> = Tree::Branch(
                Tree::Branch(Tree::Leaf, Tree::Leaf),
                Tree::Branch(Tree::Leaf, Tree::Leaf),
            );
        }

        enum Tree<T> {
            Branch(T, T),
            Leaf,
        }
        ";
    let program = get_monomorphized_with_enums(src).unwrap();
    insta::assert_snapshot!(program, @r"
    global Leaf$g0: (Field, ((), ()), ()) = (1, ((), ()), ());
    fn main$f0() -> () {
        let _tree$l0 = Branch$f1(Branch$f2(Leaf$g0, Leaf$g0), Branch$f2(Leaf$g0, Leaf$g0))
    }
    fn Branch$f1($0$l1: (Field, ((Field, ((), ()), ()), (Field, ((), ()), ())), ()), $1$l2: (Field, ((Field, ((), ()), ()), (Field, ((), ()), ())), ())) -> (Field, ((Field, ((Field, ((), ()), ()), (Field, ((), ()), ())), ()), (Field, ((Field, ((), ()), ()), (Field, ((), ()), ())), ())), ()) {
        (0, ($0$l1, $1$l2), ())
    }
    fn Branch$f2($0$l3: (Field, ((), ()), ()), $1$l4: (Field, ((), ()), ())) -> (Field, ((Field, ((), ()), ()), (Field, ((), ()), ())), ()) {
        (0, ($0$l3, $1$l4), ())
    }
    ");
}

#[test]
fn bounded_recursive_type_through_alias_monomorphizes() {
    let src = "
        fn main() {
            let _tree: Opt<OptAlias<()>> = Opt::Some(OptAlias::None);
        }

        type OptAlias<T> = Opt<T>;

        enum Opt<T> {
            Some(T),
            None,
        }
        ";
    let program = get_monomorphized_with_enums(src).unwrap();
    insta::assert_snapshot!(program, @r"
    global None$g0: (Field, ((),), ()) = (1, (()), ());
    fn main$f0() -> () {
        let _tree$l0 = Some$f1(None$g0)
    }
    fn Some$f1($0$l1: (Field, ((),), ())) -> (Field, ((Field, ((),), ()),), ()) {
        (0, ($0$l1), ())
    }
    ");
}

#[test]
fn recursive_type_behind_unused_generic_errors() {
    // A recursive type used only as an *unused* generic argument reaches monomorphization
    // through `check_type` rather than `convert_type` (the argument is never lowered to a
    // field). `check_type` must still detect the recursion, exactly as `convert_type` does for
    // a used position. Recursive types cannot be declared (the resolver rejects them with a
    // dependency-cycle error), so we let monomorphization run past that error to exercise the
    // `check_type` path directly.
    let src = r#"
    struct Phantom<T> { x: Field }
    struct A { b: B }
    struct B { a: A }
    fn main() {
        let _p: Phantom<A> = Phantom { x: 1 };
    }
    "#;
    let err = get_monomorphized_with_options(
        src,
        GetProgramOptions { allow_elaborator_errors: true, ..Default::default() },
    )
    .unwrap_err();
    assert!(
        matches!(&err, MonomorphizationError::RecursiveType { .. }),
        "expected RecursiveType, got: {err:?}"
    );
}

#[test]
fn numeric_generic_checked_cast_in_instantiation_bindings() {
    // Chaining calls that return arithmetic-sized arrays instantiates a numeric generic to a
    // `CheckedCast` over an `InfixExpr` (e.g. `M -> 3 + 1`). That binding is validated through
    // `check_type`, which must not hand a type-level numeric value to `convert_type` — doing so
    // hits `convert_type`'s `unreachable!` for non-value types. This is a valid program and must
    // monomorphize successfully.
    let src = r#"
    fn make<let N: u32>(x: [Field; N]) -> [Field; N + 1] {
        let mut r = [0; N + 1];
        for i in 0..N {
            r[i] = x[i];
        }
        r
    }
    fn use_it<let M: u32>(x: [Field; M]) -> [Field; M + 2] {
        make(make(x))
    }
    fn main() {
        let _ = use_it([1, 2, 3]);
    }
    "#;
    assert!(get_monomorphized(src).is_ok());
}

fn unbound_u32_variable(id: usize) -> TypeVariable {
    TypeVariable::unbound(TypeVariableId(id), Kind::Numeric(Box::new(Type::u32())))
}

/// Check the cast `from -> to`, asserting that it is accepted and that `variable`, which one of
/// the two sides mentions, is still unbound afterwards.
///
/// `check_checked_cast` validates a cast that is already part of the elaborated program, and the
/// type variables it meets are shared with that program: a binding it left behind would outlive
/// monomorphization and be seen by every later compilation against the same context. The cast
/// must still be accepted, which requires both sides to be evaluated under the bindings that
/// unifying them found.
fn assert_checked_cast_accepted_without_binding(from: &Type, to: &Type, variable: &TypeVariable) {
    let result = Monomorphizer::check_checked_cast(from, to, Location::dummy());
    assert!(result.is_ok(), "checking `{from} -> {to}` failed: {result:?}");
    assert!(
        variable.binding().is_unbound(),
        "checking `{from} -> {to}` left type variable {} as {:?}",
        variable.id().0,
        *variable.binding()
    );
}

#[test]
fn check_checked_cast_does_not_bind_a_variable_in_its_source() {
    let variable = unbound_u32_variable(0);
    let from = Type::TypeVariable(variable.clone());
    let to = Type::Constant(Integer::U32(1));
    assert_checked_cast_accepted_without_binding(&from, &to, &variable);
}

#[test]
fn check_checked_cast_does_not_bind_a_variable_in_its_destination() {
    let variable = unbound_u32_variable(1);
    let from = Type::Constant(Integer::U32(1));
    let to = Type::TypeVariable(variable.clone());
    assert_checked_cast_accepted_without_binding(&from, &to, &variable);
}

#[test]
fn check_checked_cast_does_not_bind_a_variable_inside_arithmetic() {
    let variable = unbound_u32_variable(2);
    let from = Type::InfixExpr(
        Box::new(Type::TypeVariable(variable.clone())),
        BinaryTypeOperator::Addition,
        Box::new(Type::Constant(Integer::U32(1))),
        false,
    );
    let to = Type::Constant(Integer::U32(3));
    assert_checked_cast_accepted_without_binding(&from, &to, &variable);
}

#[test]
fn simple_closure_with_no_captured_variables() {
    let src = r#"
    fn main(y: call_data(0) Field) -> pub Field {
        let x = 1;
        let closure = || x;
        closure()
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(y$l0: call_data(0) Field) -> pub Field {
        let x$l1 = 1;
        let closure$l4 = {
            let closure_variable$l3 = {
                let env$l2 = (x$l1);
                ((env$l2, lambda$f1), (env$l2, lambda$f2))
            };
            closure_variable$l3
        };
        {
            let tmp$l5 = closure$l4.0;
            tmp$l5.1(tmp$l5.0)
        }
    }
    fn lambda$f1(mut env$l2: (Field,)) -> Field {
        env$l2.0
    }
    unconstrained fn lambda$f2(mut env$l2: (Field,)) -> Field {
        env$l2.0
    }
    ");
}

/// Each closure reads its captures from its own environment, including a capture it only holds to
/// pass on to a closure nested inside it, and the enclosing closure still reads its own
/// environment once the nested one is done.
#[test]
fn nested_closures_capturing_through_two_levels() {
    let src = r#"
    fn main(a: Field, b: Field) -> pub Field {
        let outer = |x: Field| {
            let middle = |y: Field| {
                let inner = |z: Field| a + x + y + z;
                inner(1) + b
            };
            middle(2) + a
        };
        outer(3)
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(a$l0: Field, b$l1: Field) -> pub Field {
        let outer$l30 = {
            let closure_variable$l29 = {
                let env$l3 = (a$l0, b$l1);
                ((env$l3, lambda$f1), (env$l3, lambda$f7))
            };
            closure_variable$l29
        };
        {
            let tmp$l31 = outer$l30.0;
            tmp$l31.1(tmp$l31.0, 3)
        }
    }
    fn lambda$f1(mut env$l3: (Field, Field), x$l2: Field) -> Field {
        let middle$l17 = {
            let closure_variable$l16 = {
                let env$l5 = (env$l3.0, x$l2, env$l3.1);
                ((env$l5, lambda$f2), (env$l5, lambda$f5))
            };
            closure_variable$l16
        };
        ({
            let tmp$l18 = middle$l17.0;
            tmp$l18.1(tmp$l18.0, 2)
        } + env$l3.0)
    }
    fn lambda$f2(mut env$l5: (Field, Field, Field), y$l4: Field) -> Field {
        let inner$l9 = {
            let closure_variable$l8 = {
                let env$l7 = (env$l5.0, env$l5.1, y$l4);
                ((env$l7, lambda$f3), (env$l7, lambda$f4))
            };
            closure_variable$l8
        };
        ({
            let tmp$l10 = inner$l9.0;
            tmp$l10.1(tmp$l10.0, 1)
        } + env$l5.2)
    }
    fn lambda$f3(mut env$l7: (Field, Field, Field), z$l6: Field) -> Field {
        (((env$l7.0 + env$l7.1) + env$l7.2) + z$l6)
    }
    unconstrained fn lambda$f4(mut env$l7: (Field, Field, Field), z$l6: Field) -> Field {
        (((env$l7.0 + env$l7.1) + env$l7.2) + z$l6)
    }
    unconstrained fn lambda$f5(mut env$l5: (Field, Field, Field), y$l4: Field) -> Field {
        let inner$l14 = {
            let closure_variable$l13 = {
                let env$l12 = (env$l5.0, env$l5.1, y$l4);
                ((env$l12, lambda$f6), (env$l12, lambda$f6))
            };
            closure_variable$l13
        };
        ({
            let tmp$l15 = inner$l14.1;
            tmp$l15.1(tmp$l15.0, 1)
        } + env$l5.2)
    }
    unconstrained fn lambda$f6(mut env$l12: (Field, Field, Field), z$l11: Field) -> Field {
        (((env$l12.0 + env$l12.1) + env$l12.2) + z$l11)
    }
    unconstrained fn lambda$f7(mut env$l3: (Field, Field), x$l2: Field) -> Field {
        let middle$l27 = {
            let closure_variable$l26 = {
                let env$l20 = (env$l3.0, x$l2, env$l3.1);
                ((env$l20, lambda$f8), (env$l20, lambda$f8))
            };
            closure_variable$l26
        };
        ({
            let tmp$l28 = middle$l27.1;
            tmp$l28.1(tmp$l28.0, 2)
        } + env$l3.0)
    }
    unconstrained fn lambda$f8(mut env$l20: (Field, Field, Field), y$l19: Field) -> Field {
        let inner$l24 = {
            let closure_variable$l23 = {
                let env$l22 = (env$l20.0, env$l20.1, y$l19);
                ((env$l22, lambda$f9), (env$l22, lambda$f9))
            };
            closure_variable$l23
        };
        ({
            let tmp$l25 = inner$l24.1;
            tmp$l25.1(tmp$l25.0, 1)
        } + env$l20.2)
    }
    unconstrained fn lambda$f9(mut env$l22: (Field, Field, Field), z$l21: Field) -> Field {
        (((env$l22.0 + env$l22.1) + env$l22.2) + z$l21)
    }
    ");
}

/// Stress test for type propagation through very deep call chains. Type should propagate correctly to level 5.
#[test]
fn deep_call_chain() {
    let src = r#"
    pub fn main() -> pub u32 {
        level1(42)
    }

    fn level1<T1>(x: T1) -> T1 {
        level2(x)
    }

    fn level2<T2>(x: T2) -> T2 {
        level3(x)
    }

    fn level3<T3>(x: T3) -> T3 {
        level4(x)
    }

    fn level4<T4>(x: T4) -> T4 {
        level5(x)
    }

    fn level5<T5>(x: T5) -> T5 {
        x
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        level1$f1(42)
    }
    fn level1$f1(x$l0: u32) -> u32 {
        level2$f2(x$l0)
    }
    fn level2$f2(x$l1: u32) -> u32 {
        level3$f3(x$l1)
    }
    fn level3$f3(x$l2: u32) -> u32 {
        level4$f4(x$l2)
    }
    fn level4$f4(x$l3: u32) -> u32 {
        level5$f5(x$l3)
    }
    fn level5$f5(x$l4: u32) -> u32 {
        x$l4
    }
    ");
}

#[test]
fn generic_struct_through_deep_call_chain() {
    let src = r#"
    pub struct Wrapper<T> {
        value: T
    }

    pub fn main(x: u8) -> pub Wrapper<u8> {
        level1(Wrapper { value: x })
    }

    fn level1<T>(w: Wrapper<T>) -> Wrapper<T> {
        level2(w)
    }

    fn level2<U>(w: Wrapper<U>) -> Wrapper<U> {
        level3(w)
    }

    fn level3<V>(w: Wrapper<V>) -> Wrapper<V> {
        w
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u8) -> pub (u8,) {
        level1$f1({
            let value$l1 = x$l0;
            (value$l1)
        })
    }
    fn level1$f1(w$l2: (u8,)) -> (u8,) {
        level2$f2(w$l2)
    }
    fn level2$f2(w$l3: (u8,)) -> (u8,) {
        level3$f3(w$l3)
    }
    fn level3$f3(w$l4: (u8,)) -> (u8,) {
        w$l4
    }
    ");
}

#[test]
fn nested_generic_structs() {
    let src = r#"
    pub struct Outer<T> {
        inner: Inner<T>
    }

    pub struct Inner<U> {
        value: U
    }

    pub fn main() -> pub Outer<u32> {
        level1(Outer { inner: Inner { value: 10 } })
    }

    fn level1<A>(o: Outer<A>) -> Outer<A> {
        level2(o)
    }

    fn level2<B>(o: Outer<B>) -> Outer<B> {
        level3(o)
    }

    fn level3<C>(o: Outer<C>) -> Outer<C> {
        o
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub ((u32,),) {
        level1$f1({
            let inner$l0 = {
                let value$l1 = 10;
                (value$l1)
            };
            (inner$l0)
        })
    }
    fn level1$f1(o$l2: ((u32,),)) -> ((u32,),) {
        level2$f2(o$l2)
    }
    fn level2$f2(o$l3: ((u32,),)) -> ((u32,),) {
        level3$f3(o$l3)
    }
    fn level3$f3(o$l4: ((u32,),)) -> ((u32,),) {
        o$l4
    }
    ");
}

#[test]
fn mixed_constrained_unconstrained() {
    let src = r#"
    pub fn main(x: u8) -> pub u8 {
        level1(x)
    }

    fn level1<T>(x: T) -> T {
        // Safety: For testing type propagation in monomorphization
        unsafe {
            level2(x)
        }
    }

    unconstrained fn level2<U>(x: U) -> U {
        level3(x)
    }

    fn level3<V>(x: V) -> V {
        x
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u8) -> pub u8 {
        level1$f1(x$l0)
    }
    fn level1$f1(x$l1: u8) -> u8 {
        {
            level2$f2(x$l1)
        }
    }
    unconstrained fn level2$f2(x$l2: u8) -> u8 {
        level3$f3(x$l2)
    }
    unconstrained fn level3$f3(x$l3: u8) -> u8 {
        x$l3
    }
    ");
}

#[test]
fn static_trait_method_call_with_multiple_generics() {
    // Test that static trait method calls correctly bind trait generics to impl generics.
    // The trait has two generic parameters (T, U) that must be bound to (u8, u32).
    let src = r#"
    trait MyTrait<T, U> {
        fn foo(input: T) -> U;
    }

    struct Foo<A, B>;

    impl MyTrait<u8, u32> for Foo<u8, u32> {
        fn foo(input: u8) -> u32 {
            input as u32
        }
    }

    pub fn main(x: u8) -> pub u32 {
        Foo::<u8, u32>::foo(x)
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u8) -> pub u32 {
        foo$f1(x$l0)
    }
    fn foo$f1(input$l1: u8) -> u32 {
        (input$l1 as u32)
    }
    ");
}

#[test]
fn generic_struct_implementing_generic_trait() {
    // Make sure trait generics Input=X=u8 and Output=Y=u32 bind correctly.
    let src = r#"
    trait MyTrait<Input, Output> {
        fn foo(input: Input) -> Output;
    }

    struct Foo<A, B>;

    impl MyTrait<u8, u32> for Foo<u8, u32> {
        fn foo(input: u8) -> u32 {
            input as u32
        }
    }

    pub fn main(x: u8) -> pub u32 {
        Foo::<u8, u32>::foo(x)
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u8) -> pub u32 {
        foo$f1(x$l0)
    }
    fn foo$f1(input$l1: u8) -> u32 {
        (input$l1 as u32)
    }
    ");
}

#[test]
fn multiple_trait_impls_with_different_instantiations() {
    // Implement the same trait twice with different type parameters.
    let src = r#"
    trait MyTrait<T, U> {
        fn foo(left: T, right: T) -> U;
    }

    struct Foo<A, B>;

    impl MyTrait<u8, u8> for Foo<u8, u8> {
        fn foo(left: u8, right: u8) -> u8 {
            left + right
        }
    }

    impl MyTrait<u32, u64> for Foo<u32, u64> {
        fn foo(left: u32, right: u32) -> u64 {
            (left as u64) * (right as u64)
        }
    }

    pub fn main(x: u8, y: u32) -> pub u8 {
        let r1: u8 = Foo::<u8, u8>::foo(x, x);
        let _r2: u64 = Foo::<u32, u64>::foo(y, y);
        r1
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u8, y$l1: u32) -> pub u8 {
        let r1$l2 = foo$f1(x$l0, x$l0);
        let _r2$l3 = foo$f2(y$l1, y$l1);
        r1$l2
    }
    fn foo$f1(left$l4: u8, right$l5: u8) -> u8 {
        (left$l4 + right$l5)
    }
    fn foo$f2(left$l6: u32, right$l7: u32) -> u64 {
        ((left$l6 as u64) * (right$l7 as u64))
    }
    ");
}

#[test]
fn impl_generic_in_body_only_distinct_monomorphizations() {
    // When an impl-level generic is referenced only in the method body (not
    // in the signature, not in the method turbofish), the monomorphization
    // cache must produce a distinct specialization per impl instantiation
    // rather than aliasing all callsites to the first-queued body.
    let src = r#"
    trait Guard<let N: u32> {
        fn check(x: Field);
    }

    struct S {}

    impl<let N: u32> Guard<N> for S {
        fn check(x: Field) {
            for _ in 0..N {
                assert(x == 0);
            }
        }
    }

    pub fn main(x: Field) {
        <S as Guard<0>>::check(x);
        <S as Guard<2>>::check(x);
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @"
    fn main$f0(x$l0: Field) -> () {
        check$f1(x$l0);;
        check$f2(x$l0);
    }
    fn check$f1(x$l1: Field) -> () {
        for _$l2 in 0 .. 0 {
            assert((x$l1 == 0));
        }
    }
    fn check$f2(x$l3: Field) -> () {
        for _$l4 in 0 .. 2 {
            assert((x$l3 == 0));
        }
    }
    ");
}

#[test]
#[should_panic(expected = "Type recursion limit reached - types are too large")]
fn extreme_type_alias_chain_stack_overflow() {
    // Generate a chain of 2,000 type aliases programmatically
    // This exercises follow_bindings_shallow which handles alias chains.
    // ```
    // type Alias2000 = u8;
    // type Alias1999 = Alias2000;
    // type Alias1998 = Alias1999;
    // ...
    // type Alias1 = Alias2;
    // ```
    const DEPTH: usize = 2000;
    let mut aliases = String::new();

    // Start with the base type
    aliases.push_str(&format!("    type Alias{DEPTH} = u8;\n"));

    // Chain aliases from top to bottom
    for i in (1..DEPTH).rev() {
        aliases.push_str(&format!("    type Alias{} = Alias{};\n", i, i + 1));
    }

    // Insert the following alias chain:
    let src = format!(
        r#"
        {aliases}

        pub fn main(x: Alias1) -> pub u8 {{
            x
        }}
    "#
    );

    let _ = get_monomorphized(&src);
}

#[test]
#[should_panic(expected = "Type recursion limit reached - types are too large")]
fn deeply_nested_tuple_type_stack_overflow() {
    // Generate deeply nested tuple types by wrapping values repeatedly.
    // This exercises follow_bindings which handles nested type structures.
    // Each wrap adds one level: Field -> (Field,) -> ((Field,),) -> ...
    use crate::TYPE_RECURSION_LIMIT;
    const DEPTH: usize = TYPE_RECURSION_LIMIT as usize + 10;

    let mut body = String::from("let v0: Field = 1;\n");
    for i in 1..=DEPTH {
        body.push_str(&format!("    let v{i} = (v{},);\n", i - 1));
    }

    let src = format!(
        r#"
fn main() {{
    {body}
}}
"#
    );

    let _ = get_monomorphized(&src);
}

#[test]
fn tuple_pattern_becomes_separate_params() {
    let src = r#"
    fn main() -> pub u32 {
        let ab = (1, 2);
        let cd = (3, 4);
        foo(ab, cd)
    }

    fn foo((a, b): (u32, u32), cd: (u32, u32)) -> u32 {
        a + b + cd.0 + cd.1
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        let ab$l0 = (1, 2);
        let cd$l1 = (3, 4);
        foo$f1(ab$l0, cd$l1)
    }
    fn foo$f1(a$l2: u32, b$l3: u32, cd$l4: (u32, u32)) -> u32 {
        (((a$l2 + b$l3) + cd$l4.0) + cd$l4.1)
    }
    ");
}

#[test]
fn return_impl_trait_becomes_underlying_type() {
    let src = r#"
    trait Foo {}
    struct Bar { x: u32, y: Field }
    impl Foo for Bar {}

    fn foo_bar() -> impl Foo {
        Bar { x: 0, y: 0 }
    }

    fn main() {
        let _fb = foo_bar();
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _fb$l0 = foo_bar$f1()
    }
    fn foo_bar$f1() -> (u32, Field) {
        {
            let x$l1 = 0;
            let y$l2 = 0;
            (x$l1, y$l2)
        }
    }
    ");
}

#[test]
fn unused_generic_in_enum_inferred() {
    let src = r#"
    enum Foo<T> {
        A(T),
        B
    }
    fn main() {
        let _foo: Foo<u32> = Foo::B;
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    global B$g0: (Field, (u32,), ()) = (1, (0), ());
    fn main$f0() -> () {
        let _foo$l0 = B$g0
    }
    ");
}

#[test]
fn unused_str_const_generic_in_enum_inferred() {
    let src = r#"
    enum Foo<let N: u32> {
        A(str<N>),
        B
    }

    fn main() {
        let _f: Foo<3> = Foo::B;
    }
    "#;

    // The enum is represented as (<index>, <variant-1-fields>, <variant-2-fields>)
    // Note that a default character is `\0`, so even though it's `"\0\0\0"` it's printed as `""`.
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @"
global B$g0: (Field, (str<3>,), ()) = (1, (\"\0\0\0\"), ());
fn main$f0() -> () {
    let _f$l0 = B$g0
}
");
}

#[test]
fn generic_enum_singleton_becomes_global_per_type() {
    let src = r#"
    enum Foo<T> {
        A(T),
        B
    }
    fn main() {
        let _: Foo<u32> = Foo::B;
        let _: Foo<bool> = Foo::B;
        // Repeat to make sure we only monomorphize them once.
        let _: Foo<u32> = Foo::B;
        let _: Foo<bool> = Foo::B;
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    global B$g0: (Field, (u32,), ()) = (1, (0), ());
    global B$g1: (Field, (bool,), ()) = (1, (false), ());
    fn main$f0() -> () {
        let _$l0 = B$g0;
        let _$l1 = B$g1;
        let _$l2 = B$g0;
        let _$l3 = B$g1
    }
    ");
}

#[test]
fn repeated_array() {
    let src = r#"
    fn main() {
        let _a = [1 + 2; 3];
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _a$l0 = [(1 + 2); 3]
    }
    ");
}

#[test]
fn repeated_array_zero() {
    let src = r#"
    fn main() {
        let _a = @[foo(); 0];
    }
    fn foo() -> Field {
        1 + 2
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _a$l0 = @[foo$f1(); 0]
    }
    fn foo$f1() -> Field {
        (1 + 2)
    }
    ");
}

#[test]
fn trait_method() {
    let src = r#"
    struct Foo {
        a: u32,
    }

    trait Bar {
        fn bar(self, other: Self) -> bool;
    }

    impl Bar for Foo {
        fn bar(self, other: Self) -> bool {
            self.a == other.a
        }
    }

    fn main() -> pub bool {
        let f1 = Foo { a: 1 };
        let f2 = Foo { a: 2 };
        f1.bar(f2)
    }
    "#;

    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub bool {
        let f1$l1 = {
            let a$l0 = 1;
            (a$l0)
        };
        let f2$l3 = {
            let a$l2 = 2;
            (a$l2)
        };
        bar$f1(f1$l1, f2$l3)
    }
    fn bar$f1(self$l4: (u32,), other$l5: (u32,)) -> bool {
        (self$l4.0 == other$l5.0)
    }
    ");
}

#[test]
fn infix_trait_method() {
    let src = r#"
    struct Foo {
        a: u32,
    }

    impl Eq for Foo {
        fn eq(self, other: Self) -> bool {
            self.a == other.a
        }
    }

    fn main() -> pub bool {
        let f1 = Foo { a: 1 };
        let f2 = Foo { a: 2 };
        f1 == f2
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::EQ]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub bool {
        let f1$l1 = {
            let a$l0 = 1;
            (a$l0)
        };
        let f2$l3 = {
            let a$l2 = 2;
            (a$l2)
        };
        eq$f1(f1$l1, f2$l3)
    }
    fn eq$f1(self$l4: (u32,), other$l5: (u32,)) -> bool {
        (self$l4.0 == other$l5.0)
    }
    ");
}

#[test]
fn prefix_trait_method() {
    let src = r#"
    struct Foo {
        a: i32,
    }

    impl Neg for Foo {
        fn neg(self) -> Self {
            Self { a: -self.a }
        }
    }

    fn main() {
        let f1 = Foo { a: 1 };
        let _f2 = -f1;
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::NEG]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let f1$l1 = {
            let a$l0 = 1;
            (a$l0)
        };
        let _f2$l2 = neg$f1(f1$l1)
    }
    fn neg$f1(self$l3: (i32,)) -> (i32,) {
        {
            let a$l4 = (-self$l3.0);
            (a$l4)
        }
    }
    ");
}

#[test]

fn fail_to_call_enum_member_without_panic() {
    // The 'Unexpected Type::Error found during monomorphization' error doesn't occur
    // when running this code as a real source file because in actual Noir code we don't
    // run the monomorphizer if there were previous errors. Here we do want to do that to
    // ensure this panic does not re-emerge.
    let src = "
        enum Foo {
            A
        }

        fn main() {
            foo(Foo::A);
            let foo: Foo = Foo::A;
            foo(foo);
            ^^^^^^^^ Expected a function, but found a(n) Foo
            ^^^^^^^^ Unexpected Type::Error found during monomorphization
        }

        fn foo(f: Foo) {
            let _ = f;
        }
    ";
    let features = vec![UnstableFeature::Enums];
    check_monomorphization_error_using_features(src, &features, true);
}

#[test]
fn lambda_pairs() {
    let src = r#"
    fn main() {
        constrained_context();
        // safety: test
        unsafe { unconstrained_context(); }
    }

    fn foo() {}
    unconstrained fn bar() {}

    fn baz(f: fn () -> ()) {
        f();
    }
    fn qux(f: unconstrained fn () -> ()) {
        // safety: test
        unsafe { f(); }
    }
    unconstrained fn quy(f: fn () -> ()) {
        f();
    }
    unconstrained fn quz(f: unconstrained fn () -> ()) {
        f();
    }

    fn constrained_context() {
        let f = foo; // should be (constrained, unconstrained), because we could call the constrained, or pass on the unconstrained
        let b = bar; // should be (unconstrained, unconstrained), because we only have unconstrained
        f();
        // safety: test
        unsafe {
            b();
        }
        baz(f);
        // baz(b);   // cannot pass unconstrained where constrained is expected
        qux(f);
        qux(b);
        // safety: test
        unsafe {
            quy(f);
            quy(b);
            quz(f);
            quz(b);
        }
    }

    unconstrained fn unconstrained_context() {
        let f = foo; // should be (unconstrained, unconstrained), because we can only call unconstrained
        let b = bar; // should be (unconstrained, unconstrained), because we only have unconstrained
        f();
        b();
        baz(f);
        // baz(b);   // cannot pass unconstrained where constrained is expected
        qux(f);
        qux(b);
        quy(f);
        quy(b);
        quz(f);
        quz(b);
    }
    "#;

    let program = get_monomorphized(src).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        constrained_context$f1();;
        {
            unconstrained_context$f2();
        }
    }
    fn constrained_context$f1() -> () {
        let f$l0 = (foo$f3, foo$f4);
        let b$l1 = (bar$f5, bar$f5);
        f$l0.0();;
        {
            b$l1.0();
        };
        baz$f6(f$l0);;
        qux$f7(f$l0);;
        qux$f7(b$l1);;
        {
            quy$f8(f$l0);;
            quy$f8(b$l1);;
            quz$f9(f$l0);;
            quz$f9(b$l1);
        }
    }
    unconstrained fn unconstrained_context$f2() -> () {
        let f$l2 = (foo$f4, foo$f4);
        let b$l3 = (bar$f5, bar$f5);
        f$l2.1();;
        b$l3.1();;
        baz$f10(f$l2);;
        qux$f11(f$l2);;
        qux$f11(b$l3);;
        quy$f8(f$l2);;
        quy$f8(b$l3);;
        quz$f9(f$l2);;
        quz$f9(b$l3);
    }
    fn foo$f3() -> () {
    }
    unconstrained fn foo$f4() -> () {
    }
    unconstrained fn bar$f5() -> () {
    }
    fn baz$f6(f$l4: (fn() -> (), unconstrained fn() -> ())) -> () {
        f$l4.0();
    }
    fn qux$f7(f$l5: (fn() -> (), unconstrained fn() -> ())) -> () {
        {
            f$l5.0();
        }
    }
    unconstrained fn quy$f8(f$l6: (fn() -> (), unconstrained fn() -> ())) -> () {
        f$l6.1();
    }
    unconstrained fn quz$f9(f$l7: (fn() -> (), unconstrained fn() -> ())) -> () {
        f$l7.1();
    }
    unconstrained fn baz$f10(f$l8: (fn() -> (), unconstrained fn() -> ())) -> () {
        f$l8.1();
    }
    unconstrained fn qux$f11(f$l9: (fn() -> (), unconstrained fn() -> ())) -> () {
        {
            f$l9.1();
        }
    }
    ");
}

#[test]
fn global_lambda_becomes_local() {
    let src = r#"
    global FOO: u32 = 1;
    global BAR: fn(u32) -> u32 = bar;
    global BAZ: u32 = BAR(2);

    fn main(x: u32) -> pub u32 {
        let f = BAR;
        f(x) + BAZ
    }

    fn bar(x: u32) -> u32 { x + FOO }
    "#;

    let program = get_monomorphized(src).unwrap();

    insta::assert_snapshot!(program, @r"
    global BAZ$g0: u32 = 3;
    global FOO$g1: u32 = 1;
    fn main$f0(x$l0: u32) -> pub u32 {
        let f$l1 = (bar$f1, bar$f2);
        (f$l1.0(x$l0) + BAZ$g0)
    }
    fn bar$f1(x$l2: u32) -> u32 {
        (x$l2 + FOO$g1)
    }
    unconstrained fn bar$f2(x$l3: u32) -> u32 {
        (x$l3 + FOO$g1)
    }
    ");
}

#[test]
fn match_missing_case_becomes_constrain() {
    let src = r#"
    enum Foo {
        A(u32),
        B
    }

    fn main() {
        let _ = foo(Foo::A(0));
    }

    fn foo(f: Foo) -> bool {
        match f {
            Foo::A(0) => true,
        }
    }
    "#;

    let program = get_monomorphized_with_options(
        src,
        GetProgramOptions {
            // Normally a missing case causes an elaboration failure,
            // which prevents monomorphization, but here we want to exercise
            // the code that would handle this, although it should never have to.
            allow_elaborator_errors: true,
            ..Default::default()
        },
    )
    .unwrap();

    insta::assert_snapshot!(program, @r#"
    fn main$f0() -> () {
        let _$l0 = foo$f1(A$f2(0))
    }
    fn foo$f1(f$l1: (Field, (u32,), ())) -> bool {
        {
            let internal variable$l2 = f$l1;
            match $2 {
                A($3) => match $3 {
                    0 => true,
                    _ => assert(false, "match failure"),
                },
                B => assert(false, "match failure"),
            }
        }
    }
    fn A$f2($0$l4: u32) -> (Field, (u32,), ()) {
        (0, ($0$l4), ())
    }
    "#);
}

#[test]
fn match_tuple_becomes_multiple_matches() {
    let src = r#"
    fn main(xy: (u32, u32)) -> pub bool {
        match xy {
            (0, _) => true,
            (_, 0) => true,
            _ => false,
        }
    }
    "#;

    let program = get_monomorphized(src).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0(xy$l0: (u32, u32)) -> pub bool {
        {
            let internal variable$l1 = xy$l0;
            match $1 {
                ($2, $3) => match $2 {
                    0 => {
                        let _$l4 = internal_match_variable_1$l3;
                        true
                    },
                    _ => match $3 {
                        0 => {
                            let _$l5 = internal_match_variable_0$l2;
                            true
                        },
                        _ => {
                            let _$l6 = internal variable$l1;
                            false
                        },
                    },
                },
            }
        }
    }
    ");
}

// Placeholder: code exists in the monomorphizer to handle `HirExpression::Guard`,
// but it looks like a guard is never constructed at the moment.
// When it is implemented, we should complete this test.
#[test]
#[should_panic(expected = "ParseError")]
fn match_guard_becomes_if_then_else() {
    let src = r#"
    fn main(xy: (u32, u32)) -> pub u32 {
        match xy {
            (x, y) if x == 0 => y,
            (x, _) => x,
        }
    }
    "#;

    let program = get_monomorphized(src).unwrap();

    insta::assert_snapshot!(program, @r"???");
}

#[test]
fn direct_unconstrained_closure_call_rejects_captured_mutable_ref() {
    // A local closure that captures a `&mut` from constrained code, coerced to
    // `unconstrained fn[Env](..)` and called directly under `unsafe`, must be rejected.
    // The captured reference lives in the closure's environment, which monomorphization
    // inserts as a synthetic first argument after the boundary check, so the environment
    // type must be validated explicitly.
    let src = r#"
    fn main() {
        let mut x = 0;
        let xr = &mut x;
        let f: unconstrained fn[(&mut u32,)](u32) -> () = |y| {
            *xr = y;
        };
        // safety: test
        unsafe { f(7); }
                 ^ Cannot pass mutable reference `(&mut u32,)` from a constrained runtime to an unconstrained runtime
        assert(x == 0);
    }
    "#;
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn direct_unconstrained_closure_call_rejects_captured_immutable_ref() {
    // Even a captured immutable reference is rejected: the closure environment is a
    // container (a tuple), and only a direct immutable reference `&T` is supported across
    // the boundary, not one embedded in a container.
    let src = r#"
    fn main() {
        let x: u32 = 5;
        let xr = &x;
        let f: unconstrained fn[(&u32,)](u32) -> u32 = |y| {
            *xr + y
        };
        // safety: test
        let _z = unsafe { f(7) };
                          ^ Cannot pass `(&u32,)` across the constrained/unconstrained boundary: only a direct immutable reference `&T` to a reference-free type is supported
    }
    "#;
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn direct_unconstrained_call_rejects_closure_with_mutable_ref() {
    let src = r#"
    fn main()  {
        let mut x = 0;
        let f = foo(&mut x);
        f(1_u32);
        // safety: test
        unsafe { bar(f, 2_u32) }
                     ^ Cannot pass mutable reference `fn[(&mut u32,)](u32) -> ()` from a constrained runtime to an unconstrained runtime
    }

    fn foo(x: &mut u32) -> fn[(&mut u32,)](u32) -> () {
        |y| { *x = y; }
    }

    unconstrained fn bar<Env>(f: fn[Env](u32) -> (), x: u32) {
        f(x);
    }
    "#;
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn indirect_unconstrained_call_rejects_closure_with_mutable_ref() {
    // When an unconstrained function is called indirectly through a local binding,
    // the boundary check should still detect the reference crossing.
    let src = r#"
    fn main()  {
        let mut x = 0;
        let f = foo(&mut x);
        let b = bar;
        // safety: test
        unsafe { b(f, 2_u32) }
                   ^ Cannot pass mutable reference `fn[(&mut u32,)](u32) -> ()` from a constrained runtime to an unconstrained runtime
    }

    fn foo(x: &mut u32) -> fn[(&mut u32,)](u32) -> () {
        |y| { *x = y; }
    }

    unconstrained fn bar<Env>(f: fn[Env](u32) -> (), x: u32) {
        f(x);
    }
    "#;
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn pass_ref_from_constrained_to_unconstrained_via_arg() {
    let src = r#"
    fn main()  {
        // safety: test
        unsafe { foo(&mut 0); }
                     ^^^^^^ Cannot pass a mutable reference from a constrained runtime to an unconstrained runtime
                     ^^^^^^ Cannot pass mutable reference `&mut u32` from a constrained runtime to an unconstrained runtime
    }

    unconstrained fn foo(_x: &mut u32) {}
    "#;
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn pass_ref_from_unconstrained_to_unconstrained_via_return() {
    let src = r#"
    fn main()  {
        // safety: test
        unsafe {
            let _x = foo();
                     ^^^^^ Cannot pass a reference from an unconstrained runtime to an constrained runtime
                     ^^^^^ Reference `&mut u32` cannot be returned from an unconstrained runtime to a constrained runtime
        }
    }

    unconstrained fn foo() -> &mut u32 {
        &mut 0
    }
    "#;
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn return_enum_from_unconstrained_to_constrained() {
    // The elaborator rejects this first (see tests/enums.rs); this asserts the
    // monomorphization defense-in-depth check also rejects an enum return, so the gap
    // cannot reappear through a boundary-crossing call the elaborator did not lint.
    let src = r#"
    enum E {
        A,
        B,
    }

    fn main() {
        // safety: test
        unsafe {
            let _e = choose();
                     ^^^^^^^^ Enums cannot be returned from an unconstrained runtime to a constrained runtime
                     ^^^^^^^^ Enum `E` cannot be returned from an unconstrained runtime to a constrained runtime
        }
    }

    unconstrained fn choose() -> E {
        E::A
    }
    "#;
    check_monomorphization_error_using_features(src, &[UnstableFeature::Enums], true);
}

#[test]
fn evaluates_builtin_zeroed() {
    let src = r#"
    fn main() {
        let _a: [(u32, str<3>); 2] = zeroed();
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::ZEROED]).unwrap();

    // Note that the zeroed value of a `str<3>` is `"\0\0\0"`, which prints as "".
    insta::assert_snapshot!(program, @"
    fn main$f0() -> () {
        let _a$l0 = [(0, \"\0\0\0\"); 2]
    }
    ");
}

#[test]
fn evaluates_builtin_zeroed_function() {
    let src = r#"
    fn main() {
        let _f: fn (u32, str<3>) -> [Field; 2] = zeroed();
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::ZEROED]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _f$l4 = (zeroed_lambda$f1, zeroed_lambda$f2)
    }
    fn zeroed_lambda$f1(_$l0: u32, _$l1: str<3>) -> [Field; 2] {
        [0; 2]
    }
    unconstrained fn zeroed_lambda$f2(_$l2: u32, _$l3: str<3>) -> [Field; 2] {
        [0; 2]
    }
    ");
}

#[test]
fn evaluates_builtin_zeroed_closure_type() {
    let src = r#"
    fn main(x: u32) {
        let f: fn[(Field,)](u32) -> [Field; 2] = zeroed();
        let _ = f(x);
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::ZEROED]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u32) -> () {
        let f$l5 = (((0), zeroed_lambda$f1), ((0), zeroed_lambda$f2));
        let _$l7 = {
            let tmp$l6 = f$l5.0;
            tmp$l6.1(tmp$l6.0, x$l0)
        }
    }
    fn zeroed_lambda$f1(mut env$l1: (Field,), _$l2: u32) -> [Field; 2] {
        [0; 2]
    }
    unconstrained fn zeroed_lambda$f2(mut env$l3: (Field,), _$l4: u32) -> [Field; 2] {
        [0; 2]
    }
    ");
}

#[test]
fn evaluates_builtin_checked_transmute() {
    let src = r#"
    fn main() {
        let _a = foo([1, 2, 3]);
    }

    fn foo<let N: u32>(a: [u32; N]) -> [u32; 3] {
        checked_transmute(a)
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::CHECKED_TRANSMUTE]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _a$l0 = foo$f1([1, 2, 3])
    }
    fn foo$f1(a$l1: [u32; 3]) -> [u32; 3] {
        a$l1
    }
    ");
}

#[test]
fn wraps_aliased_builtin_functions() {
    let src = r#"
    fn main() {
        let f = modulus_num_bits;
        let g = poseidon2_config_state_size;
        let _ = f();
    }
    "#;

    let program =
        get_monomorphized_with_stdlib(src, &[stdlib_src::MODULUS, stdlib_src::POSEIDON2]).unwrap();

    // We are using `modulus_num_bits` as a function value.
    // The monomorphizer creates a function that returns a comptime value,
    // because there is no such builtin to be called from SSA.
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let f$l0 = (modulus_num_bits$f1, modulus_num_bits$f2);
        let g$l1 = (poseidon2_config_state_size$f3, poseidon2_config_state_size$f4);
        let _$l2 = f$l0.0()
    }
    #[inline_always]
    fn modulus_num_bits$f1() -> u64 {
        254
    }
    #[inline_always]
    unconstrained fn modulus_num_bits$f2() -> u64 {
        254
    }
    #[inline_always]
    fn poseidon2_config_state_size$f3() -> u32 {
        4
    }
    #[inline_always]
    unconstrained fn poseidon2_config_state_size$f4() -> u32 {
        4
    }
    ");
}

#[test]
fn evaluates_builtin_modulus_functions() {
    let src = r#"
    fn main() {
        let _ = modulus_num_bits();
        let _ = modulus_le_bits();
        let _ = modulus_be_bits();
        let _ = modulus_le_bytes();
        let _ = modulus_be_bytes();
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::MODULUS]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _$l0 = 254;
        let _$l1 = @[true, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, true, true, true, true, true, true, false, false, true, false, false, true, true, false, true, false, true, true, true, true, true, false, false, false, false, true, true, true, true, true, false, false, false, false, true, false, true, false, false, false, true, false, false, true, false, false, false, false, true, true, true, false, true, false, false, true, true, true, false, true, true, false, false, true, true, true, true, false, false, false, false, true, false, false, true, false, false, false, false, true, false, true, true, true, true, true, false, false, true, true, false, false, false, false, false, true, false, true, false, false, true, false, true, true, true, false, true, false, false, false, false, true, true, false, true, false, true, false, false, false, false, false, false, true, true, false, false, false, false, false, false, true, false, true, true, false, true, true, false, true, true, false, true, false, false, false, true, false, false, false, false, false, true, false, true, false, false, false, false, true, true, true, false, true, true, false, false, true, false, true, false, false, false, false, false, false, false, true, false, true, true, false, false, false, true, true, false, false, true, false, false, false, false, true, true, true, false, true, false, false, true, true, true, false, false, true, true, true, false, false, true, false, false, false, true, false, false, true, true, false, false, false, false, false, true, true];
        let _$l2 = @[true, true, false, false, false, false, false, true, true, false, false, true, false, false, false, true, false, false, true, true, true, false, false, true, true, true, false, false, true, false, true, true, true, false, false, false, false, true, false, false, true, true, false, false, false, true, true, false, true, false, false, false, false, false, false, false, true, false, true, false, false, true, true, false, true, true, true, false, false, false, false, true, false, true, false, false, false, false, false, true, false, false, false, true, false, true, true, false, true, true, false, true, true, false, true, false, false, false, false, false, false, true, true, false, false, false, false, false, false, true, false, true, false, true, true, false, false, false, false, true, false, true, true, true, false, true, false, false, true, false, true, false, false, false, false, false, true, true, false, false, true, true, true, true, true, false, true, false, false, false, false, true, false, false, true, false, false, false, false, true, true, true, true, false, false, true, true, false, true, true, true, false, false, true, false, true, true, true, false, false, false, false, true, false, false, true, false, false, false, true, false, true, false, false, false, false, true, true, true, true, true, false, false, false, false, true, true, true, true, true, false, true, false, true, true, false, false, true, false, false, true, true, true, true, true, true, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, true];
        let _$l3 = @[1, 0, 0, 240, 147, 245, 225, 67, 145, 112, 185, 121, 72, 232, 51, 40, 93, 88, 129, 129, 182, 69, 80, 184, 41, 160, 49, 225, 114, 78, 100, 48];
        let _$l4 = @[48, 100, 78, 114, 225, 49, 160, 41, 184, 80, 69, 182, 129, 129, 88, 93, 40, 51, 232, 72, 121, 185, 112, 145, 67, 225, 245, 147, 240, 0, 0, 1]
    }
    ");
}

#[test]
fn evaluates_foreign_poseidon2_config_function() {
    let src = r#"
    fn main() {
        let _ = poseidon2_config_state_size();
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::POSEIDON2]).unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _$l0 = 4
    }
    ");
}

#[test]
fn does_not_evaluate_array_len() {
    let src = r#"
    fn main() -> pub u32 {
        let a = [1, 2, 3];
        a.len()
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::ARRAY_LEN]).unwrap();

    // The evaluation of array_len has been moved to the SSA in #1736
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        let a$l0 = [1, 2, 3];
        len$array_len(a$l0)
    }
    ");
}

#[test]
fn out_of_order_globals() {
    // FOO;BAZ;BAR was fine, but BAZ;FOO;BAR gave type error.
    let src = r#"
    global BAZ: u32 = BAR(2);
    global FOO: u32 = 1;
    global BAR: fn(u32) -> u32 = bar;

    fn main(x: u32) -> pub u32 {
        BAR(x) + BAZ + FOO
    }

    fn bar(x: u32) -> u32 { x + FOO }
    "#;

    let program = get_monomorphized(src).unwrap();

    insta::assert_snapshot!(program, @r"
    global BAZ$g0: u32 = 3;
    global FOO$g1: u32 = 1;
    fn main$f0(x$l0: u32) -> pub u32 {
        ((bar$f1(x$l0) + BAZ$g0) + FOO$g1)
    }
    fn bar$f1(x$l1: u32) -> u32 {
        (x$l1 + FOO$g1)
    }
    unconstrained fn bar$f2(x$l2: u32) -> u32 {
        (x$l2 + FOO$g1)
    }
    ");
}

#[test]
fn very_large_array() {
    let src = r#"
    fn main() {
        // 1.3 billion elements
        let _arr: [Field; 1294967295] = [0; 1294967295];
    }
    "#;
    assert!(get_monomorphized(src).is_ok());
}

#[test]
fn closure_capture_chain_oom() {
    let src = "
    fn main() {
        let x: Field = 1;
        let f0 = || x;
        let f1 = || f0();
        let f2 = || f1();
        let f3 = || f2();
        let f4 = || f3();
        let f5 = || f4();
        let f6 = || f5();
        let f7 = || f6();
        let f8 = || f7();
        let f9 = || f8();
        let f10 = || f9();
        let _ = f10();
    }
    ";
    let _ = get_monomorphized(src);
}

#[test]
fn deeply_nested_closures() {
    const DEPTH: usize = 20;

    // Build: let f0 = || { let f1 = || { ... let fN = || { 0 }; fN() }; ... f1() }; f0()
    // The closures do not have exponential growth and should be allowed.
    let mut opening = String::new();
    let mut closing = String::new();

    for i in 0..DEPTH {
        opening.push_str(&format!("let f{i} = || {{ "));
    }
    // Close in reverse order
    for i in (0..DEPTH).rev() {
        closing.push_str(&format!("}}; f{i}() "));
    }

    let src = format!(
        r#"
    fn main() {{
        {opening}0{closing};
    }}
    "#
    );
    assert!(get_monomorphized(&src).is_ok());
}

#[test]
fn unbounded_monomorphization_queue() {
    // Generate many unique monomorphic functions via different array sizes.
    // Each [Field; N] is a distinct type, creating foo<[Field; N]>.
    const NUM_MONOMORPHIC_FUNCTIONS: usize = 9000;

    let mut calls = String::new();
    for i in 1..=NUM_MONOMORPHIC_FUNCTIONS {
        calls.push_str(&format!("        let v{i} = foo([0; {i}]);\n"));
    }

    let src = format!(
        r#"
    fn foo<T>(x: T) -> T {{ x }}
    fn main() {{
{calls}    }}
    "#
    );

    assert!(get_monomorphized(&src).is_ok());
}

#[test]
fn exponential_type_complexity_should_fail() {
    // This test verifies that exponentially growing types are caught by the complexity limit.
    // Each wrap(x) doubles the type size: Field -> (Field, Field) -> ((Field, Field), (Field, Field))
    const DEPTH: usize = 20;

    let mut body = String::from("let v0 = 1;\n");
    for i in 1..=DEPTH {
        body.push_str(&format!("    let v{} = wrap(v{});\n", i, i - 1));
    }

    let src = format!(
        r#"
fn wrap<T>(x: T) -> (T, T) {{
    (x, x)
}}
fn main() {{
    {body}
}}
"#
    );

    let result = get_monomorphized(&src);
    match result {
        Ok(_) => panic!("Expected ComplexType error, but got Ok"),
        Err(MonomorphizationError::ComplexType { complexity, max_complexity, .. }) => {
            // Verify the error is correct
            assert!(
                complexity > max_complexity,
                "Complexity {complexity} should exceed max {max_complexity}",
            );
        }
        Err(e) => panic!("Expected ComplexType error, but got {e:?}"),
    }
}

#[test]
fn deref_of_ref_is_simplified() {
    let src = "
        unconstrained fn main() {
            let mut x: Field = 5;
            let y = *&mut x;
            assert(y == 5);
        }
    ";
    let program = get_monomorphized(src).unwrap();
    // `*&mut x` should be simplified to just `x` during elaboration
    insta::assert_snapshot!(program, @r"
    unconstrained fn main$f0() -> () {
        let mut x$l0 = 5;
        let y$l1 = x$l0;
        assert((y$l1 == 5));
    }
    ");
}

#[test]
fn deref_of_immutable_ref_is_simplified() {
    let src = "
        unconstrained fn main() {
            let x: Field = 5;
            let y = *&x;
            assert(y == 5);
        }
    ";
    let program = get_monomorphized(src).unwrap();
    // `*&x` should be simplified to just `x` during elaboration
    insta::assert_snapshot!(program, @r"
    unconstrained fn main$f0() -> () {
        let x$l0 = 5;
        let y$l1 = x$l0;
        assert((y$l1 == 5));
    }
    ");
}

#[test]
fn outer_immref_to_brillig_is_accepted() {
    let src = "
        fn main() {
            let x: Field = 5;
            // Safety:
            let y = unsafe { foo(&x) };
            assert(y == 5);
        }

        unconstrained fn foo(x: &Field) -> Field {
            *x
        }
    ";
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn inner_immref_to_brillig_is_rejected() {
    let src = "
        fn main() {
            let x: Field = 5;
            // Safety:
            let y = unsafe { foo(&&x) };
                                 ^^^ Cannot pass `&&Field` across the constrained/unconstrained boundary: only a direct immutable reference `&T` to a reference-free type is supported
            assert(y == 5);
        }

        unconstrained fn foo(x: &&Field) -> Field {
            **x
        }
    ";
    check_monomorphization_error_using_features(src, &[], true);
}

#[test]
fn outer_immref_from_brillig_is_rejected() {
    let src = "
        fn main() {
            // Safety:
            let y = unsafe { foo(5) };
                             ^^^^^^ Cannot pass a reference from an unconstrained runtime to an constrained runtime
                             ^^^^^^ Reference `&Field` cannot be returned from an unconstrained runtime to a constrained runtime
            assert(*y == 5);
        }

        unconstrained fn foo(x: Field) -> &Field {
            &x
        }
    ";
    check_monomorphization_error_using_features(src, &[], true);
}

const STATIC_ASSERT_STDLIB: &str = "
    #[builtin(static_assert)]
    pub fn static_assert<T>(predicate: bool, message: T) {}
";

#[test]
fn static_assert_used_as_value_in_let_is_rejected() {
    let src = r#"
    fn main() {
        let f = static_assert;
        f(true, "msg");
    }
    "#;
    let err = get_monomorphized_with_stdlib(src, &[STATIC_ASSERT_STDLIB]).unwrap_err();
    assert!(
        matches!(&err, MonomorphizationError::CannotUseFunctionAsValue { name, .. } if name == "static_assert"),
        "expected CannotUseFunctionAsValue for static_assert, got: {err:?}"
    );
}

#[test]
fn static_assert_passed_as_argument_is_rejected() {
    let src = r#"
    fn main() {
        call_it(static_assert);
    }

    fn call_it(f: fn(bool, str<3>) -> ()) {
        f(true, "msg");
    }
    "#;
    let err = get_monomorphized_with_stdlib(src, &[STATIC_ASSERT_STDLIB]).unwrap_err();
    assert!(
        matches!(&err, MonomorphizationError::CannotUseFunctionAsValue { name, .. } if name == "static_assert"),
        "expected CannotUseFunctionAsValue for static_assert, got: {err:?}"
    );
}

#[test]
fn static_assert_in_block_callee_is_rejected() {
    // The block expression evaluates to the static_assert function value, which is then called.
    // Even though the program "looks like" a direct call, the value form goes through monomorphization.
    let src = r#"
    fn main() {
        ({ static_assert })(true, "msg");
    }
    "#;
    let err = get_monomorphized_with_stdlib(src, &[STATIC_ASSERT_STDLIB]).unwrap_err();
    assert!(
        matches!(&err, MonomorphizationError::CannotUseFunctionAsValue { name, .. } if name == "static_assert"),
        "expected CannotUseFunctionAsValue for static_assert, got: {err:?}"
    );
}

#[test]
fn print_oracle_used_as_value_is_rejected() {
    let src = r#"
    fn main() {
        // Safety: test
        unsafe {
            let p = print_oracle;
            p(true, 1);
        }
    }
    "#;
    let err = get_monomorphized_with_stdlib(src, &[stdlib_src::PRINT]).unwrap_err();
    assert!(
        matches!(&err, MonomorphizationError::CannotUseFunctionAsValue { name, .. } if name == "print"),
        "expected CannotUseFunctionAsValue for print oracle, got: {err:?}"
    );
}

#[test]
fn static_assert_called_directly_still_works() {
    let src = r#"
    fn main() {
        static_assert(true, "msg");
    }
    "#;
    get_monomorphized_with_stdlib(src, &[STATIC_ASSERT_STDLIB])
        .expect("direct call to static_assert should still monomorphize");
}

const ZEROED_STDLIB: &str = "
    #[builtin(zeroed)]
    pub fn zeroed<T>() -> T {}
";

#[test]
fn zeroed_array_of_references_does_not_alias() {
    // Each slot of a zeroed `[&mut Field; N]` must get its own `allocate`. Wrapping a single
    // `&mut 0` sub-expression in a repeated array literal would make every slot share one
    // allocation, so a write through one slot would be visible through all the others.
    let src = r#"
    fn main() {
        let _arr: [&mut Field; 3] = zeroed();
    }
    "#;
    let program = get_monomorphized_with_stdlib(src, &[ZEROED_STDLIB]).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> () {
        let _arr$l0 = [(&mut 0), (&mut 0), (&mut 0)]
    }
    ");
}

#[test]
fn constrained_fn_value_nested_in_unconstrained_fn_target_keeps_mixed_pair() {
    // A `let` whose declared type is `unconstrained fn(..)` forces every function value in its
    // initializer to be built as an `(unconstrained, unconstrained)` pair, so that a constrained
    // caller dispatching through slot `.0` still runs Brillig. That is correct for the value that
    // occupies the slot -- here `dummy`.
    //
    // It must not extend to `g`, which is a separate binding with its own, constrained, `fn` type
    // and never flows into that slot. `g` must stay a mixed `(constrained, unconstrained)` pair so
    // that `g(x)` -- a call from constrained code with no `unsafe` -- selects the constrained
    // specialization of `compute` and its `x * x` becomes an ACIR constraint.
    let src = r#"
    fn compute(x: u32) -> u32 { x * x }
    unconstrained fn dummy(x: u32) -> u32 { x }

    fn main(x: u32) -> pub u32 {
        let mut r: u32 = 0;
        let _f: unconstrained fn(u32) -> u32 = {
            let g: fn(u32) -> u32 = compute;
            r = g(x);
            dummy
        };
        r
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    // `g$l2` is a mixed pair and slot `.0` -- the one `g$l2.0(x$l0)` selects from constrained
    // code -- is the constrained `compute$f1`, so `x * x` becomes an ACIR constraint. `dummy`,
    // which does occupy the `unconstrained fn` slot, is still forced to a
    // `(unconstrained, unconstrained)` pair.
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u32) -> pub u32 {
        let mut r$l1 = 0;
        let _f$l3 = {
            let g$l2 = (compute$f1, compute$f2);
            r$l1 = g$l2.0(x$l0);
            (dummy$f3, dummy$f3)
        };
        r$l1
    }
    fn compute$f1(x$l4: u32) -> u32 {
        (x$l4 * x$l4)
    }
    unconstrained fn compute$f2(x$l5: u32) -> u32 {
        (x$l5 * x$l5)
    }
    unconstrained fn dummy$f3(x$l6: u32) -> u32 {
        x$l6
    }
    ");
}

#[test]
fn lambda_in_if_condition_of_unconstrained_fn_target_is_not_forced() {
    // An `if` condition does not produce the value that lands in the enclosing `unconstrained fn`
    // slot -- only the branches do. A lambda built in the condition is therefore an ordinary
    // constrained function value, and `(|y| y * y)(x)` must be constrained.
    //
    // If it is forced, the comparison feeding the `if` becomes a free witness, so every assertion
    // inside a branch is predicated on a value the prover chooses and can be made vacuous.
    let src = r#"
    unconstrained fn dummy(y: u32) -> u32 { y }

    fn main(x: u32) -> pub u32 {
        let _f: unconstrained fn(u32) -> u32 =
            if (|y: u32| y * y)(x) == 9 { dummy } else { dummy };
        x
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    // The condition calls the constrained `lambda$f1` directly, with no `unsafe` wrapper, so
    // `y * y` is constrained. The branches, which do produce the value occupying the
    // `unconstrained fn` slot, are still forced to `(dummy$f3, dummy$f3)`.
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u32) -> pub u32 {
        let _f$l3 = if (lambda$f1(x$l0) == 9) {
            (dummy$f3, dummy$f3)
        } else {
            (dummy$f3, dummy$f3)
        };
        x$l0
    }
    fn lambda$f1(y$l1: u32) -> u32 {
        (y$l1 * y$l1)
    }
    unconstrained fn lambda$f2(y$l2: u32) -> u32 {
        (y$l2 * y$l2)
    }
    unconstrained fn dummy$f3(y$l4: u32) -> u32 {
        y$l4
    }
    ");
}

#[test]
fn constrained_fn_value_in_unconstrained_fn_target_control() {
    // Control for `constrained_fn_value_nested_in_unconstrained_fn_target_keeps_mixed_pair`:
    // the identical program with the `unconstrained fn` ascription removed. `g` is bound to a
    // mixed pair whose slot `.0` is the constrained `compute$f1`, so `x * x` is constrained.
    // This is the shape the forced case must also produce for its nested `g` binding.
    let src = r#"
    fn compute(x: u32) -> u32 { x * x }

    fn main(x: u32) -> pub u32 {
        let mut r: u32 = 0;
        let _f: u32 = {
            let g: fn(u32) -> u32 = compute;
            r = g(x);
            0
        };
        r
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u32) -> pub u32 {
        let mut r$l1 = 0;
        let _f$l3 = {
            let g$l2 = (compute$f1, compute$f2);
            r$l1 = g$l2.0(x$l0);
            0
        };
        r$l1
    }
    fn compute$f1(x$l4: u32) -> u32 {
        (x$l4 * x$l4)
    }
    unconstrained fn compute$f2(x$l5: u32) -> u32 {
        (x$l5 * x$l5)
    }
    ");
}

#[test]
fn errors_on_unknown_builtin_name() {
    // The name in a `#[builtin]`/`#[foreign]` attribute is free-form at parse time;
    // it is resolved to `shared::Builtin` when a call to it is monomorphized. A name
    // the compiler does not implement must produce a diagnostic here rather than
    // surviving to SSA generation and panicking there.
    let src = r#"
    #[builtin(not_a_real_builtin)]
    pub fn not_a_real_builtin() {}

    fn main() {
        not_a_real_builtin();
    }
    "#;
    let err = get_monomorphized_with_options(
        src,
        GetProgramOptions { root_and_stdlib: true, ..Default::default() },
    )
    .unwrap_err();
    assert!(
        matches!(&err, MonomorphizationError::UnknownBuiltin { name, .. } if name == "not_a_real_builtin"),
        "expected UnknownBuiltin, got: {err:?}"
    );
}

/// The monomorphization function cache is a `HashMap` keyed on `Type`, and `Type::eq` looks
/// through `Type::CheckedCast` — so `Type::hash` has to look through it too, or two keys the
/// cache considers equal land in different buckets and the same instantiation is monomorphized
/// twice.
///
/// `take` is reached at `N = 4` from a plain `[Field; 4]` and from `[Field; (M - 1) + 1]`, whose
/// length still carries the `CheckedCast` wrapper the elaborator builds for arithmetic generics
/// (`follow_bindings` preserves it, so normalizing the key does not strip it). One specialization
/// must serve both call sites.
#[test]
fn checked_cast_and_plain_array_lengths_share_one_specialization() {
    let src = r#"
    fn take<let N: u32>(x: [Field; N]) -> u32 { N }

    fn via_checked_cast<let M: u32>(x: [Field; (M - 1) + 1]) -> u32 { take(x) }

    pub fn main() -> pub u32 {
        let arr: [Field; 4] = [0; 4];
        via_checked_cast::<4>(arr) + take(arr)
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        let arr$l0 = [0; 4];
        (via_checked_cast$f1(arr$l0) + take$f2(arr$l0))
    }
    fn via_checked_cast$f1(x$l1: [Field; 4]) -> u32 {
        take$f2(x$l1)
    }
    fn take$f2(x$l2: [Field; 4]) -> u32 {
        4
    }
    ");
}

/// Control for `checked_cast_and_plain_array_lengths_share_one_specialization`: two call sites
/// whose lengths are *different* arithmetic expressions over `M` share one specialization,
/// because both `Type::eq` and `Type::hash` ignore a `CheckedCast`'s `from` side and compare its
/// `to`. A regression that splits the cache on `from` fails here and not in the mixed case.
#[test]
fn distinct_checked_cast_array_lengths_share_one_specialization() {
    let src = r#"
    fn take<let N: u32>(x: [Field; N]) -> u32 { N }

    fn minus_then_plus<let M: u32>(x: [Field; (M - 1) + 1]) -> u32 { take(x) }
    fn plus_then_minus<let M: u32>(x: [Field; (M + 2) - 2]) -> u32 { take(x) }

    pub fn main() -> pub u32 {
        let arr: [Field; 4] = [0; 4];
        minus_then_plus::<4>(arr) + plus_then_minus::<4>(arr)
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        let arr$l0 = [0; 4];
        (minus_then_plus$f1(arr$l0) + plus_then_minus$f2(arr$l0))
    }
    fn minus_then_plus$f1(x$l1: [Field; 4]) -> u32 {
        take$f3(x$l1)
    }
    fn plus_then_minus$f2(x$l2: [Field; 4]) -> u32 {
        take$f3(x$l2)
    }
    fn take$f3(x$l3: [Field; 4]) -> u32 {
        4
    }
    ");
}

/// The duplication is visible in the shipped artifact: `#[fold]` means "compile me as a
/// standalone ACIR circuit", so a `#[fold]` function monomorphized twice for one instantiation
/// becomes two entry-point circuits with two verification keys. One source `#[fold] fn heavy`
/// called at `N = 4` must survive as exactly one entry point.
#[test]
fn fold_function_reached_through_checked_cast_is_one_entry_point() {
    let src = r#"
    #[fold]
    fn heavy<let N: u32>(x: [Field; N]) -> Field { x[0] + N as Field }

    fn via_checked_cast<let M: u32>(x: [Field; (M - 1) + 1]) -> Field { heavy(x) }

    pub fn main(a: [Field; 4]) -> pub Field {
        heavy(a) + via_checked_cast::<4>(a)
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    let entry_points: Vec<_> =
        program.functions.iter().filter(|function| function.is_entry_point).collect();
    assert_eq!(
        entry_points.iter().filter(|function| function.name == "heavy").count(),
        1,
        "`#[fold] fn heavy` at one instantiation must be one ACIR circuit, got: {}",
        entry_points
            .iter()
            .map(|function| format!("{}${:?}", function.name, function.id))
            .collect::<Vec<_>>()
            .join(", ")
    );

    insta::assert_snapshot!(program, @r"
    fn main$f0(a$l0: [Field; 4]) -> pub Field {
        (heavy$f1(a$l0) + via_checked_cast$f2(a$l0))
    }
    #[fold]
    fn heavy$f1(x$l1: [Field; 4]) -> Field {
        (x$l1[0] + (4 as Field))
    }
    fn via_checked_cast$f2(x$l2: [Field; 4]) -> Field {
        heavy$f1(x$l2)
    }
    ");
}

#[test]
fn locals_reports_the_most_recently_monomorphized_function() {
    use crate::monomorphization::debug_types::DebugTypeTracker;
    use crate::test_utils::get_program;

    let src = r#"
    fn main(x: Field) {
        foo(x, x);
    }

    fn foo(a: Field, b: Field) {
        assert_eq(a, b);
    }
    "#;
    let (_, context, _) = get_program(src);
    let main = context.get_main_function(context.root_crate_id()).expect("program has a main");
    let mut monomorphizer =
        Monomorphizer::new(&context.def_interner, DebugTypeTracker::default(), None, false);

    monomorphizer.compile_main(main).unwrap();
    assert_eq!(monomorphizer.locals().len(), 1, "expected the locals of `main`: `x`");

    assert!(monomorphizer.process_next_job().unwrap(), "expected `foo` to be queued");
    assert_eq!(monomorphizer.locals().len(), 2, "expected the locals of `foo`: `a` and `b`");
}

#[test]
fn operator_on_generic_resolved_to_primitive_is_primitive() {
    // `a < b` and `-a` on a generic operand are elaborated as calls to `Ord::cmp` and `Neg::neg`.
    // When the operand resolves to a primitive type they are emitted as the primitive operators,
    // and a struct operand calls its impl.
    let src = r#"
    use cmp::{Ord, Ordering};

    impl Ord for u8 {
        fn cmp(self, other: u8) -> Ordering {
            if self < other {
                Ordering::less()
            } else if self > other {
                Ordering::greater()
            } else {
                Ordering::equal()
            }
        }
    }

    impl Neg for i8 {
        fn neg(self) -> i8 {
            -self
        }
    }

    struct Foo {
        a: u8,
    }

    impl Ord for Foo {
        fn cmp(self, other: Self) -> Ordering {
            self.a.cmp(other.a)
        }
    }

    fn lt<T: Ord>(a: T, b: T) -> bool {
        a < b
    }

    fn neg<T: Neg>(a: T) -> T {
        -a
    }

    fn main(x: u8, y: u8, z: i8) -> pub (bool, i8, bool) {
        (lt(x, y), neg(z), lt(Foo { a: x }, Foo { a: y }))
    }
    "#;

    let program =
        get_monomorphized_with_stdlib(src, &[stdlib_src::EQ, stdlib_src::ORD, stdlib_src::NEG])
            .unwrap();

    insta::assert_snapshot!(program, @r"
    fn main$f0(x$l0: u8, y$l1: u8, z$l2: i8) -> pub (bool, i8, bool) {
        (lt$f1(x$l0, y$l1), neg$f2(z$l2), lt$f3({
            let a$l3 = x$l0;
            (a$l3)
        }, {
            let a$l4 = y$l1;
            (a$l4)
        }))
    }
    fn lt$f1(a$l5: u8, b$l6: u8) -> bool {
        (a$l5 < b$l6)
    }
    fn neg$f2(a$l7: i8) -> i8 {
        (-a$l7)
    }
    fn lt$f3(a$l8: (u8,), b$l9: (u8,)) -> bool {
        (cmp$f4(a$l8, b$l9).0 == 0)
    }
    fn cmp$f4(self$l10: (u8,), other$l11: (u8,)) -> (Field,) {
        cmp$f5(self$l10.0, other$l11.0)
    }
    fn cmp$f5(self$l12: u8, other$l13: u8) -> (Field,) {
        if (self$l12 < other$l13) {
            less$f6()
        } else {
            if (self$l12 > other$l13) {
                greater$f7()
            } else {
                equal$f8()
            }
        }
    }
    fn less$f6() -> (Field,) {
        {
            let result$l14 = 0;
            (result$l14)
        }
    }
    fn greater$f7() -> (Field,) {
        {
            let result$l15 = 2;
            (result$l15)
        }
    }
    fn equal$f8() -> (Field,) {
        {
            let result$l16 = 1;
            (result$l16)
        }
    }
    ");
}

#[test]
fn coerce_struct_field_array_to_vector() {
    let src = r#"
    struct Pair {
        tag: u8,
        a: [u8; 2],
    }

    struct Outer {
        inner: Pair,
    }

    struct Holder {
        v: [u8],
    }

    fn take_vec(v: [u8]) -> u8 {
        v[0]
    }

    fn from_ref(p: &mut Pair) -> [u8] {
        let v: [u8] = p.a;
        v
    }

    fn main(x: u8) -> pub u8 {
        let mut p = Pair { tag: 9, a: [x, 1] };
        let outer = Outer { inner: p };
        let v: [u8] = p.a;
        let mut h = Holder { v: outer.inner.a };
        h.v = p.a;
        let via_arg = take_vec(p.a);
        let via_ref = from_ref(&mut p);
        v[0] + h.v[0] + via_arg + via_ref[0] + p.tag
    }
    "#;

    let program = get_monomorphized_with_stdlib(src, &[stdlib_src::AS_VECTOR]).unwrap();
    let rendered = program.to_string();
    assert_eq!(
        rendered.matches("as_vector$as_vector(").count(),
        5,
        "expected all 5 field coercions to emit as_vector in:\n{rendered}"
    );
    assert_eq!(
        rendered.matches(".1)").count(),
        5,
        "expected all 5 coerced Pair::a accesses to preserve field index .1 in:\n{rendered}"
    );
}

#[test]
fn coerce_overloaded_operator_array_to_vector() {
    let src = r#"
    impl Neg for [u8; 2] {
        fn neg(self) -> Self {
            [self[1], self[0]]
        }
    }

    fn negate_generic<T>(arr: [T; 2]) -> [T]
    where
        [T; 2]: Neg,
    {
        let v: [T] = -arr;
        v
    }

    fn main(x: u8) -> pub u8 {
        let arr = [x, 1];
        let v: [u8] = -arr;
        let w = negate_generic(arr);
        v[0] + w[0]
    }
    "#;

    let program =
        get_monomorphized_with_stdlib(src, &[stdlib_src::AS_VECTOR, stdlib_src::NEG]).unwrap();
    let rendered = program.to_string();
    assert_eq!(
        rendered.matches("as_vector$as_vector(neg$f").count(),
        2,
        "expected both concrete and generic coercions to wrap Neg::neg in:\n{rendered}"
    );
}

#[test]
fn coerce_overloaded_operator_string_to_ctstring() {
    let src = r#"
    impl Neg for str<3> {
        fn neg(self) -> Self {
            "cba"
        }
    }

    fn main() {
        comptime {
            let s: str<3> = "abc";
            let c: CtString = -s;
            let expected: CtString = "cba";
            assert(c == expected);
        }
    }
    "#;

    get_monomorphized_with_stdlib(src, &[stdlib_src::EQ, stdlib_src::NEG, stdlib_src::AS_CTSTRING])
        .unwrap();
}
