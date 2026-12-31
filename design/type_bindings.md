# Type bindings and substitution

A `TypeBindings` map ([`hir_def/types.rs`](../compiler/noirc_frontend/src/hir_def/types.rs)) pairs
type variables with replacement types. Type checking builds one during each unification and
commits it with `Type::apply_type_bindings`. Instantiation builds one to replace a definition's
generics. Passes over an elaborated program, such as monomorphization, apply one with
`Type::substitute`.

## Substitution is one pass

`Type::substitute` replaces each type variable the map names with its replacement, and uses that
replacement as it is: it does not substitute inside it again. A type is therefore resolved all
the way through a map only when the map is **idempotent**: no replacement mentions a type
variable that the map replaces. With `'c := 'b` and `'b := 'a`, substituting `'c` gives `'b`,
not `'a`.

`Type::substitute_fully` repeats the substitution until nothing changes, and stops after one pass
more than there are bindings. The trait impl search in
[`node_interner/trait_impl.rs`](../compiler/noirc_frontend/src/node_interner/trait_impl.rs) reads
its bindings through it. Those bindings come from unification, so they are idempotent and one
pass gives the same result. The bound on the number of passes is defensive: it keeps the search
finite even if a map holds a cycle.

## Pending bindings stay idempotent

Unification does not bind a type variable straight away. `Type::try_unify` collects proposed
bindings in a map, and `Type::unify` commits them only if the whole unification succeeds, so a
failed unification leaves no trace.

Unifying two kinds (`Kind::unifies`) is a check made in the middle of a type unification, so it
binds nothing. Two numeric kinds unify along their types, which are `Field` or integer types, so
that never needs a binding. `Kind::unifies` asserts it (see
`failed_unification_leaves_no_numeric_kind_binding` in
[`hir_def/types.rs`](../compiler/noirc_frontend/src/hir_def/types.rs)).

The elaborator upholds this wherever a numeric kind comes from source: a numeric generic
(`let N: T`), a trait impl's associated constant and a numeric type alias (`type A: T = ...`).
An annotation that does not resolve to `Field` or an integer type, including an unbound type
variable from a `_` placeholder or a spliced `std::meta::typ::fresh_type_variable()`, is reported
and the kind's type becomes `Type::Error`, which unifies with anything without a binding. The
annotation is not inferred from how the item is used, because that inference would be a binding
made by kind unification.

Every binding unification proposes goes through `insert_pending_binding`, which keeps that map
idempotent:

- The new replacement must already be substituted against the map, so it names no type
  variable the map replaces.
- Each existing replacement that mentions the newly bound variable is substituted with the new
  replacement.
- A type variable is never bound twice. Replacing a pending binding would drop the equality it
  records, so that is a panic, not a silent overwrite.

Unification relies on the map being idempotent wherever it compares a type against the map:

- `try_bind_to` and `try_bind_to_polymorphic_int` resolve the type they are binding to through
  the map before checking whether it is the variable itself (binding a variable to itself is a
  no-op) and whether the variable occurs in it (an infinite type is a unification error). On a
  partly resolved type the first check misses a chain that leads back to the variable, and
  committing the map then binds the variable to itself.
- The arithmetic-generic rules in
  [`hir_def/types/unification.rs`](../compiler/noirc_frontend/src/hir_def/types/unification.rs)
  substitute the map into an `InfixExpr` before evaluating it. A partly resolved operand does
  not evaluate, and unification fails for an operator with no inverse to solve for, such as `%`.
- An impl search shares its map with the searches for the impl's where clauses, and
  monomorphization applies the resulting map with one-pass substitution (`with_bindings` in
  [`monomorphization/mod.rs`](../compiler/noirc_frontend/src/monomorphization/mod.rs)). A generic
  the impl solves through a nested where clause would otherwise stay an unbound variable in the
  impl body.

`insert_pending_binding` asserts that each new binding keeps the map idempotent. In debug builds,
`debug_assert_bindings_idempotent` checks a whole map where `Type::apply_type_bindings` commits it,
and where monomorphization computes and applies impl bindings (`compute_impl_bindings`,
`with_bindings`).

The tests in [`hir_def/types.rs`](../compiler/noirc_frontend/src/hir_def/types.rs)
(`unifying_type_variables_in_rotation_makes_them_one_type`,
`unifying_a_rotation_with_a_numeric_variable_keeps_every_equality`) unify three type variables
related in a rotation, which builds a chain of pending bindings, and check that every equality
survives. Source-level cases:

- [`tests/lambdas.rs`](../compiler/noirc_frontend/src/tests/lambdas.rs):
  `numeric_rotation_in_array_assignment_relates_every_closure_parameter`
- [`tests/arithmetic_generics.rs`](../compiler/noirc_frontend/src/tests/arithmetic_generics.rs):
  `arithmetic_generic_over_a_chain_of_unified_lengths`
- [`tests/traits/trait_associated_items.rs`](../compiler/noirc_frontend/src/tests/traits/trait_associated_items.rs):
  `impl_generic_solved_through_a_nested_where_clause_at_monomorphization`
