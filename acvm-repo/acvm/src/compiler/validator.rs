use crate::pwg::{
    ErrorLocation, OpcodeNotSolvable, OpcodeResolutionError, ResolvedAssertionPayload,
    arithmetic::ExpressionSolver,
    blackbox::embedded_curve_ops::{execute_embedded_curve_add, execute_multi_scalar_mul},
    blackbox::{self, hash::get_hash_input},
    get_value, input_to_value,
    memory_op::MemoryOpSolver,
    witness_to_value,
};
use acir::{
    AcirField,
    circuit::{
        Circuit, Opcode, OpcodeLocation,
        opcodes::{BlackBoxFuncCall, BlockId, MemOp, MemOpKind},
    },
    native_types::{Witness, WitnessMap},
};
use acvm_blackbox_solver::{
    BlackBoxFunctionSolver, bit_and, bit_xor, blake2s, blake3, keccakf1600,
};
use itertools::Itertools;
use std::collections::HashMap;

fn unsatisfied_constraint<F>(opcode_index: usize, message: String) -> OpcodeResolutionError<F> {
    OpcodeResolutionError::UnsatisfiedConstrain {
        opcode_location: ErrorLocation::Resolved(OpcodeLocation::Acir(opcode_index)),
        payload: Some(ResolvedAssertionPayload::String(message)),
    }
}

fn witness_value<F: AcirField>(
    w: &Witness,
    witness_map: &WitnessMap<F>,
) -> Result<F, OpcodeResolutionError<F>> {
    Ok(*witness_map.get(w).ok_or(OpcodeNotSolvable::MissingAssignment(w.witness_index()))?)
}

fn check_fits_in_bits<F: AcirField>(
    value: F,
    num_bits: u32,
    opcode_index: usize,
    opcode_name: &str,
) -> Result<(), OpcodeResolutionError<F>> {
    if value.num_bits() > num_bits {
        return Err(unsatisfied_constraint(
            opcode_index,
            format!(
                "{opcode_name} opcode violation: value {value} does not fit in {num_bits} bits"
            ),
        ));
    }
    Ok(())
}

/// Checks that an already-complete `witness_map` satisfies every *constraint* imposed by
/// `circuit`, returning the first violation found.
///
/// This is a debugging/checking aid that re-evaluates each opcode's constraint against the
/// provided witness, mirroring what a proving backend enforces: a witness that passes here is
/// one the backend should accept, and a witness that fails here is one it should reject.
///
/// The unit of correctness is constraint satisfaction. Only opcodes that *impose constraints*
/// are checked here; opcodes that impose none are intentionally skipped, because there is
/// nothing about them for a witness to satisfy or violate. The most important example is
/// [`Opcode::BrilligCall`], which runs unconstrained bytecode and is ignored entirely.
pub fn validate_witness<F: AcirField>(
    backend: &impl BlackBoxFunctionSolver<F>,
    witness_map: &WitnessMap<F>,
    circuit: &Circuit<F>,
) -> Result<(), OpcodeResolutionError<F>> {
    let mut block_solvers: HashMap<BlockId, MemoryOpSolver<F>> = HashMap::new();

    for (opcode_index, opcode) in circuit.opcodes.iter().enumerate() {
        match opcode {
            Opcode::AssertZero(expression) => {
                let result = &ExpressionSolver::evaluate(expression, witness_map);
                if !result.is_zero() {
                    return Err(unsatisfied_constraint(
                        opcode_index,
                        format!("Invalid witness assignment: {expression}"),
                    ));
                }
            }
            Opcode::BlackBoxFuncCall(black_box_func_call) => {
                match black_box_func_call {
                    BlackBoxFuncCall::AES128Encrypt { inputs, iv, key, outputs } => {
                        let ciphertext = blackbox::aes128::execute_aes128_encryption_opcode(
                            witness_map,
                            inputs,
                            iv,
                            key,
                        )?;
                        for (output_witness, value) in outputs.iter().zip_eq(ciphertext) {
                            let witness_value = witness_value(output_witness, witness_map)?;
                            let output_value = F::from(u128::from(value));
                            if witness_value != output_value {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "AES128 opcode violation: expected {output_value} but found {witness_value} for output witness {output_witness}",
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::AES256Encrypt { inputs, iv, key, outputs } => {
                        let ciphertext = blackbox::aes128::execute_aes256_encryption_opcode(
                            witness_map,
                            inputs,
                            iv,
                            key,
                        )?;
                        for (output_witness, value) in outputs.iter().zip_eq(ciphertext) {
                            let witness_value = witness_value(output_witness, witness_map)?;
                            let output_value = F::from(u128::from(value));
                            if witness_value != output_value {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "AES256 opcode violation: expected {output_value} but found {witness_value} for output witness {output_witness}",
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::AND { lhs, rhs, num_bits, output } => {
                        let lhs_value = input_to_value(witness_map, *lhs)?;
                        let rhs_value = input_to_value(witness_map, *rhs)?;
                        check_fits_in_bits(lhs_value, *num_bits, opcode_index, "AND")?;
                        check_fits_in_bits(rhs_value, *num_bits, opcode_index, "AND")?;
                        let and_result = bit_and(lhs_value, rhs_value, *num_bits);
                        let output_value = witness_map
                            .get(output)
                            .ok_or(OpcodeNotSolvable::MissingAssignment(output.witness_index()))?;
                        if and_result != *output_value {
                            return Err(unsatisfied_constraint(
                                opcode_index,
                                format!(
                                    "AND opcode violation: {lhs_value} AND {rhs_value} != {output_value} for {num_bits} bits"
                                ),
                            ));
                        }
                    }
                    BlackBoxFuncCall::XOR { lhs, rhs, num_bits, output } => {
                        let lhs_value = input_to_value(witness_map, *lhs)?;
                        let rhs_value = input_to_value(witness_map, *rhs)?;
                        check_fits_in_bits(lhs_value, *num_bits, opcode_index, "XOR")?;
                        check_fits_in_bits(rhs_value, *num_bits, opcode_index, "XOR")?;
                        let xor_result = bit_xor(lhs_value, rhs_value, *num_bits);
                        let output_value = witness_map
                            .get(output)
                            .ok_or(OpcodeNotSolvable::MissingAssignment(output.witness_index()))?;
                        if xor_result != *output_value {
                            return Err(unsatisfied_constraint(
                                opcode_index,
                                format!(
                                    "XOR opcode violation: {lhs_value} XOR {rhs_value} != {output_value} for {num_bits} bits"
                                ),
                            ));
                        }
                    }
                    BlackBoxFuncCall::RANGE { input, num_bits } => {
                        let value = input_to_value(witness_map, *input)?;
                        check_fits_in_bits(value, *num_bits, opcode_index, "RANGE")?;
                    }
                    BlackBoxFuncCall::Blake2s { inputs, outputs } => {
                        let message_input = get_hash_input(witness_map, inputs, None, 8)?;
                        let digest: [u8; 32] = blake2s(&message_input)?;
                        for i in 0..32 {
                            let output_witness = &outputs[i];
                            let witness_value = witness_map.get(output_witness).ok_or(
                                OpcodeNotSolvable::MissingAssignment(
                                    output_witness.witness_index(),
                                ),
                            )?;
                            if *witness_value != F::from_be_bytes_reduce(&[digest[i]]) {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "BLAKE2s opcode violation: expected {:?} but found {:?} for output witness {:?}",
                                        F::from_be_bytes_reduce(&[digest[i]]),
                                        witness_value,
                                        output_witness
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::Blake3 { inputs, outputs } => {
                        let message_input = get_hash_input(witness_map, inputs, None, 8)?;
                        let digest: [u8; 32] = blake3(&message_input)?;
                        for i in 0..32 {
                            let output_witness = &outputs[i];
                            let witness_value = witness_value(output_witness, witness_map)?;
                            if witness_value != F::from_be_bytes_reduce(&[digest[i]]) {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "BLAKE3 opcode violation: expected {:?} but found {:?} for output witness {:?}",
                                        F::from_be_bytes_reduce(&[digest[i]]),
                                        witness_value,
                                        output_witness
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::EcdsaSecp256k1 {
                        public_key_x,
                        public_key_y,
                        signature,
                        hashed_message,
                        predicate,
                        output,
                    } => {
                        let predicate_value = input_to_value(witness_map, *predicate)?.is_one();
                        if predicate_value {
                            let is_valid = blackbox::signature::ecdsa::execute_ecdsa(
                                witness_map,
                                public_key_x,
                                public_key_y,
                                signature,
                                hashed_message,
                                predicate,
                                true,
                            )?;
                            let output_value = witness_value(output, witness_map)?;
                            if output_value != F::from(is_valid) {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "EcdsaSecp256k1 opcode violation: expected {:?} but found {:?} for output witness {:?}",
                                        F::from(is_valid),
                                        output_value,
                                        output
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::EcdsaSecp256r1 {
                        public_key_x,
                        public_key_y,
                        signature,
                        hashed_message,
                        predicate,
                        output,
                    } => {
                        let predicate_value = input_to_value(witness_map, *predicate)?.is_one();
                        if predicate_value {
                            let is_valid = blackbox::signature::ecdsa::execute_ecdsa(
                                witness_map,
                                public_key_x,
                                public_key_y,
                                signature,
                                hashed_message,
                                predicate,
                                false,
                            )?;
                            let output_value = witness_value(output, witness_map)?;
                            if output_value != F::from(is_valid) {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "EcdsaSecp256r1 opcode violation: expected {:?} but found {:?} for output witness {:?}",
                                        F::from(is_valid),
                                        output_value,
                                        output
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::MultiScalarMul { points, scalars, predicate, outputs } => {
                        let predicate_value = input_to_value(witness_map, *predicate)?.is_one();
                        if predicate_value {
                            let (res_x, res_y) = execute_multi_scalar_mul(
                                backend,
                                witness_map,
                                points,
                                scalars,
                                *predicate,
                            )?;
                            let output_x_value = witness_value(&outputs.0, witness_map)?;
                            let output_y_value = witness_value(&outputs.1, witness_map)?;
                            if res_x != output_x_value || res_y != output_y_value {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "MultiScalarMul opcode violation: expected ({res_x}, {res_y}) but found ({output_x_value}, {output_y_value})"
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::EmbeddedCurveAdd { input1, input2, predicate, outputs } => {
                        let predicate_value = input_to_value(witness_map, *predicate)?.is_one();
                        if predicate_value {
                            let (res_x, res_y) = execute_embedded_curve_add(
                                backend,
                                witness_map,
                                **input1,
                                **input2,
                                *predicate,
                            )?;
                            let output_x_value = witness_value(&outputs.0, witness_map)?;
                            let output_y_value = witness_value(&outputs.1, witness_map)?;
                            if res_x != output_x_value || res_y != output_y_value {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "EmbeddedCurveAdd opcode violation: expected ({res_x}, {res_y}) but found ({output_x_value}, {output_y_value})"
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::Keccakf1600 { inputs, outputs } => {
                        let mut state = [0; 25];
                        for (it, input) in state.iter_mut().zip_eq(inputs.as_ref()) {
                            let witness_assignment = input_to_value(witness_map, *input)?;
                            check_fits_in_bits(
                                witness_assignment,
                                64,
                                opcode_index,
                                "Keccakf1600",
                            )?;
                            *it = witness_assignment
                                .try_to_u64()
                                .expect("value was just checked to fit in 64 bits");
                        }
                        let output_state = keccakf1600(state)?;
                        for (output_witness, value) in outputs.iter().zip_eq(output_state) {
                            let witness_value = witness_value(output_witness, witness_map)?;
                            if witness_value != F::from(u128::from(value)) {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "Keccakf1600 opcode violation: expected {value} but found {witness_value} for output witness {output_witness}",
                                    ),
                                ));
                            }
                        }
                    }
                    // Recursive aggregation is verified by the backend rather than the ACVM, so
                    // there is no constraint to evaluate here. Its operands must still be present
                    // in the witness map though, matching the PWG solver which requires every
                    // `get_inputs_vec()` operand to be assigned before treating the opcode as
                    // backend-owned.
                    BlackBoxFuncCall::RecursiveAggregation { .. } => {
                        for input in black_box_func_call.get_inputs_vec() {
                            input_to_value(witness_map, input)?;
                        }
                    }
                    BlackBoxFuncCall::Poseidon2Permutation { inputs, outputs } => {
                        let state = blackbox::hash::execute_poseidon2_permutation_opcode(
                            backend,
                            witness_map,
                            inputs,
                        )?;
                        for (output_witness, value) in outputs.iter().zip_eq(state) {
                            let witness_value = witness_map.get(output_witness).ok_or(
                                OpcodeNotSolvable::MissingAssignment(
                                    output_witness.witness_index(),
                                ),
                            )?;
                            if *witness_value != value {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "Poseidon2 opcode violation: expected {value} but found {witness_value} for output witness {output_witness}",
                                    ),
                                ));
                            }
                        }
                    }
                    BlackBoxFuncCall::Sha256Compression { inputs, hash_values, outputs } => {
                        let state = blackbox::hash::execute_sha_256_permutation_opcode(
                            witness_map,
                            inputs,
                            hash_values,
                        )?;

                        for (output_witness, value) in outputs.iter().zip_eq(state) {
                            let witness_value = witness_map.get(output_witness).ok_or(
                                OpcodeNotSolvable::MissingAssignment(
                                    output_witness.witness_index(),
                                ),
                            )?;
                            if *witness_value != F::from(u128::from(value)) {
                                return Err(unsatisfied_constraint(
                                    opcode_index,
                                    format!(
                                        "SHA256 Compression opcode violation: expected {:?} but found {:?} for output witness {:?}",
                                        F::from(u128::from(value)),
                                        witness_value,
                                        output_witness
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            Opcode::MemoryOp { block_id, op } => {
                let solver = block_solvers
                    .get_mut(block_id)
                    .expect("Memory block should have been initialized");
                solver.check_memory_op(op, witness_map, opcode_index)?;
            }
            Opcode::MemoryInit { block_id, init, .. } => {
                let solver = MemoryOpSolver::new(init, witness_map)?;
                let existing_block_id = block_solvers.insert(*block_id, solver);
                if existing_block_id.is_some() {
                    return Err(unsatisfied_constraint(
                        opcode_index,
                        format!(
                            "Attempted reinitialization of memory block {:?}",
                            block_id.as_u32(),
                        ),
                    ));
                }
            }
            // A `BrilligCall` runs unconstrained bytecode: it generates no constraints on either
            // its inputs or its outputs, so there is nothing for a witness to satisfy and the
            // opcode is ignored entirely.
            Opcode::BrilligCall { .. } => (),
            Opcode::Call { id: _, inputs, outputs, predicate } => {
                // Skip validation when predicate is false
                let pred_value = get_value(predicate, witness_map)?;
                if pred_value.is_zero() {
                    continue;
                }

                // Verify input witnesses exist
                for input in inputs {
                    if witness_map.get(input).is_none() {
                        return Err(
                            OpcodeNotSolvable::MissingAssignment(input.witness_index()).into()
                        );
                    }
                }

                // Verify output witnesses exist (value should have been validated by the called function)
                for output in outputs {
                    if witness_map.get(output).is_none() {
                        return Err(
                            OpcodeNotSolvable::MissingAssignment(output.witness_index()).into()
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

impl<F: AcirField> MemoryOpSolver<F> {
    pub(crate) fn check_memory_op(
        &mut self,
        op: &MemOp,
        witness_map: &WitnessMap<F>,
        opcode_index: usize,
    ) -> Result<(), OpcodeResolutionError<F>> {
        // Find the memory index associated with this memory operation.
        let index = *witness_to_value(witness_map, op.index)?;
        let memory_index = self.index_from_field(index)?;

        let value = *witness_to_value(witness_map, op.value)?;

        match op.operation {
            MemOpKind::Read => {
                // `value = arr[memory_index]`
                let value_in_array = self.read_memory_index(memory_index)?;
                if value != value_in_array {
                    return Err(unsatisfied_constraint(
                        opcode_index,
                        format!(
                            "Memory read opcode violation at index {memory_index}: expected {value_in_array} but found {value}",
                        ),
                    ));
                }
                Ok(())
            }
            MemOpKind::Write => {
                // `arr[memory_index] = value`
                self.write_memory_index(memory_index, value)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use acir::{
        AcirField, BlackBoxFunc, FieldElement,
        circuit::{
            Circuit, Opcode, OpcodeLocation, PublicInputs,
            brillig::{BrilligFunctionId, BrilligInputs, BrilligOutputs},
            opcodes::{AcirFunctionId, BlackBoxFuncCall, BlockId, FunctionInput, MemOp},
        },
        native_types::{Expression, Witness, WitnessMap},
    };
    use bn254_blackbox_solver::Bn254BlackBoxSolver;

    use super::validate_witness;
    use crate::pwg::{
        ErrorLocation, OpcodeNotSolvable, OpcodeResolutionError, ResolvedAssertionPayload,
    };

    fn assert_unsatisfied_constraint(
        result: Result<(), OpcodeResolutionError<FieldElement>>,
        opcode_index: usize,
        message: &str,
    ) {
        assert_eq!(
            result.unwrap_err(),
            OpcodeResolutionError::UnsatisfiedConstrain {
                opcode_location: ErrorLocation::Resolved(OpcodeLocation::Acir(opcode_index)),
                payload: Some(ResolvedAssertionPayload::String(message.to_string())),
            },
        );
    }

    /// Helper to create a simple circuit with the given opcodes
    fn make_circuit(opcodes: Vec<Opcode<FieldElement>>) -> Circuit<FieldElement> {
        Circuit {
            opcodes,
            private_parameters: Default::default(),
            public_parameters: PublicInputs::default(),
            return_values: PublicInputs::default(),
            assert_messages: Default::default(),
            function_name: "test".to_string(),
        }
    }

    /// Builds a Keccakf1600 circuit over input witnesses `0..25` and output witnesses `25..50`.
    fn keccakf1600_circuit() -> Circuit<FieldElement> {
        let inputs: Box<[FunctionInput<FieldElement>; 25]> =
            Box::new(std::array::from_fn(|i| FunctionInput::Witness(Witness(i as u32))));
        let outputs: Box<[Witness; 25]> =
            Box::new(std::array::from_fn(|i| Witness((25 + i) as u32)));
        make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::Keccakf1600 {
            inputs,
            outputs,
        })])
    }

    #[test]
    fn test_keccakf1600_out_of_range_lane_does_not_panic() {
        // A lane holding 2^64 does not fit in 64 bits: `validate_witness` must report a
        // graceful, opcode-located constraint violation rather than panicking on the
        // internal `try_to_u64` conversion.
        let circuit = keccakf1600_circuit();
        let mut witness_map = WitnessMap::new();
        witness_map.insert(Witness(0), FieldElement::from(1u128 << 64));
        for i in 1..50u32 {
            witness_map.insert(Witness(i), FieldElement::zero());
        }

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            0,
            "Keccakf1600 opcode violation: value 18446744073709551616 does not fit in 64 bits",
        );
    }

    #[test]
    fn test_multi_scalar_mul_mixed_scalar_limbs_rejected() {
        // The `MultiScalarMul` opcode requires each scalar's `(lo, hi)` limbs to be
        // uniformly witnesses or uniformly constants, just like each point's coordinates.
        // A witness cannot satisfy a circuit whose declared input shape is invalid, so
        // `validate_witness` must reject the circuit rather than compute an output for it.
        let generator_y = FieldElement::try_from_str(
            "17631683881184975370165255887551781615748388533673675138860",
        )
        .unwrap();

        let circuit =
            make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::MultiScalarMul {
                points: vec![
                    FunctionInput::Witness(Witness(0)),
                    FunctionInput::Witness(Witness(1)),
                ],
                scalars: vec![
                    FunctionInput::Constant(FieldElement::one()),
                    FunctionInput::Witness(Witness(2)),
                ],
                predicate: FunctionInput::Constant(FieldElement::one()),
                outputs: (Witness(3), Witness(4)),
            })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(0), FieldElement::one()),
            (Witness(1), generator_y),
            (Witness(2), FieldElement::zero()),
            (Witness(3), FieldElement::one()),
            (Witness(4), generator_y),
        ]));

        let result = validate_witness(&Bn254BlackBoxSolver, &witness_map, &circuit);
        let Err(OpcodeResolutionError::BlackBoxFunctionFailed(func, message)) = result else {
            panic!("expected a mixed constant/witness scalar pair to be rejected, got {result:?}");
        };
        assert_eq!(func, BlackBoxFunc::MultiScalarMul);
        assert!(
            message.contains("both witnesses or both constants"),
            "unexpected failure message: {message}"
        );
    }

    #[test]
    fn test_assert_zero_valid() {
        // w1 + w2 - w3 = 0, where w1=2, w2=3, w3=5
        let expr = Expression {
            mul_terms: vec![],
            linear_combinations: vec![
                (FieldElement::one(), Witness(1)),
                (FieldElement::one(), Witness(2)),
                (-FieldElement::one(), Witness(3)),
            ],
            q_c: FieldElement::zero(),
        };

        let circuit = make_circuit(vec![Opcode::AssertZero(expr)]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(2u128)),
            (Witness(2), FieldElement::from(3u128)),
            (Witness(3), FieldElement::from(5u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_assert_zero_invalid() {
        // w1 + w2 - w3 = 0, but w1=2, w2=3, w3=6 (should be 5)
        let expr = Expression {
            mul_terms: vec![],
            linear_combinations: vec![
                (FieldElement::one(), Witness(1)),
                (FieldElement::one(), Witness(2)),
                (-FieldElement::one(), Witness(3)),
            ],
            q_c: FieldElement::zero(),
        };

        let circuit = make_circuit(vec![Opcode::AssertZero(expr)]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(2u128)),
            (Witness(2), FieldElement::from(3u128)),
            (Witness(3), FieldElement::from(6u128)), // Wrong value!
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            0,
            "Invalid witness assignment: w1 + w2 - w3",
        );
    }

    #[test]
    fn test_assert_zero_with_multiplication() {
        // w1 * w2 - w3 = 0, where w1=3, w2=4, w3=12
        let expr = Expression {
            mul_terms: vec![(FieldElement::one(), Witness(1), Witness(2))],
            linear_combinations: vec![(-FieldElement::one(), Witness(3))],
            q_c: FieldElement::zero(),
        };

        let circuit = make_circuit(vec![Opcode::AssertZero(expr)]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(3u128)),
            (Witness(2), FieldElement::from(4u128)),
            (Witness(3), FieldElement::from(12u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_range_valid() {
        // w1 should fit in 8 bits
        let circuit = make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::RANGE {
            input: FunctionInput::Witness(Witness(1)),
            num_bits: 8,
        })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(255u128)), // Max 8-bit value
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_range_invalid() {
        // w1 should fit in 8 bits, but 256 doesn't
        let circuit = make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::RANGE {
            input: FunctionInput::Witness(Witness(1)),
            num_bits: 8,
        })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(256u128)), // Too large for 8 bits
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            0,
            "RANGE opcode violation: value 256 does not fit in 8 bits",
        );
    }

    #[test]
    fn test_and_valid() {
        // w1 AND w2 = w3, where w1=0b1010, w2=0b1100, w3=0b1000
        let circuit = make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::AND {
            lhs: FunctionInput::Witness(Witness(1)),
            rhs: FunctionInput::Witness(Witness(2)),
            num_bits: 8,
            output: Witness(3),
        })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(0b1010u128)),
            (Witness(2), FieldElement::from(0b1100u128)),
            (Witness(3), FieldElement::from(0b1000u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_and_invalid() {
        // w1 AND w2 = w3, but w3 has wrong value
        let circuit = make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::AND {
            lhs: FunctionInput::Witness(Witness(1)),
            rhs: FunctionInput::Witness(Witness(2)),
            num_bits: 8,
            output: Witness(3),
        })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(0b1010u128)),
            (Witness(2), FieldElement::from(0b1100u128)),
            (Witness(3), FieldElement::from(0b1111u128)), // Wrong!
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            0,
            "AND opcode violation: 10 AND 12 != 15 for 8 bits",
        );
    }

    #[test]
    fn test_xor_valid() {
        // w1 XOR w2 = w3, where w1=0b1010, w2=0b1100, w3=0b0110
        let circuit = make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::XOR {
            lhs: FunctionInput::Witness(Witness(1)),
            rhs: FunctionInput::Witness(Witness(2)),
            num_bits: 8,
            output: Witness(3),
        })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(0b1010u128)),
            (Witness(2), FieldElement::from(0b1100u128)),
            (Witness(3), FieldElement::from(0b0110u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_xor_invalid() {
        // w1 XOR w2 = w3, but w3 has wrong value
        let circuit = make_circuit(vec![Opcode::BlackBoxFuncCall(BlackBoxFuncCall::XOR {
            lhs: FunctionInput::Witness(Witness(1)),
            rhs: FunctionInput::Witness(Witness(2)),
            num_bits: 8,
            output: Witness(3),
        })]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(0b1010u128)),
            (Witness(2), FieldElement::from(0b1100u128)),
            (Witness(3), FieldElement::from(0b1111u128)), // Wrong!
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            0,
            "XOR opcode violation: 10 XOR 12 != 15 for 8 bits",
        );
    }

    #[test]
    fn test_missing_witness_in_expression() {
        let expr = Expression {
            mul_terms: vec![],
            linear_combinations: vec![(FieldElement::one(), Witness(1))],
            q_c: FieldElement::zero(),
        };

        let circuit = make_circuit(vec![Opcode::AssertZero(expr)]);

        // Empty witness map - missing w1
        let witness_map = WitnessMap::default();

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            0,
            "Invalid witness assignment: w1",
        );
    }

    #[test]
    fn test_call_opcode_valid() {
        let circuit = make_circuit(vec![Opcode::Call {
            id: AcirFunctionId::new(1),
            inputs: vec![Witness(1), Witness(2)],
            outputs: vec![Witness(3)],
            predicate: Expression::one(),
        }]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(1u128)),
            (Witness(2), FieldElement::from(2u128)),
            (Witness(3), FieldElement::from(3u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_call_opcode_missing_input() {
        let circuit = make_circuit(vec![Opcode::Call {
            id: AcirFunctionId::new(1),
            inputs: vec![Witness(1), Witness(2)],
            outputs: vec![Witness(3)],
            predicate: Expression::one(),
        }]);

        // Missing Witness(2)
        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(1u128)),
            (Witness(3), FieldElement::from(3u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_eq!(
            validate_witness(&backend, &witness_map, &circuit).unwrap_err(),
            OpcodeResolutionError::OpcodeNotSolvable(OpcodeNotSolvable::MissingAssignment(2)),
        );
    }

    #[test]
    fn test_call_opcode_missing_output() {
        let circuit = make_circuit(vec![Opcode::Call {
            id: AcirFunctionId::new(1),
            inputs: vec![Witness(1), Witness(2)],
            outputs: vec![Witness(3)],
            predicate: Expression::one(),
        }]);

        // Missing Witness(3) output
        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(1u128)),
            (Witness(2), FieldElement::from(2u128)),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_eq!(
            validate_witness(&backend, &witness_map, &circuit).unwrap_err(),
            OpcodeResolutionError::OpcodeNotSolvable(OpcodeNotSolvable::MissingAssignment(3)),
        );
    }

    #[test]
    fn test_call_opcode_skipped_with_zero_predicate() {
        // Predicate is zero, so call should be skipped even with missing witnesses
        let circuit = make_circuit(vec![Opcode::Call {
            id: AcirFunctionId::new(1),
            inputs: vec![Witness(1), Witness(2)],
            outputs: vec![Witness(3)],
            predicate: Expression {
                mul_terms: vec![],
                linear_combinations: vec![(FieldElement::one(), Witness(4))],
                q_c: FieldElement::zero(),
            },
        }]);

        // Witness(4) = 0, so predicate is false, call is skipped
        // Missing input/output witnesses should not cause an error
        let witness_map =
            WitnessMap::from(BTreeMap::from_iter([(Witness(4), FieldElement::zero())]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_memory_init_and_read() {
        let block_id = BlockId::new(0);

        let circuit = make_circuit(vec![
            // Initialize memory block with witnesses 1 and 2
            Opcode::MemoryInit {
                block_id,
                init: vec![Witness(1), Witness(2)],
                block_type: acir::circuit::opcodes::BlockType::Memory,
            },
            // Read from index 0 (Witness(0)=0) into witness 3
            Opcode::MemoryOp { block_id, op: MemOp::read_at_mem_index(Witness(0), Witness(3)) },
        ]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(0), FieldElement::zero()),
            (Witness(1), FieldElement::from(42u128)),
            (Witness(2), FieldElement::from(43u128)),
            (Witness(3), FieldElement::from(42u128)), // Should match value at index 0
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_memory_read_wrong_value() {
        let block_id = BlockId::new(0);

        let circuit = make_circuit(vec![
            Opcode::MemoryInit {
                block_id,
                init: vec![Witness(1), Witness(2)],
                block_type: acir::circuit::opcodes::BlockType::Memory,
            },
            Opcode::MemoryOp { block_id, op: MemOp::read_at_mem_index(Witness(0), Witness(3)) },
        ]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(0), FieldElement::zero()),
            (Witness(1), FieldElement::from(42u128)),
            (Witness(2), FieldElement::from(43u128)),
            (Witness(3), FieldElement::from(99u128)), // Wrong! Should be 42
        ]));

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            1,
            "Memory read opcode violation at index 0: expected 42 but found 99",
        );
    }

    #[test]
    fn test_memory_write_then_read() {
        let block_id = BlockId::new(0);

        let circuit = make_circuit(vec![
            // Initialize memory block
            Opcode::MemoryInit {
                block_id,
                init: vec![Witness(1), Witness(2)],
                block_type: acir::circuit::opcodes::BlockType::Memory,
            },
            // Write value from witness 3 to index 0 (Witness(0)=0)
            Opcode::MemoryOp { block_id, op: MemOp::write_to_mem_index(Witness(0), Witness(3)) },
            // Read from index 0 into witness 4
            Opcode::MemoryOp { block_id, op: MemOp::read_at_mem_index(Witness(0), Witness(4)) },
        ]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(0), FieldElement::zero()),
            (Witness(1), FieldElement::from(42u128)), // Initial value at index 0
            (Witness(2), FieldElement::from(43u128)), // Initial value at index 1
            (Witness(3), FieldElement::from(100u128)), // Value to write
            (Witness(4), FieldElement::from(100u128)), // Read should get written value
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_brillig_call_with_empty_witness_map() {
        // Create a BrilligCall opcode with input and output witnesses
        // Brillig calls are unconstrained and should be skipped during validation,
        // so this should pass even with an empty witness map
        let circuit = make_circuit(vec![Opcode::BrilligCall {
            id: BrilligFunctionId::new(0),
            inputs: vec![
                BrilligInputs::Single(Witness(1).into()),
                BrilligInputs::Single(Witness(2).into()),
            ],
            outputs: vec![BrilligOutputs::Simple(Witness(3))],
            predicate: Expression::one(),
        }]);

        // Empty witness map
        let witness_map = WitnessMap::default();

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_brillig_call_outputs_are_not_validated() {
        // A `BrilligCall` imposes no constraints, so the validator must not check its outputs.
        // Here the output witness holds an arbitrary value that no Brillig program needs to have
        // produced, and nothing constrained consumes it. Validation must still succeed because the
        // witness satisfies every constraint in the circuit (there are none). This is exactly the
        // behavior audit finding noir-claude#502 mistook for a bug.
        let circuit = make_circuit(vec![Opcode::BrilligCall {
            id: BrilligFunctionId::new(0),
            inputs: vec![BrilligInputs::Single(Witness(1).into())],
            outputs: vec![BrilligOutputs::Simple(Witness(2))],
            predicate: Expression::one(),
        }]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::from(7u128)),
            (Witness(2), FieldElement::from(123_456u128)), // arbitrary; intentionally not checked
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }

    #[test]
    fn test_brillig_output_validated_by_consuming_constraint() {
        // Brillig outputs are only ever "checked" via the later *constrained* opcodes that read
        // them. A wrong value is reported against that constrained opcode (index 1 here), never
        // against the unconstrained `BrilligCall` (index 0).
        let circuit = make_circuit(vec![
            Opcode::BrilligCall {
                id: BrilligFunctionId::new(0),
                inputs: vec![],
                outputs: vec![BrilligOutputs::Simple(Witness(1))],
                predicate: Expression::one(),
            },
            // Constrain the Brillig output: w1 - 5 == 0.
            Opcode::AssertZero(Expression {
                mul_terms: vec![],
                linear_combinations: vec![(FieldElement::one(), Witness(1))],
                q_c: -FieldElement::from(5u128),
            }),
        ]);

        let witness_map =
            WitnessMap::from(BTreeMap::from_iter([(Witness(1), FieldElement::from(6u128))]));

        let backend = Bn254BlackBoxSolver;
        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            1,
            "Invalid witness assignment: w1 - 5",
        );
    }

    #[test]
    fn error_on_memory_init_duplicate_block_id() {
        let block_id = BlockId::new(0);

        let circuit = make_circuit(vec![
            Opcode::MemoryInit {
                block_id,
                init: vec![],
                block_type: acir::circuit::opcodes::BlockType::Memory,
            },
            Opcode::MemoryInit {
                block_id,
                init: vec![],
                block_type: acir::circuit::opcodes::BlockType::Memory,
            },
        ]);

        let witness_map = WitnessMap::default();
        let backend = Bn254BlackBoxSolver;

        assert_unsatisfied_constraint(
            validate_witness(&backend, &witness_map, &circuit),
            1,
            format!("Attempted reinitialization of memory block {}", block_id.as_u32()).as_str(),
        );
    }

    fn recursive_aggregation_opcode() -> Opcode<FieldElement> {
        Opcode::BlackBoxFuncCall(BlackBoxFuncCall::RecursiveAggregation {
            verification_key: vec![FunctionInput::Witness(Witness(1))],
            proof: vec![FunctionInput::Witness(Witness(2))],
            public_inputs: vec![FunctionInput::Witness(Witness(3))],
            key_hash: FunctionInput::Witness(Witness(4)),
            proof_type: 0,
            predicate: FunctionInput::Witness(Witness(5)),
        })
    }

    #[test]
    fn test_recursive_aggregation_missing_inputs() {
        // Recursive aggregation is verified by the backend, but its operands must still be
        // assigned. An empty witness map leaves every operand unassigned, so validation must
        // report the first missing operand rather than silently succeeding.
        let circuit = make_circuit(vec![recursive_aggregation_opcode()]);

        let witness_map = WitnessMap::default();

        let backend = Bn254BlackBoxSolver;
        assert_eq!(
            validate_witness(&backend, &witness_map, &circuit).unwrap_err(),
            OpcodeResolutionError::OpcodeNotSolvable(OpcodeNotSolvable::MissingAssignment(1)),
        );
    }

    #[test]
    fn test_recursive_aggregation_with_assigned_inputs() {
        // With every operand assigned the opcode is treated as backend-owned and validation
        // succeeds without evaluating a constraint.
        let circuit = make_circuit(vec![recursive_aggregation_opcode()]);

        let witness_map = WitnessMap::from(BTreeMap::from_iter([
            (Witness(1), FieldElement::zero()),
            (Witness(2), FieldElement::zero()),
            (Witness(3), FieldElement::zero()),
            (Witness(4), FieldElement::zero()),
            (Witness(5), FieldElement::one()),
        ]));

        let backend = Bn254BlackBoxSolver;
        assert!(validate_witness(&backend, &witness_map, &circuit).is_ok());
    }
}
