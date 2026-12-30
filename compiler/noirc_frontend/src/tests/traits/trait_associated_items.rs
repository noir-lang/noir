//! Tests for associated types and associated constants in traits.
//! Validates accessing, computing with, and constraining associated items.

use crate::{
    test_utils::get_monomorphized,
    tests::{assert_no_errors, check_errors, check_monomorphization_error},
};

#[test]
fn passes_trait_with_associated_number_to_generic_function() {
    let src = "
    trait Trait {
        let N: u32;
    }

    pub struct Foo {}

    impl Trait for Foo {
        let N: u32 = 1;
    }

    fn main() {
        foo::<Foo>();
    }

    fn foo<T>()
    where
        T: Trait,
    {}
    ";
    assert_no_errors(src);
}

#[test]
fn passes_trait_with_associated_number_to_generic_function_inside_struct_impl() {
    let src = "
    trait Trait {
        let N: u32;
    }

    pub struct Foo {}

    impl Trait for Foo {
        let N: u32 = 1;
    }

    pub struct Bar<T> {}

    impl<T> Bar<T> {
        fn bar<U>(self) where U: Trait {
            let _ = self;
        }
    }

    fn main() {
        let bar = Bar::<i32> {};
        bar.bar::<Foo>();
    }
    ";
    assert_no_errors(src);
}

#[test]
fn accesses_associated_constant_inside_trait_impl_using_self() {
    let src = r#"
    pub trait Trait {
        let N: u32;

        fn foo() -> u32;
    }

    impl Trait for i32 {
        let N: u32 = 10;

        fn foo() -> u32 {
            Self::N
        }
    }

    fn main() {
        let _ = i32::foo();
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for #9020: a default method body whose return value comes from an
/// associated constant (`Self::N`) must monomorphize correctly when the impl inherits
/// the default. Without binding the trait's `Self` to the impl's concrete type at
/// monomorphization time, `Self::N` can't pick the right impl and fails with
/// "Type annotations needed".
#[test]
fn shared_default_method_resolves_self_associated_constant() {
    let src = r#"
    trait Foo {
        let N: i32;

        fn n() -> i32 {
            Self::N
        }
    }

    impl Foo for i32 {
        let N: i32 = 7i32;
    }

    fn main() {
        let _ = i32::n();
    }
    "#;
    check_monomorphization_error(src);
}

/// Regression test for #9020: when one impl inherits a trait's default method and
/// another impl overrides the same method, the two paths must not interfere with each
/// other through the trait's shared `Self` type variable.
#[test]
fn shared_and_overridden_default_method_coexist() {
    let src = r#"
    pub trait H {
        fn finish(self) -> Field;

        fn finish_ref(&self) -> Field {
            (*self).finish()
        }
    }

    pub trait BH {
        type Hasher: H;
        fn build(self) -> Self::Hasher;
    }

    pub struct A {}
    pub struct B {}
    pub struct BA {}
    pub struct BB {}

    impl H for A {
        // Override `finish_ref`.
        fn finish(self) -> Field { let _ = self; self.finish_ref() }
        fn finish_ref(&self) -> Field { let _ = self; 1 }
    }
    impl H for B {
        // Inherit `finish_ref` default.
        fn finish(self) -> Field { let _ = self; 2 }
    }
    impl BH for BA {
        type Hasher = A;
        fn build(self) -> A { let _ = self; A {} }
    }
    impl BH for BB {
        type Hasher = B;
        fn build(self) -> B { let _ = self; B {} }
    }

    pub fn use_hasher<X, T>(bh: T) -> Field where T: BH<Hasher = X>, X: H {
        let h = bh.build();
        h.finish_ref()
    }

    fn main() {
        let _ = use_hasher(BA {});
        let _ = use_hasher(BB {});
    }
    "#;
    check_monomorphization_error(src);
}

/// Regression test: two impls that both inherit a trait's default method must each
/// resolve `Self::N` to their own associated constant. The default method body is
/// shared (one `FuncId`), and its `Self: Trait` constraint must use a fresh
/// associated-type variable per dispatch. Otherwise the trait definition's shared
/// `N` cell gets bound to the first impl's value (`10`) and leaks into the second,
/// failing with "No matching impl found for `B: Score<N = 10>`".
#[test]
fn shared_default_method_associated_constant_does_not_leak_across_impls() {
    let src = r#"
    struct A {}
    struct B {}

    trait Score {
        let N: u32;

        fn base(self) -> Field;

        fn value(self) -> Field {
            self.base() + (Self::N as Field)
        }
    }

    impl Score for A {
        let N: u32 = 10;

        fn base(self) -> Field {
            1
        }
    }

    impl Score for B {
        let N: u32 = 20;

        fn base(self) -> Field {
            2
        }
    }

    fn main() {
        assert(A {}.value() == 11);
        assert(B {}.value() == 22);
    }
    "#;
    check_monomorphization_error(src);
}

/// Same leak as above, reached through a generic function rather than direct calls on
/// concrete types, and with the impls resolved in the opposite source order.
#[test]
fn shared_default_method_associated_constant_does_not_leak_through_generic_dispatch() {
    let src = r#"
    struct A {}
    struct B {}

    trait Score {
        let N: u32;

        fn base(self) -> Field;

        fn value(self) -> Field {
            self.base() + (Self::N as Field)
        }
    }

    impl Score for A {
        let N: u32 = 10;

        fn base(self) -> Field {
            1
        }
    }

    impl Score for B {
        let N: u32 = 20;

        fn base(self) -> Field {
            2
        }
    }

    fn use_score<T>(x: T) -> Field where T: Score {
        x.value()
    }

    fn main() {
        assert(use_score(B {}) == 22);
        assert(use_score(A {}) == 11);
    }
    "#;
    check_monomorphization_error(src);
}

#[test]
fn accesses_associated_constant_inside_trait_using_self() {
    let src = r#"
    pub trait Trait {
        let N: u32;

        fn foo() -> u32 {
            Self::N
        }
    }

    impl Trait for i32 {
        let N: u32 = 10;
    }

    fn main() {
        let _ = i32::foo();
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn accesses_associated_type_inside_trait_and_impl_using_self() {
    let src = r#"
    pub struct CustomType {}

    pub trait Trait {
        type Output;
        fn foo() -> Self::Output;
    }

    impl Trait for i32 {
        type Output = CustomType;

        fn foo() -> Self::Output {
            CustomType {}
        }
    }

    fn main() {
        let _: CustomType = i32::foo();
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn accesses_associated_constant_on_data_type_using_self() {
    let src = r#"
    trait Container {
        let N: u32;
        fn get_item() -> u32;
    }

    struct MyContainer {}

    impl Container for MyContainer {
        let N: u32 = 10;

        fn get_item() -> u32 {
            Self::N
        }
    }

    fn main() {
        let _: u32 = MyContainer::get_item();
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn serialize_test_with_a_previous_unrelated_definition() {
    let src = r#"
    // There used to be a bug where this unrelated definition would cause compilation to fail
    // with a "No impl found" error.
    pub trait Trait {}

    trait Serialize {
        let Size: u32;

        fn serialize(self);
    }

    impl<A, B> Serialize for (A, B)
    where
        A: Serialize,
        B: Serialize,
    {
        let Size: u32 = <A as Serialize>::Size + <B as Serialize>::Size;

        fn serialize(self: Self) {
            self.0.serialize();
        }
    }

    impl Serialize for Field {
        let Size: u32 = 1;

        fn serialize(self) { }
    }

    fn main() {
        let x = (((1, 2), 5), 9);
        x.serialize();
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_of_generic_type_used_in_another_associated_constant() {
    let src = r#"
    trait Serialize {
        let N: u32;

        fn serialize(self) -> [Field; N];
    }

    impl<let M: u32> Serialize for [Field; M] {
        let N: u32 = M;

        fn serialize(self) -> [Field; Self::N] {
            self
        }
    }

    struct Foo {}

    impl Serialize for Foo {
        let N: u32 = <[Field; 3] as Serialize>::N;

        fn serialize(self) -> [Field; Self::N] {
            [0; Self::N]
        }
    }

    fn main() {
        let _ = Foo {}.serialize();
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_of_generic_type_used_in_expression() {
    let src = r#"
    trait Serialize {
        let N: u32;
    }

    impl<let M: u32> Serialize for [Field; M] {
        let N: u32 = M;
    }

    fn main() {
        let _ = <[Field; 3] as Serialize>::N;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn ambiguous_associated_type() {
    let src = r#"
    trait MyTrait {
        type X;
    }

    fn main() {
        let _: MyTrait::X = 1;
               ^^^^^^^^^^ Ambiguous associated type
               ~~~~~~~~~~ If there were a type named `Example` that implemented `MyTrait`, you could use the fully-qualified path: `<Example as MyTrait>::X`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_sum_of_other_constants() {
    let src = r#"
    pub trait Deserialize {
        let N: u32;

        fn deserialize(_: [Field; Self::N]);
    }

    impl Deserialize for Field {
        let N: u32 = 1;

        fn deserialize(_: [Field; Self::N]) {}
    }

    struct Gen<T> {}

    impl<T> Deserialize for Gen<T>
    where
        T: Deserialize,
    {
        let N: u32 = <T as Deserialize>::N + <T as Deserialize>::N;

        fn deserialize(_: [Field; Self::N]) {}
    }

    fn main() {
        let f = <Gen<Field> as Deserialize>::deserialize;
        f([0; 2]);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_sum_of_other_constants_2() {
    let src = r#"
    pub trait Deserialize {
        let N: u32;

        fn deserialize(_: [Field; N]);
    }

    impl Deserialize for Field {
        let N: u32 = 1;

        fn deserialize(_: [Field; Self::N]) {}
    }

    impl<T, let M: u32> Deserialize for [T; M]
    where
        T: Deserialize,
    {
        let N: u32 = <T as Deserialize>::N + M;

        fn deserialize(_: [Field; Self::N]) {}
    }

    pub fn foo<let X: u32>() {
        let f = <[Field; X] as Deserialize>::deserialize;
        let _ = f([0; X + 1]);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_sum_of_other_constants_3() {
    let src = r#"
    pub trait Deserialize {
        let N: u32;

        fn deserialize(_: [Field; N]);
    }

    impl Deserialize for Field {
        let N: u32 = 1;

        fn deserialize(_: [Field; Self::N]) {}
    }

    impl<T, let M: u32> Deserialize for [T; M]
    where
        T: Deserialize,
    {
        let N: u32 = <T as Deserialize>::N + M - 1;

        fn deserialize(_: [Field; Self::N]) {}
    }

    pub fn foo<let X: u32>() {
        let f = <[Field; X] as Deserialize>::deserialize;
        let _ = f([0; X]);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_mul_of_other_constants() {
    let src = r#"
    pub trait Deserialize {
        let N: u32;

        fn deserialize(_: [Field; N]);
    }

    impl Deserialize for Field {
        let N: u32 = 1;

        fn deserialize(_: [Field; Self::N]) {}
    }

    impl<T, let M: u32> Deserialize for [T; M]
    where
        T: Deserialize,
    {
        let N: u32 = <T as Deserialize>::N * M;

        fn deserialize(_: [Field; Self::N]) {}
    }

    pub fn foo<let X: u32>() {
        let f = <[Field; X] as Deserialize>::deserialize;
        let _ = f([0; X]);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn trait_impl_with_where_clause_with_trait_with_associated_numeric() {
    let src = "
    trait Bar {
        let N: Field;
    }

    impl Bar for Field {
        let N: Field = 42_Field;
    }

    trait Foo {
        fn foo<B>(b: B) where B: Bar;
    }

    impl Foo for Field{
        fn foo<B>(_: B) where B: Bar {}
    }
    ";
    assert_no_errors(src);
}

#[test]
fn trait_impl_with_where_clause_with_trait_with_associated_type() {
    let src = "
    trait Bar {
        type typ;
    }

    impl Bar for Field {
        type typ = Field;
    }

    trait Foo {
        fn foo<B>(b: B) where B: Bar;
    }

    impl Foo for Field{
        fn foo<B>(_: B) where B: Bar {}
    }
    ";
    assert_no_errors(src);
}

#[test]
fn self_associated_constant_from_different_trait() {
    // Self::N resolves based on which trait impl we're in, even when multiple traits define a constant with the same name
    let src = r#"
    trait Trait1 {
        let N: u32;
    }

    trait Trait2 {
        let N: u32;
        fn get_n() -> u32;
    }

    impl Trait1 for u32 {
        let N: u32 = 100;
    }

    impl Trait2 for u32 {
        let N: u32 = 200;
        fn get_n() -> u32 {
            // Self::N should resolve to Trait2's N (200), not Trait1's N (100)
            Self::N
        }
    }

    fn main() {
        assert(u32::get_n() == 200);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn self_associated_constant_does_not_cross_trait_boundaries() {
    // Self::AssociatedConstant cannot access constants from other trait impls
    let src = r#"
    trait Base {
        let N: u32;
    }

    trait Derived {
        fn get_base() -> u32;
    }

    impl Base for u32 {
        let N: u32 = 10;
    }

    impl Derived for u32 {
        fn get_base() -> u32 {
            Self::N
                  ^ No method named 'N' found for type 'u32'
        }
    }

    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_and_generic_type_share_name() {
    let src = r#"
    pub trait Foo<Bar> {
        type Bar;

        fn gen_to_assoc(x: Bar) -> Self::Bar {
                                   ^^^^^^^^^ expected type Self::Bar, found type Bar
                                   ~~~~~~~~~ expected Self::Bar because of return type
            x
            ~ Bar returned here
        }

        fn assoc_to_gen(x: Self::Bar) -> Bar {
                                         ^^^ expected type Bar, found type Self::Bar
                                         ~~~ expected Bar because of return type
            x
            ~ Self::Bar returned here
        }
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_type_mismatch_across_traits() {
    let src = r#"
    pub trait Spam {
        type Item;
        fn give_spam() -> Self::Item;
    }

    pub trait Eggs {
        type Item;
        fn take_eggs(eggs: Self::Item);
    }

    pub fn mix<A: Spam, B: Eggs>() {
        B::take_eggs(A::give_spam());
                     ^^^^^^^^^^^^^^ Expected type <B as Eggs>::Item, found type <A as Spam>::Item
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constants_of_one_trait_at_two_generic_arguments_are_distinguished() {
    let src = r#"
        pub trait Tr<let X: u32> { let N: u32; }

        pub fn g<T>(xs: [Field; <T as Tr<1>>::N]) where T: Tr<1>, T: Tr<2> {
            let _ys: [Field; <T as Tr<2>>::N] = xs;
                                                ^^ Expected type [Field; <T as Tr<2>>::N], found type [Field; <T as Tr<1>>::N]
        }

        fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_mismatch_across_modules() {
    let src = r#"
        pub mod one {
            pub trait Eggs {
                type Item;
                fn give() -> Self::Item;
            }
        }

        pub mod two {
            pub trait Eggs {
                type Item;
                fn take(eggs: Self::Item);
            }
        }

        pub fn mix<T: one::Eggs + two::Eggs>() {
            T::take(T::give());
                    ^^^^^^^^^ Expected type <T as two::Eggs>::Item, found type <T as one::Eggs>::Item
        }

        fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_mismatch_with_inheritance() {
    // This code would be rejected by Rust, without further evidence to support their equivalence.
    let src = r#"
    pub trait Foo {
        type Bar;
        fn foo(x: Self::Bar) -> Self::Bar;
    }

    pub trait Qux: Foo {
        type Baz;
        fn qux(x: Self::Baz) -> Self::Baz {
                                ^^^^^^^^^ expected type Self::Baz, found type Self::Bar
                                ~~~~~~~~~ expected Self::Baz because of return type
            <Self as Foo>::foo(x)
                               ^ Expected type Self::Bar, found type Self::Baz
            ~~~~~~~~~~~~~~~~~~~~~ Self::Bar returned here
        }
    }

    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_and_constant_composite() {
    let src = r#"
    pub trait Foo {
        type Bar;
        let Baz: u32;
        fn foo(x: [Self::Bar; Self::Baz]) -> u32;
    }

    impl Foo for () {
        type Bar = ();
        let Baz: u32 = 0;
        fn foo(_x: [Self::Bar; Self::Baz]) -> u32 {
            0
        }
    }

    fn main() {
        let _ = <() as Foo>::foo([(); 0]);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_refer_to_generic() {
    let src = r#"
    pub trait Deserialize {
        let N: u32;
        fn deserialize(fields: [Field; N]) -> Self;
    }

    impl<let M: u32> Deserialize for [Field; M] {
        let N: u32 = M;

        fn deserialize(fields: Self) -> Self {
            fields
        }
    }

    pub fn go<let M: u32>(fields: [Field; M]) {
        let _data = <[Field; M] as Deserialize<N = M>>::deserialize(fields);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_behind_self_as_trait() {
    let src = r#"
    pub trait Foo {
        type Bar;
        fn bar_one() -> Self::Bar;
        fn bar_two() -> <Self as Foo>::Bar;
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_behind_self_as_trait_with_generics() {
    let src = r#"
    pub trait Foo<Baz> {
        type Bar;
        fn bar_one() -> Self::Bar;
        fn bar_two() -> <Self as Foo<Baz>>::Bar;
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_behind_self_as_trait_with_different_generics() {
    let src = r#"
    pub trait Foo<Baz> {
        type Bar;
        fn bar() -> <Self as Foo<u32>>::Bar;
                             ^^^ No matching impl found for `Self: Foo<u32, Bar = _>`
                             ~~~ No impl for `Self: Foo<u32, Bar = _>`
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_behind_self_as_trait_with_method_generic() {
    // Regression test: `<Self as Foo<U>>::Bar` where `U` is a method-level generic
    // (distinct from the trait's own type parameter `Baz`) must not be silently
    // rewritten to `Self::Bar` (which would resolve to `<Self as Foo<Baz>>::Bar`).
    let src = r#"
    pub trait Foo<Baz> {
        type Bar;
        fn bar<U>() -> <Self as Foo<U>>::Bar;
                                ^^^ No matching impl found for `Self: Foo<U, Bar = _>`
                                ~~~ No impl for `Self: Foo<U, Bar = _>`
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_direct_access() {
    let src = "
    trait MyTrait {
        let N: u32;
    }
    struct Foo {}
    impl MyTrait for Foo {
        let N: u32 = 5;
    }
    fn main() {
        let _: u32 = Foo::N;
    }
    ";
    assert_no_errors(src);
}

#[test]
fn associated_constant_direct_access_no_impl() {
    let src = r#"
    trait MyTrait {
        let N: u32;
    }
    struct Foo {}
    struct Bar {}
    impl MyTrait for Bar {
        let N: u32 = 5;
    }
    fn main() {
        let _ = Bar {};
        let _: u32 = Foo::N;
                          ^ associated item `N` not found for `Foo`
                          ~ associated item `N` is defined by trait `MyTrait`, which is not implemented for `Foo`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_direct_access_generic_impl() {
    // Verify that Foo::N works when the impl is generic.
    // The impl is for Wrapper<T>, and we access Wrapper<Field>::N.
    // This requires unification to match Wrapper<Field> against Wrapper<T>.
    let src = "
    trait MyTrait {
        let N: u32;
    }
    struct Wrapper<T> { inner: T }
    impl<T> MyTrait for Wrapper<T> {
        let N: u32 = 10;
    }
    fn main() {
        let _: u32 = Wrapper::<Field>::N;
    }
    ";
    assert_no_errors(src);
}

#[test]
fn associated_constant_on_field() {
    let src = "
    trait Foo {
        let BAR: u32;

        fn bar(_: Self) -> u32 {
            Foo::BAR
        }
    }
    impl Foo for Field {
        let BAR: u32 = 254;
    }
    ";
    assert_no_errors(src);
}

#[test]
fn associated_constant_direct_access_generic_impl_wrong_struct() {
    // Verify that unification correctly rejects non-matching struct types.
    // We have impl MyTrait for Wrapper<T>, but try to access Other<Field>::N.
    // Unification should NOT match Wrapper<T> with Other<Field>.
    let src = r#"
    trait MyTrait {
        let N: u32;
    }
    struct Wrapper<T> { inner: T }
    struct Other<T> { inner: T }
    impl<T> MyTrait for Wrapper<T> {
        let N: u32 = 10;
    }
    fn main() {
        let _ = Wrapper::<Field> { inner: 1 };
        let _ = Other::<Field> { inner: 1 };
        let _: u32 = Other::<Field>::N;
                                     ^ associated item `N` not found for `Other<Field>`
                                     ~ associated item `N` is defined by trait `MyTrait`, which is not implemented for `Other<Field>`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_direct_access_generic_impl_wrong_type_arg() {
    // Verify that unification correctly distinguishes between
    // different concrete instantiations of the same generic type.
    // We have impl MyTrait for Wrapper<Field>, but try to access Wrapper<u32>::N.
    // Unification should NOT match Wrapper<Field> with Wrapper<u32>.
    let src = r#"
    trait MyTrait {
        let N: u32;
    }
    struct Wrapper<T> { inner: T }
    impl MyTrait for Wrapper<Field> {
        let N: u32 = 10;
    }
    fn main() {
        let _ = Wrapper::<Field> { inner: 1 };
        let _ = Wrapper::<u32> { inner: 1 };
        let _: u32 = Wrapper::<u32>::N;
                                     ^ associated item `N` not found for `Wrapper<u32>`
                                     ~ associated item `N` is defined by trait `MyTrait`, which is not implemented for `Wrapper<u32>`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_direct_access_ambiguous() {
    let src = r#"
    trait Trait1 {
        let N: u32;
    }
    trait Trait2 {
        let N: u32;
    }
    struct Bar {}
    impl Trait1 for Bar {
        let N: u32 = 1;
    }
    impl Trait2 for Bar {
        let N: u32 = 2;
    }
    fn main() {
        let _ = Bar::N;
                     ^ Multiple applicable items in scope
                     ~ Multiple traits which provide `N` are implemented and in scope: `Trait1`, `Trait2`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_direct_access_ambiguous_resolved_with_fully_qualified_path() {
    let src = "
    trait Trait1 {
        let N: u32;
    }
    trait Trait2 {
        let N: u32;
    }
    struct Bar {}
    impl Trait1 for Bar {
        let N: u32 = 1;
    }
    impl Trait2 for Bar {
        let N: u32 = 2;
    }
    fn main() {
        let _: u32 = <Bar as Trait1>::N;
        let _: u32 = <Bar as Trait2>::N;
    }
    ";
    assert_no_errors(src);
}

#[test]
fn associated_type_direct_access() {
    let src = r#"
    pub struct CustomType {}

    trait MyTrait {
        type MyType;
    }
    struct Foo {}
    impl MyTrait for Foo {
        type MyType = CustomType;
    }
    fn main() {
        // `<Foo as MyTrait>::MyType` would succeed; the unqualified form below does not.
        let _: Foo::MyType = CustomType { };
                    ^^^^^^ associated type `MyType` cannot be accessed directly
                    ~~~~~~ use the fully-qualified syntax `<Foo as MyTrait>::MyType` instead
    }"#;
    check_errors(src);
}

#[test]
fn associated_type_direct_access_no_impl() {
    let src = r#"
    pub struct CustomType {}

    trait MyTrait {
        type MyType;
    }
    struct Foo {}
    struct Bar {}
    impl MyTrait for Bar {
        type MyType = CustomType;
    }
    fn main() {
        let _ = Bar {};
        let _: Foo::MyType = CustomType { };
                    ^^^^^^ associated item `MyType` not found for `Foo`
                    ~~~~~~ associated item `MyType` is defined by trait `MyTrait`, which is not implemented for `Foo`
    }"#;
    check_errors(src);
}

#[test]
fn associated_constant_direct_access_no_impl_multiple_traits() {
    let src = r#"
    trait Trait1 {
        let N: u32;
    }
    trait Trait2 {
        let N: u32;
    }
    struct Foo {}
    struct Bar {}
    impl Trait1 for Bar {
        let N: u32 = 1;
    }
    impl Trait2 for Bar {
        let N: u32 = 2;
    }
    fn main() {
        let _ = Bar {};
        let _: u32 = Foo::N;
                          ^ associated item `N` not found for `Foo`
                          ~ associated item `N` is defined by traits `Trait1`, `Trait2`, which are not implemented for `Foo`
    }
    "#;
    check_errors(src);
}

#[test]
fn nonexistent_associated_item_errors() {
    let src = r#"
    trait MyTrait {
        let N: u32;
    }
    struct Foo {}
    impl MyTrait for Foo {
        let N: u32 = 5;
    }
    fn main() {
        let _: u32 = Foo::DoesNotExist;
                          ^^^^^^^^^^^^ no associated item named `DoesNotExist` found for `Foo`
                          ~~~~~~~~~~~~ a path can only name an associated type, constant or function of `Foo`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_in_trait_method_missing_in_impl() {
    // When an impl is missing an associated constant that is accessed in a default trait method,
    // we should only get ONE error (the "missing associated type" error)
    let src = "
    trait MyTrait {
        let N: u32;

        fn foo() {
            let _ = Self::N;
        }
    }

    impl MyTrait for i32 {
         ^^^^^^^ `MyTrait` is missing the associated type `N`
    }

    fn main() {}
    ";
    check_errors(src);
}

#[test]
fn associated_type_via_self_as_in_impl() {
    let src = r#"
    pub trait Foo {
        type Bar;
        fn foo() -> Self::Bar;
    }

    pub struct Qux;

    impl Foo for Qux {
        type Bar = u32;
        fn foo() -> <Self as Foo>::Bar { 10 }
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn generic_associated_type_access_direct_bound() {
    // T::Qux works when T: Baz and Baz defines Qux (direct bound syntax)
    let src = r#"
    trait Foo { type Bar; }
    trait Baz { type Qux; }

    impl<T: Baz> Foo for T {
        type Bar = T::Qux;
    }
    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_via_self_in_impl() {
    let src = r#"
    pub trait Foo {
        type Bar;
        fn foo() -> Self::Bar;
    }

    pub struct Qux;

    impl Foo for Qux {
        type Bar = u32;
        fn foo() -> Self::Bar { 10 }
    }"#;
    assert_no_errors(src);
}

#[test]
fn generic_associated_type_access_where_clause() {
    // T::Qux works when T: Baz and Baz defines Qux (where clause syntax)
    let src = r#"
    trait Foo { type Bar; }
    trait Baz { type Qux; }

    impl<T> Foo for T where T: Baz {
        type Bar = T::Qux;
    }
    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_referred_via_full_path_from_function() {
    let src = r#"
    pub trait Foo {
        type Bar;
    }

    pub struct Qux;

    impl Foo for Qux {
        type Bar = u32;
    }

    pub fn qux_foo_bar() -> <Qux as Foo>::Bar {
        0
    }
    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn generic_associated_type_in_function_signature() {
    // T::Bar works in generic function signatures
    let src = r#"
    trait Foo { type Bar; }

    pub fn use_bar<T>(_x: T::Bar) where T: Foo {
    }
    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn generic_associated_type_ambiguous() {
    // Error when multiple traits define the same associated type
    let src = r#"
    trait Foo { type Bar; }
    trait Trait1 { type Qux; }
    trait Trait2 { type Qux; }

    impl<T> Foo for T where T: Trait1 + Trait2 {
        type Bar = T::Qux;
                   ^^^^^^ Multiple applicable items in scope
                   ~~~~~~ Multiple traits which provide `Qux` are implemented and in scope: `Trait1`, `Trait2`
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn generic_associated_type_not_found() {
    // Error when no trait defines the associated type - falls through to normal resolution
    // which fails because 'T' is a generic
    let src = r#"
    trait Foo { type Bar; }
    trait Baz { type Other; }

    impl<T> Foo for T where T: Baz {
        type Bar = T::Qux;
                   ^ Could not resolve 'T' in path
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_through_multiple_traits() {
    // T::Bar works when T: Foo and Foo has associated type Bar
    let src = "
    trait HasQux { type Qux; }
    trait Foo { type Bar: HasQux; }
    trait Result { type Output; }

    impl<T> Result for T where T: Foo {
        type Output = T::Bar;
    }
    fn main() {}
    ";
    assert_no_errors(src);
}

#[test]
fn associated_type_in_trait_impl_method_direct_bound() {
    // T::Bar in a trait impl method
    let src = "
    trait HasQux { type Qux; }
    trait Foo { type Bar: HasQux; }
    trait WithMethod {
        type Output;
        fn use_bar(x: Self::Output);
    }

    impl<T: Foo> WithMethod for T {
        type Output = T::Bar;
        fn use_bar(_x: T::Bar) {}
    }
    fn main() {}
    ";
    assert_no_errors(src);
}

#[test]
fn associated_type_in_trait_impl_method_where_clause() {
    // T::Bar in a trait impl method
    let src = "
    trait HasQux { type Qux; }
    trait Foo { type Bar: HasQux; }
    trait WithMethod {
        type Output;
        fn use_bar(x: Self::Output);
    }

    impl<T> WithMethod for T where T: Foo {
        type Output = T::Bar;
        fn use_bar(_x: T::Bar) {}
    }
    fn main() {}
    ";
    assert_no_errors(src);
}

#[test]
fn associated_type_accessed_through_self_in_trait_impl_method() {
    let src = "
    trait HasQux { type Qux; }
    trait Foo { type Bar: HasQux; }
    trait Result {
        type Output;
        fn use_bar(_x: Self::Output) {}
    }

    impl<T> Result for T where T: Foo {
        type Output = T::Bar;
        fn use_bar(_x: Self::Output) {}
    }
    fn main() { }
    ";
    check_errors(src);
}

/// Regression test for https://github.com/noir-lang/noir/issues/11376.
#[test]
fn fully_qualified_nested_associated_type() {
    let src = "
    trait HasQux { type Qux; }
    trait Foo { type Bar: HasQux; }
    trait Result { type Output; }

    impl<T> Result for T where T: Foo {
        type Output = <T::Bar as HasQux>::Qux;
    }
    fn main() {}
    ";
    assert_no_errors(src);
}

/// A bound implied by one item's where clause does not carry over to another item, even one that
/// shares its generics. A sibling method writing that bound itself is not told it is redundant,
/// and writing it a second time still is.
#[test]
fn implied_associated_type_bound_stays_with_the_item_that_implies_it() {
    let src = "
    trait HasQux {}
    trait Foo { type Bar: HasQux; }

    pub struct S<T, U> { t: T, u: U }

    impl<T, U> S<T, U> {
        pub fn implies() where T: Foo<Bar = U> {}

        pub fn restates() where U: HasQux, U: HasQux {}
                                              ^^^^^^ Constraint for `U: HasQux` is not needed, another matching impl is already in scope
                                              ~~~~~~ Unnecessary trait constraint in where clause
    }
    fn main() {}
    ";
    check_errors(src);
}

#[test]
fn associated_constant_references_generic_in_impl() {
    let src = r#"
    trait HasSize {
        let SIZE: u32;
    }

    struct Wrapper<T> {
        inner: T,
    }

    impl HasSize for Field {
        let SIZE: u32 = 1;
    }

    impl<T> HasSize for Wrapper<T> where T: HasSize {
        let SIZE: u32 = <T as HasSize>::SIZE;
    }

    fn main() {
        let _: u32 = <Wrapper<Field> as HasSize>::SIZE;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_arithmetic_with_generic_param() {
    let src = r#"
    trait HasSize {
        let SIZE: u32;
    }

    struct Pair<A, B> {
        a: A,
        b: B,
    }

    impl HasSize for Field {
        let SIZE: u32 = 1;
    }

    impl HasSize for bool {
        let SIZE: u32 = 1;
    }

    impl<A, B> HasSize for Pair<A, B> where A: HasSize, B: HasSize {
        let SIZE: u32 = <A as HasSize>::SIZE + <B as HasSize>::SIZE;
    }

    fn main() {
        let _: u32 = <Pair<Field, bool> as HasSize>::SIZE;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_with_trait_bound_in_generic_fn() {
    let src = r#"
    trait ToField {
        fn to_field(self) -> Field;
    }

    trait Container {
        type Element: ToField;
        fn get(self) -> Self::Element;
    }

    impl ToField for u32 {
        fn to_field(self) -> Field {
            self as Field
        }
    }

    struct MyBox {
        value: u32,
    }

    impl Container for MyBox {
        type Element = u32;
        fn get(self) -> Self::Element {
            self.value
        }
    }

    fn extract_as_field<C>(c: C) -> Field where C: Container {
        c.get().to_field()
    }

    fn main() {
        let b = MyBox { value: 42 };
        assert(extract_as_field(b) == 42);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_equals_generic_param_in_impl() {
    let src = r#"
    trait Mappable {
        type Item;
        fn first(self) -> Self::Item;
    }

    struct List<T> {
        head: T,
    }

    impl<T> Mappable for List<T> {
        type Item = T;
        fn first(self) -> Self::Item {
            self.head
        }
    }

    fn get_head<T>(list: List<T>) -> T {
        list.first()
    }

    fn main() {
        let l = List { head: 42 as Field };
        assert(get_head(l) == 42);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_as_array_length_in_generic_fn() {
    let src = r#"
    trait Sized {
        let SIZE: u32;
    }

    struct Packet {}

    impl Sized for Packet {
        let SIZE: u32 = 4;
    }

    fn make_buffer<T>() -> [Field; <T as Sized>::SIZE] where T: Sized {
        [0; <T as Sized>::SIZE]
    }

    fn main() {
        let buf: [Field; 4] = make_buffer::<Packet>();
        assert(buf[0] == 0);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn numeric_generic_constrained_by_associated_constant() {
    let src = r#"
    trait HasLen {
        let LEN: u32;
    }

    struct MyArray<let N: u32> {
        data: [Field; N],
    }

    impl<let N: u32> HasLen for MyArray<N> {
        let LEN: u32 = N;
    }

    fn check_len<T>() -> u32 where T: HasLen {
        <T as HasLen>::LEN
    }

    fn main() {
        assert(check_len::<MyArray<5>>() == 5);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_used_in_generic_function_body() {
    let src = r#"
    trait Config {
        let MAX: u32;
        let MIN: u32;
    }

    struct Settings {}

    impl Config for Settings {
        let MAX: u32 = 100;
        let MIN: u32 = 0;
    }

    fn range<T>() -> u32 where T: Config {
        <T as Config>::MAX - <T as Config>::MIN
    }

    fn main() {
        assert(range::<Settings>() == 100);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn trait_with_comptime_and_associated_constant() {
    let src = r#"
    trait TypeInfo {
        let SIZE: u32;
        comptime fn type_id() -> u32;
    }

    struct MyStruct {}

    impl TypeInfo for MyStruct {
        let SIZE: u32 = 10;
        comptime fn type_id() -> u32 {
            42
        }
    }

    fn get_size<T>() -> u32 where T: TypeInfo {
        <T as TypeInfo>::SIZE
    }

    fn main() {
        assert(get_size::<MyStruct>() == 10);
        comptime {
            assert(MyStruct::type_id() == 42);
        }
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn trait_with_numeric_generic_and_associated_type() {
    let src = r#"
    trait Serializable<let N: u32> {
        type Aux;
        fn serialize(self) -> [Field; N];
    }

    struct Point {
        x: Field,
        y: Field,
    }

    impl Serializable<2> for Point {
        type Aux = bool;
        fn serialize(self) -> [Field; 2] {
            [self.x, self.y]
        }
    }

    fn ser<T, let N: u32>(val: T) -> [Field; N] where T: Serializable<N> {
        val.serialize()
    }

    fn main() {
        let p = Point { x: 1, y: 2 };
        let arr = ser(p);
        assert(arr[0] == 1);
        assert(arr[1] == 2);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn numeric_generic_with_trait_bound_and_arithmetic() {
    let src = r#"
    trait Sized {
        let SIZE: u32;
    }

    impl Sized for Field {
        let SIZE: u32 = 1;
    }

    fn double_size<T>() -> u32 where T: Sized {
        <T as Sized>::SIZE * 2
    }

    fn main() {
        assert(double_size::<Field>() == 2);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn numeric_generic_in_associated_constant_with_arithmetic() {
    let src = r#"
    trait StorageInfo {
        let TOTAL_SIZE: u32;
    }

    struct DoubleArray<let N: u32> {
        data: [Field; N],
    }

    impl<let N: u32> StorageInfo for DoubleArray<N> {
        let TOTAL_SIZE: u32 = N * 2;
    }

    fn get_storage_size<T>() -> u32 where T: StorageInfo {
        <T as StorageInfo>::TOTAL_SIZE
    }

    fn main() {
        assert(get_storage_size::<DoubleArray<5>>() == 10);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11545>
#[test]
fn associated_type_shorthand_in_return_type() {
    let src = r#"
    trait Transform {
        type Output;
        fn transform(self) -> Self::Output;
    }

    impl Transform for Field {
        type Output = Field;
        fn transform(self) -> Self::Output {
            self
        }
    }

    fn apply_transform<T>(w: T) -> T::Output where T: Transform {
        w.transform()
    }

    fn main() {
        let _: Field = apply_transform(1 as Field);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11545>
#[test]
fn associated_type_shorthand_in_return_type_with_trait_having_constant() {
    let src = r#"
    trait Collection {
        type Item;
        let MAX_SIZE: u32;

        fn get(self, index: u32) -> Self::Item;
    }

    struct FieldVec {
        data: [Field; 4],
    }

    impl Collection for FieldVec {
        type Item = Field;
        let MAX_SIZE: u32 = 4;

        fn get(self, index: u32) -> Self::Item {
            self.data[index]
        }
    }

    fn first_element<C>(c: C) -> C::Item where C: Collection {
        c.get(0)
    }

    fn main() {
        let v = FieldVec { data: [10, 20, 30, 40] };
        let _ = first_element(v);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11545>
#[test]
fn associated_type_shorthand_simple_identity() {
    let src = r#"
    trait HasItem {
        type Item;
        fn item(self) -> Self::Item;
    }

    impl HasItem for Field {
        type Item = bool;
        fn item(self) -> Self::Item {
            true
        }
    }

    fn get_item<T>(t: T) -> T::Item where T: HasItem {
        t.item()
    }

    fn main() {
        let _ = get_item(1 as Field);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11562>
#[test]
fn associated_type_of_self_generic_in_param_position_for_parent() {
    let src = r#"
    trait KeyType {
        type Key;
    }

    trait Lookup: KeyType {
        fn lookup(self, key: Self::Key);
    }

    impl KeyType for u32 {
        type Key = Field;
    }

    impl Lookup for u32 {
        fn lookup(self, _key: Self::Key) {}
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11562>
#[test]
fn associated_type_of_non_self_generic_in_param_position_for_parent() {
    // M::Key should resolve when Key is defined on parent trait KeyType
    let src = r#"
    trait KeyType {
        type Key;
    }

    trait Lookup: KeyType {}

    struct Map {}
    impl KeyType for Map { type Key = Field; }
    impl Lookup for Map {}

    fn find<M: Lookup>(_m: M, _key: M::Key) {}

    fn main() {
        find(Map {}, 1);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11545>
#[test]
fn associated_type_shorthand_in_param_position() {
    let src = r#"
    trait Container {
        type Item;
        fn contains(self, item: Self::Item) -> bool;
    }

    struct Bag {
        val: Field,
    }

    impl Container for Bag {
        type Item = Field;
        fn contains(self, _item: Self::Item) -> bool {
            true
        }
    }

    fn check<C>(c: C, item: C::Item) -> bool where C: Container {
        c.contains(item)
    }

    fn main() {
        let b = Bag { val: 42 };
        assert(check(b, 42));
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11549>
#[test]
fn nested_associated_type_access_fails() {
    // Bug: nested associated type resolution fails
    let src = r#"
    trait HasInner {
        type Inner;
    }

    trait HasValue {
        type Value;
        fn get_value(self) -> Self::Value;
    }

    struct A {}
    struct B {}

    impl HasValue for B {
        type Value = Field;
        fn get_value(self) -> Self::Value { 0 }
    }

    impl HasInner for A {
        type Inner = B;
    }

    fn process<T>(val: <T as HasInner>::Inner) -> <<T as HasInner>::Inner as HasValue>::Value
    where
        T: HasInner,
        <T as HasInner>::Inner: HasValue,
    {
        val.get_value()
    }

    fn main() {
        let b = B {};
        let _: Field = process::<A>(b);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11545>
#[test]
fn associated_type_in_generic_function_local_var() {
    let src = r#"
    trait HasItem {
        type Item;
        fn get(self) -> Self::Item;
    }

    struct Holder {
        val: Field,
    }

    impl HasItem for Holder {
        type Item = Field;
        fn get(self) -> Self::Item {
            self.val
        }
    }

    fn extract<T>(t: T) -> Field where T: HasItem {
        let x: T::Item = t.get();
        let _ = x;
        0
    }

    fn main() {
        let h = Holder { val: 42 };
        let _ = extract(h);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11545>
#[test]
fn generic_impl_with_associated_type_in_method_signature() {
    let src = r#"
    trait HasItem {
        type Item;
        fn get_item(self) -> Self::Item;
    }

    impl HasItem for Field {
        type Item = bool;
        fn get_item(self) -> Self::Item {
            self != 0
        }
    }

    struct Processor<T> {
        source: T,
    }

    impl<T> Processor<T> where T: HasItem {
        fn process(self) -> T::Item {
            self.source.get_item()
        }
    }

    fn main() {
        let p = Processor { source: 42 as Field };
        assert(p.process());
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11550>
#[test]
fn generic_fn_returning_tuple_with_associated_type() {
    let src = r#"
    trait HasOutput {
        type Out;
        fn produce(self) -> Self::Out;
    }

    impl HasOutput for Field {
        type Out = bool;
        fn produce(self) -> Self::Out {
            self != 0
        }
    }

    fn produce_pair<T>(a: T, b: T) -> (T::Out, T::Out) where T: HasOutput {
        (a.produce(), b.produce())
    }

    fn main() {
        let (x, y) = produce_pair(1 as Field, 0 as Field);
        assert(x);
        assert(!y);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11551>
#[test]
fn trait_with_associated_type_used_in_other_method_signature() {
    let src = r#"
    trait Mappable {
        type Target;
        fn map_to(self) -> Self::Target;
    }

    trait Chainable: Mappable {
        fn chain(self) -> <Self::Target as Mappable>::Target where Self::Target: Mappable;
    }

    impl Mappable for Field {
        type Target = bool;
        fn map_to(self) -> Self::Target {
            self != 0
        }
    }

    impl Mappable for bool {
        type Target = u32;
        fn map_to(self) -> Self::Target {
            if self { 1 } else { 0 }
        }
    }

    impl Chainable for Field {
        fn chain(self) -> <Self::Target as Mappable>::Target where Self::Target: Mappable {
            self.map_to().map_to()
        }
    }

    fn main() {
        let x: Field = 5;
        let result = x.chain();
        assert(result == 1);
    }
    "#;
    assert_no_errors(src);
}

/// A chained associated-type projection in a trait method signature normalizes to the concrete
/// associated type for a concrete impl, so the impl may spell the return type out concretely.
#[test]
fn chained_associated_type_in_signature_normalizes_to_concrete() {
    let src = r#"
    trait Mappable {
        type Target;
        fn map_to(self) -> Self::Target;
    }

    trait Chainable: Mappable {
        fn chain(self) -> <Self::Target as Mappable>::Target where Self::Target: Mappable;
    }

    impl Mappable for Field {
        type Target = bool;
        fn map_to(self) -> Self::Target {
            self != 0
        }
    }

    impl Mappable for bool {
        type Target = u32;
        fn map_to(self) -> Self::Target {
            if self { 1 } else { 0 }
        }
    }

    impl Chainable for Field {
        fn chain(self) -> u32 where Self::Target: Mappable {
            self.map_to().map_to()
        }
    }

    fn main() {
        let x: Field = 5;
        let result: u32 = x.chain();
        assert(result == 1);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn chained_associated_type_in_signature_rejects_wrong_concrete_impl_return() {
    let src = r#"
    trait Mappable {
        type Target;
        fn map_to(self) -> Self::Target;
    }

    trait Chainable: Mappable {
        fn chain(self) -> <Self::Target as Mappable>::Target where Self::Target: Mappable;
    }

    impl Mappable for Field {
        type Target = bool;
        fn map_to(self) -> Self::Target {
            self != 0
        }
    }

    impl Mappable for bool {
        type Target = u32;
        fn map_to(self) -> Self::Target {
            if self { 1 } else { 0 }
        }
    }

    impl Chainable for Field {
        fn chain(self) -> bool where Self::Target: Mappable {
                          ^^^^ Expected type u32, found type bool
            self.map_to()
        }
    }

    fn main() {}
    "#;
    check_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/12889>
///
/// The projection `<Wrapper<T> as Mappable>::Target` has both a real generic impl and a
/// `where Self: Mappable` assumed impl in scope. The real impl discharges the hypothesis,
/// so no "multiple matching impls" ambiguity should be reported.
#[test]
fn partially_generic_associated_type_in_signature_subsumed_by_real_impl() {
    let src = r#"
    trait Mappable {
        type Target;
        fn map_to(self) -> Self::Target;
    }

    struct Wrapper<T> {
        val: T,
    }

    impl<U> Mappable for Wrapper<U> {
        type Target = U;
        fn map_to(self) -> U {
            self.val
        }
    }

    trait Chainable {
        fn chain(self) -> <Self as Mappable>::Target where Self: Mappable;
    }

    impl<T> Chainable for Wrapper<T> {
        fn chain(self) -> <Self as Mappable>::Target where Self: Mappable {
            self.map_to()
        }
    }

    fn main() {
        let w: Wrapper<u32> = Wrapper { val: 5 };
        assert(w.chain() == 5);
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn partially_generic_associated_type_rejects_wrong_impl_return() {
    let src = r#"
    trait Mappable {
        type Target;
        fn map_to(self) -> Self::Target;
    }

    struct Wrapper<T> {
        val: T,
    }

    impl<U> Mappable for Wrapper<U> {
        type Target = U;
        fn map_to(self) -> U {
            self.val
        }
    }

    trait Chainable {
        fn chain(self) -> <Self as Mappable>::Target where Self: Mappable;
    }

    impl<T> Chainable for Wrapper<T> {
        fn chain(self) -> bool where Self: Mappable {
                          ^^^^ Expected type T, found type bool
                          ^^^^ expected type bool, found type T
                          ~~~~ expected bool because of return type
            self.map_to()
            ~~~~~~~~~~~~~ T returned here
        }
    }

    fn main() {
        let _ = Wrapper { val: 1 };
    }
    "#;
    check_errors(src);
}

/// A fully generic object type (bare `T`) has no real impl matching it, so the projection
/// must still resolve through the assumed `where` clause impl.
#[test]
fn fully_generic_object_projection_uses_assumed_impl() {
    let src = r#"
    trait Mappable {
        type Target;
        fn map_to(self) -> Self::Target;
    }

    struct Wrapper<T> {
        val: T,
    }

    impl<U> Mappable for Wrapper<U> {
        type Target = U;
        fn map_to(self) -> U {
            self.val
        }
    }

    fn map_it<T>(x: T) -> <T as Mappable>::Target where T: Mappable {
        x.map_to()
    }

    fn main() {
        let w: Wrapper<u32> = Wrapper { val: 5 };
        let r: u32 = map_it(w);
        assert(r == 5);
    }
    "#;
    assert_no_errors(src);
}

/// When the object type still contains an unbound type variable, a real impl and an assumed impl
/// may bind it differently. As in Rust, the single assumed impl is selected, so `_` becomes `T`
/// and the projection stays `<Wrapper<T> as Foo>::Bar` rather than the real impl's `u8`.
#[test]
fn assumed_impl_is_selected_over_real_impl_for_unbound_type_variable() {
    let src = r#"
    trait Foo {
        type Bar;
    }

    struct Wrapper<T> {
        val: T,
    }

    impl Foo for Wrapper<u32> {
        type Bar = u8;
    }

    pub fn f<T>() where Wrapper<T>: Foo {
        let _x: <Wrapper<_> as Foo>::Bar = 0;
                                           ^ Expected type <Wrapper<T> as Foo>::Bar, found type Field
    }

    fn main() {
        let _ = Wrapper { val: 1 };
    }
    "#;
    check_errors(src);
}

/// Two assumed impls that bind an unbound type variable differently are ambiguous.
#[test]
fn ambiguous_assumed_impls_with_unbound_type_variable_still_error() {
    let src = r#"
    trait Foo {
        type Bar;
    }

    struct Wrapper<T> {
        val: T,
    }

    impl Foo for Wrapper<u32> {
        type Bar = u8;
    }

    pub fn f<T, U>() where Wrapper<T>: Foo, Wrapper<U>: Foo {
        let _x: <Wrapper<_> as Foo>::Bar = 0;
                               ^^^ Multiple trait impls match the object type `Wrapper<_>`
                               ~~~ Ambiguous impl
    }

    fn main() {
        let _ = Wrapper { val: 1 };
    }
    "#;
    check_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11538>
#[test]
fn associated_constant_can_reference_generic_from_trait_bound() {
    let src = r#"
    pub trait E {
        let x: u32;
    }

    pub struct A<F> {
        pub f: F,
    }

    impl<X: E> E for A<X> {
        let x: u32 = X::x;
    }

    fn main() {}
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11538>
#[test]
fn associated_constant_in_return_type_with_generic_impl_forwarding() {
    let src = r#"
    pub struct A<F> { pub f: F }

    pub trait E {
        let x: u32;
        fn g() -> str<Self::x>;
    }

    impl<F: E> E for A<F> {
        let x: u32 = F::x;

        fn g() -> str<Self::x> {
            F::g()
        }
    }

    fn main() {}
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11562>
/// `M::Key` resolves through a grandparent chain: A: B, B: C, type Key on C.
#[test]
fn associated_type_of_generic_resolves_through_grandparent() {
    let src = r#"
    trait Level1 {
        type Key;
    }

    trait Level2: Level1 {}

    trait Level3: Level2 {}

    struct Data {}
    impl Level1 for Data { type Key = Field; }
    impl Level2 for Data {}
    impl Level3 for Data {}

    fn use_key<M: Level3>(_m: M, _k: M::Key) {}

    fn main() {
        use_key(Data {}, 42);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11562>
/// Diamond inheritance: both paths to the same associated type should not cause ambiguity.
/// C inherits from A and B, both of which inherit from Base which defines Key.
#[test]
fn associated_type_of_generic_diamond_inheritance() {
    let src = r#"
    trait Base {
        type Key;
    }

    trait Left: Base {}
    trait Right: Base {}

    trait Child: Left + Right {}

    struct S {}
    impl Base for S { type Key = Field; }
    impl Left for S {}
    impl Right for S {}
    impl Child for S {}

    fn use_key<M: Child>(_m: M, _k: M::Key) {}

    fn main() {
        use_key(S {}, 1);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11562>
/// `M::Key` from a parent trait used in an impl method signature and body.
#[test]
fn associated_type_of_generic_in_impl_method() {
    let src = r#"
    trait HasKey {
        type Key;
    }

    trait Lookup: HasKey {}

    struct Processor {}

    impl Processor {
        fn process<M: Lookup>(_m: M, key: M::Key) -> M::Key {
            key
        }
    }

    struct Map {}
    impl HasKey for Map { type Key = Field; }
    impl Lookup for Map {}

    fn main() {
        assert(Processor::process(Map {}, 42) == 42);
    }
    "#;
    assert_no_errors(src);
}

/// Regression test for <https://github.com/noir-lang/noir/issues/11562>
/// Ambiguous associated type: M has bounds on two unrelated traits that each define Key.
/// This should produce a clear error.
#[test]
fn associated_type_of_generic_ambiguous_from_multiple_traits() {
    let src = r#"
    trait Foo {
        type Key;
    }

    trait Bar {
        type Key;
    }

    pub fn ambiguous<M>(_m: M, _k: M::Key) where M: Foo + Bar {}
                                   ^^^^^^ Multiple applicable items in scope
                                   ~~~~~~ Multiple traits which provide `Key` are implemented and in scope: `Bar`, `Foo`
    fn main() {}
    "#;
    check_errors(src);
}

// Regression test for https://github.com/noir-lang/noir/issues/11655
#[test]
fn self_method_call_on_trait_impl_for_unknown_trait() {
    let src = r#"
    impl Unknown for Field {
         ^^^^^^^ Trait Unknown not found
        fn unknown() {
            Self::method()
                  ^^^^^^ No method named 'method' found for type 'Field'
        }
    }
    "#;
    check_errors(src);
}

// Regression test for https://github.com/noir-lang/noir/issues/11562
#[test]
fn associated_type_on_parent_and_child() {
    let src = r#"
    trait KeyType {
        type Key;
    }

    trait Lookup: KeyType {
        type Key;
    }

    fn find<M: Lookup>(m: M, key: M::Key) {}
       ^^^^ unused function find
       ~~~~ unused function
                       ^ unused variable m
                       ~ unused variable
                             ^^^ unused variable key
                             ~~~ unused variable
                                  ^^^^^^ Multiple applicable items in scope
                                  ~~~~~~ Multiple traits which provide `Key` are implemented and in scope: `KeyType`, `Lookup`
    "#;
    check_errors(src);
}

#[test]
fn associated_type_conflict_with_parent() {
    let src = r#"
    trait KeyType {
        type Key;
    }

    pub trait Lookup: KeyType {
        type Key;

        fn find(_: Self::Key) {}
                   ^^^^^^^^^ Multiple applicable items in scope
                   ~~~~~~~~~ Multiple traits which provide `Key` are implemented and in scope: `KeyType`, `Lookup`
    }
    "#;
    check_errors(src);
}

/// Diamond inheritance with a generic parameter: M: B + C where B shadows Key from A,
/// and C inherits Key from A. `M::Key` is ambiguous.
#[test]
fn associated_type_diamond_ambiguity_on_generic() {
    let src = r#"
    trait A {
        type Key;
    }

    trait B: A {
        type Key;
    }

    trait C: A {}

    pub fn find<M>(_m: M, _k: M::Key) where M: B + C {}
                              ^^^^^^ Multiple applicable items in scope
                              ~~~~~~ Multiple traits which provide `Key` are implemented and in scope: `A`, `B`
    fn main() {}
    "#;
    check_errors(src);
}

/// Regression test: associated constant with mismatched type between trait and impl
/// used to crash the compiler with `unreachable!` in `resolve_trait_item` when
/// accessed from a comptime block.
#[test]
fn associated_constant_type_mismatch_does_not_crash() {
    let src = r#"
    trait Serialize {
        let N: Field;
    }

    impl Serialize for Field {
        let N: u32 = 1;
            ^ The numeric generic is not of type `Field`
            ~ expected `Field`, found `u32`
    }

    fn main() {
        comptime {
            let _x = <Field as Serialize>::N;
                      ^^^^^^^^^^^^^^^^^^ No method or constant named `N` found in impl due to prior type error
        }
    }
    "#;
    check_errors(src);
}

/// Regression test for https://github.com/noir-lang/noir/issues/9430
#[test]
fn explicit_type_annotation_matches_trait_method_call_with_associated_constant() {
    let src = r#"
    trait Serialize {
        let N: u32;

        fn serialize(self) -> [u32; N];
    }

    impl Serialize for u32 {
        let N: u32 = 1;

        fn serialize(self) -> [u32; Self::N] {
            [self; 1]
        }
    }

    impl<let N: u32, T: Serialize> Serialize for [T; N] {
        let N: u32 = <T as Serialize>::N * N;

        fn serialize(self) -> [u32; Self::N] {
            [0; Self::N]
        }
    }

    pub struct CompressedString<let N: u32> {
        value: [u32; N],
    }

    impl<let N: u32> Serialize for CompressedString<N> {
        let N: u32 = N;

        fn serialize(self) -> [u32; Self::N] {
            let _: [u32; N] = self.value.serialize();
            [0; Self::N]
        }
    }

    fn main() {}
    "#;
    assert_no_errors(src);
}

/// Regression test for https://github.com/noir-lang/noir/issues/9430.
/// Variant where the leaf impl's associated constant is `5` and the user's
/// let-binding annotation is wrong (it writes `[u32; N]` but the method
/// actually returns `[u32; 5 * N]`). With eager resolution `<T as Serialize>::N`
/// is bound to `5` before the let-annotation unification, so the user gets a
/// clear length mismatch pointing at the `(N * 5)` shape that the method
/// actually returns.
#[test]
fn explicit_type_mismatch_at_trait_method_call_with_non_unit_associated_constant() {
    let src = r#"
    trait Serialize {
        let N: u32;

        fn serialize(self) -> [u32; N];
    }

    impl Serialize for u32 {
        let N: u32 = 5;

        fn serialize(self) -> [u32; Self::N] {
            [self; 5]
        }
    }

    impl<let N: u32, T: Serialize> Serialize for [T; N] {
        let N: u32 = <T as Serialize>::N * N;

        fn serialize(self) -> [u32; Self::N] {
            [0; Self::N]
        }
    }

    pub struct CompressedString<let N: u32> {
        value: [u32; N],
    }

    impl<let N: u32> Serialize for CompressedString<N> {
        let N: u32 = <[u32; N] as Serialize>::N;

        fn serialize(self) -> [u32; Self::N] {
            let _: [u32; N] = self.value.serialize();
                              ^^^^^^^^^^^^^^^^^^^^^^ Expected type [u32; N], found type [u32; (N * 5)]
            [0; Self::N]
        }
    }

    fn main() {}
    "#;
    check_errors(src);
}

/// Regression test for https://github.com/noir-lang/noir/issues/9430.
/// Variant where the leaf impl's associated constant is `0`. Eager resolution
/// binds `<T as Serialize>::N` to `0`, so the impl method's instantiated return
/// type is `[u32; (N * 0)]`, which the canonicalizer reduces to `[u32; 0]` and
/// unifies with the user's `[u32; 0]` annotation.
#[test]
fn explicit_type_at_trait_method_call_with_zero_associated_constant() {
    let src = r#"
    trait Serialize {
        let N: u32;

        fn serialize(self) -> [u32; N];
    }

    impl Serialize for u32 {
        let N: u32 = 0;

        fn serialize(self) -> [u32; Self::N] {
            []
        }
    }

    impl<let N: u32, T: Serialize> Serialize for [T; N] {
        let N: u32 = <T as Serialize>::N * N;

        fn serialize(self) -> [u32; Self::N] {
            [0; Self::N]
        }
    }

    pub struct CompressedString<let N: u32> {
        value: [u32; N],
    }

    impl<let N: u32> Serialize for CompressedString<N> {
        let N: u32 = <[u32; N] as Serialize>::N;

        fn serialize(self) -> [u32; Self::N] {
            let _: [u32; 0] = self.value.serialize();
            [0; Self::N]
        }
    }

    fn main() {}
    "#;
    assert_no_errors(src);
}

/// The associated type a path call returns is decided by a trait constraint. That constraint is
/// solved when the result's type is needed, so the result can be used right away.
#[test]
fn associated_type_returned_by_path_call_is_known_when_the_result_is_used() {
    let src = r#"
    pub trait Tr {
        type Out;
        fn mk() -> Self::Out;
        fn mk2(self) -> Self::Out;
    }

    pub struct K {}
    impl Tr for K {
        type Out = (u8, u16);
        fn mk() -> (u8, u16) { (1, 2) }
        fn mk2(self) -> (u8, u16) { (3, 4) }
    }

    pub struct G<let N: u32> {}
    impl<let N: u32> Tr for G<N> {
        type Out = [u8; N];
        fn mk() -> [u8; N] { [5; N] }
        fn mk2(self) -> [u8; N] { [6; N] }
    }

    trait Size { fn size(self) -> u32; }
    impl<let N: u32> Size for [u8; N] { fn size(self) -> u32 { N } }

    pub struct B {}
    impl Tr for B {
        type Out = bool;
        fn mk() -> bool { true }
        fn mk2(self) -> bool { true }
    }

    fn bt<T: Tr>() -> T::Out { T::mk() }

    fn bound_with_associated_type<T: Tr<Out = (u8, u16)>>(t: T) -> u16 { Tr::mk2(t).1 }

    fn main() {
        let _: u16 = <K as Tr>::mk().1;
        let a = <K as Tr>::mk();
        let _: u16 = a.1;
        let _: u16 = Tr::mk2(K {}).1;
        let _: u16 = bt::<K>().1;
        let _: u32 = <G<3> as Tr>::mk().size();
        let _: u8 = <G<3> as Tr>::mk()[0];
        let _: u32 = Tr::mk2(G::<3> {}).size();
        let _: u16 = bound_with_associated_type(K {});
        let f = <K as Tr>::mk;
        let _: u16 = f().1;
        let mut b = <G<3> as Tr>::mk();
        b[0] = 1;
        let (_, c) = <K as Tr>::mk();
        let _: u16 = c;
        let _: u8 = <B as Tr>::mk() as u8;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn trait_associated_constant_global_uses_placeholder_statement() {
    use crate::hir::def_map::ModuleDefId;
    use crate::hir_def::stmt::HirStatement;

    let src = r#"
    pub trait Foo {
        let N: u32;
    }

    impl Foo for u32 {
        let N: u32 = 0u32;
    }

    fn main() {}
    "#;

    let context = assert_no_errors(src);

    let mut found_trait_constant_global = false;
    for def_map in context.def_maps.values() {
        for (_, module_data) in def_map.modules().iter() {
            for module_def in module_data.definitions().definitions() {
                if let ModuleDefId::GlobalId(global_id) = module_def {
                    let info = context.def_interner.get_global(*global_id);
                    if info.ident.as_str() == "N" {
                        match context.def_interner.statement(&info.let_statement) {
                            HirStatement::TraitAssociatedConstant => {
                                found_trait_constant_global = true;
                            }
                            HirStatement::Let(_) => {} // the impl-side let is fine
                            other => panic!("unexpected statement for global N: {other:?}"),
                        }
                    }
                }
            }
        }
    }
    assert!(
        found_trait_constant_global,
        "expected at least one global named N backed by HirStatement::TraitAssociatedConstant",
    );
}

#[test]
fn trait_associated_constant_duplicate_is_an_error() {
    let src = r#"
    pub trait Foo {
        let N: u32;
            ~ First definition found here
        let N: u8;
            ^ Duplicate definitions of trait associated item with name N found
            ~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn duplicate_trait_function_is_an_error() {
    let src = r#"
    pub trait MyTrait {
        fn SomeFunc();
           ~~~~~~~~ First definition found here
        fn SomeFunc();
           ^^^^^^^^ Duplicate definitions of trait associated item with name SomeFunc found
           ~~~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn duplicate_trait_associated_type_is_an_error() {
    let src = r#"
    pub trait MyTrait {
        type SomeType;
             ~~~~~~~~ First definition found here
        type SomeType;
             ^^^^^^^^ Duplicate definitions of trait associated item with name SomeType found
             ~~~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn trait_associated_constant_and_function_with_same_name_is_an_error() {
    let src = r#"
    pub trait MyTrait {
        let MyItem: u32;
            ~~~~~~ First definition found here
        fn MyItem();
           ^^^^^^ Duplicate definitions of trait associated item with name MyItem found
           ~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn trait_function_and_associated_constant_with_same_name_is_an_error() {
    let src = r#"
    pub trait MyTrait {
        fn MyItem();
           ~~~~~~ First definition found here
        let MyItem: u32;
            ^^^^^^ Duplicate definitions of trait associated item with name MyItem found
            ~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn trait_associated_type_and_constant_with_same_name_is_an_error() {
    let src = r#"
    pub trait Trait {
        type Tralala;
             ~~~~~~~ First definition found here
        let Tralala: u32;
            ^^^^^^^ Duplicate definitions of trait associated item with name Tralala found
            ~~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn trait_associated_constant_and_type_with_same_name_is_an_error() {
    let src = r#"
    pub trait Trait {
        let Tralala: u32;
            ~~~~~~~ First definition found here
        type Tralala;
             ^^^^^^^ Duplicate definitions of trait associated item with name Tralala found
             ~~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn trait_associated_type_and_function_with_same_name_is_an_error() {
    let src = r#"
    pub trait Trait {
        type Tralala;
             ~~~~~~~ First definition found here
        fn Tralala();
           ^^^^^^^ Duplicate definitions of trait associated item with name Tralala found
           ~~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn trait_function_and_associated_type_with_same_name_is_an_error() {
    let src = r#"
    pub trait Trait {
        fn Tralala();
           ~~~~~~~ First definition found here
        type Tralala;
             ^^^^^^^ Duplicate definitions of trait associated item with name Tralala found
             ~~~~~~~ Second definition found here
    }
    "#;
    check_errors(src);
}

#[test]
fn resolves_associated_constant_shorthand_on_generic_trait() {
    let src = r#"
    trait Foo<T> {
        let CONST: u32;
    }

    pub struct Bar {}

    impl Foo<u8> for Bar {
        let CONST: u32 = 8;
    }

    fn main() {
        let _: u32 = Bar::CONST;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_constant_shorthand_on_generic_trait_is_ambiguous_with_multiple_impls() {
    let src = r#"
    trait Foo<T> {
        let CONST: u32;
    }

    pub struct Bar {}

    impl Foo<u8> for Bar {
                     ~~~ candidate `Foo<u8>` defined here
        let CONST: u32 = 8;
    }

    impl Foo<u16> for Bar {
                      ~~~ candidate `Foo<u16>` defined here
        let CONST: u32 = 16;
    }

    fn main() {
        let _: u32 = Bar::CONST;
                          ^^^^^ Multiple `impl`s of `Foo` apply to `Bar`
    }
    "#;
    check_errors(src);
}

#[test]
fn associated_constant_shorthand_on_generic_impl_uses_the_type_arguments() {
    let src = r#"
    pub trait Tr<let M: u32> { let C: u32; }
    pub struct G<let N: u32> {}
    impl<let N: u32> Tr<N> for G<N> { let C: u32 = N * 10; }
    fn main() -> pub u32 { G::<7>::C }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        70
    }
    ");
}

#[test]
fn associated_constant_shorthand_on_generic_impl_is_ambiguous_with_another_impl() {
    let src = r#"
    pub trait Tr<let M: u32> { let C: u32; }
    pub struct G<let N: u32> {}
    impl<let N: u32> Tr<N> for G<N> { let C: u32 = N * 10; }
                               ~~~~ candidate `Tr<N>` defined here
    impl Tr<5> for G<7> { let C: u32 = 1; }
                   ~~~~ candidate `Tr<5>` defined here
    fn main() -> pub u32 { G::<7>::C }
                                   ^ Multiple `impl`s of `Tr` apply to `G<7>`
    "#;
    check_errors(src);
}

#[test]
fn elided_bounded_associated_type_does_not_wildcard_match_unrelated_type() {
    // `where T: Foo` elides `Foo`'s bounded associated type `Bar: Baz`, so the
    // elaborator synthesizes an implicit generic for it and assumes `<T as Foo>::Bar: Baz`.
    // That assumed bound must be keyed on the rigid associated-type generic, not on a
    // bindable type variable. Otherwise the assumed `Baz` impl wildcard-matches the
    // unrelated `u32` query from `needs_baz`, binding the synthetic generic to `u32` and
    // misreporting the failure at the call site instead of in `caller`'s body.
    let src = r#"
    pub trait Baz { fn baz() -> u32; }
    pub trait Foo {
        type Bar: Baz;
        fn make_bar(self) -> Self::Bar;
    }

    fn needs_baz<X>(_x: X) -> u32 where X: Baz { X::baz() }

    fn caller<T>(_t: T) -> u32 where T: Foo {
        needs_baz(5_u32)
        ^^^^^^^^^ No matching impl found for `u32: Baz`
        ~~~~~~~~~ No impl for `u32: Baz`
    }

    pub struct S {}
    impl Baz for S { fn baz() -> u32 { 2 } }
    pub struct M {}
    impl Foo for M {
        type Bar = S;
        fn make_bar(self) -> S { S {} }
    }

    fn main() {
        let m: M = M {};
        let _ = caller(m);
    }
    "#;
    check_errors(src);
}

#[test]
fn cyclic_associated_type() {
    let src = r#"
    trait Foo {
        type Bar;
    }

    impl Foo for () {
        type Bar = Self::Bar;
                   ^^^^^^^^^ Binding `<() as Foo>::Bar` here to the `_` inside would create a cyclic type
                   ~~~~~~~~~ Cyclic types have unlimited size and are prohibited in Noir
    }

    fn main() { }
    "#;
    check_errors(src);
}

#[test]
fn associated_type_bound_is_assumed_in_trait_default_method() {
    // Regression test for https://github.com/noir-lang/noir/issues/8601
    // The bound on `Foo::E` (`type E: Bar`) should be assumed for `<T as Foo>::E`
    // inside `Baz`'s default method body, so `bar_method` resolves.
    let src = "
    pub trait Foo {
        type E: Bar;
        fn bar(self) -> Self::E;
    }

    pub trait Bar {
        fn bar_method(self);
    }

    pub trait Baz<T>
    where
        T: Foo,
    {
        fn baz(t: T) {
            let bar = t.bar();
            bar.bar_method();
        }
    }

    fn main() {}
    ";
    assert_no_errors(src);
}

// Two `where` bounds naming one trait at different ordered generics — `T: Foo<u8>` and
// `T: Foo<u32>` — are distinct bounds, each carrying its own associated types. The assumed
// trait-impl entry the compiler records for one must stay untouched when the other is
// registered, so a projection through either reads the associated type its own bound states.

#[test]
fn sibling_bounds_on_one_trait_keep_their_own_associated_types() {
    // `<T as Foo<u8>>::Assoc` is `u8`. If registering `T: M32b` — whose implied
    // `Foo<u32, Assoc = u32>` is already satisfied by `T: M32a` — writes onto the `Foo<u8>`
    // entry instead, the projection becomes `u32` and the body no longer type-checks.
    let src = "
    pub trait Foo<A> {
        type Assoc;
    }

    pub trait M8: Foo<u8, Assoc = u8> {}
    pub trait M32a: Foo<u32, Assoc = u32> {}
    pub trait M32b: Foo<u32, Assoc = u32> {}

    pub struct S {}

    impl Foo<u8> for S {
        type Assoc = u8;
    }
    impl Foo<u32> for S {
        type Assoc = u32;
    }
    impl M8 for S {}
    impl M32a for S {}
    impl M32b for S {}

    pub fn u8_assoc<T>(x: <T as Foo<u8>>::Assoc) -> u8
    where
        T: M8,
        T: M32a,
        T: M32b,
    {
        x
    }

    fn main() {
        let _ = u8_assoc::<S>(7);
    }
    ";
    assert_no_errors(src);
}

#[test]
fn super_trait_bound_stays_findable_beside_a_sibling_bound_on_the_same_trait() {
    // `T: M8` supplies `Foo<u8, Assoc = u8>`. The blanket impl satisfies the `Foo<u32>` bound
    // beside it, so registering that bound reconciles rather than pushing a new entry; it must
    // reconcile into a `Foo<u32>` entry and leave `Foo<u8>`'s findable by `Foo::<u8>::get`.
    let src = "
    pub trait Foo<A> {
        type Assoc;
        fn get(self) -> Self::Assoc;
    }

    impl<U> Foo<u32> for U {
        type Assoc = u32;

        fn get(self) -> u32 {
            4294967295
        }
    }

    pub trait M8: Foo<u8, Assoc = u8> {}

    pub struct S {}

    impl Foo<u8> for S {
        type Assoc = u8;

        fn get(self) -> u8 {
            7
        }
    }
    impl M8 for S {}

    pub fn f<T>(x: T) -> u8
    where
        T: M8,
        T: Foo<u32, Assoc = u32>,
    {
        Foo::<u8>::get(x)
    }

    fn main() {
        let _ = f(S {});
    }
    ";
    assert_no_errors(src);
}

#[test]
fn repeating_a_bound_does_not_change_a_sibling_bounds_associated_type() {
    // The repeated `T: Foo<u8, Assoc = u8>` is satisfied by the bound above it, so it is
    // reconciled into an existing entry. That entry must be the `Foo<u8>` one, not the
    // `Foo<u32>` one listed first, which `Foo::<u32>::get` still reads.
    let src = "
    pub trait Foo<A> {
        type Assoc;
        fn get(self) -> Self::Assoc;
    }

    pub struct S {}

    impl Foo<u32> for S {
        type Assoc = u32;

        fn get(self) -> u32 {
            4294967295
        }
    }
    impl Foo<u8> for S {
        type Assoc = u8;

        fn get(self) -> u8 {
            7
        }
    }

    pub fn f<T>(x: T) -> u32
    where
        T: Foo<u32, Assoc = u32>,
        T: Foo<u8, Assoc = u8>,
        T: Foo<u8, Assoc = u8>,
    {
        Foo::<u32>::get(x)
    }

    fn main() {
        let _ = f(S {});
    }
    ";
    assert_no_errors(src);
}

#[test]
fn sibling_bound_on_one_trait_is_rejected_when_it_makes_the_body_ill_typed() {
    // The counterpart of the test above: `f` promises `u8` but returns `<T as Foo<u32>>::Assoc`,
    // which is `u32`. Collapsing the repeated `Foo<u8>` bound onto the `Foo<u32>` entry would
    // rebind that projection to `u8` and let this ill-typed program through `nargo check`.
    let src = r#"
    pub trait Foo<A> {
        type Assoc;
        fn get(self) -> Self::Assoc;
    }

    pub struct S {}

    impl Foo<u32> for S {
        type Assoc = u32;

        fn get(self) -> u32 {
            4294967295
        }
    }
    impl Foo<u8> for S {
        type Assoc = u8;

        fn get(self) -> u8 {
            7
        }
    }

    pub fn f<T>(x: T) -> u8
    where
        T: Foo<u32, Assoc = u32>,
        T: Foo<u8, Assoc = u8>,
        T: Foo<u8, Assoc = u8>,
    {
        Foo::<u32>::get(x)
        ^^^^^^^^^^^^^^^ No matching impl found for `T: Foo<u32, Assoc = u8>`
        ~~~~~~~~~~~~~~~ No impl for `T: Foo<u32, Assoc = u8>`
    }

    fn main() {
        let _ = f(S {});
    }
    "#;
    check_errors(src);
}

#[test]
fn sibling_bounds_on_one_trait_without_an_overlapping_impl() {
    // Control for the tests above: here neither `Foo<u32>` bound is satisfiable at registration
    // time, so no reconciliation is attempted at all and two entries are pushed. This shape
    // must keep compiling however the reconciliation path changes.
    let src = "
    pub trait Foo<A> {
        type Assoc;
        fn get(self) -> Self::Assoc;
    }

    pub trait M8: Foo<u8, Assoc = u8> {}

    pub struct S {}

    impl Foo<u8> for S {
        type Assoc = u8;

        fn get(self) -> u8 {
            7
        }
    }
    impl Foo<u32> for S {
        type Assoc = u32;

        fn get(self) -> u32 {
            4294967295
        }
    }
    impl M8 for S {}

    pub fn f<T>(x: T) -> u8
    where
        T: M8,
        T: Foo<u32, Assoc = u32>,
    {
        Foo::<u8>::get(x)
    }

    fn main() {
        let _ = f(S {});
    }
    ";
    assert_no_errors(src);
}

#[test]
fn comptime_self_associated_constant_uses_impl_generics() {
    let src = r#"
    pub trait Trait {
        let N: u32;

        fn foo() -> u32;
    }

    struct Foo<let A: u32, let B: u32> {}

    impl<let A: u32, let B: u32> Trait for Foo<A, B> {
        let N: u32 = A + B;

        fn foo() -> u32 {
            Self::N
        }
    }

    fn main() {
        comptime {
            assert_eq(Foo::<10, 20>::foo(), 30);
        }
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn comptime_as_trait_associated_constant_uses_function_generics() {
    let src = r#"
    pub trait Trait {
        let N: u32;
    }

    struct Foo<let A: u32> {}

    impl<let A: u32> Trait for Foo<A> {
        let N: u32 = A * 2;
    }

    fn double<let M: u32>() -> u32 {
        <Foo<M> as Trait>::N
    }

    fn main() {
        comptime {
            assert_eq(double::<3>(), 6);
        }
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_bound_mentioning_self_is_checked_for_each_impl() {
    let src = r#"
    trait Conv<T> {}
    trait Foo {
        type Out: Conv<Self>;
    }
    pub struct A {}
    pub struct S {}
    pub struct W {}
    impl Conv<W> for A {}
    impl Foo for W {
        type Out = A;
    }
    impl Foo for S {
        type Out = A;
             ^^^ No matching impl found for `A: Conv<S>`
             ~~~ No impl for `A: Conv<S>`
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_bound_mentioning_trait_generic_is_checked_with_impl_arguments() {
    let src = r#"
    trait Bound<T> {}
    trait Foo<T> {
        type Output: Bound<T>;
    }
    pub struct Out {}
    pub struct MyType {}
    impl Bound<u32> for Out {}
    impl Foo<u32> for MyType {
        type Output = Out;
    }
    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn associated_type_bound_mentioning_self_is_assumed_for_the_bounded_type() {
    let src = r#"
    trait Conv<T> {
        fn conv(self) -> Field;
    }
    trait Foo {
        type Out: Conv<Self>;
    }
    pub struct Item {}
    pub struct Wide {}
    impl Conv<Wide> for Item {
        fn conv(self) -> Field { 1 }
    }
    impl Foo for Wide {
        type Out = Item;
    }
    fn needs_conv<X, O: Conv<X>>(o: O) -> Field {
        o.conv()
    }
    pub fn run<X: Foo>(o: X::Out) -> Field {
        needs_conv::<X, X::Out>(o)
    }
    pub fn pin<X: Foo>(o: X::Out) -> Field {
        needs_conv::<Wide, X::Out>(o)
        ^^^^^^^^^^^^^^^^^^^^^^^^^^ No matching impl found for `<X as Foo>::Out: Conv<Wide>`
        ~~~~~~~~~~~~~~~~~~~~~~~~~~ No impl for `<X as Foo>::Out: Conv<Wide>`
    }
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn associated_type_bound_mentioning_self_dispatches_per_bounded_type() {
    let src = r#"
    trait Conv<T> {
        fn conv(self) -> Field;
    }
    trait Foo {
        type Out: Conv<Self>;
    }
    struct A {
        v: Field,
    }
    struct B {
        v: Field,
    }
    struct S {}
    struct W {}
    impl Conv<W> for B {
        fn conv(self) -> Field {
            self.v
        }
    }
    impl Conv<S> for A {
        fn conv(self) -> Field {
            assert(self.v != 100);
            self.v
        }
    }
    impl Conv<W> for A {
        fn conv(self) -> Field {
            self.v
        }
    }
    impl Foo for W {
        type Out = B;
    }
    impl Foo for S {
        type Out = A;
    }
    fn run<X: Foo>(_x: X, o: X::Out) -> Field {
        o.conv()
    }
    fn main(v: Field) -> pub Field {
        run(W {}, B { v: 0 }) + run(S {}, A { v })
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0(v$l0: Field) -> pub Field {
        (run$f1({
            ()
        }, {
            let v$l1 = 0;
            (v$l1)
        }) + run$f2({
            ()
        }, {
            let v$l2 = v$l0;
            (v$l2)
        }))
    }
    fn run$f1(_x$l3: (), o$l4: (Field,)) -> Field {
        conv$f3(o$l4)
    }
    fn run$f2(_x$l5: (), o$l6: (Field,)) -> Field {
        conv$f4(o$l6)
    }
    fn conv$f3(self$l7: (Field,)) -> Field {
        self$l7.0
    }
    fn conv$f4(self$l8: (Field,)) -> Field {
        assert((self$l8.0 != 100));;
        self$l8.0
    }
    ");
}

#[test]
fn impl_method_matches_bound_on_associated_type_of_another_bound() {
    let src = "
    trait Bar { type T; }
    trait Baz { type U; }
    trait Foo { fn foo<B>(b: B) where B: Bar, <B as Bar>::T: Baz; }
    impl Foo for Field { fn foo<B>(_: B) where B: Bar, <B as Bar>::T: Baz {} }
    fn main() {}
    ";
    assert_no_errors(src);
}

#[test]
fn impl_method_matches_bound_on_associated_type_of_a_later_bound() {
    let src = "
    trait Bar { type T; }
    trait Baz { type U; }
    trait Foo { fn foo<B>(b: B) where <B as Bar>::T: Baz, B: Bar; }
    impl Foo for Field { fn foo<B>(_: B) where <B as Bar>::T: Baz, B: Bar {} }
    fn main() {}
    ";
    assert_no_errors(src);
}

#[test]
fn impl_method_matches_bound_with_associated_type_of_another_bound_as_argument() {
    let src = "
    trait Bar { type T; }
    trait Qux<X> { type U; }
    trait Foo { fn foo<B, C>(b: B, c: C) where B: Bar, C: Qux<<B as Bar>::T>; }
    impl Foo for Field { fn foo<B, C>(_: B, _: C) where B: Bar, C: Qux<<B as Bar>::T> {} }
    fn main() {}
    ";
    assert_no_errors(src);
}

#[test]
fn impl_method_pinning_associated_type_of_another_bound_is_stricter_than_trait() {
    let src = "
    trait Bar { type T; }
    trait Baz { type U; }
    trait Foo { fn foo<B>(b: B) where B: Bar, <B as Bar>::T: Baz; }
                   ~~~ definition of `foo` from trait
    impl Foo for Field { fn foo<B>(_: B) where B: Bar, <B as Bar>::T: Baz<U = u8> {} }
                                                                      ^^^ impl has stricter requirements than trait
                                                                      ~~~ impl has extra requirement `<B as Bar>::T: Baz<U = u8>`
    fn main() {}
    ";
    check_errors(src);
}

#[test]
fn impl_used_before_it_is_finished_needs_its_where_clause() {
    let src = r#"
    trait B {}
    trait C { type T; }
    pub struct W {}
    pub struct S {}
    impl C for S { type T = <W as C>::T; }
                                  ^ No matching impl found for `W: B`
                                  ~ No impl for `W: B`
    impl C for W where W: B { type T = u8; }
                          ^ No matching impl found for `W: B`
                          ~ No impl for `W: B`
    fn main() {}
    "#;
    check_errors(src);
}

#[test]
fn impl_used_before_it_is_finished_applies_when_its_where_clause_holds() {
    let src = r#"
    trait B {}
    trait C { let N: u32; }
    pub struct W {}
    pub struct S {}
    impl C for S { let N: u32 = <W as C>::N; }
    impl C for W where W: B { let N: u32 = 5; }
    impl B for W {}
    fn main() -> pub u32 { <S as C>::N }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        5
    }
    ");
}

#[test]
fn associated_constant_shorthand_on_generic_impl_of_non_generic_trait_uses_the_type_arguments() {
    let src = r#"
    pub trait Tr { let C: u32; }
    pub struct G<let N: u32> {}
    impl<let N: u32> Tr for G<N> { let C: u32 = N * 10; }
    fn main() -> pub u32 { G::<7>::C }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        70
    }
    ");
}

#[test]
fn associated_constant_shorthand_inside_generic_impl_uses_its_own_type_arguments() {
    let src = r#"
    pub trait HasBits { let BITS: u32; fn bits_of_eight() -> u32; }
    pub struct UInt<let N: u32> {}
    impl<let N: u32> HasBits for UInt<N> {
        let BITS: u32 = N;
        fn bits_of_eight() -> u32 { UInt::<8>::BITS }
    }
    fn main() -> pub u32 { UInt::<16>::bits_of_eight() }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        bits_of_eight$f1()
    }
    fn bits_of_eight$f1() -> u32 {
        8
    }
    ");
}

#[test]
fn associated_constant_shorthand_inside_generic_impl_uses_its_own_type_arguments_at_comptime() {
    let src = r#"
    pub trait HasBits { let BITS: u32; fn bits_of_eight() -> u32; }
    pub struct UInt<let N: u32> {}
    impl<let N: u32> HasBits for UInt<N> {
        let BITS: u32 = N;
        fn bits_of_eight() -> u32 { UInt::<8>::BITS }
    }
    fn main() -> pub u32 { comptime { UInt::<16>::bits_of_eight() } }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        8
    }
    ");
}

#[test]
fn associated_constant_type_path_inside_generic_impl_uses_its_own_type_arguments() {
    let src = r#"
    pub trait HasBits { let BITS: u32; fn bits_of_eight() -> u32; }
    pub struct UInt<let N: u32> {}
    impl<let N: u32> HasBits for UInt<N> {
        let BITS: u32 = N;
        fn bits_of_eight() -> u32 { <UInt<8>>::BITS }
    }
    fn main() -> pub u32 { UInt::<16>::bits_of_eight() }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        bits_of_eight$f1()
    }
    fn bits_of_eight$f1() -> u32 {
        8
    }
    ");
}

#[test]
fn associated_constant_type_path_inside_generic_impl_uses_its_own_type_arguments_at_comptime() {
    let src = r#"
    pub trait HasBits { let BITS: u32; fn bits_of_eight() -> u32; }
    pub struct UInt<let N: u32> {}
    impl<let N: u32> HasBits for UInt<N> {
        let BITS: u32 = N;
        fn bits_of_eight() -> u32 { <UInt<8>>::BITS }
    }
    fn main() -> pub u32 { comptime { UInt::<16>::bits_of_eight() } }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        8
    }
    ");
}

#[test]
fn associated_constant_type_path_of_generic_impl_outside_the_impl() {
    let src = r#"
    pub trait HasBits { let BITS: u32; }
    pub struct UInt<let N: u32> {}
    impl<let N: u32> HasBits for UInt<N> {
        let BITS: u32 = N;
    }
    fn bits<let M: u32>() -> u32 { <UInt<M>>::BITS }
    fn main() -> pub u32 { <UInt<11>>::BITS + bits::<5>() }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        (11 + bits$f1())
    }
    fn bits$f1() -> u32 {
        5
    }
    ");
}

/// An associated type a call returns can already be known to be numeric (through `a + 1`) when a
/// method is called on it, and the call's constraint still decides which numeric type it is.
#[test]
fn numeric_associated_type_result_is_known_when_a_method_is_called_on_it() {
    let src = r#"
    pub trait Tr { type Out; fn mk() -> Self::Out; }
    pub struct K {}
    impl Tr for K { type Out = u8; fn mk() -> u8 { 7 } }
    fn make<T: Tr>() -> T::Out { T::mk() }
    trait Byte { fn tag(self) -> u32; }
    impl Byte for u8 { fn tag(self) -> u32 { self as u32 } }
    trait Word { fn tag(self) -> u32; }
    impl Word for u16 { fn tag(self) -> u32 { self as u32 } }
    fn main() {
        let a = make::<K>();
        let _ = a + 1;
        let _: u32 = a.tag();
    }
    "#;
    assert_no_errors(src);
}

/// When the call already says which impl it uses (`make::<K>()`, `<K as Tr>::mk()`), its
/// associated type is that impl's from the start, so a mismatch is reported as one.
#[test]
fn associated_type_of_a_fully_known_trait_is_the_impls_at_the_call() {
    let src = r#"
    pub trait Tr { type Out; fn mk() -> Self::Out; }
    pub struct K {}
    impl Tr for K { type Out = u8; fn mk() -> u8 { 7 } }
    fn make<T: Tr>() -> T::Out { T::mk() }
    fn main() {
        let _a: u16 = make::<K>();
                      ^^^^^^^^^^^ Expected type u16, found type u8
        let _b: u16 = <K as Tr>::mk();
                      ^^^^^^^^^^^^^^^ Expected type u16, found type u8
    }
    "#;
    check_errors(src);
}

/// `K: Tr<_>` has two candidates here: `Tr<u8>`, and `Tr<T>` for any `T: Foo`. Whether the second
/// applies isn't known when the call is checked, so no impl is chosen for it then, and the
/// annotation that follows picks `Tr<u16>`.
#[test]
fn method_call_keeps_trait_argument_open_while_an_impl_where_clause_is_undecided() {
    let src = r#"
    trait Foo { fn make() -> Self; }
    impl Foo for u16 { fn make() -> u16 { 2 } }

    trait Tr<T> { fn mk(self) -> T; }
    pub struct K {}
    impl Tr<u8> for K { fn mk(self) -> u8 { 1 } }
    impl<T> Tr<T> for K where T: Foo { fn mk(self) -> T { T::make() } }

    fn main() {
        let x = K {}.mk();
        let _y: u16 = x;
    }
    "#;
    assert_no_errors(src);
}

#[test]
fn path_call_keeps_trait_argument_open_while_an_impl_where_clause_is_undecided() {
    let src = r#"
    trait Foo { fn make() -> Self; }
    impl Foo for u16 { fn make() -> u16 { 2 } }

    trait Tr<T> { fn mk(self) -> T; }
    pub struct K {}
    impl Tr<u8> for K { fn mk(self) -> u8 { 1 } }
    impl<T> Tr<T> for K where T: Foo { fn mk(self) -> T { T::make() } }

    fn main() {
        let x = Tr::mk(K {});
        let _y: u16 = x;
    }
    "#;
    assert_no_errors(src);
}

/// Nothing decides between `Tr<u8>` and `Tr<T> where T: Foo`, so the call needs an annotation,
/// as in Rust (E0283). Choosing `Tr<u8>` because it is the only impl whose where clause is known
/// to hold would make the choice depend on the order constraints are checked in.
#[test]
fn method_call_with_an_undecided_where_clause_needs_an_annotation() {
    let src = r#"
    trait Foo { fn make() -> Self; }
    impl Foo for u16 { fn make() -> u16 { 2 } }

    trait Tr<T> { fn mk(self) -> T; }
    pub struct K {}
    impl Tr<u8> for K { fn mk(self) -> u8 { 1 } }
    impl<T> Tr<T> for K where T: Foo { fn mk(self) -> T { T::make() } }

    fn main() {
        let _x = K {}.mk();
                 ^^^^^^^ Object type is unknown in method call
                 ~~~~~~~ Type must be known by this point to know which method to call
    }
    "#;
    check_errors(src);
}

const IMPLS_DECIDED_BY_WHERE_CLAUSES: &str = r#"
    trait Bar {}
    impl Bar for u64 {}
    trait Baz {}
    impl Baz for u8 {}

    trait Check<U> { fn check(self, u: U, y: Field); }
    struct A {}
    impl Check<u8> for A { fn check(self, _u: u8, y: Field) { assert(y == 1); } }
    impl<U> Check<U> for A where U: Bar { fn check(self, _u: U, _y: Field) {} }

    trait Conv<U> { fn conv(self, u: U) -> Field; }
    struct W {}
    impl Conv<u64> for W { fn conv(self, _u: u64) -> Field { 10 } }
    impl<U> Conv<U> for W where U: Baz { fn conv(self, _u: U) -> Field { 20 } }
    "#;

/// `x` could be `u8` (for `impl Check<u8>`) or `u64` (for the impl whose where clause is
/// `U: Bar`). Nothing decides between them, so neither impl is chosen for it and `x` defaults to
/// `Field`, which neither applies to. Swapping the two statements gives the same errors.
#[test]
fn check_first_does_not_choose_the_impl_for_an_unannotated_integer() {
    let main = r#"
    fn main(y: Field) -> pub Field {
        let x = 5;
        A {}.check(x, y);
        ^^^^^^^^^^ No matching impl found for `U: Bar`
        ~~~~~~~~~~ No impl for `U: Bar`
        W {}.conv(x)
        ^^^^^^^^^ No matching impl found for `U: Baz`
        ~~~~~~~~~ No impl for `U: Baz`
    }
    "#;
    check_errors(&format!("{IMPLS_DECIDED_BY_WHERE_CLAUSES}{main}"));
}

#[test]
fn conv_first_does_not_choose_the_impl_for_an_unannotated_integer() {
    let main = r#"
    fn main(y: Field) -> pub Field {
        let x = 5;
        let r = W {}.conv(x);
                ^^^^^^^^^ No matching impl found for `U: Baz`
                ~~~~~~~~~ No impl for `U: Baz`
        A {}.check(x, y);
        ^^^^^^^^^^ No matching impl found for `U: Bar`
        ~~~~~~~~~~ No impl for `U: Bar`
        r
    }
    "#;
    check_errors(&format!("{IMPLS_DECIDED_BY_WHERE_CLAUSES}{main}"));
}

#[test]
fn annotated_integer_chooses_the_impl_that_applies() {
    let main = r#"
    fn main(y: Field) -> pub Field {
        let x: u8 = 5;
        A {}.check(x, y);
        let z: u64 = 5;
        A {}.check(z, y);
        W {}.conv(x) + W {}.conv(z)
    }
    "#;
    assert_no_errors(&format!("{IMPLS_DECIDED_BY_WHERE_CLAUSES}{main}"));
}

/// A call's argument decides the trait argument (`2_u16` makes it `Tr<u16>`), and with it which
/// impl applies and so its associated type.
#[test]
fn trait_argument_decided_by_a_call_argument_is_known_before_the_impl_is_chosen() {
    let src = r#"
    trait Foo {}
    impl Foo for u16 {}
    trait Tr<T> {
        type Out;
        fn mk(self, x: T) -> Self::Out;
    }
    struct K {}
    impl Tr<u8> for K {
        type Out = u8;
        fn mk(self, _x: u8) -> u8 { 1 }
    }
    impl<T> Tr<T> for K where T: Foo {
        type Out = bool;
        fn mk(self, _x: T) -> bool { true }
    }
    fn main() {
        let k = K {};
        let a: bool = Tr::mk(k, 2_u16);
        let b: u8 = Tr::mk(k, 3_u8);
        let c: bool = k.mk(4_u16);
        let d: u8 = k.mk(5_u8);
        let _ = (a, b, c, d);
    }
    "#;
    assert_no_errors(src);
}

/// An impl's associated constant can name the constant of a generic impl declared after it.
#[test]
fn associated_constant_names_a_generic_impl_declared_later() {
    let src = r#"
    trait C { let N: u32; }
    struct S {}
    impl C for S { let N: u32 = <[u8; 3] as C>::N; }
    impl<let M: u32> C for [u8; M] { let N: u32 = M * 2; }
    fn main() -> pub u32 { <S as C>::N }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        6
    }
    ");
}

/// An impl's associated type can name the type of a generic impl declared after it, including
/// one written in terms of that impl's generics.
#[test]
fn associated_type_names_a_generic_impl_declared_later() {
    let src = r#"
    trait C { type T; }
    struct S {}
    struct W<Y> {}
    impl C for S { type T = <W<u8> as C>::T; }
    impl<Y> C for W<Y> { type T = Y; }
    fn main() -> pub u8 {
        let x: <S as C>::T = 7;
        x
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u8 {
        let x$l0 = 7;
        x$l0
    }
    ");
}

/// An impl is matched only where its where clause holds, also while it isn't collected yet.
#[test]
fn associated_constant_of_an_impl_declared_later_needs_its_where_clause() {
    let src = r#"
    trait B {}
    trait C { let N: u32; }
    struct W {}
    struct S {}
    impl C for S { let N: u32 = <W as C>::N; }
                                      ^ No matching impl found for `W: B`
                                      ~ No impl for `W: B`
    impl C for W where W: B { let N: u32 = 5; }
                          ^ No matching impl found for `W: B`
                          ~ No impl for `W: B`
    fn main() -> pub u32 { <S as C>::N }
    "#;
    check_errors(src);
}

/// `W: Conv<_>` has two candidates: `Conv<[u8]>`, and `Conv<U>` where `Wb<U>: Baz`. That where
/// clause can't be decided yet, because the only `Baz` impl has a where clause of its own on the
/// array's element type. So no impl is chosen until the argument makes `U` an array.
#[test]
fn where_clause_undecided_one_level_down_waits_for_the_call_argument() {
    let src = r#"
    pub struct Wb<T> { t: T }
    trait Qux {}
    impl Qux for u8 {}
    trait Baz {}
    impl<V, let N: u32> Baz for Wb<[V; N]> where V: Qux {}
    trait Conv<U> { fn conv(self, u: U) -> Field; }
    pub struct W {}
    impl Conv<[u8]> for W { fn conv(self, _u: [u8]) -> Field { 10 } }
    impl<U> Conv<U> for W where Wb<U>: Baz { fn conv(self, _u: U) -> Field { 20 } }
    fn main() -> pub Field {
        let x: [u8; 3] = [1, 2, 3];
        W {}.conv(x)
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub Field {
        let x$l0 = [1, 2, 3];
        conv$f1({
            ()
        }, x$l0)
    }
    fn conv$f1(self$l1: (), _u$l2: [u8; 3]) -> Field {
        20
    }
    ");
}

/// As above, but `Wb<U>: Baz` can't be decided yet because two `Baz` impls match it.
#[test]
fn where_clause_with_several_matching_impls_waits_for_the_call_argument() {
    let src = r#"
    pub struct Wb<T> { t: T }
    trait Baz {}
    impl Baz for Wb<u8> {}
    impl Baz for Wb<u16> {}
    trait Conv<U> { fn conv(self, u: U) -> Field; }
    pub struct W {}
    impl Conv<u64> for W { fn conv(self, _u: u64) -> Field { 10 } }
    impl<U> Conv<U> for W where Wb<U>: Baz { fn conv(self, _u: U) -> Field { 20 } }
    fn main() -> pub Field {
        let x: u8 = 5;
        W {}.conv(x)
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub Field {
        let x$l0 = 5;
        conv$f1({
            ()
        }, x$l0)
    }
    fn conv$f1(self$l1: (), _u$l2: u8) -> Field {
        20
    }
    ");
}

/// An associated constant whose value reads a global that reads another constant of the same
/// impl. There is no cycle: `N` is `G`, which is `M`, which is `1`.
#[test]
fn associated_constant_reads_a_global_that_reads_another_constant_of_the_same_impl() {
    let src = r#"
    trait HasN { let N: u32; let M: u32; }
    struct Foo {}
    impl HasN for Foo {
        let N: u32 = G;
        let M: u32 = 1;
    }
    global G: u32 = <Foo as HasN>::M;
    fn main() -> pub u32 { <Foo as HasN>::N }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        1
    }
    ");
}

/// A real cycle between an associated constant and a global is an error.
#[test]
fn associated_constant_and_global_that_read_each_other() {
    let src = r#"
    trait HasN { let N: u32; }
    struct Foo {}
    impl HasN for Foo { let N: u32 = G; }
                                     ^ expected type, found global `G`
    global G: u32 = <Foo as HasN>::N;
                     ^^^^^^^^^^^ Invalid numeric generic
                     ~~~~~~~~~~~ Expected a constant, but found `error`
                     ^^^^^^^^^^^ Global failed to evaluate
    fn main() -> pub u32 { <Foo as HasN>::N }
    "#;
    check_errors(src);
}

/// Reading one associated constant of an impl doesn't resolve its other constants first:
/// `Bar::A` reads `Foo::B` while `Foo::A`, through `G`, reads `Bar::A`.
#[test]
fn reading_an_associated_constant_resolves_only_that_constant() {
    let src = r#"
    trait HasN { let A: u32; let B: u32; }
    struct Bar {}
    struct Foo {}
    impl HasN for Bar { let A: u32 = <Foo as HasN>::B; let B: u32 = 2; }
    impl HasN for Foo { let A: u32 = G; let B: u32 = 1; }
    global G: u32 = <Bar as HasN>::A;
    fn main() -> pub u32 { <Foo as HasN>::A }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        1
    }
    ");
}

/// A global evaluated while `Foo`'s impl is collected calls a method of `Bar`'s impl, which isn't
/// collected yet, so its methods aren't known.
#[test]
fn global_calls_a_method_of_an_impl_declared_later() {
    let src = r#"
    trait T { let J: u32; fn f() -> u32; }
    struct Foo {}
    struct Bar {}
    impl T for Foo { let J: u32 = G; fn f() -> u32 { 3 } }
                                  ^ expected type, found global `G`
    impl T for Bar { let J: u32 = 1; fn f() -> u32 { 5 } }
    global G: u32 = <Bar as T>::f();
                     ^^^^^^^^ Cannot call `f` before its trait impl is defined
                     ~~~~~~~~ This is evaluated at compile time while trait impls are being defined. Declaring the impl earlier avoids this
                    ^^^^^^^^^^^^^^^ Global failed to evaluate
    fn main() -> pub u32 { <Foo as T>::J }
    "#;
    check_errors(src);
}

/// The same program with `Bar`'s impl declared first.
#[test]
fn global_calls_a_method_of_an_impl_declared_earlier() {
    let src = r#"
    trait T { let J: u32; fn f() -> u32; }
    struct Foo {}
    struct Bar {}
    impl T for Bar { let J: u32 = 1; fn f() -> u32 { 5 } }
    impl T for Foo { let J: u32 = G; fn f() -> u32 { 3 } }
    global G: u32 = <Bar as T>::f();
    fn main() -> pub u32 { <Foo as T>::J }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub u32 {
        5
    }
    ");
}

/// A call returning an associated type that its impl sets to `bool` is a `bool` operand of a
/// bitwise operator, whatever the other operand is.
#[test]
fn bool_associated_type_result_is_a_bitwise_operand() {
    let src = r#"
    trait Tr { type A; fn first(self) -> Self::A; }
    struct S { m0: bool }
    impl Tr for S { type A = bool; fn first(self) -> bool { self.m0 } }
    fn g<P: Tr>(p: P) -> P::A { p.first() }
    fn main(x: bool) -> pub bool {
        let a = g(S { m0: x }) | false;
        let b = false | g(S { m0: x });
        let c = g(S { m0: x }) & true;
        let d = g(S { m0: x }) ^ g(S { m0: x });
        let mut e = g(S { m0: x });
        e |= g(S { m0: x });
        a & b & c & d & e
    }
    "#;
    assert_no_errors(src);
}

/// A call returning an associated type that its impl sets to `bool` is still not a valid operand of
/// an operator `bool` doesn't support.
#[test]
fn bool_associated_type_result_is_not_a_shift_operand() {
    let src = r#"
    trait Tr { type A; fn first(self) -> Self::A; }
    struct S { m0: bool }
    impl Tr for S { type A = bool; fn first(self) -> bool { self.m0 } }
    fn g<P: Tr>(p: P) -> P::A { p.first() }
    fn main(x: bool) -> pub bool {
        g(S { m0: x }) << false
        ^^^^^^^^^^^^^^^^^^^^^^^ No implementation for `bool << bool`
    }
    "#;
    check_errors(src);
}

/// `g` leaves `x.foo()` to be resolved at monomorphization. Searching for the `Foo` impl solves
/// `U` through the where clause of the `Conv<W>` impl, so `U` in the body of `foo` is `Field`.
#[test]
fn impl_generic_solved_through_a_nested_where_clause_at_monomorphization() {
    let src = r#"
    pub struct Wrap<V> {}

    trait Mk {
        type Out;
        fn mk() -> Self::Out;
    }

    impl Mk for u8 {
        type Out = Field;
        fn mk() -> Field {
            7
        }
    }

    trait Conv<W> {
        fn conv(self) -> W;
    }

    impl<V, W> Conv<W> for Wrap<V> where V: Mk<Out = W> {
        fn conv(self) -> W {
            V::mk()
        }
    }

    trait Getter {
        type Out;
    }

    impl<V> Getter for Wrap<V> {
        type Out = Field;
    }

    trait Foo {
        fn foo(self) -> Field;
    }

    impl<T, U> Foo for T where T: Conv<U>, T: Getter<Out = U> {
        fn foo(self) -> Field {
            let u: U = self.conv();
            let _ = u;
            3
        }
    }

    fn g<X: Foo>(x: X) -> Field {
        x.foo()
    }

    fn main() -> pub Field {
        g(Wrap::<u8> {})
    }
    "#;
    let program = get_monomorphized(src).unwrap();
    insta::assert_snapshot!(program, @r"
    fn main$f0() -> pub Field {
        g$f1({
            ()
        })
    }
    fn g$f1(x$l0: ()) -> Field {
        foo$f2(x$l0)
    }
    fn foo$f2(self$l1: ()) -> Field {
        let u$l2 = conv$f3(self$l1);
        let _$l3 = u$l2;
        3
    }
    fn conv$f3(self$l4: ()) -> Field {
        mk$f4()
    }
    fn mk$f4() -> Field {
        7
    }
    ");
}

#[test]
fn placeholder_impl_associated_constant_type() {
    let src = r#"
    trait Tr {
        let N: u32;
    }

    pub struct Foo {}

    impl Tr for Foo {
        let N: _ = 3;
               ^ The placeholder `_` is not allowed in associated type definitions
               ^ Associated constants may only be a field or integer type
               ~ Only numeric constants are allowed
    }

    fn get<T: Tr>() -> u32 {
        T::N
    }

    fn main() {
        let _ = get::<Foo>();
    }
    "#;
    check_errors(src);
}
