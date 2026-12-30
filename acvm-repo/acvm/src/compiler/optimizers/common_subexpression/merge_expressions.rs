use std::collections::BTreeSet;

use acir::{
    AcirField,
    circuit::{
        Circuit, Opcode,
        brillig::{BrilligInputs, BrilligOutputs},
        opcodes::BlockId,
    },
    native_types::{Expression, Witness},
};
use itertools::Itertools;
use rustc_hash::{FxHashMap, FxHashSet};

use super::InverseCache;
use crate::compiler::{CircuitSimulator, optimizers::GeneralOptimizer};

pub(crate) struct MergeExpressionsOptimizer<F: AcirField> {
    resolved_blocks: FxHashMap<BlockId, Vec<Witness>>,
    modified_gates: FxHashMap<usize, Opcode<F>>,
    deleted_gates: FxHashSet<usize>,
}

impl<F: AcirField> MergeExpressionsOptimizer<F> {
    pub(crate) fn new() -> Self {
        MergeExpressionsOptimizer {
            resolved_blocks: FxHashMap::default(),
            modified_gates: FxHashMap::default(),
            deleted_gates: FxHashSet::default(),
        }
    }

    /// This pass analyzes the circuit and identifies intermediate variables that are
    /// only used in two `AssertZero` opcodes. It then merges the opcode which produces the
    /// intermediate variable into the second one that uses it
    ///
    /// The first pass maps witnesses to the indices of the opcodes using them.
    /// Public inputs are not considered because they cannot be simplified.
    /// Witnesses used by `MemoryInit` opcodes are put in a separate map and marked as used by a Brillig call
    /// if the memory block is an input to the call.
    ///
    /// The second pass looks for `AssertZero` opcodes having a witness which is only used by another arithmetic opcode.
    /// In that case, the opcode with the smallest index is merged into the other one via Gaussian elimination.
    /// For instance, if we have 'w1' used only by these two opcodes,
    /// `5*w2*w3` and `w1`:
    /// w2*w3 + 2*w2 + w1 + w3 = 0   // This opcode 'defines' the variable w1
    /// 2*w3*w4 + w1 + w4 = 0        // which is only used here
    ///
    /// For w1 we can say:
    /// w1 = -w2*w3 - 2*w2 - w3
    ///
    /// Then we will remove the first one and modify the second one like this:
    /// 2*w3*w4 + w4 - 2*w2 - w3 - w2*w3 = 0
    ///
    /// Pre-condition:
    /// - This pass is relevant for backends that can handle unlimited width and
    ///   Plonk-ish backends. Although they have a limited width, they can potentially
    ///   handle expressions with large linear combinations using 'big-add' gates.
    /// - The CSAT pass should have been run prior to this one.
    /// - `acir_opcode_positions` holds one entry per opcode of `circuit`.
    #[tracing::instrument(level = "trace", name = "merge_expressions", skip_all)]
    pub(crate) fn eliminate_intermediate_variable(
        &mut self,
        mut circuit: Circuit<F>,
        acir_opcode_positions: Vec<usize>,
    ) -> (Circuit<F>, Vec<usize>) {
        assert_eq!(
            circuit.opcodes.len(),
            acir_opcode_positions.len(),
            "merge_expressions: expected one ACIR opcode position per opcode"
        );

        // Initialization
        self.modified_gates.clear();
        self.deleted_gates.clear();
        self.resolved_blocks.clear();

        // Keep track, for each witness, of the gates that use it
        let circuit_io: FxHashSet<Witness> =
            circuit.circuit_arguments().union(&circuit.public_inputs().0).copied().collect();

        let mut used_witnesses: FxHashMap<Witness, BTreeSet<usize>> = FxHashMap::default();
        for (i, opcode) in circuit.opcodes.iter().enumerate() {
            let witnesses = self.witness_inputs(opcode);
            if let Opcode::MemoryInit { block_id, .. } = opcode {
                self.resolved_blocks.insert(*block_id, witnesses.clone());
            }
            for w in witnesses {
                // We do not simplify circuit inputs and outputs
                if !circuit_io.contains(&w) {
                    used_witnesses.entry(w).or_default().insert(i);
                }
            }
        }

        let mut inverses = InverseCache::default();

        // For each opcode, try to get a target opcode to merge with
        for (op1, opcode) in circuit.opcodes.iter().enumerate() {
            if !matches!(opcode, Opcode::AssertZero(_)) {
                continue;
            }
            // The opcode might have been modified by an earlier merge, so use its current version.
            let input_witnesses = match self.get_opcode(op1, &circuit) {
                Some(opcode) => self.witness_inputs(opcode),
                None => continue,
            };
            for w in input_witnesses {
                let Some(gates_using_w) = used_witnesses.get(&w) else {
                    continue;
                };
                // We only consider witness which are used in exactly two arithmetic gates
                if gates_using_w.len() == 2 {
                    let first = *gates_using_w.first().expect("gates_using_w.len == 2");
                    let second = *gates_using_w.last().expect("gates_using_w.len == 2");
                    let op2 = if second == op1 {
                        first
                    } else {
                        // sanity check
                        assert!(op1 == first);
                        second
                    };

                    // Merge the opcode with smaller index into the other one
                    // by updating modified_gates/deleted_gates/used_witnesses.
                    if op1 != op2 {
                        let (source, target) = if op1 < op2 { (op1, op2) } else { (op2, op1) };

                        // Compute the merged expression and the witnesses it touches from the
                        // borrowed opcodes, collecting owned results so the borrows are released
                        // before we mutate the optimizer state below.
                        let merge = match (
                            self.get_opcode(target, &circuit),
                            self.get_opcode(source, &circuit),
                        ) {
                            (
                                Some(Opcode::AssertZero(expr_use)),
                                Some(Opcode::AssertZero(expr_define)),
                            ) => Self::merge_expression(&mut inverses, expr_use, expr_define, w)
                                .map(|expr| {
                                    // Updating the usage of a witness is idempotent, so each witness
                                    // only needs to be visited once.
                                    let mut witnesses: Vec<Witness> =
                                        CircuitSimulator::expr_witness(expr_use)
                                            .chain(CircuitSimulator::expr_witness(expr_define))
                                            .collect();
                                    witnesses.sort_unstable();
                                    witnesses.dedup();
                                    (expr, witnesses)
                                }),
                            _ => None,
                        };

                        if let Some((expr, witnesses)) = merge {
                            self.modified_gates.insert(target, Opcode::AssertZero(expr));
                            self.deleted_gates.insert(source);
                            // Update the 'used_witnesses' map to account for the merge.
                            for w2 in witnesses {
                                if !circuit_io.contains(&w2) {
                                    used_witnesses.entry(w2).and_modify(|v| {
                                        v.insert(target);
                                        v.remove(&source);
                                    });
                                }
                            }
                            // We need to stop here and continue with the next opcode
                            // because the merge invalidates the current opcode.
                            break;
                        }
                    }
                }
            }
        }

        // Construct the new circuit from modified/deleted gates
        let mut new_opcodes = Vec::with_capacity(circuit.opcodes.len() - self.deleted_gates.len());
        let mut new_acir_opcode_positions = Vec::with_capacity(new_opcodes.capacity());

        let opcodes = std::mem::take(&mut circuit.opcodes);
        for (i, (opcode, opcode_position)) in
            opcodes.into_iter().zip_eq(acir_opcode_positions).enumerate()
        {
            if self.deleted_gates.contains(&i) {
                continue;
            }
            new_opcodes.push(self.modified_gates.remove(&i).unwrap_or(opcode));
            new_acir_opcode_positions.push(opcode_position);
        }
        (Circuit { opcodes: new_opcodes, ..circuit }, new_acir_opcode_positions)
    }

    fn for_each_brillig_input_witness(&self, input: &BrilligInputs<F>, mut f: impl FnMut(Witness)) {
        match input {
            BrilligInputs::Single(expr) => {
                for witness in CircuitSimulator::expr_witness(expr) {
                    f(witness);
                }
            }
            BrilligInputs::Array(exprs) => {
                for expr in exprs {
                    for witness in CircuitSimulator::expr_witness(expr) {
                        f(witness);
                    }
                }
            }
            BrilligInputs::MemoryArray(block_id) => {
                for witness in self.resolved_blocks.get(block_id).expect("Unknown block id") {
                    f(*witness);
                }
            }
        }
    }

    fn for_each_brillig_output_witness(&self, output: &BrilligOutputs, mut f: impl FnMut(Witness)) {
        match output {
            BrilligOutputs::Simple(witness) => f(*witness),
            BrilligOutputs::Array(witnesses) => {
                for witness in witnesses {
                    f(*witness);
                }
            }
        }
    }

    /// Returns the witnesses used by the opcode, in ascending order and without duplicates.
    fn witness_inputs(&self, opcode: &Opcode<F>) -> Vec<Witness> {
        let mut witnesses: Vec<Witness> = match opcode {
            Opcode::AssertZero(expr) => CircuitSimulator::expr_witness(expr).collect(),
            Opcode::BlackBoxFuncCall(bb_func) => {
                let mut witnesses: Vec<Witness> =
                    bb_func.get_input_witnesses().into_iter().collect();
                witnesses.extend(bb_func.get_outputs_vec());
                witnesses.extend(bb_func.get_predicate());
                witnesses
            }
            Opcode::MemoryOp { block_id: _, op } => vec![op.index, op.value],
            Opcode::MemoryInit { block_id: _, init, block_type: _ } => init.clone(),
            Opcode::BrilligCall { inputs, outputs, predicate, .. } => {
                let mut witnesses = Vec::new();
                for i in inputs {
                    self.for_each_brillig_input_witness(i, |witness| witnesses.push(witness));
                }
                witnesses.extend(CircuitSimulator::expr_witness(predicate));
                for i in outputs {
                    self.for_each_brillig_output_witness(i, |witness| witnesses.push(witness));
                }
                witnesses
            }
            Opcode::Call { id: _, inputs, outputs, predicate } => {
                let mut witnesses = inputs.clone();
                witnesses.extend(outputs);
                witnesses.extend(CircuitSimulator::expr_witness(predicate));
                witnesses
            }
        };
        witnesses.sort_unstable();
        witnesses.dedup();
        witnesses
    }

    // Merge 'expr' into 'target' via Gaussian elimination on 'w'
    // Returns None if the expressions cannot be merged
    fn merge_expression(
        inverses: &mut InverseCache<F>,
        target: &Expression<F>,
        expr: &Expression<F>,
        witness: Witness,
    ) -> Option<Expression<F>> {
        // Check that the witness is not part of multiplication terms
        for m in &target.mul_terms {
            if m.1 == witness || m.2 == witness {
                return None;
            }
        }
        for m in &expr.mul_terms {
            if m.1 == witness || m.2 == witness {
                return None;
            }
        }

        for k in &target.linear_combinations {
            if k.1 == witness {
                for i in &expr.linear_combinations {
                    if i.1 == witness {
                        assert!(
                            i.0 != F::zero(),
                            "merge_expression: attempting to divide k.0 by F::zero"
                        );
                        let expr = target.add_mul(-inverses.divide(k.0, i.0), expr);
                        let expr = GeneralOptimizer::optimize(expr);
                        return Some(expr);
                    }
                }
            }
        }
        None
    }

    /// Returns a reference to the 'updated' opcode at the given index in the circuit.
    /// The modifications to the circuit are stored with '`deleted_gates`' and '`modified_gates`'.
    /// These structures are used to give the 'updated' opcode.
    /// For instance, if the opcode has been deleted inside '`deleted_gates`', then it returns None.
    fn get_opcode<'a>(&'a self, index: usize, circuit: &'a Circuit<F>) -> Option<&'a Opcode<F>> {
        if self.deleted_gates.contains(&index) {
            return None;
        }
        self.modified_gates.get(&index).or_else(|| circuit.opcodes.get(index))
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        assert_circuit_snapshot,
        compiler::{
            CircuitSimulator,
            optimizers::common_subexpression::{
                InverseCache, merge_expressions::MergeExpressionsOptimizer,
            },
        },
    };
    use acir::{
        AcirField, FieldElement,
        circuit::Circuit,
        native_types::{Expression, Witness},
    };

    fn merge_expressions(circuit: Circuit<FieldElement>) -> Circuit<FieldElement> {
        assert!(CircuitSimulator::check_circuit(&circuit).is_none());
        let mut merge_optimizer = MergeExpressionsOptimizer::new();
        let acir_opcode_positions = vec![0; circuit.opcodes.len()];
        let (optimized_circuit, _) =
            merge_optimizer.eliminate_intermediate_variable(circuit, acir_opcode_positions);

        // check that the circuit is still valid after optimization
        assert!(CircuitSimulator::check_circuit(&optimized_circuit).is_none());
        optimized_circuit
    }

    #[test]
    fn merges_expressions() {
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: [w2]
        ASSERT 2*w1 = w0 + 5
        ASSERT w2 = 4*w1 + 4
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit);
        assert_circuit_snapshot!(optimized_circuit, @r"
        private parameters: [w0]
        public parameters: []
        return values: [w2]
        ASSERT w2 = 2*w0 + 14
        ");
    }

    #[test]
    fn merges_expressions_scaled_by_a_non_unit_coefficient() {
        // w1 = (w0 + 6) / 3 is substituted into w2 = 6*w1 and w3 = 9*w1 + w0, each scaling the
        // definition by `k / 3`, which reuses the inverse of 3.
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: [w2, w3]
        ASSERT 3*w1 = w0 + 6
        ASSERT w2 = 6*w1
        ASSERT 3*w4 = w0 + 3
        ASSERT w3 = 9*w4 + w0
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit);
        assert_circuit_snapshot!(optimized_circuit, @r"
        private parameters: [w0]
        public parameters: []
        return values: [w2, w3]
        ASSERT w2 = 2*w0 + 12
        ASSERT w3 = 4*w0 + 9
        ");
    }

    #[test]
    fn merges_expressions_scaled_by_a_unit_coefficient() {
        // The witness being eliminated has coefficient 1 in one definition and -1 in the other.
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: [w2, w3]
        ASSERT w1 = 2*w0 + 1
        ASSERT w2 = 5*w1
        ASSERT -w4 = 3*w0 + 2
        ASSERT w3 = 7*w4 + w0
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit);
        assert_circuit_snapshot!(optimized_circuit, @r"
        private parameters: [w0]
        public parameters: []
        return values: [w2, w3]
        ASSERT w2 = 10*w0 + 5
        ASSERT w3 = -20*w0 - 14
        ");
    }

    #[test]
    fn merge_expression_scales_by_the_ratio_of_coefficients() {
        // Eliminating w0 from `k*w0 + w2` using `i*w0 + w1` gives `w2 - (k / i)*w1`.
        let field = |v: i128| FieldElement::from(v);
        let half = FieldElement::from(2u128).inverse();
        let cases = [
            // (k, i, k / i)
            (field(3), field(1), field(3)),
            (field(3), field(-1), field(-3)),
            (field(6), field(3), field(2)),
            (field(-8), field(4), field(-2)),
            (field(3), field(2), field(3) * half),
        ];
        let mut inverses = InverseCache::default();
        // Every case runs twice, so the second run reuses the memoized inverses.
        for (k, i, ratio) in cases.into_iter().chain(cases) {
            let target = Expression {
                mul_terms: vec![],
                linear_combinations: vec![(k, Witness(0)), (FieldElement::one(), Witness(2))],
                q_c: FieldElement::zero(),
            };
            let definition = Expression {
                mul_terms: vec![],
                linear_combinations: vec![(i, Witness(0)), (FieldElement::one(), Witness(1))],
                q_c: FieldElement::zero(),
            };
            let expected = Expression {
                mul_terms: vec![],
                linear_combinations: vec![(-ratio, Witness(1)), (FieldElement::one(), Witness(2))],
                q_c: FieldElement::zero(),
            };
            let merged = MergeExpressionsOptimizer::merge_expression(
                &mut inverses,
                &target,
                &definition,
                Witness(0),
            );
            assert_eq!(merged, Some(expected), "k = {k}, i = {i}");
        }
    }

    #[test]
    fn merges_a_chain_of_expressions_and_keeps_the_positions_of_the_remaining_opcodes() {
        // `w1` links the first two opcodes and `w2` links the merged opcode with the third one,
        // so the whole chain collapses into the last opcode.
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: [w3]
        BLACKBOX::RANGE input: w0, bits: 8
        ASSERT w1 = w0 + 1
        ASSERT w2 = w1 + 2
        ASSERT w3 = w2 + 3
        BLACKBOX::RANGE input: w3, bits: 8
        ";
        let circuit = Circuit::<FieldElement>::from_str(src).unwrap();
        let acir_opcode_positions = vec![10, 11, 12, 13, 14];
        let (optimized_circuit, new_positions) = MergeExpressionsOptimizer::new()
            .eliminate_intermediate_variable(circuit, acir_opcode_positions);
        assert_circuit_snapshot!(optimized_circuit, @r"
        private parameters: [w0]
        public parameters: []
        return values: [w3]
        BLACKBOX::RANGE input: w0, bits: 8
        ASSERT w3 = w0 + 6
        BLACKBOX::RANGE input: w3, bits: 8
        ");
        assert_eq!(new_positions, vec![10, 13, 14]);
    }

    #[test]
    #[should_panic(expected = "expected one ACIR opcode position per opcode")]
    fn requires_one_opcode_position_per_opcode() {
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: [w2]
        ASSERT w1 = w0 + 1
        ASSERT w2 = w1 + 2
        ";
        let circuit = Circuit::<FieldElement>::from_str(src).unwrap();
        MergeExpressionsOptimizer::new().eliminate_intermediate_variable(circuit, vec![0; 3]);
    }

    #[test]
    fn does_not_eliminate_witnesses_returned_from_brillig() {
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: []
        BRILLIG CALL func: 0, predicate: 1, inputs: [], outputs: [w1]
        ASSERT 2*w0 + 3*w1 + w2 + 1 = 0
        ASSERT 2*w0 + 2*w1 + w5 + 1 = 0
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit.clone());
        assert_eq!(circuit, optimized_circuit);
    }

    #[test]
    fn does_not_eliminate_witnesses_returned_from_circuit() {
        let src = "
        private parameters: [w0]
        public parameters: []
        return values: [w1, w2]
        ASSERT -w0*w0 + w1 = 0
        ASSERT -w1 + w2 = 0
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit.clone());
        assert_eq!(circuit, optimized_circuit);
    }

    #[test]
    fn does_not_attempt_to_merge_into_previous_opcodes() {
        let src = "
        private parameters: [w0, w1]
        public parameters: []
        return values: []
        ASSERT w0*w0 - w4 = 0
        ASSERT w0*w1 + w5 = 0
        ASSERT -w2 + w4 + w5 = 0
        ASSERT w2 - w3 + w4 + w5 = 0
        BLACKBOX::RANGE input: w3, bits: 32
        ";
        let circuit = Circuit::from_str(src).unwrap();

        let optimized_circuit = merge_expressions(circuit);
        assert_circuit_snapshot!(optimized_circuit, @r"
        private parameters: [w0, w1]
        public parameters: []
        return values: []
        ASSERT w5 = -w0*w1
        ASSERT w3 = 2*w0*w0 + 2*w5
        BLACKBOX::RANGE input: w3, bits: 32
        ");
    }

    #[test]
    fn takes_blackbox_opcode_outputs_into_account() {
        // Regression test for https://github.com/noir-lang/noir/issues/6527
        // Previously we would not track the usage of witness 4 in the output of the blackbox function.
        // We would then merge the final two opcodes losing the check that the brillig call must match
        // with `w0 ^ w1`.
        let src = "
        private parameters: [w0, w1]
        public parameters: []
        return values: [w2]
        BRILLIG CALL func: 0, predicate: 1, inputs: [], outputs: [w3]
        BLACKBOX::AND lhs: w0, rhs: w1, output: w4, bits: 8
        ASSERT w3 - w4 = 0
        ASSERT -w2 + w4 = 0
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit.clone());
        assert_eq!(circuit, optimized_circuit);
    }

    #[test]
    #[should_panic(expected = "merge_expression: attempting to divide k.0 by F::zero")]
    fn merge_expression_on_zero_linear_combination_panics() {
        let opcode_a = Expression {
            mul_terms: vec![],
            linear_combinations: vec![(FieldElement::one(), Witness(0))],
            q_c: FieldElement::zero(),
        };
        let opcode_b = Expression {
            mul_terms: vec![],
            linear_combinations: vec![(FieldElement::zero(), Witness(0))],
            q_c: FieldElement::zero(),
        };
        assert_eq!(
            MergeExpressionsOptimizer::merge_expression(
                &mut InverseCache::default(),
                &opcode_a,
                &opcode_b,
                Witness(0),
            ),
            Some(opcode_a)
        );
    }

    #[test]
    fn does_not_eliminate_witnesses_used_in_brillig_call_predicates() {
        let src = "
        private parameters: [w2]
        public parameters: [w0, w1]
        return values: [w3]
        BLACKBOX::RANGE input: w0, bits: 1
        BLACKBOX::RANGE input: w1, bits: 1
        BLACKBOX::RANGE input: w2, bits: 1
        ASSERT w4 = w0*w1
        ASSERT w5 = -w2 + 1
        BRILLIG CALL func: 0, predicate: w4*w5, inputs: [w2], outputs: [w6]
        ASSERT w3 = -w5 + 1
        ";
        let circuit = Circuit::from_str(src).unwrap();
        let optimized_circuit = merge_expressions(circuit.clone());
        assert_eq!(circuit, optimized_circuit);
    }
}
