//! The `CommonSubexpressionOptimizer`: a meta-transformer which factors common subexpressions out
//! of a [`Circuit`] into intermediate witnesses, reducing the total number of opcodes.
//!
//! The name comes from its net effect. The sub-passes below collectively detect subexpressions that
//! the circuit computes more than once and bind each of them to a single intermediate witness, so
//! the value is constrained once and then reused. [`csat::CSatTransformer`] is the pass that *forms*
//! the candidate subexpressions (by slicing wide expressions into backend-width-sized chunks, caching
//! identical chunks so the same subexpression maps to the same witness), and
//! [`merge_expressions::MergeExpressionsOptimizer`] is the pass that *discards* the candidates which
//! turned out not to be common (those used in only two opcodes are merged back). What survives are the
//! genuinely shared subexpressions.
//!
//! ## On opcode "width"
//!
//! Several passes here are parameterized by a `width`. This is **not** a hard upper bound on the size
//! of an emitted opcode: ACIR places no limit on how many terms an `AssertZero` opcode may contain,
//! and proving backends are expected to handle linear combinations of unbounded width. The `width` is
//! a heuristic target that controls the granularity at which the [`csat::CSatTransformer`] slices
//! expressions, which in turn determines which subexpressions become reuse candidates. Because it is
//! only a target, an emitted opcode may legitimately exceed it — see [`csat::CSatTransformer`] for the
//! cases where this happens (e.g. an opcode whose sole unknown sits inside a multiplication term, which
//! cannot be sliced without making the circuit unsolvable). Solvability, checked by
//! [`crate::compiler::CircuitSimulator`], is the property these passes actually preserve; width is not.
//!
//! ## Sub-passes
//!
//! ### CSAT: slices `AssertZero` opcodes towards the backend's preferred width.
//!
//! For instance, with a width of 4, the `AssertZero` opcode `x1 + x2 + x3 + x4 + x5 - y = 0` is sliced using
//! 2 intermediate variables (z1, z2):
//! ```text
//! x1 + x2 + x3 = z1
//! x4 + x5 = z2
//! z1 + z2 - y = 0
//! ```
//! If x1,..x5 are inputs to the program, they are tagged as 'solvable', and would be used to compute the value of y.
//! If we generated the intermediate variable `x4 + x5 - y = z3` instead, we would get an unsolvable circuit because
//! that `AssertZero` opcode has two unknown values: y and z3.
//! So the CSAT transformation keeps track of which witnesses would be solved for each opcode in order to only generate
//! solvable intermediate variables. Identical slices are cached, so a subexpression appearing in several opcodes is
//! assigned a single shared intermediate witness — this is where the common subexpressions are formed.
//!
//! ### Eliminate intermediate variables
//!
//! The 'eliminate intermediate variables' pass will remove any intermediate variables (for instance created by the previous transformation)
//! that are used in exactly two `AssertZero` opcodes.
//! This results in arithmetic opcodes having linear combinations of potentially large width.
//! For instance if the intermediate variable is z1 and is only used in y:
//! ```text
//! z1 = x1 + x2 + x3
//! y = z1 + x4
//! ```
//! We remove it, undoing the work done during the CSAT transformation: `y = x1 + x2 + x3 + x4`.
//!
//! We do this because the backend is expected to handle linear combinations of 'unbounded width' in a more efficient way
//! than the 'CSAT transformation'.
//! However, it is worthwhile to keep an intermediate variable if it is used in more than two opcodes: that is precisely a
//! common subexpression, and materializing it once is cheaper than recomputing it in each opcode.
//!
//! ### `redundant_range`
//!
//! The 'range optimization' pass, from the optimizers module, will remove any redundant range opcodes.
use std::collections::{BTreeMap, HashMap};

use acir::{
    AcirField,
    circuit::{
        Circuit, Opcode,
        brillig::{BrilligFunctionId, BrilligInputs, BrilligOutputs},
        opcodes::{BlackBoxFuncCall, FunctionInput},
    },
    native_types::{Expression, Witness},
};

mod csat;
mod merge_expressions;

use csat::CSatTransformer;
use merge_expressions::MergeExpressionsOptimizer;

use tracing::info;

use super::RangeOptimizer;

/// We use multiple passes to stabilize the output in many cases
const DEFAULT_MAX_TRANSFORMER_PASSES: usize = 3;
const DEFAULT_EXPRESSION_WIDTH: usize = 4;

/// Applies backend specific optimizations to a [`Circuit`].
///
/// Accepts an injected `acir_opcode_positions` to allow transformations to be applied directly after optimizations.
///
/// Does multiple passes until the output stabilizes.
///
/// Pre-Conditions:
/// - General Optimizer must run before this pass,
///   when `max_transformer_passes_or_default.unwrap_or(DEFAULT_MAX_TRANSFORMER_PASSES)` is greater than 0
#[tracing::instrument(level = "trace", name = "transform_acir", skip(acir, acir_opcode_positions))]
pub(super) fn transform_internal<F: AcirField>(
    mut acir: Circuit<F>,
    mut acir_opcode_positions: Vec<usize>,
    brillig_side_effects: &BTreeMap<BrilligFunctionId, bool>,
    max_transformer_passes_or_default: Option<usize>,
) -> (Circuit<F>, Vec<usize>, bool) {
    if acir.opcodes.len() == 1 && matches!(acir.opcodes[0], Opcode::BrilligCall { .. }) {
        info!("Program is fully unconstrained, skipping transformation pass");
        return (acir, acir_opcode_positions, true);
    }

    // Allow multiple passes until we have stable output.
    // We use opcode count rather than a structural hash as the convergence signal,
    // because intermediate variables are created in step 1. to slice expressions towards the width
    // and then sometimes are removed in step 2. to benefit from the 'big-add' gates of the proving system.
    // Opcode count tracks the metric we actually care about.
    let mut prev_opcode_count = acir.opcodes.len();

    let mut opcode_count_stabilized = false;

    let max_transformer_passes =
        max_transformer_passes_or_default.unwrap_or(DEFAULT_MAX_TRANSFORMER_PASSES);

    // For most test programs it would be enough to loop here, but some of them
    // don't stabilize unless we also repeat the backend agnostic optimizations.
    for _ in 0..max_transformer_passes {
        info!("Number of opcodes {}", acir.opcodes.len());
        let (new_acir, new_acir_opcode_positions) =
            transform_internal_once(acir, acir_opcode_positions, brillig_side_effects);

        acir = new_acir;
        acir_opcode_positions = new_acir_opcode_positions;

        let new_opcode_count = acir.opcodes.len();

        if new_opcode_count == prev_opcode_count {
            opcode_count_stabilized = true;
            break;
        }
        prev_opcode_count = new_opcode_count;
    }

    (acir, acir_opcode_positions, opcode_count_stabilized)
}

/// Accepts an injected `acir_opcode_positions` to allow transformations to be applied directly after optimizations.
///
/// It first performs the 'CSAT transformation' in one pass, slicing wide expressions into intermediate variables.
/// Then it performs `eliminate_intermediate_variable()` which (re-)combines intermediate variables used only twice.
/// It concludes with a round of `replace_redundant_ranges()` which removes range checks made redundant by the previous pass.
///
/// Pre-Conditions:
/// - General Optimizer must run before this pass
#[tracing::instrument(
    level = "trace",
    name = "transform_acir_once",
    skip(acir, acir_opcode_positions)
)]
fn transform_internal_once<F: AcirField>(
    mut acir: Circuit<F>,
    acir_opcode_positions: Vec<usize>,
    brillig_side_effects: &BTreeMap<BrilligFunctionId, bool>,
) -> (Circuit<F>, Vec<usize>) {
    // 1. CSAT transformation
    // Process each opcode in the circuit by marking the solvable witnesses and slicing the AssertZero opcodes
    // towards the backend's preferred width by creating intermediate variables.
    // Knowing if a witness is solvable avoids creating un-solvable intermediate variables.
    let csat_span = tracing::trace_span!("csat_transformer").entered();
    let mut transformer = CSatTransformer::new(DEFAULT_EXPRESSION_WIDTH);
    for value in acir.circuit_arguments() {
        transformer.mark_solvable(value);
    }

    let mut new_acir_opcode_positions: Vec<usize> = Vec::with_capacity(acir_opcode_positions.len());
    // Optimize the assert-zero gates by slicing them towards the backend's preferred width and
    // creating intermediate variables when necessary
    let mut transformed_opcodes = Vec::new();

    let mut next_witness_index = max_witness(&acir).witness_index() + 1;
    // maps a normalized expression to the intermediate variable which represents the expression, along with its 'norm'
    // the 'norm' is simply the value of the first non-zero coefficient in the expression, taken from the linear terms, or quadratic terms if there is none.
    let mut intermediate_variables = csat::IntermediateVariables::<F>::default();
    for (index, opcode) in acir.opcodes.into_iter().enumerate() {
        match opcode {
            Opcode::AssertZero(arith_expr) => {
                let len = intermediate_variables.len();

                let arith_expr = transformer.transform(
                    arith_expr,
                    &mut intermediate_variables,
                    &mut next_witness_index,
                );

                let mut new_opcodes = Vec::new();
                for (g, (norm, w)) in intermediate_variables.iter().skip(len) {
                    // de-normalize
                    let mut intermediate_opcode = g * *norm;
                    // constrain the intermediate opcode to the intermediate variable
                    intermediate_opcode.linear_combinations.push((-F::one(), *w));
                    intermediate_opcode.sort();
                    new_opcodes.push(intermediate_opcode);
                }
                new_opcodes.push(arith_expr);
                for opcode in new_opcodes {
                    new_acir_opcode_positions.push(acir_opcode_positions[index]);
                    transformed_opcodes.push(Opcode::AssertZero(opcode));
                }
            }
            Opcode::BlackBoxFuncCall(ref func) => {
                for witness in func.get_outputs_vec() {
                    transformer.mark_solvable(witness);
                }

                new_acir_opcode_positions.push(acir_opcode_positions[index]);
                transformed_opcodes.push(opcode);
            }
            Opcode::MemoryInit { .. } => {
                // `MemoryInit` does not write values to the `WitnessMap`
                new_acir_opcode_positions.push(acir_opcode_positions[index]);
                transformed_opcodes.push(opcode);
            }
            Opcode::MemoryOp { ref op, .. } => {
                transformer.mark_solvable(op.value);
                new_acir_opcode_positions.push(acir_opcode_positions[index]);
                transformed_opcodes.push(opcode);
            }
            Opcode::BrilligCall { ref outputs, .. } => {
                for output in outputs {
                    match output {
                        BrilligOutputs::Simple(witness) => transformer.mark_solvable(*witness),
                        BrilligOutputs::Array(witnesses) => {
                            for witness in witnesses {
                                transformer.mark_solvable(*witness);
                            }
                        }
                    }
                }

                new_acir_opcode_positions.push(acir_opcode_positions[index]);
                transformed_opcodes.push(opcode);
            }
            Opcode::Call { ref outputs, .. } => {
                for witness in outputs {
                    transformer.mark_solvable(*witness);
                }

                // `Call` does not write values to the `WitnessMap`
                // A separate ACIR function should have its own respective `WitnessMap`
                new_acir_opcode_positions.push(acir_opcode_positions[index]);
                transformed_opcodes.push(opcode);
            }
        }
    }

    acir = Circuit {
        opcodes: transformed_opcodes,
        // The transformer does not add new public inputs
        ..acir
    };
    drop(csat_span);

    // 2. Eliminate intermediate variables, when they are used in exactly two arithmetic opcodes.
    let mut merge_optimizer = MergeExpressionsOptimizer::new();

    let (acir, new_acir_opcode_positions) =
        merge_optimizer.eliminate_intermediate_variable(acir, new_acir_opcode_positions);

    // 3. Remove redundant range constraints.
    // The `MergeOptimizer` can merge two witnesses which have range opcodes applied to them
    // so we run the `RangeOptimizer` afterwards to clear these up.
    let range_optimizer = RangeOptimizer::new(acir, brillig_side_effects);
    let (acir, new_acir_opcode_positions) =
        range_optimizer.replace_redundant_ranges(new_acir_opcode_positions);

    (acir, new_acir_opcode_positions)
}

/// Memoized field-element inverses for the sub-passes that scale expressions by a coefficient.
///
/// A modular inversion costs far more than a multiplication, and the same coefficients recur
/// throughout a circuit (e.g. constant matrices, powers of two), so each inverse is computed once.
/// Dividing by ±1 needs no inverse at all.
#[derive(Default)]
struct InverseCache<F: AcirField> {
    inverses: HashMap<F, F>,
}

impl<F: AcirField> InverseCache<F> {
    /// Returns `a⁻¹`, or zero if `a` is zero (as [`AcirField::inverse`] does).
    fn inverse(&mut self, a: F) -> F {
        *self.inverses.entry(a).or_insert_with(|| a.inverse())
    }

    /// Returns `numerator / denominator`, the same field element as the `/` operator.
    fn divide(&mut self, numerator: F, denominator: F) -> F {
        if denominator == F::one() {
            numerator
        } else if denominator == -F::one() {
            -numerator
        } else {
            numerator * self.inverse(denominator)
        }
    }
}

/// Find the witness with the highest ID in the circuit.
fn max_witness<F: AcirField>(circuit: &Circuit<F>) -> Witness {
    let mut witnesses = WitnessFolder::new(Witness::default(), |state, witness| {
        *state = witness.max(*state);
    });
    witnesses.fold_circuit(circuit);
    witnesses.into_state()
}

/// Fold all witnesses in a circuit.
struct WitnessFolder<S, A> {
    state: S,
    accumulate: A,
}

impl<S, A> WitnessFolder<S, A>
where
    A: Fn(&mut S, Witness),
{
    /// Create the folder with some initial state and an accumulator function.
    fn new(init: S, accumulate: A) -> Self {
        Self { state: init, accumulate }
    }

    /// Take the accumulated state.
    fn into_state(self) -> S {
        self.state
    }

    /// Add all witnesses from the circuit.
    fn fold_circuit<F: AcirField>(&mut self, circuit: &Circuit<F>) {
        self.fold_many(circuit.private_parameters.iter());
        self.fold_many(circuit.public_parameters.0.iter());
        self.fold_many(circuit.return_values.0.iter());
        for opcode in &circuit.opcodes {
            self.fold_opcode(opcode);
        }
    }

    /// Fold a witness into the state.
    fn fold(&mut self, witness: Witness) {
        (self.accumulate)(&mut self.state, witness);
    }

    /// Fold many witnesses into the state.
    fn fold_many<'w, I: Iterator<Item = &'w Witness>>(&mut self, witnesses: I) {
        for witness in witnesses {
            self.fold(*witness);
        }
    }

    /// Add witnesses from the opcode.
    fn fold_opcode<F: AcirField>(&mut self, opcode: &Opcode<F>) {
        match opcode {
            Opcode::AssertZero(expr) => {
                self.fold_expr(expr);
            }
            Opcode::BlackBoxFuncCall(call) => self.fold_blackbox(call),
            Opcode::MemoryOp { block_id: _, op } => {
                self.fold(op.index);
                self.fold(op.value);
            }
            Opcode::MemoryInit { block_id: _, init, block_type: _ } => {
                for witness in init {
                    self.fold(*witness);
                }
            }
            // We keep the display for a BrilligCall and circuit Call separate as they
            // are distinct in their functionality and we should maintain this separation for debugging.
            Opcode::BrilligCall { id: _, inputs, outputs, predicate } => {
                self.fold_expr(predicate);
                self.fold_brillig_inputs(inputs);
                self.fold_brillig_outputs(outputs);
            }
            Opcode::Call { id: _, inputs, outputs, predicate } => {
                self.fold_expr(predicate);
                self.fold_many(inputs.iter());
                self.fold_many(outputs.iter());
            }
        }
    }

    fn fold_expr<F: AcirField>(&mut self, expr: &Expression<F>) {
        for i in &expr.mul_terms {
            self.fold(i.1);
            self.fold(i.2);
        }
        for i in &expr.linear_combinations {
            self.fold(i.1);
        }
    }

    fn fold_brillig_inputs<F: AcirField>(&mut self, inputs: &[BrilligInputs<F>]) {
        for input in inputs {
            match input {
                BrilligInputs::Single(expr) => {
                    self.fold_expr(expr);
                }
                BrilligInputs::Array(exprs) => {
                    for expr in exprs {
                        self.fold_expr(expr);
                    }
                }
                BrilligInputs::MemoryArray(_) => {}
            }
        }
    }

    fn fold_brillig_outputs(&mut self, outputs: &[BrilligOutputs]) {
        for output in outputs {
            match output {
                BrilligOutputs::Simple(witness) => {
                    self.fold(*witness);
                }
                BrilligOutputs::Array(witnesses) => self.fold_many(witnesses.iter()),
            }
        }
    }

    fn fold_blackbox<F: AcirField>(&mut self, call: &BlackBoxFuncCall<F>) {
        match call {
            BlackBoxFuncCall::AES128Encrypt { inputs, iv, key, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_inputs(iv.as_slice());
                self.fold_inputs(key.as_slice());
                self.fold_many(outputs.iter());
            }
            BlackBoxFuncCall::AES256Encrypt { inputs, iv, key, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_inputs(iv.as_slice());
                self.fold_inputs(key.as_slice());
                self.fold_many(outputs.iter());
            }
            BlackBoxFuncCall::AND { lhs, rhs, output, .. } => {
                self.fold_input(lhs);
                self.fold_input(rhs);
                self.fold(*output);
            }
            BlackBoxFuncCall::XOR { lhs, rhs, output, .. } => {
                self.fold_input(lhs);
                self.fold_input(rhs);
                self.fold(*output);
            }
            BlackBoxFuncCall::RANGE { input, .. } => {
                self.fold_input(input);
            }
            BlackBoxFuncCall::Blake2s { inputs, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_many(outputs.iter());
            }
            BlackBoxFuncCall::Blake3 { inputs, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_many(outputs.iter());
            }
            BlackBoxFuncCall::EcdsaSecp256k1 {
                public_key_x,
                public_key_y,
                signature,
                hashed_message,
                output,
                predicate,
            } => {
                self.fold_inputs(public_key_x.as_slice());
                self.fold_inputs(public_key_y.as_slice());
                self.fold_inputs(signature.as_slice());
                self.fold_inputs(hashed_message.as_slice());
                self.fold(*output);
                self.fold_input(predicate);
            }
            BlackBoxFuncCall::EcdsaSecp256r1 {
                public_key_x,
                public_key_y,
                signature,
                hashed_message,
                output,
                predicate,
            } => {
                self.fold_inputs(public_key_x.as_slice());
                self.fold_inputs(public_key_y.as_slice());
                self.fold_inputs(signature.as_slice());
                self.fold_inputs(hashed_message.as_slice());
                self.fold(*output);
                self.fold_input(predicate);
            }
            BlackBoxFuncCall::MultiScalarMul { points, scalars, predicate, outputs } => {
                self.fold_inputs(points.as_slice());
                self.fold_inputs(scalars.as_slice());
                self.fold_input(predicate);
                let (x, y) = outputs;
                self.fold(*x);
                self.fold(*y);
            }
            BlackBoxFuncCall::EmbeddedCurveAdd { input1, input2, predicate, outputs } => {
                self.fold_inputs(input1.as_slice());
                self.fold_inputs(input2.as_slice());
                self.fold_input(predicate);
                let (x, y) = outputs;
                self.fold(*x);
                self.fold(*y);
            }
            BlackBoxFuncCall::Keccakf1600 { inputs, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_many(outputs.iter());
            }
            BlackBoxFuncCall::RecursiveAggregation {
                verification_key,
                proof,
                public_inputs,
                key_hash,
                proof_type: _,
                predicate,
            } => {
                self.fold_inputs(verification_key.as_slice());
                self.fold_inputs(proof.as_slice());
                self.fold_inputs(public_inputs.as_slice());
                self.fold_input(key_hash);
                self.fold_input(predicate);
            }
            BlackBoxFuncCall::Poseidon2Permutation { inputs, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_many(outputs.iter());
            }
            BlackBoxFuncCall::Sha256Compression { inputs, hash_values, outputs } => {
                self.fold_inputs(inputs.as_slice());
                self.fold_inputs(hash_values.as_slice());
                self.fold_many(outputs.iter());
            }
        }
    }

    fn fold_inputs<F: AcirField>(&mut self, inputs: &[FunctionInput<F>]) {
        for input in inputs {
            self.fold_input(input);
        }
    }

    fn fold_input<F: AcirField>(&mut self, input: &FunctionInput<F>) {
        if let FunctionInput::Witness(witness) = input {
            self.fold(*witness);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::transform_internal;
    use crate::compiler::CircuitSimulator;
    use acir::FieldElement;
    use acir::circuit::{Circuit, Opcode, brillig::BrilligFunctionId};
    use std::collections::BTreeMap;

    #[test]
    fn assert_zero_solving_for_a_multiplication_unknown_is_kept_intact() {
        // An AssertZero whose only unknown (`w1`, the return value) sits inside a multiplication term,
        // alongside `width` solvable linear terms: `w0*w1 = w2 + w3 + w4 + w5`.
        //
        // The multiplication term cannot be hoisted into an intermediate variable (the intermediate
        // would be unsolvable, as it depends on the unknown `w1`), and the opcode as a whole is what
        // solves `w1`. So the transformer must emit it unchanged, as a single opcode whose `width()`
        // exceeds the `width` of 4. ACIR places no upper bound on opcode width, so this is valid; the
        // property that matters is that the circuit stays solvable.
        let src = r#"private parameters: [w0, w2, w3, w4, w5]
        public parameters: []
        return values: [w1]
        ASSERT w0*w1 = w2 + w3 + w4 + w5
        "#;
        let acir = Circuit::<FieldElement>::from_str(src).unwrap();
        assert!(CircuitSimulator::check_circuit(&acir).is_none());

        let acir_opcode_positions = (0..acir.opcodes.len()).collect();
        let (transformed, _, _) =
            transform_internal(acir, acir_opcode_positions, &BTreeMap::new(), None);

        // The opcode is emitted as-is: a single AssertZero with its multiplication term retained.
        assert_eq!(transformed.opcodes.len(), 1);
        let Opcode::AssertZero(expr) = &transformed.opcodes[0] else {
            panic!("expected a single AssertZero opcode");
        };
        assert_eq!(expr.mul_terms.len(), 1, "the multiplication term must be preserved");
        assert!(expr.width() > 4, "the opcode is wider than the target width, as expected");

        // The transformed circuit remains solvable, which is the contract the transformer upholds.
        assert!(CircuitSimulator::check_circuit(&transformed).is_none());
    }

    #[test]
    fn test_max_transformer_passes() {
        let formatted_acir = r#"private parameters: [w0]
        public parameters: []
        return values: [w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15, w16, w17, w18, w19, w20, w21, w22, w23, w24, w25, w26, w27, w28, w29, w30, w31]
        BRILLIG CALL func: 0, predicate: 1, inputs: [w0, 31, 256], outputs: [w32, w33, w34, w35, w36, w37, w38, w39, w40, w41, w42, w43, w44, w45, w46, w47, w48, w49, w50, w51, w52, w53, w54, w55, w56, w57, w58, w59, w60, w61, w62]
        BLACKBOX::RANGE input: w35, bits: 8
        BLACKBOX::RANGE input: w36, bits: 8
        BLACKBOX::RANGE input: w37, bits: 8
        BLACKBOX::RANGE input: w38, bits: 8
        BLACKBOX::RANGE input: w39, bits: 8
        BLACKBOX::RANGE input: w40, bits: 8
        BLACKBOX::RANGE input: w41, bits: 8
        BLACKBOX::RANGE input: w42, bits: 8
        BLACKBOX::RANGE input: w43, bits: 8
        BLACKBOX::RANGE input: w44, bits: 8
        BLACKBOX::RANGE input: w45, bits: 8
        BLACKBOX::RANGE input: w46, bits: 8
        BLACKBOX::RANGE input: w47, bits: 8
        BLACKBOX::RANGE input: w48, bits: 8
        BLACKBOX::RANGE input: w49, bits: 8
        BLACKBOX::RANGE input: w50, bits: 8
        BLACKBOX::RANGE input: w51, bits: 8
        BLACKBOX::RANGE input: w52, bits: 8
        BLACKBOX::RANGE input: w53, bits: 8
        BLACKBOX::RANGE input: w54, bits: 8
        BLACKBOX::RANGE input: w55, bits: 8
        BLACKBOX::RANGE input: w56, bits: 8
        BLACKBOX::RANGE input: w57, bits: 8
        BLACKBOX::RANGE input: w58, bits: 8
        BLACKBOX::RANGE input: w59, bits: 8
        BLACKBOX::RANGE input: w60, bits: 8
        BLACKBOX::RANGE input: w61, bits: 8
        BLACKBOX::RANGE input: w62, bits: 8
        ASSERT w32 = w0 - 256*w33 - 65536*w34 - 16777216*w35 - 4294967296*w36 - 1099511627776*w37 - 281474976710656*w38 - 72057594037927936*w39 - 18446744073709551616*w40 - 4722366482869645213696*w41 - 1208925819614629174706176*w42 - 309485009821345068724781056*w43 - 79228162514264337593543950336*w44 - 20282409603651670423947251286016*w45 - 5192296858534827628530496329220096*w46 - 1329227995784915872903807060280344576*w47 - 340282366920938463463374607431768211456*w48 - 87112285931760246646623899502532662132736*w49 - 22300745198530623141535718272648361505980416*w50 - 5708990770823839524233143877797980545530986496*w51 - 1461501637330902918203684832716283019655932542976*w52 - 374144419156711147060143317175368453031918731001856*w53 - 95780971304118053647396689196894323976171195136475136*w54 - 24519928653854221733733552434404946937899825954937634816*w55 - 6277101735386680763835789423207666416102355444464034512896*w56 - 1606938044258990275541962092341162602522202993782792835301376*w57 - 411376139330301510538742295639337626245683966408394965837152256*w58 - 105312291668557186697918027683670432318895095400549111254310977536*w59 - 26959946667150639794667015087019630673637144422540572481103610249216*w60 - 6901746346790563787434755862277025452451108972170386555162524223799296*w61 - 1766847064778384329583297500742918515827483896875618958121606201292619776*w62
        ASSERT w32 = 60
        ASSERT w33 = 33
        ASSERT w34 = 31
        ASSERT w0 = 16777216*w35 + 4294967296*w36 + 1099511627776*w37 + 281474976710656*w38 + 72057594037927936*w39 + 18446744073709551616*w40 + 4722366482869645213696*w41 + 1208925819614629174706176*w42 + 309485009821345068724781056*w43 + 79228162514264337593543950336*w44 + 20282409603651670423947251286016*w45 + 5192296858534827628530496329220096*w46 + 1329227995784915872903807060280344576*w47 + 340282366920938463463374607431768211456*w48 + 87112285931760246646623899502532662132736*w49 + 22300745198530623141535718272648361505980416*w50 + 5708990770823839524233143877797980545530986496*w51 + 1461501637330902918203684832716283019655932542976*w52 + 374144419156711147060143317175368453031918731001856*w53 + 95780971304118053647396689196894323976171195136475136*w54 + 24519928653854221733733552434404946937899825954937634816*w55 + 6277101735386680763835789423207666416102355444464034512896*w56 + 1606938044258990275541962092341162602522202993782792835301376*w57 + 411376139330301510538742295639337626245683966408394965837152256*w58 + 105312291668557186697918027683670432318895095400549111254310977536*w59 + 26959946667150639794667015087019630673637144422540572481103610249216*w60 + 6901746346790563787434755862277025452451108972170386555162524223799296*w61 + 1766847064778384329583297500742918515827483896875618958121606201292619776*w62 + 2040124
        ASSERT w62 = w1
        ASSERT w61 = w2
        ASSERT w60 = w3
        ASSERT w59 = w4
        ASSERT w58 = w5
        ASSERT w57 = w6
        ASSERT w56 = w7
        ASSERT w55 = w8
        ASSERT w54 = w9
        ASSERT w53 = w10
        ASSERT w52 = w11
        ASSERT w51 = w12
        ASSERT w50 = w13
        ASSERT w49 = w14
        ASSERT w48 = w15
        ASSERT w47 = w16
        ASSERT w46 = w17
        ASSERT w45 = w18
        ASSERT w44 = w19
        ASSERT w43 = w20
        ASSERT w42 = w21
        ASSERT w41 = w22
        ASSERT w40 = w23
        ASSERT w39 = w24
        ASSERT w38 = w25
        ASSERT w37 = w26
        ASSERT w36 = w27
        ASSERT w35 = w28
        ASSERT w29 = 31
        ASSERT w30 = 33
        ASSERT w31 = 60
        "#;

        let acir = Circuit::from_str(formatted_acir).unwrap();
        assert!(CircuitSimulator::check_circuit(&acir).is_none());

        let acir_opcode_positions = vec![
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
            24, 25, 26, 27, 28, 29, 29, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43,
            44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64,
        ];
        let mut brillig_side_effects = BTreeMap::new();
        brillig_side_effects.insert(BrilligFunctionId::new(0), false);

        let (_, _, opcode_count_stabilized) =
            transform_internal(acir, acir_opcode_positions, &brillig_side_effects, None);
        assert!(!opcode_count_stabilized);
    }
}
