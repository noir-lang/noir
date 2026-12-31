//! Tests for the impl search: which impls of a trait it finds for an object type, depending on
//! how the head of the object type and the head of each impl's type are known.

use iter_extended::vecmap;
use noirc_errors::CustomDiagnostic;

use crate::tests::{assert_no_errors, check_errors, get_program_errors};

#[test]
fn finds_an_impl_for_a_bare_generic_among_impls_for_other_types() {
    let src = r#"
    pub trait Marker {}
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}
    pub struct B {}

    impl Marker for B {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl<T> Describe for T where T: Marker {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl Describe for [u32; 2] {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn main() {
        assert_eq(A {}.describe(), 1);
        assert_eq(B {}.describe(), 2);
        assert_eq([1, 2].describe(), 3);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn bare_generic_impl_whose_where_clause_fails_reports_the_failing_bound() {
    let src = r#"
    pub trait Marker {}
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}
    pub struct C {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl<T> Describe for T where T: Marker {
        fn describe(_self: Self) -> u32 { 2 }
    }

    fn main() {
        let _ = A {}.describe();
        let _ = C {}.describe();
                ^^^^^^^^^^^^^ No matching impl found for `C: Marker`
                ~~~~~~~~~~~~~ No impl for `C: Marker`
    }
    "#;
    check_errors(src);
}

#[test]
fn finds_an_impl_for_a_generic_type_by_its_head() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct Wrapper<T> { pub inner: T }

    impl<T> Describe for Wrapper<T> {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl<T, let N: u32> Describe for [T; N] {
        fn describe(_self: Self) -> u32 { N }
    }
    impl<A, B> Describe for (A, B) {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl<A, B, C> Describe for (A, B, C) {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn main() {
        assert_eq(Wrapper { inner: 1 }.describe(), 1);
        assert_eq([true; 5].describe(), 5);
        assert_eq((1, 2).describe(), 2);
        assert_eq((1, 2, 3).describe(), 3);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn finds_an_impl_on_a_type_alias_for_the_aliased_type() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}
    pub struct B {}
    type AliasOfA = A;
    type Pair<T> = (T, T);

    impl Describe for AliasOfA {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl Describe for B {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl Describe for Pair<u8> {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn main() {
        let a: AliasOfA = A {};
        assert_eq(a.describe(), 1);
        assert_eq(A {}.describe(), 1);
        assert_eq(B {}.describe(), 2);
        let p: Pair<u8> = (1, 2);
        assert_eq(p.describe(), 3);
        assert_eq((1 as u8, 2 as u8).describe(), 3);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn finds_an_impl_for_an_object_type_written_as_an_alias() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}
    pub struct B {}
    type AliasOfA = A;
    type Pair<T> = (T, T);

    impl Describe for B {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl Describe for A {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl Describe for (u8, u8) {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn describe<T: Describe>(x: T) -> u32 {
        x.describe()
    }

    fn main() {
        let a: AliasOfA = A {};
        assert_eq(a.describe(), 2);
        assert_eq(describe(a), 2);
        let p: Pair<u8> = (1, 2);
        assert_eq(p.describe(), 3);
        assert_eq(describe(p), 3);
        assert_eq(describe(B {}), 1);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn integer_literal_of_unknown_type_finds_the_only_integer_impl() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl Describe for bool {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl Describe for u8 {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn main() {
        let x = 3;
        assert_eq(x.describe(), 3);
        let _: u8 = x;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn object_type_known_after_the_call_finds_its_impl() {
    let src = r#"
    pub trait Make {
        fn make() -> Self;
    }

    pub struct A {}
    pub struct B { pub x: u32 }

    impl Make for A {
        fn make() -> Self { A {} }
    }
    impl Make for B {
        fn make() -> Self { B { x: 7 } }
    }
    impl Make for u32 {
        fn make() -> Self { 3 }
    }

    fn main() {
        let b = Make::make();
        let _a: A = Make::make();
        let c: B = b;
        assert_eq(c.x, 7);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn object_type_never_known_needs_annotations() {
    let src = r#"
    pub trait Make {
        fn make() -> Self;
    }

    pub struct A {}

    impl Make for A {
        fn make() -> Self { A {} }
    }
    impl Make for u32 {
        fn make() -> Self { 3 }
    }

    fn main() {
        let _ = Make::make();
                ^^^^^^^^^^ Object type is unknown in method call
                ~~~~~~~~~~ Type must be known by this point to know which method to call
    }
    "#;
    check_errors(src);
}

#[test]
fn impl_for_a_bare_generic_overlaps_an_earlier_impl_for_a_struct() {
    let src = r#"
    pub trait Describe {}

    pub struct A {}

    impl Describe for A {}
         ~~~~~~~~ Previous impl defined here
    impl<T> Describe for T {}
                         ^ Impl for type `T` overlaps with existing impl
                         ~ Overlapping impl

    fn main() {
        let _ = A {};
    }
    "#;
    check_errors(src);
}

#[test]
fn impl_for_a_struct_overlaps_an_earlier_impl_for_a_bare_generic() {
    let src = r#"
    pub trait Describe {}

    pub struct A {}

    impl<T> Describe for T {}
            ~~~~~~~~ Previous impl defined here
    impl Describe for A {}
                      ^ Impl for type `A` overlaps with existing impl
                      ~ Overlapping impl

    fn main() {
        let _ = A {};
    }
    "#;
    check_errors(src);
}

#[test]
fn impls_for_different_heads_do_not_overlap() {
    let src = r#"
    pub trait Describe {}

    pub struct A {}
    pub struct B<T> {}
    type AliasOfB = B<u8>;

    impl Describe for A {}
    impl<T> Describe for B<T> {}
    impl Describe for [A; 2] {}
    impl Describe for [B<u8>] {}
    impl Describe for (A, A) {}
    impl Describe for (A, A, A) {}
    impl Describe for u8 {}
    impl Describe for u16 {}
    impl Describe for i8 {}
    impl Describe for Field {}
    impl Describe for bool {}
    impl Describe for () {}
    impl Describe for fn(A) -> A {}
    impl Describe for fn(A, A) -> A {}
    impl Describe for unconstrained fn(A) -> A {}
    impl Describe for str<2> {}

    fn main() {
        let _ = A {};
        let _: AliasOfB = B {};
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn impl_on_an_alias_overlaps_an_impl_for_a_generic_of_the_aliased_type() {
    let src = r#"
    pub trait Describe {}

    pub struct B<T> {}
    type AliasOfB = B<u8>;

    impl<T> Describe for B<T> {}
            ~~~~~~~~ Previous impl defined here
    impl Describe for AliasOfB {}
                      ^^^^^^^^ Impl for type `AliasOfB` overlaps with existing impl
                      ~~~~~~~~ Overlapping impl

    fn main() {
        let _: AliasOfB = B {};
    }
    "#;
    check_errors(src);
}

/// Each impl that matches is listed, in the order the impls are declared, whatever the head of
/// its type.
#[test]
fn lists_impls_matching_an_ambiguous_object_type_in_declaration_order() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl<T> Describe for T {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl Describe for u32 {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn main() {
        let _ = A {}.describe();
        let _ = (3 as u32).describe();
    }
    "#;
    let errors = get_program_errors(src);
    let diagnostics = vecmap(&errors, CustomDiagnostic::from);
    let summary = vecmap(&diagnostics, |diagnostic| {
        let mut line = diagnostic.message.clone();
        for note in &diagnostic.notes {
            line.push_str(&format!(" | {note}"));
        }
        line
    });
    insta::assert_snapshot!(summary.join("\n"), @"
    Impl for type `T` overlaps with existing impl
    Impl for type `u32` overlaps with existing impl
    Multiple trait impls match the object type `A` | Candidate 1: `A: Describe` | Candidate 2: `_: Describe`
    Multiple trait impls match the object type `u32` | Candidate 1: `_: Describe` | Candidate 2: `u32: Describe`
    ");
}

/// Inside a generic function the object type `T` is an unbound named generic, which unifies only
/// with itself: the bound `T: Describe` is the impl found for it. A call with a concrete type
/// finds that type's impl. The calls run at comptime, so that the impl picked is checked as well.
#[test]
fn finds_the_bound_of_a_generic_object_type_among_impls_for_concrete_types() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl Describe for u8 {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl Describe for u32 {
        fn describe(_self: Self) -> u32 { 3 }
    }

    fn f<T: Describe>(x: T) -> u32 {
        x.describe()
    }

    fn main() {
        comptime {
            assert_eq(f(A {}), 1);
            assert_eq(f(7 as u8), 2);
            assert_eq(f(7 as u32), 3);
        }
    }
    "#;
    assert_no_errors(src);
}

/// `Wrapper<T>: Describe` holds through an impl whose where-clause asks for `T: Describe`, which
/// the bound of the generic object type `T` satisfies.
#[test]
fn where_clause_on_a_generic_object_type_is_met_by_its_bound() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}
    pub struct Wrapper<T> { pub inner: T }

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl Describe for u8 {
        fn describe(_self: Self) -> u32 { 2 }
    }
    impl<T: Describe> Describe for Wrapper<T> {
        fn describe(self) -> u32 { 10 + self.inner.describe() }
    }

    fn f<T: Describe>(x: T) -> u32 {
        Wrapper { inner: x }.describe()
    }

    fn main() {
        comptime {
            assert_eq(f(A {}), 11);
            assert_eq(f(7 as u8), 12);
        }
    }
    "#;
    assert_no_errors(src);
}

/// A generic object type `U` bounded by `Marker` finds the impl for a bare generic whose
/// where-clause asks for `Marker`, alongside impls for concrete types. The trait method is called
/// by its path, which looks up the impls of the trait rather than the bounds on `U`.
#[test]
fn finds_an_impl_for_a_bare_generic_for_a_generic_object_type() {
    let src = r#"
    pub trait Marker {}
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}
    pub struct B {}

    impl Marker for B {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl<T> Describe for T where T: Marker {
        fn describe(_self: Self) -> u32 { 2 }
    }

    fn f<U: Marker>(x: U) -> u32 {
        Describe::describe(x)
    }

    fn main() {
        comptime {
            assert_eq(A {}.describe(), 1);
            assert_eq(f(B {}), 2);
        }
    }
    "#;
    assert_no_errors(src);
}

/// An unbound generic object type without the bound matches none of the impls for concrete types,
/// so the trait method called on it has no impl.
#[test]
fn generic_object_type_without_the_bound_has_no_impl() {
    let src = r#"
    pub trait Describe {
        fn describe(self) -> u32;
    }

    pub struct A {}

    impl Describe for A {
        fn describe(_self: Self) -> u32 { 1 }
    }
    impl Describe for u8 {
        fn describe(_self: Self) -> u32 { 2 }
    }

    fn f<T>(x: T) -> u32 {
        Describe::describe(x)
        ^^^^^^^^^^^^^^^^^^ No matching impl found for `T: Describe`
        ~~~~~~~~~~~~~~~~~~ No impl for `T: Describe`
    }

    fn main() {
        let _ = f(A {});
    }
    "#;
    check_errors(src);
}
