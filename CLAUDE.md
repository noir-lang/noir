# Noir Monorepo Development Guide

## Project Overview

Noir is a domain-specific language for SNARK proving systems (zero-knowledge proofs). The compiler is written in Rust and produces ACIR (Abstract Circuit Intermediate Representation), which can be consumed by any ACIR-compatible proving backend. The project also includes a CLI (`nargo`), LSP server, debugger, formatter, and JavaScript/WASM bindings.

## Architecture

### Compilation Pipeline

```
Source Code → [Lexing] → Tokens → [Parsing] → AST → [Name Resolution + Type Checking (Elaboration)] → HIR → [Monomorphization] → Monomorphized AST → [SSA Generation] → SSA → [SSA Optimizations] → ACIR/Brillig
```

### Workspace Structure

**Compiler** (`compiler/`):
- `noirc_frontend` — Lexer, parser, elaborator (name resolution + type checking), monomorphization. Entry point for the frontend pipeline.
- `noirc_evaluator` — SSA generation, SSA optimization passes, ACIR generation, Brillig generation. The middle/back-end.
- `noirc_driver` — Orchestrates the full compilation pipeline from source to artifacts.
- `fm` — File manager abstraction for source file handling.
- `noirc_errors` — Error reporting with source spans.

**ACVM** (`acvm-repo/`):
- `acir` — Circuit intermediate representation (analogous to LLVM IR for circuits).
- `brillig` — Bytecode format for unconstrained (non-deterministic) execution.
- `acvm` — Virtual machine that executes ACIR circuits.
- `brillig_vm` — Virtual machine that executes Brillig bytecode.
- `blackbox_solver`, `bn254_blackbox_solver` — Cryptographic primitives (hash functions, elliptic curve ops).

**Tooling** (`tooling/`):
- `nargo_cli` — Main CLI tool. Also hosts integration test harness (`tests/execute.rs`, `tests/stdlib-tests.rs`).
- `nargo` — Package manager core (dependency resolution, workspace handling).
- `lsp` — Language Server Protocol implementation.
- `nargo_fmt` — Code formatter.
- `noirc_abi` — ABI handling (conversion between JSON/TOML inputs and Noir types).

**Standard Library** (`noir_stdlib/`): Pure Noir implementations of stdlib functions (arrays, hashing, crypto, etc.).

### Test Programs

`test_programs/` contains integration test suites organized by expected outcome:
- `execution_success/` — Programs that should execute successfully (have `Prover.toml` inputs).
- `execution_failure/` — Programs that should fail at runtime.
- `compile_failure/` — Programs that should fail to compile.
- `compile_success_empty/` — Programs that compile to empty circuits.
- `compile_success_contract/` — Smart contract compilation tests.

Test cases are auto-generated from these directories by `tooling/nargo_cli/build.rs`.

### Key Patterns

- **Unsafe code is forbidden** (`#![forbid(unsafe_code)]` workspace-wide).
- **SSA passes** live in `compiler/noirc_evaluator/src/ssa/opt/` — each module has its own unit tests. See `.claude/skills/noir-ssa-tests/SKILL.md` for how to write them: a snapshot alone does not prove a pass is correct, so default to `assert_pass_does_not_affect_execution` (interprets the SSA before and after the pass) and pair it with `assert_ssa_snapshot!`.
- **Elaboration** (`compiler/noirc_frontend/src/elaborator/`) combines name resolution and type checking in a single pass.
- PRs are **squash-merged** into `master`.

### Code Comments

A code comment must stand on its own when read against the post-change state of the file. Do not reference transitions between states ("was a `debug_assert!`, now a plain `assert!`"), the current task or fix ("added for the Y flow"), or what the code used to do. That context belongs in the commit message and PR description, where it naturally lives alongside the diff. In the code it rots the moment the PR stops being recent, leaving a reader with a narrative they cannot verify.

Test: imagine cherry-picking this file into a fresh repository with no git history. If the comment would still make sense to that reader, keep it. If it only makes sense to someone who remembers the change that introduced it, move it to the commit message.

Explain why the code is needed, not the bug it fixes. A comment written alongside a fix tends to describe the broken behavior and then the repair, which only makes sense to someone who saw the code before the fix. Instead, state the requirement the code meets in terms of what it does now, and leave the bug to the regression test, the commit message and the PR description:

```rust
// BAD: describes the bug, then the fix
// An associated item the parent bound leaves out is a placeholder shared by every use of the
// trait, so it is matched with a fresh variable instead.

// GOOD: states why the code is the way it is
// An associated item the parent bound leaves out puts no requirement on the parent impl, so it
// is matched against a fresh variable.
```

Words such as "instead", "now", "no longer" or "anymore" in a new comment usually mean it is narrating a change. The same goes for a "rather than ..." that names what the code used to do.

## Design Decisions

The `design/` directory records specific design decisions for the Noir language, compiler, and
tooling (e.g. `design/comptime.md`, `design/oracles.md`). It is a record of why things work the
way they do, not user-facing documentation (that lives in `docs/docs`).

When changing a potentially niche or subtle part of the language, compiler, or tooling design:

- **Consult `design/` first.** Check whether a relevant decision is already recorded before
  changing behavior, the existing rationale may explain why the current design exists.
- **Keep it in sync.** If a change alters or invalidates a recorded decision, update the
  corresponding file in the same PR.
- **Record new decisions.** If a change introduces a non-obvious design decision that isn't
  captured anywhere, add it to the appropriate file in `design/` (or create a new one).

## Formal Verification (`fv/acir_lean`)

`fv/acir_lean` holds Lean proofs that ACIR circuits the compiler emits are not
underconstrained. The proofs are pinned to the compiler's actual output, so a
compiler change can turn their checks red without touching `fv/`:

| You changed | What can fail | Fix |
|---|---|---|
| `AcirContext`'s gadgets (`euclidean_division_var`, `truncate_var`, `more_than_eq_var`, ...), ACIR generation, `expand_signed_math`, or `acvm::compiler::optimize` | `integer_gadgets_match_lean_templates` (`cargo test -p noirc_evaluator --lib fv_`) | Its failure message names the changed sections. Corpus sections: `just fv-regen-corpus`. Other sections: update `fv/acir_lean/AcirLean/Templates/` and the proofs. |
| The SSA interpreter (`compiler/noirc_evaluator/src/ssa/interpreter/`) | `fv_semantics` (`cargo test -p noirc_evaluator --lib fv_semantics`) | The Lean meaning of SSA (`fv/acir_lean/AcirLean/Spec/SsaSemantics.lean`) must match the interpreter. Decide which side is right; fix the spec and proofs if it is the interpreter. |

`just fv-check` runs everything the `FV Lean` job runs. `fv/acir_lean/CLAUDE.md`
has the rules for working inside `fv/`, and `fv/acir_lean/README.md` lists
which files are reviewed. One of those rules applies to every PR: a change to
the reviewed Lean (`fv/acir_lean/AcirLean/Spec/` or `fv/acir_lean/Check.lean`)
must update `fv/acir_lean/REVIEWING.md`, the plain-English guide reviewers
read, in the same PR. `just fv-check` fails if it has fallen behind.

## Build & Development Commands

The project uses `just` as a task runner and `cargo` for Rust builds. Minimum Rust version: 1.100.0. Run `just --list` to see all available commands.

### Building

```bash
cargo build                          # Build default members (nargo_cli, artifact_cli, etc.)
cargo build -p noirc_frontend        # Build a specific crate
cargo build --release                # Release build
```

### Testing philosophy

**Red-green-refactor is the law.** Every feature and bug fix follows this cycle strictly:

1. **Red** — Write a failing test first. Run it. Watch it fail. If it doesn't fail, your test is wrong. The failure message must clearly describe what's broken — if you can't tell what went wrong from the output, rewrite the assertion.
2. **Green** — Write the minimum code to make the test pass. Not the "right" code. Not the "clean" code. The *least* code that turns red to green. Resist the urge to generalize.
3. **Refactor** — Now clean up. Extract helpers, rename, restructure — but only while tests stay green. If a refactor breaks a test, you went too far. Back up.
4. **Harden** — Ask: "what would break this?" Add that case. Repeat until you can't think of anything. Edge cases, error paths, boundary values, concurrent access.

Tests are never "done" — they grow with the system. The test file is the primary development artifact, not the implementation.

- Run the related tests after every change — **every** change.
- A PR without a failing-then-passing test is incomplete. No exceptions.
- When debugging, write a test that reproduces the bug **before** fixing it. The test is proof the bug existed and proof it's gone.
- **Never skip tests. Always fix.** If a refactor breaks tests, fix the tests — don't `t.Skip("TODO")` them. Broken tests that get skipped are invisible debt. If fixing requires significant rework, that's a signal the tests were brittle (testing implementation details instead of behavior). Reflect on why and write better tests.
- **Tests should survive refactors.** Test observable behavior (output SSA, return values/side-effects), not internal implementation (what state is stored in internal context variable). If changing an internal detail breaks 5 tests, those 5 tests were coupled to internals.

#### Testing (Rust / Noir)

```bash
just test                                              # Full test suite (uses cargo nextest)
cargo nextest run --workspace                          # Equivalent to above
cargo nextest run -p noirc_frontend                    # Tests for a specific crate
cargo nextest run -p nargo_cli --test execute           # Integration tests (execution)
cargo nextest run -p nargo_cli --test execute sha256    # Single integration test by name
cargo test -p nargo_cli --test stdlib-tests             # Noir stdlib tests
cargo test -p nargo_cli --test stdlib-tests -- run_stdlib_tests array  # Stdlib tests for one module
cargo test -p noir_ast_fuzzer --test smoke              # Fuzz tests (quick)
```

Integration tests use `insta` for snapshot testing. When adding new tests or changing outputs:
- Always use `insta::assert_snapshot!(actual, expected)` with the inlined expected snapshot, never with just one argument
- **Do NOT use `cargo insta review`** — it launches an interactive TUI that cannot be used from a CLI agent. Instead, read `.snap.new` files directly to review before accepting.
- `cargo insta accept` — accept all pending snapshots non-interactively
- `cargo insta accept --snapshot <pattern>` — accept specific snapshots
- `cargo insta test --accept -p <crate> --test-runner cargo-test -- <test_name>` — run a single test and accept its pending snapshot in one step, needed when the snapshot hasn't been generated yet since `cargo insta accept` alone only applies already-pending snapshots

##### Bug-fix PRs with snapshot-based regression tests

When fixing a bug that is caught by a snapshot assertion, split the work into **two commits** on the feature branch:

1. **Red commit** — add the regression test and accept the *buggy* snapshot (the output produced by the broken code). This commit exists purely so git history preserves a machine-readable fingerprint of what the bug looked like.
2. **Green commit** — apply the code fix, re-run the test, and accept the updated snapshot.

Do not squash these two commits locally. If the PR is squash-merged into `master` the record is lost from `master`, but it is still preserved in the PR's commit list on GitHub, which is good enough.

This only applies when the regression test uses a snapshot assertion. For regression tests that assert on concrete values (e.g. `assert_eq!`), a single red-then-green commit is fine — the failing assertion's expected/actual values already document the bug.

#### Testing (JavaScript/TypeScript)

**Never run `yarn test` from the project root — always cd into a specific package first.**

```bash
cd <package-name>
yarn test FILENAME                    # Run test file
yarn test FILENAME -t 'test-name'     # Run specific test
```

Before running JS tests, compile first:

```bash
yarn build                            # Full JS compilation
cd <package-name> && yarn build       # Or a specific package
```

### Formatting & Linting

```bash
# Rust
just format          # cargo fmt --all
just format-check    # Check without applying
just clippy          # cargo clippy (release mode, all targets)

# Noir
just format-noir     # Format Noir source files (stdlib + test programs)

# TypeScript/JavaScript
just lint            # ESLint
```

### Installing Dev Tools

```bash
just install-tools        # All tools (Rust + JS + Foundry)
just install-rust-tools   # nextest, insta, cargo-mutants
```

### Dependency Management

After modifying any `package.json`:

```bash
yarn install
```

## 🔀 Git & PR Guidelines

### Branch Naming

Prefix branches with author initials:

```
ab/feature-name
jd/fix-something
```

**Setting Author Initials:**
Configure your git initials for automatic branch naming:

```bash
# Local repository only
git config user.initials "jd"

# Global (all repositories)
git config --global user.initials "jd"
```

**How Claude Determines Author Initials:**

1. First checks `git config user.initials`
2. If not set, derives from `git config user.name` (e.g., "John Doe" → "jd")
3. Uses lowercase initials for branch names
4. Ask to set the user's initials for them if unset.

### Commit Messages - Conventional Commits

Follow [Conventional Commits v1.0.0](https://www.conventionalcommits.org/en/v1.0.0/)

**Supported types** (from `.github/workflows/pull-request-title.yml`):

- `fix`: Bug fixes
- `feat`: New features
- `chore`: Maintenance tasks

**Format**:

```
<type>(<scope>): <description>

[optional body]

[optional footer(s)]
```

### Branch Strategy

- **Primary development**: `master` branch (default PR target)
- **Default PR target**: `master` (unless specified otherwise)

### Breaking Changes

When introducing breaking changes:

1. **Include in PR description**: Clearly document the breaking changes

### CI Labels

Special labels to control CI behavior:

- **`bench-show`**: Print the comparisons of CI benchmarks between the PR commit and the base branch.

  - Use when you think that the PR will result in improvements/degradation of compilation time or memory usage.

### GitHub Actions

Third-party actions in `.github/workflows/` are pinned by full commit SHA with the human-readable version in a trailing comment, e.g. `uses: actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a # v7`. When updating an action, rewrite the reference to the new commit SHA rather than a mutable `@vN` tag, and keep the `# vN` comment in sync.

### Workflow Reminders

- ✅ Always compile before testing
- ✅ Run tests for modified code
- ✅ Use single-package commands when possible (faster)
- ❌ Never run `yarn test` from project root - always cd into package first

## Workflow Orchestration

### Plan Mode
- Enter plan mode for any non-trivial task (3+ steps, multi-file changes, or architectural decisions).
- Include verification steps in the plan upfront, not as an afterthought.
- If new information invalidates the plan: stop, update the plan, then continue.
- Write a crisp spec first when requirements are ambiguous (inputs/outputs, edge cases, success criteria).

### Subagent Strategy
- Use subagents to keep the main context clean and to parallelize: repo exploration, pattern discovery, test failure triage, dependency research.
- Give each subagent one focused objective and a concrete deliverable.
- Merge subagent outputs into a short, actionable synthesis before coding.

### Incremental Delivery
- Prefer thin vertical slices over big-bang changes.
- Land work in small, verifiable increments: implement, test, verify, then expand.
- When feasible, keep changes behind safe defaults or conditional checks.

### Verification Before "Done"
- Never mark a task complete without evidence: tests pass, lint/typecheck clean, build succeeds.
- Compare baseline vs changed behavior when relevant.

### Autonomous Bug Fixing
- When given a bug report: reproduce, isolate root cause, fix, add regression coverage, verify.
- Do not offload debugging work to the user unless truly blocked.
- If blocked, ask for one specific missing detail with a recommended default.

### Lessons Learned
- After any user correction or discovered mistake, add an entry to `tasks/lessons.md` capturing:
  - The failure mode, the detection signal, and a prevention rule.
- Review `tasks/lessons.md` at session start and before major refactors.
- This file acts as an evolving extension of CLAUDE.md for project-specific learnings.
