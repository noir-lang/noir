//! Comptime calls of trait methods resolve the metas of the trait's methods and of every impl's
//! methods. These tests add impls between such calls, so that a later call reaches a method
//! whose meta is still pending.

use crate::test_utils::get_program_with_stdlib_dependency;
use crate::tests::assert_no_errors;

#[test]
fn comptime_trait_call_sees_impl_generated_after_an_earlier_call() {
    let src = r#"
    pub trait Tr {
        fn value(self) -> Field;
    }

    pub struct A {}
    pub struct B {}

    impl Tr for A {
        fn value(self) -> Field {
            1
        }
    }

    comptime fn get<T: Tr>(x: T) -> Field {
        x.value()
    }

    #[add_impl]
    pub comptime fn dummy() {}

    comptime fn add_impl(_f: FunctionDefinition) -> Quoted {
        assert_eq(get(A {}), 1);
        quote {
            impl Tr for B {
                fn value(self) -> Field {
                    2
                }
            }

            #[check]
            pub comptime fn dummy2() {}
        }
    }

    comptime fn check(_f: FunctionDefinition) {
        assert_eq(get(A {}), 1);
        assert_eq(get(B {}), 2);
    }

    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn comptime_trait_call_before_between_and_after_generated_impls() {
    let src = r#"
    pub trait Tr {
        fn value(self) -> Field;

        fn doubled(self) -> Field {
            self.value() * 2
        }
    }

    pub struct A {}
    pub struct B {}
    pub struct C {}

    impl Tr for A {
        fn value(self) -> Field {
            1
        }
    }

    comptime fn get<T: Tr>(x: T) -> Field {
        x.value() + x.doubled()
    }

    #[add_impl_for_b]
    pub comptime fn dummy() {}

    comptime fn add_impl_for_b(_f: FunctionDefinition) -> Quoted {
        assert_eq(get(A {}), 3);
        quote {
            impl Tr for B {
                fn value(self) -> Field {
                    2
                }
            }

            #[add_impl_for_c]
            pub comptime fn dummy2() {}
        }
    }

    comptime fn add_impl_for_c(_f: FunctionDefinition) -> Quoted {
        assert_eq(get(A {}), 3);
        assert_eq(get(B {}), 6);
        quote {
            impl Tr for C {
                fn value(self) -> Field {
                    3
                }

                fn doubled(self) -> Field {
                    0
                }
            }

            #[check]
            pub comptime fn dummy3() {}
        }
    }

    comptime fn check(_f: FunctionDefinition) {
        assert_eq(get(A {}), 3);
        assert_eq(get(B {}), 6);
        assert_eq(get(C {}), 3);
    }

    fn main() {}
    "#;
    assert_no_errors(src);
}

#[test]
fn comptime_trait_call_sees_generated_impl_of_dependency_trait() {
    let library = r#"
    pub trait Tr {
        fn value(self) -> Field;
    }

    pub struct A {}

    impl Tr for A {
        fn value(self) -> Field {
            1
        }
    }

    pub comptime fn get<T: Tr>(x: T) -> Field {
        x.value()
    }
    "#;
    let application = r#"
    use std::{A, Tr, get};

    pub struct B {}

    #[add_impl]
    pub comptime fn dummy() {}

    comptime fn add_impl(_f: FunctionDefinition) -> Quoted {
        assert_eq(get(A {}), 1);
        quote {
            impl Tr for B {
                fn value(self) -> Field {
                    2
                }
            }

            #[check]
            pub comptime fn dummy2() {}
        }
    }

    comptime fn check(_f: FunctionDefinition) {
        assert_eq(get(A {}), 1);
        assert_eq(get(B {}), 2);
    }

    fn main() {}
    "#;
    let errors = get_program_with_stdlib_dependency(library, application);
    assert!(errors.is_empty(), "Expected no errors, got: {errors:?}");
}
