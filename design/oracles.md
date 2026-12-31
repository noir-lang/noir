# Accepted types restriction

- Oracles should be able to accept & return function types even though they are lowered into
field values during SSA. This is undocumented but shouldn't break anything. `println` currently
would break if it weren't allowed to accept functions.

# Modifier restrictions

- An `#[oracle(...)]` function must be `unconstrained` (an oracle is resolved by the external
oracle handler at runtime, which only happens in an unconstrained context).
- An `#[oracle(...)]` function cannot be `comptime`. An oracle is resolved at runtime, whereas a
`comptime` function is evaluated at compile time, so the two are fundamentally incompatible.
Without this restriction a `comptime` oracle could still be called at runtime from Brillig (its
empty body bypasses the usual "comptime functions are only callable at compile time" check),
which contradicts the meaning of `comptime`.

# Oracles in the comptime interpreter

- The comptime interpreter answers `print` and the `__debug*` oracles itself. Any other oracle is
handed to the `ComptimeOracleExecutor` in its `ComptimeIo`, if there is one; without one the call
is an `Unimplemented` error.
- Elaboration runs without an executor, so comptime code evaluated while compiling cannot reach an
oracle: the result of compilation must not depend on an external process.
- `nargo test` gives interpreted tests (`--force-comptime`, and `--coverage` for tests without
arguments) the same foreign call executor as executed tests: mocks, then `--oracle-resolver` if
given. An oracle that nothing answers gets no values back, as when the test is executed: that is
fine for an oracle returning unit, and fails the test for any other. A failed oracle call is a
test failure, not a compile error, and `NARGO_TEST_FOREIGN_CALL_LOG` and
`NARGO_IGNORE_TEST_FAILURES_FROM_FOREIGN_CALLS` apply as they do to executed tests.
- The executor sees the layout Brillig uses for foreign calls, so the same mocks and resolvers
serve both: a scalar is one `Single` param, an array or string one `Array` param of its
flattened elements, a vector a `Single` length followed by an `Array`, and a struct or tuple the
params of each of its fields in order. Results are read back with the same layout, guided by
the oracle's return type, and checked the way Brillig checks them (number of values, vector
semantic length), failing with the same messages so `should_fail_with` behaves the same.
