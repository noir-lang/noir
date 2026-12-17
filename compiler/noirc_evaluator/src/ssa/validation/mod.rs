//! Validator that checks whether a function is well formed.
//!
//! It validates:
//!
//! SSA form
//!
//! - That the function contains exactly one return block.
//! - That every checked signed addition or subtraction instruction is
//!   followed by a corresponding truncate instruction with the expected bit sizes.
//! - That every narrowing cast is preceded by an instruction proving the value
//!   being cast fits into the destination type.
//! - That neither a `Truncate` nor a checked signed add/sub/mul consumes the result of an
//!   unchecked signed `Sub` (which may have underflowed to a field-negative value).
//!
//! Type checking
//! - Check that the input values of certain instructions matches that instruction's constraint
//!   At the moment, only [`Instruction::Binary`], [`Instruction::ArrayGet`], and [`Instruction::ArraySet`]
//!   are type checked.
use core::panic;
use std::borrow::Cow;
use std::sync::Arc;

use acvm::{
    AcirField, FieldElement,
    acir::{
        BlackBoxFunc,
        brillig::lengths::{ElementTypesLength, SemiFlattenedLength},
    },
};
use itertools::Itertools;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

pub(crate) mod dynamic_array_indices;
#[cfg(debug_assertions)]
pub(crate) mod flatten_post_check;
#[cfg(debug_assertions)]
pub(crate) mod rc_invariant;

use crate::ssa::{
    ir::{
        basic_block::BasicBlockId, dfg::DataFlowGraph, instruction::TerminatorInstruction,
        post_order::PostOrder,
    },
    ssa_gen::Ssa,
};

use super::ir::{
    function::Function,
    instruction::{Binary, BinaryOp, Instruction, InstructionId, Intrinsic},
    types::{NumericType, Type},
    value::{Value, ValueId},
};

/// Aside the function being validated, the validator maintains internal state
/// during instruction visitation to track patterns that span multiple instructions.
struct Validator<'f> {
    function: &'f Function,
    ssa: &'f Ssa,

    /// Whether to run the full ruleset (`true`), as for freshly parsed input SSA and fully
    /// codegen'd SSA, or only the rules that must hold at every point in the pipeline (`false`),
    /// assuming we started from valid SSA and applied a single pass.
    ///
    /// The `false` (between-passes) mode skips rules that generated (and simplified) SSA satisfies
    /// syntactically but that an optimization pass may legitimately break while staying semantically
    /// valid — e.g. the narrowing-cast guard: a pass can prove a cast is in range by construction
    /// without emitting a preceding `truncate`/`range_check` (which in ACIR would cost gates, since
    /// a `Cast` is free).
    full: bool,

    // State for validating narrowing casts.
    // Range checks are laid down in isolation and can make for safe casts
    // if they occurred before the value being cast to a smaller type.
    // Stores: A map of (value being range constrained, the value's max bit size)
    range_checks: HashMap<ValueId, u32>,

    // Element type of each `allocate` result, populated as we traverse blocks in
    // reverse post-order so the allocate is recorded before any of its uses.
    allocate_element_types: HashMap<ValueId, Type>,
}

impl<'f> Validator<'f> {
    fn new(function: &'f Function, ssa: &'f Ssa, full: bool) -> Self {
        Self {
            function,
            ssa,
            full,
            range_checks: HashMap::default(),
            allocate_element_types: HashMap::default(),
        }
    }

    /// Enforces that every narrowing cast is preceded by an instruction that
    /// guarantees the value being cast fits into the destination type.
    ///
    /// A `Cast` relabels the value's type without checking that it fits: ACIR
    /// emits no opcode for it, the SSA interpreter keeps the field element (see
    /// its handling of [`Instruction::Cast`]), and Brillig truncates to the
    /// destination bit size. So a *narrowing* cast — one whose source type can
    /// hold values that do not fit in the destination — is only well-defined
    /// when an earlier instruction has already constrained the value. A raw
    /// narrowing cast on e.g. a program input would otherwise give a value
    /// outside its type, on which the backends disagree, and downstream passes
    /// are free to fold the cast away (see the cast-chain simplifier).
    ///
    /// The value being cast must therefore be one of:
    /// 1. A value that was range-checked to a bit size that fits the destination.
    /// 2. The result of a `Truncate` to a bit size that fits the destination.
    /// 3. The quotient of a division by a constant whose result is known to fit.
    /// 4. A constant that is already in-range.
    ///
    /// Our initial SSA gen only generates preceding truncates for safe casts.
    /// The cases accepted here are extended past what we perform during our
    /// initial SSA gen to mirror the instruction simplifier and other logic that
    /// could be accepted as a safe cast.
    ///
    /// Widening casts, identity casts, and casts to `Field` keep an in-range value
    /// in range, so they are not checked.
    fn validate_narrowing_cast_invariant(&mut self, instruction_id: InstructionId) {
        let dfg = &self.function.dfg;

        let (cast_input, target_type) = match &dfg[instruction_id] {
            Instruction::Cast(cast_input, target_type) => (*cast_input, *target_type),
            // Range checks are laid down in isolation; record the constrained bit
            // size so a later cast of the same value can be recognized as safe.
            Instruction::RangeCheck { value, max_bit_size, .. } => {
                self.range_checks.insert(*value, *max_bit_size);
                return;
            }
            _ => return,
        };

        let source_type = dfg.type_of_value(cast_input).unwrap_numeric();
        let Some(target_bit_size) = narrowing_cast_target_bit_size(source_type, target_type) else {
            return;
        };

        // If the cast input has already been range constrained to a bit size that fits
        // in the destination type, we have a safe cast.
        if let Some(max_bit_size) = self.range_checks.get(&cast_input) {
            assert!(
                *max_bit_size <= target_bit_size,
                "Narrowing cast is preceded by a range check to {max_bit_size} bits, \
                 which does not fit in the {target_bit_size}-bit destination type {target_type}"
            );
            return;
        }

        match &dfg[cast_input] {
            Value::Instruction { instruction, .. } => match &dfg[*instruction] {
                Instruction::Truncate { value: _, bit_size, max_bit_size } => {
                    assert!(
                        *bit_size <= target_bit_size,
                        "Narrowing cast is preceded by a truncate to {bit_size} bits, \
                         which does not fit in the {target_bit_size}-bit destination type {target_type}"
                    );
                    assert!(*max_bit_size <= FieldElement::max_num_bits());
                }
                // Dividing a `numerator_bits`-bit value by a constant with `divisor_bits`
                // significant bits bounds the quotient: the divisor is ≥ 2^(divisor_bits - 1),
                // so the quotient is < 2^numerator_bits / 2^(divisor_bits - 1), i.e. it occupies
                // at most `numerator_bits - divisor_bits + 1` bits. (This matches the `< bit_size`
                // check in `simplify_truncate`, which folds the same `+ 1` into a strict
                // comparison.) The bound reasons about magnitude, so it only holds for
                // non-negative values: a signed division can yield a negative quotient whose
                // field representation spans the full source width, so signed numerators are
                // not accepted here.
                Instruction::Binary(Binary { lhs, rhs, operator: BinaryOp::Div, .. })
                    if dfg.is_constant(*rhs)
                        && !matches!(source_type, NumericType::Signed { .. }) =>
                {
                    let numerator_bits = dfg.type_of_value(*lhs).bit_size();
                    let divisor = dfg.get_numeric_constant(*rhs).unwrap();
                    let divisor_bits = divisor.num_bits();
                    let max_quotient_bits = numerator_bits.saturating_sub(divisor_bits) + 1;

                    assert!(
                        max_quotient_bits <= target_bit_size,
                        "Cast after div could exceed bit size: expected ≤ {target_bit_size}, got {max_quotient_bits}"
                    );
                }
                _ => {
                    panic!(
                        "Invalid narrowing cast from {source_type} to {target_type}: the value \
                         being cast is not guaranteed to fit in the destination type. A narrowing \
                         cast must be preceded by a truncate, a range check, or a division by a \
                         constant that bounds the value."
                    );
                }
            },
            Value::NumericConstant { constant, .. } => {
                let max_val_bits = constant.num_bits();
                assert!(
                    max_val_bits <= target_bit_size,
                    "Constant too large for cast target: {max_val_bits} bits > {target_bit_size}"
                );
            }
            _ => {
                panic!(
                    "Invalid narrowing cast from {source_type} to {target_type}: the value being \
                     cast is not preceded by a valid truncation or range check, nor otherwise \
                     known to be in range."
                );
            }
        }
    }

    // Validates there is exactly one return block
    fn validate_single_return_block(&self) {
        let reachable_blocks = self.function.reachable_blocks();

        let return_blocks: HashSet<_> = reachable_blocks
            .iter()
            .filter(|block| {
                let terminator = self.function.dfg[**block].terminator().unwrap_or_else(|| {
                    panic!("Function {} has no terminator in block {block}", self.function.id())
                });
                matches!(terminator, TerminatorInstruction::Return { .. })
            })
            .collect();

        if return_blocks.len() > 1 {
            panic!("Function {} has multiple return blocks {return_blocks:?}", self.function.id())
        }
    }

    /// `enable_side_effects` is only introduced once a function has been reduced to a
    /// single block by `flatten_cfg`; encountering one alongside any branching control
    /// flow indicates a malformed SSA.
    fn validate_enable_side_effects_only_without_control_flow(&self) {
        let reachable_blocks = self.function.reachable_blocks();
        if reachable_blocks.len() <= 1 {
            return;
        }

        for block in &reachable_blocks {
            for instruction in self.function.dfg[*block].instructions() {
                if matches!(
                    self.function.dfg[*instruction],
                    Instruction::EnableSideEffectsIf { .. }
                ) {
                    panic!(
                        "Function {} contains an enable_side_effects instruction but has {} blocks; \
                         enable_side_effects is only valid in functions with no control flow",
                        self.function.id(),
                        reachable_blocks.len(),
                    );
                }
            }
        }
    }

    /// Validates that the instruction has the expected types associated with the values in each instruction
    fn type_check_instruction(&self, instruction: InstructionId) {
        let dfg = &self.function.dfg;
        match &dfg[instruction] {
            Instruction::Binary(Binary { lhs, rhs, operator }) => {
                let lhs_type = dfg.type_of_value(*lhs);
                let rhs_type = dfg.type_of_value(*rhs);

                assert_eq!(
                    lhs_type, rhs_type,
                    "Left-hand side and right-hand side of `{operator}` must have the same type"
                );

                if *lhs_type == Type::field()
                    && matches!(
                        operator,
                        BinaryOp::Lt
                            | BinaryOp::And
                            | BinaryOp::Or
                            | BinaryOp::Xor
                            | BinaryOp::Shl
                            | BinaryOp::Shr
                    )
                {
                    panic!("Cannot use `{operator}` with field elements");
                }

                // `expand_signed_checks` lowers a checked signed add/sub/mul by truncating its
                // operands. Truncating the result of an unchecked signed Sub is forbidden (see the
                // `Truncate` rule below): the Sub may have underflowed to a field-negative value. So
                // a checked signed add/sub/mul must not consume an unchecked signed Sub result.
                if matches!(
                    operator,
                    BinaryOp::Add { unchecked: false }
                        | BinaryOp::Sub { unchecked: false }
                        | BinaryOp::Mul { unchecked: false }
                ) && (defined_by_unchecked_signed_sub(dfg, *lhs)
                    || defined_by_unchecked_signed_sub(dfg, *rhs))
                {
                    panic!(
                        "Checked signed `{operator}` consumes the result of an unchecked signed Sub, \
                         which may have underflowed. Prevent the underflow before the Sub (Field \
                         arithmetic with an explicit 2^bit_size addition), or its expansion would \
                         produce a forbidden Truncate of the unchecked Sub."
                    );
                }
            }
            Instruction::Not(value) => {
                let value_type = dfg.type_of_value(*value);
                if *value_type == Type::field() {
                    // ACIR lowers `not` as `2^bit_size - 1 - x`, and a field's bit size is the
                    // modulus' — there is no such constant. The frontend, the SSA interpreter and
                    // Brillig all decline `!` on a field for the same reason.
                    panic!("Cannot use `not` with field elements");
                }
                if !value_type.is_numeric() {
                    panic!("Not operand must be numeric, got {value_type}");
                }
            }
            Instruction::ArrayGet { array, index, .. }
            | Instruction::ArraySet { array, index, .. } => {
                let index_type = dfg.type_of_value(*index);
                if !matches!(*index_type, Type::Numeric(NumericType::Unsigned { bit_size: 32 })) {
                    panic!("ArrayGet/ArraySet index must be u32");
                }
                let array_type = dfg.type_of_value(*array);
                if !array_type.is_array() {
                    panic!("ArrayGet/ArraySet must operate on an array; got {array_type}");
                }
                assert!(!array_type.is_nested_vector(), "ICE: Nested vector type is not supported");
                let instruction_results = dfg.instruction_results(instruction);
                for result in instruction_results {
                    let return_type = dfg.type_of_value(*result);
                    assert!(
                        !return_type.is_nested_vector(),
                        "ICE: Nested vector type is not supported"
                    );
                }

                // An `array_get`'s result type and an `array_set`'s value type are
                // annotations on the instruction, not derived from the array type, so
                // they must be checked: otherwise an element could be read back out at
                // a *stronger* reference type than the array holds, laundering a `&T`
                // into a `&mut T` and defeating the guarantee that no write can happen
                // through an immutably-typed value (see `Type::can_be_used_as`).
                //
                // This deliberately only covers accesses where a reference is involved.
                // Passes are allowed to leave an element access whose *numeric* type no
                // longer agrees with the array in code they have already proven
                // unreachable (see
                // `remove_unreachable_instructions::tests::replaces_array_get_following_conditional_constraint_with_default_if_index_was_defaulted`),
                // and that laxness is orthogonal to reference mutability.
                if let Some(element_types) = element_types_of(&array_type)
                    && array_type.contains_reference()
                {
                    // The element the access touches, when it can be pinned down
                    // statically; `None` means "could be any of `element_types`".
                    let element_type = resolved_element_type(dfg, element_types, *array, *index);
                    let compatible = |check: &dyn Fn(&Type) -> bool| match element_type {
                        Some(element) => check(element),
                        None => element_types.iter().any(check),
                    };

                    match &dfg[instruction] {
                        Instruction::ArrayGet { .. } => {
                            let result_type = dfg.type_of_value(instruction_results[0]);
                            if !compatible(&|element: &Type| element.can_be_used_as(&result_type)) {
                                panic!(
                                    "ArrayGet result type {result_type} is not compatible with the element type of {array_type}"
                                );
                            }
                        }
                        Instruction::ArraySet { value, .. } => {
                            let value_type = dfg.type_of_value(*value);
                            if !compatible(&|element: &Type| value_type.can_be_used_as(element)) {
                                panic!(
                                    "ArraySet value type {value_type} is not compatible with the element type of {array_type}"
                                );
                            }
                            // The result exposes the untouched elements of the input
                            // array, so it must not strengthen them either. That needs
                            // no check: `Instruction::result_type` derives an
                            // `ArraySet`'s result type from its array operand, so the
                            // two are equal by construction.
                        }
                        _ => unreachable!("checked by the outer match"),
                    }
                }
            }
            Instruction::Call { func, arguments } => {
                self.type_check_call(instruction, func, arguments);
            }
            Instruction::Constrain(lhs, rhs, _) | Instruction::ConstrainNotEqual(lhs, rhs, _) => {
                let lhs_type = dfg.type_of_value(*lhs);
                let rhs_type = dfg.type_of_value(*rhs);
                if lhs_type != rhs_type {
                    panic!(
                        "Left-hand side and right-hand side of constrain must have the same type"
                    );
                }
                // Constrain instructions are only defined for numeric values: aggregate
                // equality is decomposed elementwise during SSA generation, and references
                // / functions are never legal operands. Enforcing this here lets later
                // passes assume that any `Value::Instruction` operand of a constrain is a
                // numeric instruction (e.g. `MakeArray` cannot reach here).
                if !matches!(*lhs_type, Type::Numeric(_)) {
                    panic!("Constrain operands must be numeric, got {lhs_type}");
                }
            }
            Instruction::MakeArray { elements, typ: _ } => {
                let result_type = self.assert_one_result(instruction, "MakeArray");

                let composite_type = match &*result_type {
                    Type::Array(composite_type, length) => {
                        let types_length =
                            ElementTypesLength(crate::brillig::assert_u32(composite_type.len()));
                        let array_semi_flattened_length = types_length * *length;
                        let elements_length =
                            SemiFlattenedLength(crate::brillig::assert_u32(elements.len()));
                        if elements_length != array_semi_flattened_length {
                            panic!(
                                "MakeArray returns an array of flattened length {array_semi_flattened_length}, but it has {elements_length} elements"
                            );
                        }
                        composite_type
                    }
                    Type::Vector(composite_type) => {
                        if composite_type.is_empty() {
                            if !elements.is_empty() {
                                panic!(
                                    "MakeArray vector has non-zero {} elements but composite type is empty",
                                    elements.len(),
                                );
                            }
                        } else if elements.len() % composite_type.len() != 0 {
                            panic!(
                                "MakeArray vector has {} elements but composite type has {} types which don't divide the number of elements",
                                elements.len(),
                                composite_type.len()
                            );
                        }
                        composite_type
                    }
                    _ => {
                        panic!("MakeArray must return an array or vector type, not {result_type}");
                    }
                };

                let composite_type_len = composite_type.len();
                for (index, element) in elements.iter().enumerate() {
                    let element_type = dfg.type_of_value(*element);
                    let expected_type = &composite_type[index % composite_type_len];
                    if !element_type.can_be_used_as(expected_type) {
                        panic!(
                            "MakeArray has incorrect element type at index {index}: expected {expected_type}, got {element_type}"
                        );
                    }
                }
            }
            Instruction::IfElse { then_value, else_value, .. } => {
                // `Instruction::result_type` derives an `IfElse`'s result type from its
                // `then_value` alone, so the `else_value` is the side that can smuggle a
                // stronger reference out: `if_else c, <&mut Field>, <&Field>` would hand
                // back the immutable reference typed `&mut Field` on the else path.
                let result_type = self.assert_one_result(instruction, "IfElse");
                for (value, side) in [(then_value, "then"), (else_value, "else")] {
                    let value_type = dfg.type_of_value(*value);
                    if !value_type.can_be_used_as(&result_type) {
                        panic!(
                            "IfElse {side} value type {value_type} is not compatible with the result type {result_type}"
                        );
                    }
                }
            }
            Instruction::Load { address } => {
                // Checked for *every* load, not just those whose address is an
                // `allocate` result tracked by `track_allocate_and_check_load_store`:
                // when the address is a parameter, a block argument, or any other
                // opaque value, that tracking sees nothing, and an unchecked result
                // type could strengthen the pointee's reference mutability — e.g.
                // `load v0 -> &mut Field` from a `v0: &&Field` hands out a writable
                // alias of an immutable reference.
                let address_type = dfg.type_of_value(*address);
                let Type::Reference(address_value_type, _) = &*address_type else {
                    panic!("Load address must be a reference type, got {address_type}");
                };

                let result_type = self.assert_one_result(instruction, "Load");
                if !address_value_type.can_be_used_as(&result_type) {
                    panic!(
                        "Load result type {result_type} is not compatible with address type {address_type}"
                    );
                }
            }
            Instruction::Store { address, value } => {
                let address_type = dfg.type_of_value(*address);
                let Type::Reference(address_value_type, mutable) = &*address_type else {
                    panic!("Store address must be a reference type, got {address_type}");
                };
                if !mutable {
                    panic!("Store address must be a mutable reference, got {address_type}");
                }

                let value_type = dfg.type_of_value(*value);
                if !value_type.can_be_used_as(address_value_type) {
                    panic!(
                        "Store address type {address_value_type} does not match value type {value_type}"
                    );
                }
            }
            Instruction::Truncate { value, .. } => {
                // Truncating an unchecked signed sub is not allowed, because the truncate
                // is not compatible with a potential underflow due to the unchecked subtraction.
                // Unsigned unchecked subs must have already proven that the underflow is impossible.
                if defined_by_unchecked_signed_sub(dfg, *value) {
                    panic!(
                        "Truncate follows a signed integer-typed unchecked Sub, which may underflow. \
                         Use Field arithmetic with an explicit 2^bit_size addition before the \
                         Sub to prevent integer underflow, then Truncate the Field result."
                    );
                }
            }
            Instruction::EnableSideEffectsIf { condition } => {
                let condition_type = dfg.type_of_value(*condition);
                assert_u1(&condition_type, "enable_side_effects condition");
            }
            Instruction::DecrementRc { .. } => {
                panic!("DecrementRc instructions unexpectedly emitted");
            }
            _ => (),
        }
    }

    fn type_check_call(&self, instruction: InstructionId, func: &ValueId, arguments: &[ValueId]) {
        let dfg = &self.function.dfg;
        match &dfg[*func] {
            Value::Intrinsic(intrinsic) => {
                self.type_check_intrinsic(instruction, arguments, intrinsic);
            }
            Value::Function(func_id) => {
                let called_function = &self.ssa.functions[func_id];

                let parameter_types = called_function.view().parameter_types();
                assert_eq!(
                    arguments.len(),
                    parameter_types.len(),
                    "Function call to {func_id} expected {} parameters, but got {}",
                    parameter_types.len(),
                    arguments.len()
                );

                for (index, (argument, parameter_type)) in
                    arguments.iter().zip_eq(parameter_types).enumerate()
                {
                    let argument_type = dfg.type_of_value(*argument);
                    if !argument_type.can_be_used_as(&parameter_type) {
                        panic!(
                            "Argument #{} to {func_id} has type {parameter_type}, but {argument_type} was given",
                            index + 1,
                        );
                    }
                }

                if let Some(returns) = called_function.returns() {
                    let instruction_results = dfg.instruction_results(instruction);
                    if instruction_results.len() != returns.len() {
                        panic!(
                            "Function call to {} expected {} return values, but got {}",
                            func_id,
                            instruction_results.len(),
                            returns.len(),
                        );
                    }
                    for (index, (instruction_result, return_value)) in
                        instruction_results.iter().zip_eq(returns).enumerate()
                    {
                        let return_type = called_function.dfg.type_of_value(*return_value);
                        let instruction_result_type = dfg.type_of_value(*instruction_result);
                        if !return_type.can_be_used_as(&instruction_result_type) {
                            panic!(
                                "Function call to {} expected return type {}, but got {} (at position {})",
                                func_id,
                                instruction_result_type,
                                return_type,
                                index + 1
                            );
                        }
                    }
                }
            }
            _ => (),
        }
    }

    fn type_check_intrinsic(
        &self,
        instruction: InstructionId,
        arguments: &[ValueId],
        intrinsic: &Intrinsic,
    ) {
        match intrinsic {
            Intrinsic::ToRadix(_) => {
                // fn __to_le_radix<let N: u32>(value: Field, radix: u32) -> [u8; N] {}
                // fn __to_be_radix<let N: u32>(value: Field, radix: u32) -> [u8; N] {}
                let (value_type, radix_type) = self.assert_two_arguments(arguments, "ToRadix");
                assert_field(&value_type, "ToRadix value");
                assert_u32(&radix_type, "ToRadix radix");

                let result_type = self.assert_one_result(instruction, "ToRadix");
                assert_u8_array(&result_type, "to_radix output");
            }
            Intrinsic::ToBits(_) => {
                // fn __to_le_bits<let N: u32>(value: Field) -> [u1; N] {}
                // fn __to_be_bits<let N: u32>(value: Field) -> [u1; N] {}
                let value_type = self.assert_one_argument(arguments, "ToBits");
                assert_field(&value_type, "ToBits value");

                let result_type = self.assert_one_result(instruction, "ToBits");
                assert_u1_array(&result_type, "to_bits output");
            }
            Intrinsic::ArrayLen => {
                // fn len(self: [T; N]) -> u32 {}
                let argument_type = self.assert_one_argument(arguments, "ArrayLen");
                assert_array(&argument_type, "ArrayLen argument");

                let result_type = self.assert_one_result(instruction, "ArrayLen");
                assert_u32(&result_type, "ArrayLen return");
            }
            Intrinsic::ArrayAsStrUnchecked => {
                // fn as_str_unchecked(self: [u8; N]) -> str<N> {}
                let argument_type = self.assert_one_argument(arguments, "ArrayAsStrUnchecked");
                let array_length = assert_u8_array(&argument_type, "ArrayAsStrUnchecked argument");

                let result_type = self.assert_one_result(instruction, "ArrayAsStrUnchecked");
                let string_length = assert_u8_array(&result_type, "ArrayAsStrUnchecked argument");
                assert_eq!(
                    array_length, string_length,
                    "ArrayAsStrUnchecked array length must match string length"
                );
            }
            Intrinsic::AsVector => {
                // fn as_vector(self: [T; N]) -> [T] {}
                let argument_type = self.assert_one_argument(arguments, "AsVector");
                let (array_types, _array_length) =
                    assert_array(&argument_type, "AsVector argument");

                let results = self.function.dfg.instruction_results(instruction);
                assert_eq!(results.len(), 2, "Expected two results for AsVector",);

                let length_type = self.function.dfg.type_of_value(results[0]);
                assert_u32(&length_type, "AsVector length");

                let vector_type = self.function.dfg.type_of_value(results[1]);
                let vector_types = assert_vector(&vector_type, "AsVector return");
                assert_eq!(
                    array_types, vector_types,
                    "AsVector input array element types must match output vector element types"
                );
            }
            Intrinsic::AssertConstant => {
                // fn assert_constant<T>(x: T) {}
                self.assert_no_results(instruction, "AssertConstant");
            }
            Intrinsic::StaticAssert => {
                // fn static_assert<T>(predicate: bool, message: T) {}
                assert!(!arguments.is_empty(), "StaticAssert must have at least one argument");

                let predicate_type = self.function.dfg.type_of_value(arguments[0]);
                assert_u1(&predicate_type, "StaticAssert predicate");

                self.assert_no_results(instruction, "StaticAssert");
            }
            Intrinsic::VectorPushBack | Intrinsic::VectorPushFront => {
                // fn push_back(self: [T], elem: T) -> Self {}
                // fn push_front(self: [T], elem: T) -> Self {}
                assert!(arguments.len() >= 2, "VectorPush must have at least two arguments");

                let vector_length_type = self.function.dfg.type_of_value(arguments[0]);
                assert_u32(&vector_length_type, "VectorPush self length");

                let vector_type = self.function.dfg.type_of_value(arguments[1]);
                let vector_element_types = assert_vector(&vector_type, "VectorPush self vector");

                let (returned_vector_length_type, returned_vector_type) =
                    self.assert_two_results(instruction, "VectorPush");
                assert_u32(&returned_vector_length_type, "VectorPush returned length");
                let returned_vector_element_types =
                    assert_vector(&returned_vector_type, "VectorPush returned vector");
                assert_eq!(
                    vector_element_types, returned_vector_element_types,
                    "VectorPush self vector element types must match returned vector element types"
                );
            }
            Intrinsic::VectorPopBack => {
                // fn pop_back(self: [T]) -> (Self, T) {}
                let (vector_length_type, vector_type) =
                    self.assert_two_arguments(arguments, "VectorPopBack");
                assert_u32(&vector_length_type, "VectorPopBack self length");
                let vector_element_types = assert_vector(&vector_type, "VectorPopBack self vector");

                let results = self.function.dfg.instruction_results(instruction);
                assert!(results.len() >= 2, "Expected at least two results for VectorPopBack");

                let returned_vector_length_type = self.function.dfg.type_of_value(results[0]);
                assert_u32(&returned_vector_length_type, "VectorPopBack returned length");

                let returned_vector_type = self.function.dfg.type_of_value(results[1]);
                let returned_vector_element_types =
                    assert_vector(&returned_vector_type, "VectorPopBack returned vector");
                assert_eq!(
                    vector_element_types, returned_vector_element_types,
                    "VectorPopBack self vector element types must match returned vector element types"
                );
            }
            Intrinsic::VectorPopFront => {
                // fn pop_front(self: [T]) -> (T, Self) {}
                let (vector_length_type, vector_type) =
                    self.assert_two_arguments(arguments, "VectorPopFront");
                assert_u32(&vector_length_type, "VectorPopFront self length");
                let vector_element_types =
                    assert_vector(&vector_type, "VectorPopFront self vector");

                let results = self.function.dfg.instruction_results(instruction);
                assert!(results.len() >= 2, "Expected at least two results for VectorPopFront");

                let returned_vector_type =
                    self.function.dfg.type_of_value(results[results.len() - 1]);
                let returned_vector_element_types =
                    assert_vector(&returned_vector_type, "VectorPopFront returned vector");
                assert_eq!(
                    vector_element_types, returned_vector_element_types,
                    "VectorPopFront self vector element types must match returned vector element types"
                );

                let returned_vector_length_type =
                    self.function.dfg.type_of_value(results[results.len() - 2]);
                assert_u32(&returned_vector_length_type, "VectorPopFront returned length");
            }
            Intrinsic::VectorInsert => {
                // fn insert(self: [T], index: u32, elem: T) -> Self {}
                assert!(arguments.len() >= 3, "VectorInsert must have at least three arguments");

                let vector_length_type = self.function.dfg.type_of_value(arguments[0]);
                assert_u32(&vector_length_type, "VectorInsert self length");

                let vector_type = self.function.dfg.type_of_value(arguments[1]);
                let vector_element_types = assert_vector(&vector_type, "VectorInsert self vector");

                let index_type = self.function.dfg.type_of_value(arguments[2]);
                assert_u32(&index_type, "VectorInsert index");

                let (returned_vector_length_type, returned_vector_type) =
                    self.assert_two_results(instruction, "VectorInsert");
                assert_u32(&returned_vector_length_type, "VectorInsert returned length");
                let returned_vector_element_types =
                    assert_vector(&returned_vector_type, "VectorInsert returned vector");
                assert_eq!(
                    vector_element_types, returned_vector_element_types,
                    "VectorInsert self vector element types must match returned vector element types"
                );
            }
            Intrinsic::VectorRemove => {
                // fn remove(self: [T], index: u32) -> (Self, T) {}
                let (vector_length_type, vector_type, index_type) =
                    self.assert_three_arguments(arguments, "VectorRemove");

                assert_u32(&vector_length_type, "VectorRemove self length");

                let vector_element_types = assert_vector(&vector_type, "VectorRemove self vector");

                assert_u32(&index_type, "VectorRemove index");

                let results = self.function.dfg.instruction_results(instruction);
                assert!(results.len() >= 2, "Expected at least two results for VectorRemove");

                let returned_vector_length_type = self.function.dfg.type_of_value(results[0]);
                assert_u32(&returned_vector_length_type, "VectorRemove returned length");

                let returned_vector_type = self.function.dfg.type_of_value(results[1]);
                let returned_vector_element_types =
                    assert_vector(&returned_vector_type, "VectorRemove returned vector");
                assert_eq!(
                    vector_element_types, returned_vector_element_types,
                    "VectorRemove self vector element types must match returned vector element types"
                );
            }
            Intrinsic::ApplyRangeConstraint => {
                // fn __assert_max_bit_size(value: Field, bit_size: u32) {}
                let (value_type, bit_size_type) =
                    self.assert_two_arguments(arguments, "ApplyRangeConstraint");
                assert_field(&value_type, "ApplyRangeConstraint value");
                assert_u32(&bit_size_type, "ApplyRangeConstraint bit size");
            }
            Intrinsic::StrAsBytes => {
                // fn as_bytes(self: str<N>) -> [u8; N] {}
                let argument_type = self.assert_one_argument(arguments, "StrAsBytes");
                let string_length = assert_u8_array(&argument_type, "StrAsBytes argument");

                let result_type = self.assert_one_result(instruction, "StrAsBytes");
                let array_length = assert_u8_array(&result_type, "StrAsBytes argument");
                assert_eq!(
                    string_length, array_length,
                    "StrAsBytes string length must match array length"
                );
            }
            Intrinsic::Hint(_) => {
                // fn black_box<T>(value: T) -> T {}
                // Not much we can do here (T might be `()` so arguments aren't guaranteed)
            }
            Intrinsic::AsWitness => {
                // fn as_witness(x: Field) {}
                let argument_type = self.assert_one_argument(arguments, "AsWitness");
                assert_field(&argument_type, "AsWitness argument");

                self.assert_no_results(instruction, "AsWitness");
            }
            Intrinsic::IsUnconstrained => {
                // fn is_unconstrained() -> bool {}
                assert_arguments_length(arguments, 0, "IsUnconstrained");

                let result_type = self.assert_one_result(instruction, "IsUnconstrained");
                assert_u1(&result_type, "IsUnconstrained result");
            }
            Intrinsic::DerivePedersenGenerators => {
                // fn __derive_generators<let N: u32, let M: u32>(
                //     domain_separator_bytes: [u8; M],
                //     starting_index: u32,
                // ) -> [EmbeddedCurvePoint; N] {}
                let (domain_separator_bytes_type, starting_index_type) =
                    self.assert_two_arguments(arguments, "DerivePedersenGenerators");
                assert_u8_array(
                    &domain_separator_bytes_type,
                    "DerivePedersenGenerators domain_separator_bytes",
                );
                assert_u32(&starting_index_type, "DerivePedersenGenerators starting_index");

                let result_type = self.assert_one_result(instruction, "DerivePedersenGenerators");
                let (result_elements, _array_length) =
                    assert_array(&result_type, "DerivePedersenGenerators result");
                assert_eq!(
                    result_elements.len(),
                    2,
                    "Expected derive_pedersen_generators result element types length to be 2, got: {}",
                    result_elements.len(),
                );
                assert_field(&result_elements[0], "derive_pedersen_generators result x");
                assert_field(&result_elements[1], "derive_pedersen_generators result y");
            }
            Intrinsic::FieldLessThan => {
                // fn __field_less_than(x: Field, y: Field) -> bool {}
                let (x_type, y_type) = self.assert_two_arguments(arguments, "FieldLessThan");
                assert_field(&x_type, "FieldLessThan x");
                assert_field(&y_type, "FieldLessThan y");

                let result_type = self.assert_one_result(instruction, "FieldLessThan");
                assert_u1(&result_type, "FieldLessThan result");
            }
            Intrinsic::ArrayRefCount => {
                // fn array_refcount<T, let N: u32>(array: [T; N]) -> u32 {}
                let array_type = self.assert_one_argument(arguments, "ArrayRefCount");
                assert_array(&array_type, "ArrayRefCount array");

                let result_type = self.assert_one_result(instruction, "ArrayRefCount");
                assert_u32(&result_type, "ArrayRefCount result");
            }
            Intrinsic::VectorRefCount => {
                // fn vector_refcount<T>(vector: [T]) -> u32 {}
                let (vector_length_type, vector_type) =
                    self.assert_two_arguments(arguments, "VectorRefCount");
                assert_u32(&vector_length_type, "VectorRefCount length");
                assert_vector(&vector_type, "VectorRefCount vector");

                let result_type = self.assert_one_result(instruction, "VectorRefCount");
                assert_u32(&result_type, "VectorRefCount result");
            }
            Intrinsic::BlackBox(blackbox) => {
                self.type_check_black_box(instruction, arguments, blackbox);
            }
        }
    }

    fn type_check_black_box(
        &self,
        instruction: InstructionId,
        arguments: &[ValueId],
        blackbox: &BlackBoxFunc,
    ) {
        let dfg = &self.function.dfg;
        match blackbox {
            BlackBoxFunc::AND | BlackBoxFunc::XOR => {
                assert_eq!(arguments.len(), 2);
                let value_typ = dfg.type_of_value(arguments[0]);
                assert!(
                    matches!(
                        *value_typ,
                        Type::Numeric(NumericType::Unsigned { .. } | NumericType::Signed { .. })
                    ),
                    "Bitwise operation performed on non-integer type"
                );
            }
            BlackBoxFunc::AES128Encrypt => {
                // fn aes128_encrypt_padded_input<let N: u32>(
                //     input: [u8; N],  // N must be a multiple of 16
                //     iv: [u8; 16],
                //     key: [u8; 16],
                // ) -> [u8; N] {}
                let (input_type, iv_type, key_type) =
                    self.assert_three_arguments(arguments, "aes128_encrypt");

                let input_length = assert_u8_array(&input_type, "aes128_encrypt input");
                assert!(
                    input_length.is_multiple_of(16),
                    "aes128_encrypt input length must be a multiple of 16"
                );

                let iv_length = assert_u8_array(&iv_type, "aes128_encrypt iv");
                assert_array_length(iv_length, 16, "aes128_encrypt iv");

                let key_length = assert_u8_array(&key_type, "aes128_encrypt key");
                assert_array_length(key_length, 16, "aes128_encrypt key");

                let result_type = self.assert_one_result(instruction, "aes128_encrypt");
                let result_length = assert_u8_array(&result_type, "aes128_encrypt output");
                assert_eq!(
                    result_length, input_length,
                    "aes128_encrypt input length must match output length"
                );
            }
            BlackBoxFunc::AES256Encrypt => {
                // fn aes256_encrypt_padded_input<let N: u32>(
                //     input: [u8; N],  // N must be a multiple of 16
                //     iv: [u8; 16],
                //     key: [u8; 32],
                // ) -> [u8; N] {}
                let (input_type, iv_type, key_type) =
                    self.assert_three_arguments(arguments, "aes256_encrypt");

                let input_length = assert_u8_array(&input_type, "aes256_encrypt input");
                assert!(
                    input_length.is_multiple_of(16),
                    "aes256_encrypt input length must be a multiple of 16"
                );

                let iv_length = assert_u8_array(&iv_type, "aes256_encrypt iv");
                assert_array_length(iv_length, 16, "aes256_encrypt iv");

                let key_length = assert_u8_array(&key_type, "aes256_encrypt key");
                assert_array_length(key_length, 32, "aes256_encrypt key");

                let result_type = self.assert_one_result(instruction, "aes256_encrypt");
                let result_length = assert_u8_array(&result_type, "aes256_encrypt output");
                assert_eq!(
                    result_length, input_length,
                    "aes256_encrypt input length must match output length"
                );
            }
            BlackBoxFunc::Blake2s | BlackBoxFunc::Blake3 => {
                // fn blake2s<let N: u32>(input: [u8; N]) -> [u8; 32]
                // fn __blake3<let N: u32>(input: [u8; N]) -> [u8; 32] {}
                let input_type = self.assert_one_argument(arguments, "blake");
                assert_u8_array(&input_type, "blake input");

                let result_type = self.assert_one_result(instruction, "blake");
                let result_length = assert_u8_array(&result_type, "blake output");
                assert_array_length(result_length, 32, "blake output");
            }
            BlackBoxFunc::EcdsaSecp256k1 | BlackBoxFunc::EcdsaSecp256r1 => {
                // fn verify_signature<let N: u32>(
                //     public_key_x: [u8; 32],
                //     public_key_y: [u8; 32],
                //     signature: [u8; 64],
                //     message_hash: [u8; N],
                //     predicate: bool,
                // ) -> bool
                assert_arguments_length(arguments, 5, "ecdsa_secp_256");

                let public_key_x = arguments[0];
                let public_key_x_type = dfg.type_of_value(public_key_x);
                let public_key_x_length =
                    assert_u8_array(&public_key_x_type, "ecdsa_secp256 public_key_x");
                assert_array_length(public_key_x_length, 32, "ecdsa_secp256 public_key_x");

                let public_key_y = arguments[1];
                let public_key_y_type = dfg.type_of_value(public_key_y);
                let public_key_y_length =
                    assert_u8_array(&public_key_y_type, "ecdsa_secp256 public_key_y");
                assert_array_length(public_key_y_length, 32, "ecdsa_secp256 public_key_y");

                let signature = arguments[2];
                let signature_type = dfg.type_of_value(signature);
                let signature_length = assert_u8_array(&signature_type, "ecdsa_secp256 signature");
                assert_array_length(signature_length, 64, "ecdsa_secp256 signature");

                let message_hash = arguments[3];
                let message_hash_type = dfg.type_of_value(message_hash);
                assert_array(&message_hash_type, "ecdsa_secp256 message_hash");

                let predicate_type = dfg.type_of_value(arguments[4]);
                assert_u1(&predicate_type, "ecdsa_secp256 predicate");

                let results = dfg.instruction_results(instruction);
                assert_eq!(results.len(), 1, "Expected one result");
                let result_type = dfg.type_of_value(results[0]);
                assert_u1(&result_type, "ecdsa_secp256 result");
            }
            BlackBoxFunc::EmbeddedCurveAdd => {
                // fn embedded_curve_add_array_return(
                //     _point1: EmbeddedCurvePoint,
                //     _point2: EmbeddedCurvePoint,
                //     _predicate: bool,
                // ) -> [EmbeddedCurvePoint; 1] {}
                //
                // struct EmbeddedCurvePoint {
                //     x: Field,
                //     y: Field,
                // }
                assert_arguments_length(arguments, 5, "embedded_curve_add");

                assert_embedded_curve_point(arguments, 0, dfg, "embedded_curve_add _point1");
                assert_embedded_curve_point(arguments, 2, dfg, "embedded_curve_add _point2");

                let predicate_type = dfg.type_of_value(arguments[4]);
                assert_u1(&predicate_type, "embedded_curve_add _predicate");

                let result_type = self.assert_one_result(instruction, "embedded_curve_add");
                let (result_elements, result_length) =
                    assert_array(&result_type, "embedded_curve_add result");
                assert_array_length(result_length, 1, "embedded_curve_add result length");
                assert_eq!(
                    result_elements.len(),
                    2,
                    "Expected embedded_curve_add result element types length to be 2, got: {}",
                    result_elements.len(),
                );
                assert_field(&result_elements[0], "embedded_curve_add result x");
                assert_field(&result_elements[1], "embedded_curve_add result y");
            }
            BlackBoxFunc::Keccakf1600 => {
                // fn keccakf1600(input: [u64; 25]) -> [u64; 25] {}
                let input_type = self.assert_one_argument(arguments, "keccakf1600");
                let input_length = assert_u64_array(&input_type, "keccakf1600 input");
                assert_array_length(input_length, 25, "keccakf1600 input");

                let results = dfg.instruction_results(instruction);
                assert_eq!(results.len(), 1);
                let result_type = dfg.type_of_value(results[0]);
                let result_length = assert_u64_array(&result_type, "keccakf1600 result");
                assert_array_length(result_length, 25, "keccakf1600 result");
            }
            BlackBoxFunc::MultiScalarMul => {
                //  fn multi_scalar_mul_array_return<let N: u32>(
                //     points: [EmbeddedCurvePoint; N],
                //     scalars: [EmbeddedCurveScalar; N],
                //     predicate: bool,
                // ) -> [EmbeddedCurvePoint; 1] {}
                let (points_type, scalars_type, predicate_type) =
                    self.assert_three_arguments(arguments, "multi_scalar_mul");

                let (points_elements, points_length) =
                    assert_array(&points_type, "multi_scalar_mul points");
                assert_eq!(
                    points_elements.len(),
                    2,
                    "Expected multi_scalar_mul points element types length to be 2, got: {}",
                    points_elements.len()
                );
                assert_field(&points_elements[0], "multi_scalar_mul points x");
                assert_field(&points_elements[1], "multi_scalar_mul points y");

                let (scalars_elements, scalars_length) =
                    assert_array(&scalars_type, "multi_scalar_mul scalars");
                assert_eq!(
                    scalars_elements.len(),
                    2,
                    "Expected multi_scalar_mul scalars element types length to be 2, got: {}",
                    scalars_elements.len()
                );
                assert_field(&scalars_elements[0], "multi_scalar_mul scalars lo");
                assert_field(&scalars_elements[1], "multi_scalar_mul scalars hi");

                assert_eq!(points_length, scalars_length, "MSM input array lengths mismatch");

                assert_u1(&predicate_type, "multi_scalar_mul predicate");
            }
            BlackBoxFunc::Poseidon2Permutation => {
                // fn poseidon2_permutation<let N: u32>(_input: [Field; N]) -> [Field; N] {}
                let input_type = self.assert_one_argument(arguments, "poseidon2_permutation");
                let input_length = assert_field_array(&input_type, "poseidon2_permutation _input");

                let result_type = self.assert_one_result(instruction, "poseidon2_permutation");
                let result_length =
                    assert_field_array(&result_type, "poseidon2_permutation result");
                assert_eq!(
                    result_length, input_length,
                    "poseidon2_permutation input/output length mismatch"
                );
            }
            BlackBoxFunc::RANGE => {}
            BlackBoxFunc::RecursiveAggregation => {
                // fn verify_proof_internal<let N: u32, let M: u32, let K: u32>(
                //     verification_key: [Field; N],
                //     proof: [Field; M],
                //     public_inputs: [Field; K],
                //     key_hash: Field,
                //     proof_type: u32,
                // ) {}
                assert_arguments_length(arguments, 5, "recursive_aggregation");

                let verification_key = arguments[0];
                let verification_key_type = dfg.type_of_value(verification_key);
                assert_field_array(
                    &verification_key_type,
                    "recursive_aggregation verification_key",
                );

                let proof = arguments[1];
                let proof_type = dfg.type_of_value(proof);
                assert_field_array(&proof_type, "recursive_aggregation proof");

                let public_inputs = arguments[2];
                let public_inputs_type = dfg.type_of_value(public_inputs);
                assert_field_array(&public_inputs_type, "recursive_aggregation public_inputs");

                let key_hash = arguments[3];
                let key_hash_type = dfg.type_of_value(key_hash);
                assert_field(&key_hash_type, "recursive_aggregation key_hash");

                let proof_type = arguments[4];
                let proof_type_type = dfg.type_of_value(proof_type);
                assert_u32(&proof_type_type, "recursive_aggregation proof_type");

                self.assert_no_results(instruction, "recursive_aggregation");
            }
            BlackBoxFunc::Sha256Compression => {
                // fn sha256_compression(input: [u32; 16], state: [u32; 8]) -> [u32; 8] {}
                let (input_type, state_type) =
                    self.assert_two_arguments(arguments, "sha256_compression");

                let input_length = assert_u32_array(&input_type, "sha256_compression input");
                assert_array_length(input_length, 16, "sha256_compression input");

                let state_length = assert_u32_array(&state_type, "sha256_compression state");
                assert_array_length(state_length, 8, "sha256_compression state");

                let result_type = self.assert_one_result(instruction, "sha256_compression");
                let result_length = assert_u32_array(&result_type, "sha256_compression result");
                assert_array_length(result_length, 8, "sha256_compression result");
            }
        }
    }

    fn assert_one_argument(&self, arguments: &[ValueId], object: &'static str) -> Cow<Type> {
        assert_arguments_length(arguments, 1, object);

        self.function.dfg.type_of_value(arguments[0])
    }

    fn assert_two_arguments(
        &self,
        arguments: &[ValueId],
        object: &'static str,
    ) -> (Cow<Type>, Cow<Type>) {
        assert_arguments_length(arguments, 2, object);

        (
            self.function.dfg.type_of_value(arguments[0]),
            self.function.dfg.type_of_value(arguments[1]),
        )
    }

    fn assert_three_arguments(
        &self,
        arguments: &[ValueId],
        object: &'static str,
    ) -> (Cow<Type>, Cow<Type>, Cow<Type>) {
        assert_arguments_length(arguments, 3, object);

        (
            self.function.dfg.type_of_value(arguments[0]),
            self.function.dfg.type_of_value(arguments[1]),
            self.function.dfg.type_of_value(arguments[2]),
        )
    }

    fn assert_no_results(&self, instruction: InstructionId, object: &'static str) {
        let results = self.function.dfg.instruction_results(instruction);
        assert_eq!(results.len(), 0, "Expected zero result for {object}",);
    }

    fn assert_one_result(&self, instruction: InstructionId, object: &'static str) -> Cow<Type> {
        let results = self.function.dfg.instruction_results(instruction);
        assert_eq!(results.len(), 1, "Expected one result for {object}",);
        self.function.dfg.type_of_value(results[0])
    }

    fn assert_two_results(
        &self,
        instruction: InstructionId,
        object: &'static str,
    ) -> (Cow<Type>, Cow<Type>) {
        let results = self.function.dfg.instruction_results(instruction);
        assert_eq!(results.len(), 2, "Expected two results for {object}",);
        (self.function.dfg.type_of_value(results[0]), self.function.dfg.type_of_value(results[1]))
    }

    /// Validates that ACIR functions are not called from unconstrained code.
    fn check_calls_in_unconstrained(&self, instruction: InstructionId) {
        if self.function.runtime().is_brillig()
            && let Instruction::Call { func, .. } = &self.function.dfg[instruction]
            && let Value::Function(func_id) = &self.function.dfg[*func]
        {
            let called_function = &self.ssa.functions[func_id];
            if called_function.runtime().is_acir() {
                panic!(
                    "Call to ACIR function '{} {}' from unconstrained '{} {}'",
                    called_function.name(),
                    called_function.id(),
                    self.function.name(),
                    self.function.id(),
                );
            }
        }
    }

    /// Check the inputs and outputs of function calls going from ACIR to Brillig:
    /// * cannot pass references from constrained to unconstrained code
    /// * cannot return functions
    /// * cannot call oracles directly
    fn check_calls_in_constrained(&self, instruction: InstructionId) {
        if !self.function.runtime().is_acir() {
            return;
        }
        let Instruction::Call { func, arguments } = &self.function.dfg[instruction] else {
            return;
        };
        let callee_id = match &self.function.dfg[*func] {
            Value::Function(func_id) => func_id,
            Value::ForeignFunction { name, .. } => {
                panic!(
                    "Trying to call foreign function '{name}' from ACIR function '{} {}'",
                    self.function.name(),
                    self.function.id()
                );
            }
            _ => return,
        };
        let called_function = &self.ssa.functions[callee_id];
        if called_function.runtime().is_acir() {
            return;
        }
        // Simple immutable references (&T where T contains no references) may cross the
        // ACIR->Brillig boundary. Nested or container references (&&T, [&T; N], etc.) may not.
        for arg_id in arguments {
            let arg_type = self.function.dfg.type_of_value(*arg_id);
            let has_unsupported_ref = match &*arg_type {
                Type::Reference(inner, _) => inner.contains_reference(),
                _ => arg_type.contains_reference(),
            };
            if has_unsupported_ref {
                panic!(
                    "Trying to pass a nested reference from ACIR function '{} {}' to unconstrained '{} {}' in argument {arg_id}: {arg_type}",
                    self.function.name(),
                    self.function.id(),
                    called_function.name(),
                    called_function.id(),
                );
            }
        }
        for result_id in self.function.dfg.instruction_results(instruction) {
            let typ = self.function.dfg.type_of_value(*result_id);
            if typ.contains_function() {
                panic!(
                    "Trying to return a function value to ACIR function '{} {}' from unconstrained '{} {}' in {result_id}: {typ}",
                    self.function.name(),
                    self.function.id(),
                    called_function.name(),
                    called_function.id()
                )
            }
        }
    }

    fn type_check_globals(&self) {
        let globals = (*self.function.dfg.globals).clone();
        for (_, global) in globals.values_iter() {
            let global_typ = global.get_type();
            if global_typ.contains_function() {
                panic!("Globals cannot contain function pointers");
            }
        }
    }

    fn run(&mut self) {
        self.type_check_globals();
        self.validate_single_return_block();
        self.validate_enable_side_effects_only_without_control_flow();

        for block in PostOrder::with_function_from_entry(self.function).into_vec_reverse() {
            for instruction in self.function.dfg[block].instructions() {
                self.track_allocate_and_check_load_store(*instruction);
                // The narrowing-cast guard is a property of generated/simplified SSA; a pass can
                // produce a cast that's safe by construction without the syntactic guard, so it's
                // only checked in the full ruleset (see the `full` field).
                if self.full {
                    self.validate_narrowing_cast_invariant(*instruction);
                }
                self.type_check_instruction(*instruction);
                self.check_calls_in_unconstrained(*instruction);
                self.check_calls_in_constrained(*instruction);
            }
            validate_block_terminator(self.function, block);
        }
    }

    /// Records the element type of each `allocate` and verifies that every
    /// subsequent `load`/`store` against such an allocate uses that element
    /// type.
    fn track_allocate_and_check_load_store(&mut self, instruction: InstructionId) {
        let dfg = &self.function.dfg;
        match &dfg[instruction] {
            Instruction::Allocate => {
                let result = dfg.instruction_results(instruction)[0];
                let result_type = dfg.type_of_value(result);
                let Type::Reference(element_type, _) = &*result_type else {
                    panic!("allocate must return a reference type, got {result_type}");
                };
                self.allocate_element_types.insert(result, (**element_type).clone());
            }
            Instruction::Load { address } => {
                let Some(expected_type) = self.allocate_element_types.get(address) else {
                    return;
                };
                let result = dfg.instruction_results(instruction)[0];
                let result_type = dfg.type_of_value(result);
                if !expected_type.can_be_used_as(&result_type) {
                    panic!(
                        "load should return {expected_type}, not {result_type}; address = {address}, result = {result}"
                    );
                }
            }
            Instruction::Store { address, value } => {
                let Some(expected_type) = self.allocate_element_types.get(address) else {
                    return;
                };
                let value_type = dfg.type_of_value(*value);
                if !value_type.can_be_used_as(expected_type) {
                    panic!(
                        "store value should have type {expected_type}, not {value_type}; address = {address}, value = {value}"
                    );
                }
            }
            _ => (),
        }
    }
}

/// The semi-flattened element types of an array or vector type, if `typ` is one.
fn element_types_of(typ: &Type) -> Option<&[Type]> {
    match typ {
        Type::Array(element_types, _) | Type::Vector(element_types) => Some(element_types),
        _ => None,
    }
}

/// The element type that an `array_get`/`array_set` at `index` touches, when it can be
/// determined statically.
///
/// SSA arrays are stored semi-flattened, so the element at flat index `i` has type
/// `element_types[i % element_types.len()]`. That is pinned down when the array has a
/// single element type, or when the index is a constant. Otherwise this returns `None`
/// and the caller must accept any of the element types.
fn resolved_element_type<'a>(
    dfg: &DataFlowGraph,
    element_types: &'a [Type],
    array: ValueId,
    index: ValueId,
) -> Option<&'a Type> {
    if element_types.len() == 1 {
        return element_types.first();
    }
    // In Brillig an index may include the array header offset (see `DataFlowGraph::array_offset`).
    let offset = dfg.array_offset(array, index).to_u32();
    let index = dfg.get_numeric_constant(index)?.try_to_u32()?.checked_sub(offset)?;
    element_types.get(index as usize % element_types.len())
}

/// Whether `value` is the result of an `unchecked` signed `Sub` — an operation whose result may be
/// a field-negative (underflowed) value that has escaped the type's range. Such a value is unsafe to
/// truncate, so it must not reach an instruction whose lowering would truncate it.
fn defined_by_unchecked_signed_sub(dfg: &DataFlowGraph, value: ValueId) -> bool {
    if let Value::Instruction { instruction, .. } = &dfg[value]
        && let Instruction::Binary(Binary {
            lhs, operator: BinaryOp::Sub { unchecked: true }, ..
        }) = &dfg[*instruction]
    {
        matches!(*dfg.type_of_value(*lhs), Type::Numeric(NumericType::Signed { .. }))
    } else {
        false
    }
}

/// Validates that the [Function] is well formed.
///
/// Panics on malformed functions.
pub(crate) fn validate_function(function: &Function, ssa: &Ssa, full: bool) {
    let mut validator = Validator::new(function, ssa, full);
    validator.run();
}

/// Validates every reachable block's terminator: see [`validate_block_terminator`].
///
/// This is a general SSA well-formedness property which must hold at every point in the
/// pipeline, so passes which rewrite block parameters or terminator arguments (e.g.
/// mem2reg, `remove_redundant_params`) call this in their debug post-checks.
#[cfg(debug_assertions)]
pub(crate) fn validate_terminators(function: &Function) {
    for block in function.reachable_blocks() {
        validate_block_terminator(function, block);
    }
}

/// Validates that the block has a terminator, that no jump targets the entry block, that
/// `JmpIf` conditions are boolean, that `Jmp`/`JmpIf` arguments match the destination
/// block's parameters (in arity and directional type compatibility), and that a `Return` returns the
/// databus when one is present.
fn validate_block_terminator(function: &Function, block: BasicBlockId) {
    let terminator = function.dfg[block]
        .terminator()
        .expect("Block is expected to have a terminator instruction");

    let entry_block = function.entry_block();
    match terminator {
        TerminatorInstruction::JmpIf {
            condition,
            then_destination,
            then_arguments,
            else_destination,
            else_arguments,
            call_stack: _,
        } => {
            let condition_type = function.dfg.type_of_value(*condition);
            assert_ne!(
                *then_destination, entry_block,
                "Entry block cannot be the target of a jump"
            );
            assert_ne!(
                *else_destination, entry_block,
                "Entry block cannot be the target of a jump"
            );
            assert_eq!(*condition_type, Type::bool(), "JmpIf conditions should have boolean type");
            check_jump_arguments_match_block_parameters(
                function,
                *then_destination,
                then_arguments,
                "jmpif then branch",
            );
            check_jump_arguments_match_block_parameters(
                function,
                *else_destination,
                else_arguments,
                "jmpif else branch",
            );
        }
        TerminatorInstruction::Jmp { destination, arguments, call_stack: _ } => {
            assert_ne!(*destination, entry_block, "Entry block cannot be the target of a jump");
            check_jump_arguments_match_block_parameters(function, *destination, arguments, "jmp");
        }
        TerminatorInstruction::Return { return_values, .. } => {
            if let Some(return_data_id) = function.dfg.data_bus.return_data {
                assert_eq!(
                    *return_values,
                    vec![return_data_id],
                    "Databus return_data does not match return terminator"
                );
            }
        }
        TerminatorInstruction::Unreachable { .. } => (),
    }
}

fn check_jump_arguments_match_block_parameters(
    function: &Function,
    destination: BasicBlockId,
    arguments: &[ValueId],
    kind: &str,
) {
    let block_parameters = function.dfg.block_parameters(destination);
    assert_eq!(
        arguments.len(),
        block_parameters.len(),
        "Number of arguments in {kind} must match number of block parameters"
    );
    for (argument, parameter) in arguments.iter().zip_eq(block_parameters) {
        let argument_type = function.dfg.type_of_value(*argument);
        let parameter_type = function.dfg.type_of_value(*parameter);
        assert!(
            argument_type.can_be_used_as(&parameter_type),
            "Argument type in {kind} must match block parameter type\n  left: {argument_type}\n right: {parameter_type}"
        );
    }
}

/// Pipeline-level sanity check: at the end of SSA, ACIR functions must contain no
/// [Load][Instruction::Load], [Store][Instruction::Store], or [Allocate][Instruction::Allocate]
/// instructions. Mem2reg + CFG flattening replace stack memory with SSA values; if either
/// of those passes regresses we want this to fail at the pipeline boundary instead of
/// allowing stale memory ops to trip later passes (e.g. `mutable_array_set_optimization`,
/// which `unreachable!`s on `Store`).
#[cfg(debug_assertions)]
pub(crate) fn validate_no_acir_memory_ops(ssa: &Ssa) -> crate::errors::RtResult<()> {
    use crate::errors::RuntimeError;

    for func in ssa.functions.values() {
        if !func.runtime().is_acir() {
            continue;
        }
        for block_id in func.reachable_blocks() {
            for instruction_id in func.dfg[block_id].instructions() {
                let instruction = &func.dfg[*instruction_id];
                if matches!(
                    instruction,
                    Instruction::Load { .. } | Instruction::Store { .. } | Instruction::Allocate
                ) {
                    let call_stack = func.dfg.get_instruction_call_stack(*instruction_id);
                    let message = format!(
                        "ACIR function {} contains a Load/Store/Allocate at the end of the SSA \
                         pipeline; mem2reg + flatten_cfg should have removed it",
                        func.name()
                    );
                    return Err(RuntimeError::SsaValidationError { message, call_stack });
                }
            }
        }
    }
    Ok(())
}

/// Returns the destination bit size when casting `source` to `target` is a
/// narrowing cast — one where the source may hold values that do not fit in the
/// destination, so the result may not fit the destination. Returns `None` when
/// an in-range value always stays in range (widening, identity, or a cast to
/// `Field`).
///
/// Every numeric value is represented as a field element in `[0, 2^bit_size)`
/// (signed values are stored in two's complement and zero-extended — see the
/// interpreter's `convert_to_field`), so casting `source` to `target` is safe
/// for every input exactly when `source`'s bit size does not exceed `target`'s.
fn narrowing_cast_target_bit_size(source: NumericType, target: NumericType) -> Option<u32> {
    // Any value fits in a field.
    if matches!(target, NumericType::NativeField) {
        return None;
    }
    let source_bit_size = source.bit_size::<FieldElement>();
    let target_bit_size = target.bit_size::<FieldElement>();
    (source_bit_size > target_bit_size).then_some(target_bit_size)
}

fn assert_arguments_length(arguments: &[ValueId], expected: usize, object: &str) {
    let actual = arguments.len();
    assert_eq!(actual, expected, "Expected {object} to have {expected} arguments, got {actual}");
}

fn assert_field(typ: &Type, object: &str) {
    if !matches!(typ, Type::Numeric(NumericType::NativeField)) {
        panic!("{object} must be a Field, not {typ}");
    }
}

fn assert_u1(typ: &Type, object: &str) {
    if !matches!(typ, Type::Numeric(NumericType::Unsigned { bit_size: 1 })) {
        panic!("{object} must be u1, not {typ}");
    }
}

fn assert_u8(typ: &Type, object: &str) {
    if !matches!(typ, Type::Numeric(NumericType::Unsigned { bit_size: 8 })) {
        panic!("{object} must be u8, not {typ}");
    }
}

fn assert_u32(typ: &Type, object: &str) {
    if !matches!(typ, Type::Numeric(NumericType::Unsigned { bit_size: 32 })) {
        panic!("{object} must be u32, not {typ}");
    }
}

fn assert_u64(typ: &Type, object: &str) {
    if !matches!(typ, Type::Numeric(NumericType::Unsigned { bit_size: 64 })) {
        panic!("{object} must be u64, not {typ}");
    }
}

fn assert_vector<'a>(typ: &'a Type, object: &str) -> &'a Arc<Vec<Type>> {
    let Type::Vector(elements) = typ else {
        panic!("{object} must be a vector");
    };
    elements
}

fn assert_array<'a>(typ: &'a Type, object: &str) -> (&'a Arc<Vec<Type>>, u32) {
    let Type::Array(elements, length) = typ else {
        panic!("{object} must be an array");
    };
    (elements, length.0)
}

/// Asserts that `typ` is an array with a single element type accepted by `assert_element`, and
/// returns its length.
fn assert_numeric_array(typ: &Type, object: &str, assert_element: fn(&Type, &str)) -> u32 {
    let (elements, length) = assert_array(typ, object);
    assert_eq!(
        elements.len(),
        1,
        "Expected {object} to be an array of length 1, not {}",
        elements.len()
    );
    assert_element(&elements[0], &format!("{object} array element"));
    length
}

fn assert_u1_array(typ: &Type, object: &str) -> u32 {
    assert_numeric_array(typ, object, assert_u1)
}

fn assert_u8_array(typ: &Type, object: &str) -> u32 {
    assert_numeric_array(typ, object, assert_u8)
}

fn assert_u32_array(typ: &Type, object: &str) -> u32 {
    assert_numeric_array(typ, object, assert_u32)
}

fn assert_u64_array(typ: &Type, object: &str) -> u32 {
    assert_numeric_array(typ, object, assert_u64)
}

fn assert_field_array(typ: &Type, object: &str) -> u32 {
    assert_numeric_array(typ, object, assert_field)
}

fn assert_array_length(actual_length: u32, expected_length: u32, object: &str) {
    assert_eq!(
        actual_length, expected_length,
        "Expected {object} to have length {expected_length}, got {actual_length}"
    );
}

fn assert_embedded_curve_point(
    arguments: &[ValueId],
    index: usize,
    dfg: &DataFlowGraph,
    object: &str,
) {
    // struct EmbeddedCurvePoint {
    //     x: Field,
    //     y: Field,
    // }
    let point_x = arguments[index];
    let point_x_type = dfg.type_of_value(point_x);
    assert_field(&point_x_type, &format!("{object} x"));

    let point_y = arguments[index + 1];
    let point_y_type = dfg.type_of_value(point_y);
    assert_field(&point_y_type, &format!("{object} y"));
}

#[cfg(test)]
mod tests {
    use noirc_frontend::monomorphization::ast::InlineType;

    use crate::ssa::{
        function_builder::FunctionBuilder,
        ir::{
            function::{FunctionId, RuntimeType},
            types::{NumericType, Type},
        },
        ssa_gen::Ssa,
        validation::Validator,
    };

    #[test]
    fn lone_truncate() {
        let src = r"
        acir(inline) pure fn main f0 {
          b0(v0: i16):
            v1 = truncate v0 to 8 bits, max_bit_size: 8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Checked signed `add` consumes the result of an unchecked signed Sub"
    )]
    fn disallows_checked_signed_op_consuming_unchecked_signed_sub() {
        // `unchecked_sub i8 127, -2` overflows i8 upward and, in ACIR, escapes as a field-negative
        // value. A checked signed `add` consuming it would expand into a forbidden truncate of the
        // unchecked sub, so the pre-expansion SSA is itself rejected.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = unchecked_sub i8 127, i8 254
            v1 = add v0, i8 0
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn allows_unchecked_op_consuming_unchecked_signed_sub() {
        // An unchecked consumer is not expanded into a truncate, so it may carry the escaped value.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = unchecked_sub i8 127, i8 254
            v1 = unchecked_add v0, i8 0
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Cannot use `lt` with field elements")]
    fn disallows_comparing_fields_with_lt() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v2 = lt Field 1, Field 2
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Left-hand side and right-hand side of `add` must have the same type"
    )]
    fn disallows_binary_add_with_different_types() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v2 = add Field 1, i32 2
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Left-hand side and right-hand side of `shr` must have the same type"
    )]
    fn disallows_shr_with_different_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v2 = shr u32 1, u16 1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Left-hand side and right-hand side of `shl` must have the same type"
    )]
    fn disallows_shl_with_different_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v2 = shl u32 1, u16 1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "ToRadix value must be a Field, not u1")]
    fn to_le_radix_on_non_field_value() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0():
            call f1(u1 1)
            return
        }
        brillig(inline) fn foo f1 {
          b0(v0: u1):
            v2 = call to_le_radix(v0, u32 256) -> [u7; 1]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "ToBits value must be a Field, not u1")]
    fn to_le_bits_on_non_field_value() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0():
            call f1(u1 1)
            return
        }
        brillig(inline) fn foo f1 {
          b0(v0: u1):
            v2 = call to_le_bits(v0) -> [u1; 32]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn valid_to_le_radix() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0(v0: Field):
            v1 = call to_le_radix(v0, u32 256) -> [u8; 1]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn valid_to_le_bits() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0(v0: Field):
            v1 = call to_le_bits(v0) -> [u1; 32]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[should_panic(
        expected = "Left-hand side and right-hand side of constrain must have the same type"
    )]
    #[test]
    fn constrain_with_different_types() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0(v0: u8, v1: i8):
            constrain v0 == v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[should_panic(
        expected = "Left-hand side and right-hand side of constrain must have the same type"
    )]
    #[test]
    fn constrain_neq_with_different_types() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0(v0: u8, v1: i8):
            constrain v0 != v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[should_panic(expected = "Constrain operands must be numeric")]
    #[test]
    fn constrain_with_array_operands_is_rejected() {
        let src = "
        brillig(inline) pure fn main f0 {
          b0(v0: [u8; 2], v1: [u8; 2]):
            constrain v0 == v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[should_panic(expected = "Constrain operands must be numeric")]
    #[test]
    fn constrain_neq_with_array_operands_is_rejected() {
        let src = "
        brillig(inline) predicate_pure fn main f0 {
          b0(v0: [u8; 2], v1: [u8; 2]):
            constrain v0 != v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[should_panic(expected = "Constrain operands must be numeric")]
    #[test]
    fn constrain_with_reference_operands_is_rejected() {
        let src = "
        brillig(inline) pure fn main f0 {
          b0(v0: &mut Field, v1: &mut Field):
            constrain v0 == v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_from_field_constant_in_range() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = cast Field 42 as u8
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_from_field_constant_out_of_range_with_truncate() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = truncate Field 123456 to 8 bits, max_bit_size: 16
            v1 = cast v0 as u8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_from_field_division_safe() {
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0():
            v0 = div u16 256, u16 256
            v1 = cast v0 as u8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Constant too large")]
    fn cast_from_field_constant_too_large() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = cast Field 300 as u8
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Invalid narrowing cast from Field to u8")]
    fn cast_from_raw_field() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = add Field 255, Field 1
            v1 = cast v0 as u8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "does not fit in the 8-bit destination type u8")]
    fn cast_after_unsafe_truncate() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = truncate Field 1000 to 16 bits, max_bit_size: 16
            v1 = cast v0 as u8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Invalid narrowing cast from u16 to u8")]
    fn cast_narrowing_integer_param_is_rejected() {
        // Audit repro: a raw `u16 -> u8` narrowing cast on a program input, with
        // nothing proving the value fits in `u8`. Such SSA lets later passes erase
        // a cast that should fail at runtime.
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u16):
            v1 = cast v0 as u8
            v2 = cast v1 as u16
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Invalid narrowing cast from i16 to i8")]
    fn cast_narrowing_signed_param_is_rejected() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: i16):
            v1 = cast v0 as i8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_narrowing_integer_after_truncate_is_allowed() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u16):
            v1 = truncate v0 to 8 bits, max_bit_size: 16
            v2 = cast v1 as u8
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_narrowing_integer_after_range_check_is_allowed() {
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: u16):
            range_check v0 to 8 bits
            v1 = cast v0 as u8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_widening_integer_is_allowed() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u8):
            v1 = cast v0 as u16
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_signed_to_unsigned_same_bit_size_is_allowed() {
        // `i8` and `u8` share the field representation `[0, 2^8)`, so this
        // reinterpretation can never fail and needs no preceding guard.
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: i8):
            v1 = cast v0 as u8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_integer_to_field_is_allowed() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u64):
            v1 = cast v0 as Field
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Constant too large for cast target")]
    fn cast_narrowing_integer_constant_too_large_is_rejected() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = cast u16 300 as u8
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_narrowing_integer_constant_in_range_is_allowed() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = cast u16 200 as u8
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Cast after div could exceed bit size")]
    fn cast_after_div_quotient_too_large_is_rejected() {
        // `u16 / 128` (128 has 9 significant bits) can yield 65535/128 = 511, which
        // needs 9 bits and does not fit `u8`. The bound is `16 - 9 + 1 = 9 > 8`.
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: u16):
            v1 = div v0, u16 128
            v2 = cast v1 as u8
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Invalid narrowing cast from i16 to i8")]
    fn cast_after_signed_div_is_rejected() {
        // A signed division can produce a negative quotient (e.g. -32768 / 256 = -128),
        // whose field representation spans the full source width and does not fit `i8`.
        // The magnitude-based div bound does not apply to signed numerators.
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: i16):
            v1 = div v0, i16 256
            v2 = cast v1 as i8
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_after_div_with_sufficient_divisor_is_allowed() {
        // `u16 / 256` yields at most 65535/256 = 255, which fits `u8`.
        // The bound is `16 - 9 + 1 = 8 <= 8`.
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: u16):
            v1 = div v0, u16 256
            v2 = cast v1 as u8
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_narrowing_signed_after_truncate_is_allowed() {
        // A truncate bounds the value's field representation regardless of signedness,
        // so a signed narrowing cast guarded by a truncate is safe.
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: i16):
            v1 = truncate v0 to 8 bits, max_bit_size: 16
            v2 = cast v1 as i8
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_narrowing_signed_after_range_check_is_allowed() {
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: i16):
            range_check v0 to 8 bits
            v1 = cast v0 as i8
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn cast_narrowing_signed_constant_in_range_is_allowed() {
        // `i16 200` has field representation 200 (8 bits), which fits `i8`
        // (where it is reinterpreted as -56).
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = cast i16 200 as i8
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Constant too large for cast target")]
    fn cast_narrowing_signed_negative_constant_is_rejected() {
        // `i16 -1` has field representation 65535 (16 bits), which does not fit `i8`:
        // a raw signed narrowing cast does not sign-extend, it reinterprets the field
        // representation, so this cast fails at runtime.
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = cast i16 -1 as i8
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Globals cannot contain function pointers")]
    fn function_pointer_in_global_array() {
        let src = "
        g2 = make_array [f1, f2] : [function; 2]

        acir(inline) fn main f0 {
          b0(v3: u32, v4: Field):
            v6 = call f1() -> Field
            v8 = call f2() -> Field
            v10 = lt v3, u32 2
            constrain v10 == u1 1
            v12 = array_get g2, index v3 -> function
            v13 = call v12() -> Field
            v14 = eq v13, v4
            constrain v13 == v4
            return
        }
        acir(inline) fn f1 f1 {
          b0():
            return Field 1
        }
        acir(inline) fn f2 f2 {
          b0():
            return Field 2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Function call to f1 expected 1 parameters, but got 0")]
    fn call_has_wrong_parameter_count() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            call f1()
            return
        }

        acir(inline) fn foo f1 {
          b0(v0: Field):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument #1 to f1 has type Field, but u32 was given")]
    fn call_has_wrong_argument_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u32):
            call f1(v0)
            return
        }

        acir(inline) fn foo f1 {
          b0(v0: Field):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Function call to f1 expected 2 return values, but got 1")]
    fn call_has_wrong_return_count() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0, v1 = call f1() -> (Field, Field)
            return v0
        }

        acir(inline) fn foo f1 {
          b0():
            return Field 1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Function call to f1 expected return type u8, but got Field (at position 1)"
    )]
    fn call_has_wrong_return_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = call f1() -> u8
            return v0
        }

        acir(inline) fn foo f1 {
          b0():
            return Field 1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn call_allows_mutable_reference_argument_for_immutable_parameter() {
        // Reference mutability is directional at the SSA level: a `&mut Field`
        // argument is accepted by a `&Field` parameter (the callee gets fewer
        // capabilities than the value carries), matching the frontend's
        // `&mut T → &T` coercion.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            call f1(v0)
            return
        }
        acir(inline) fn foo f1 {
          b0(v0: &Field):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument #1 to f1 has type &mut Field, but &Field was given")]
    fn call_rejects_immutable_reference_argument_for_mutable_parameter() {
        // The reverse direction is rejected: a callee with a `&mut Field`
        // formal may store through it, so accepting a `&Field` argument would
        // let a write happen through a value whose type promises none, e.g.
        // making Load Store Forwarding keep a stale cached load across the call.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &Field
            call f1(v0)
            return
        }
        acir(inline) fn foo f1 {
          b0(v0: &mut Field):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn call_allows_argument_reference_mutability_mismatch_nested_in_array() {
        // Array covariance must look through composite types:
        // a `[&mut Field; 1]` argument is accepted by a `[&Field; 1]` parameter.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = make_array [v0] : [&mut Field; 1]
            call f1(v1)
            return
        }
        acir(inline) fn foo f1 {
          b0(v0: [&Field; 1]):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Argument #1 to f1 has type &mut &Field, but &mut &mut Field was given"
    )]
    fn call_rejects_reference_mutability_weakening_nested_under_mutable_reference() {
        // A mutable reference is invariant in its pointee: if `&mut &mut Field`
        // were usable as `&mut &Field`, the callee could store a plain `&Field`
        // through the weak view while an alias loads it back as `&mut Field`,
        // laundering an immutable reference into a mutable one.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = allocate -> &mut &mut Field
            store v0 at v1
            call f1(v1)
            return
        }
        acir(inline) fn foo f1 {
          b0(v0: &mut &Field):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn call_allows_mutable_reference_return_for_immutable_result() {
        // A callee returning `&mut Field` satisfies a call instruction whose
        // result is declared `&Field`: the caller receives fewer capabilities
        // than the value carries.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = call f1() -> &Field
            return
        }
        acir(inline) fn foo f1 {
          b0():
            v0 = allocate -> &mut Field
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Function call to f1 expected return type &mut Field, but got &Field (at position 1)"
    )]
    fn call_rejects_immutable_reference_return_for_mutable_result() {
        // The reverse direction is rejected: declaring the result `&mut Field`
        // would grant the caller a write capability the callee's value never had.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = call f1() -> &mut Field
            return
        }
        acir(inline) fn foo f1 {
          b0():
            v0 = allocate -> &Field
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn call_allows_return_reference_mutability_mismatch_nested_in_array() {
        // Array covariance must look through composite types:
        // a callee returning `[&mut Field; 1]` satisfies a call declaring
        // `[&Field; 1]`.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = call f1() -> [&Field; 1]
            return
        }
        acir(inline) fn foo f1 {
          b0():
            v0 = allocate -> &mut Field
            v1 = make_array [v0] : [&mut Field; 1]
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Function call to f1 expected return type &mut &Field, but got &mut &mut Field (at position 1)"
    )]
    fn call_rejects_return_reference_mutability_weakening_nested_under_mutable_reference() {
        // A mutable reference is invariant in its pointee (see
        // call_rejects_reference_mutability_weakening_nested_under_mutable_reference),
        // so a callee returning `&mut &mut Field` must not satisfy a call
        // declaring `&mut &Field`.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = call f1() -> &mut &Field
            return
        }
        acir(inline) fn foo f1 {
          b0():
            v0 = allocate -> &mut Field
            v1 = allocate -> &mut &mut Field
            store v0 at v1
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Function f1 has multiple return blocks")]
    fn multiple_return_blocks() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v1 = call f1(u1 1) -> Field
            return v1
        }

        acir(inline) fn f1 f1 {
          b0(v0: u1):
            jmpif v0 then: b1(), else: b2()
          b1():
            return Field 1
          b2():
            return Field 2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "MakeArray returns an array of flattened length 2, but it has 3 elements"
    )]
    fn make_array_returns_incorrect_length() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = make_array [u8 1, u8 2, u8 3] : [u8; 2]
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "MakeArray returns an array of flattened length 4, but it has 3 elements"
    )]
    fn make_array_returns_incorrect_length_composite_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = make_array [u8 1, u8 2, u8 3] : [(u8, u8); 2]
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "MakeArray vector has 3 elements but composite type has 2 types which don't divide the number of elements"
    )]
    fn make_array_vector_returns_incorrect_length() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = make_array [u8 1, u8 2, u8 3] : [(u8, u8)]
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn make_array_vector_empty_composite_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = make_array [] : [()]
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "MakeArray has incorrect element type at index 1: expected u8, got Field"
    )]
    fn make_array_has_incorrect_element_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = make_array [u8 1, Field 2, u8 3, u8 4] : [(u8, u8); 2]
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn make_array_allows_mutable_reference_element_in_immutable_slot() {
        // Arrays are covariant in their element types (an element can only be
        // read back out, never written at a stronger type), so a `&mut Field`
        // element is accepted in a `&Field` composite slot. This is the
        // SSA-gen pattern for `[&a; 1]` over a `mut a` binding, which reuses
        // the variable's `&mut` cell (see issue #12733).
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = make_array [v0] : [&Field; 1]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "MakeArray has incorrect element type at index 0: expected &mut Field, got &Field"
    )]
    fn make_array_rejects_immutable_reference_element_in_mutable_slot() {
        // The reverse direction is rejected: reading the element back out at
        // `&mut Field` would grant a write capability the value never had.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &Field
            v1 = make_array [v0] : [&mut Field; 1]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn make_array_allows_reference_mutability_mismatch_nested_in_array() {
        // Array covariance must look through composite types:
        // a `[&mut Field; 1]` element is accepted in a `[&Field; 1]` composite
        // slot.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = make_array [v0] : [&mut Field; 1]
            v2 = make_array [v1] : [[&Field; 1]; 1]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "MakeArray has incorrect element type at index 0: expected &mut &Field, got &mut &mut Field"
    )]
    fn make_array_rejects_reference_mutability_weakening_nested_under_mutable_reference() {
        // A mutable reference is invariant in its pointee (see
        // call_rejects_reference_mutability_weakening_nested_under_mutable_reference),
        // so a `&mut &mut Field` element must not be accepted in a
        // `&mut &Field` composite slot.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = allocate -> &mut &mut Field
            store v0 at v1
            v2 = make_array [v1] : [&mut &Field; 1]
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn store_allows_mutable_reference_value_in_immutable_pointee_slot() {
        // A `&mut Field` value is accepted at a `&mut &Field` slot: the value
        // is weakened on the way in, and every load of the slot yields a
        // `&Field` that cannot be written through. The minimal SSA-gen pattern
        // this guards is an assignment like `b.1 = &b.0` inside an
        // unconstrained mutable tuple: the slot is allocated as `&mut &T`
        // while the right-hand side carries `&mut T` because `b.0` itself
        // lives in a mutable binding.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = allocate -> &mut &Field
            store v0 at v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "store value should have type &mut Field, not &Field")]
    fn store_rejects_immutable_reference_value_in_mutable_pointee_slot() {
        // The reverse direction is rejected: a later load of the slot would
        // yield a `&mut Field`, laundering the stored immutable reference into
        // a writable one.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &Field
            v1 = allocate -> &mut &mut Field
            store v0 at v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Store address must be a mutable reference, got &Field")]
    fn store_rejects_immutable_reference_address() {
        // Writes are only permitted through `&mut`-typed addresses. Together
        // with the directional rules at calls, jumps, stores, and loads, this
        // guarantees that no write can ever happen through a value whose type
        // contains only immutable references.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: &Field):
            store Field 1 at v0
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument #1 to f2 has type &mut Field, but &Field was given")]
    fn call_rejects_stale_load_repro_with_immutable_argument_for_mutable_formal() {
        // Regression test for a Load Store Forwarding stale-load scenario:
        // `mutate` stores 99 through its `&mut Field` formal while the caller
        // passes the same reference typed `&Field`. Load Store Forwarding
        // trusts caller-side argument types to decide whether a call can
        // write, so if this program validated it would forward the cached
        // `Field 1` into v3 and change the returned value. The directional
        // call-argument rule rejects the program instead.
        let src = "
        brillig(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            store Field 1 at v0
            v1 = call f1(v0) -> &Field
            v2 = load v1 -> Field
            call f2(v1)
            v3 = load v1 -> Field
            return v3
        }
        brillig(inline) fn as_imm f1 {
          b0(v0: &Field):
            return v0
        }
        brillig(inline) fn mutate f2 {
          b0(v0: &mut Field):
            store Field 99 at v0
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn load_allows_immutable_result_from_mutable_pointee_slot() {
        // The Load path mirrors the Store path: loading from a slot whose
        // recorded element type is `&mut Field` may declare the weaker result
        // type `&Field`.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut &mut Field
            v1 = load v0 -> &Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "load should return &Field, not &mut Field")]
    fn load_rejects_mutable_result_from_immutable_pointee_slot() {
        // The reverse direction is rejected: the slot only ever holds `&Field`
        // values, so a `&mut Field` result would grant a write capability the
        // stored reference never had.
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut &Field
            v1 = load v0 -> &mut Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Load result type &mut Field is not compatible with address type &&Field"
    )]
    fn load_rejects_mutable_result_when_address_is_not_a_tracked_allocate() {
        // `track_allocate_and_check_load_store` only sees loads whose address is an
        // `allocate` result in this function, so the load result type must also be
        // checked against the address's own type. Otherwise a parameter-typed
        // address launders: `v0: &&Field` promises no write can happen through what
        // it points at, but the load hands out a `&mut Field` alias of it.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: &&Field):
            v1 = load v0 -> &mut Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Load address must be a reference type, got Field")]
    fn load_rejects_non_reference_address() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field):
            v1 = load v0 -> Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn array_get_allows_immutable_result_from_mutable_element() {
        // Arrays are covariant in their element types, so reading a `&mut Field`
        // element out at the weaker `&Field` is fine.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: [&mut Field; 1]):
            v1 = array_get v0, index u32 0 -> &Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "ArrayGet result type &mut Field is not compatible with the element type of [&Field; 1]"
    )]
    fn array_get_rejects_mutable_result_from_immutable_element() {
        // The reverse direction is rejected. `MakeArray` accepts a `&mut Field`
        // element in a `&Field` slot (covariance), so without this check the get
        // side would hand the element back at `&mut Field` and launder every
        // immutable reference that can be put in an array.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: [&Field; 1]):
            v1 = array_get v0, index u32 0 -> &mut Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "ArraySet value type &Field is not compatible with the element type of [&mut Field; 1]"
    )]
    fn array_set_rejects_immutable_value_for_mutable_element() {
        // Mirrors the `MakeArray` rule: writing a `&Field` into a `&mut Field`
        // slot would let a later get read it back out as `&mut Field`.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: [&mut Field; 1], v1: &Field):
            v2 = array_set v0, index u32 0, value v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "IfElse else value type &Field is not compatible with the result type &mut Field"
    )]
    fn if_else_rejects_immutable_else_value_for_mutable_result() {
        // An `IfElse`'s result type comes from its `then_value`, so the `else_value`
        // needs its own check: otherwise the else path's `&Field` comes back out
        // typed `&mut Field`.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u1, v1: u1, v2: &mut Field, v3: &Field):
            v4 = if v0 then v2 else (if v1) v3
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Load result type &mut Field is not compatible with address type &&Field"
    )]
    fn load_rejects_stale_load_repro_laundering_through_a_reference_parameter() {
        // Regression test for a Load Store Forwarding stale-load scenario that
        // survives the directional call-argument rule.
        //
        // `f1`'s formal is `&&Field`, which contains no mutable reference, so Load
        // Store Forwarding's callee-formal gate concludes the call cannot write and
        // keeps the cached `Field 1`. `f1` writes anyway by loading the inner
        // reference back out at `&mut Field`. Without the load rule above this
        // program validates, and one Load Store Forwarding pass then changes its
        // result from `Field 100` to `Field 2`.
        let src = "
        brillig(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            store Field 1 at v0
            v1 = allocate -> &mut &Field
            store v0 at v1
            v2 = load v0 -> Field
            call f1(v1)
            v3 = load v0 -> Field
            v4 = add v2, v3
            return v4
        }
        brillig(inline) fn launder f1 {
          b0(v0: &&Field):
            v1 = load v0 -> &mut Field
            store Field 99 at v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "ArrayGet result type &mut Field is not compatible with the element type of [&Field; 1]"
    )]
    fn array_get_rejects_stale_load_repro_laundering_through_an_array() {
        // The same stale-load scenario, laundering through array covariance
        // instead of through a reference: `[&Field; 1]` contains no mutable
        // reference, so the callee-formal gate again concludes the call cannot
        // write, and `f1` writes anyway via a `&mut Field`-typed `array_get`.
        // Without the `array_get` rule above, one Load Store Forwarding pass
        // changes the result from `Field 100` to `Field 2`.
        let src = "
        brillig(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            store Field 1 at v0
            v1 = make_array [v0] : [&Field; 1]
            v2 = load v0 -> Field
            call f1(v1)
            v3 = load v0 -> Field
            v4 = add v2, v3
            return v4
        }
        brillig(inline) fn launder f1 {
          b0(v0: [&Field; 1]):
            v1 = array_get v0, index u32 0 -> &mut Field
            store Field 99 at v1
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "store value should have type u8, not Field")]
    fn store_has_incorrect_type() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v0 = allocate -> &mut u8
            store Field 1 at v0
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Cannot use `and` with field elements")]
    fn bitwise_and_has_incorrect_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field, v1: Field):
            v2 = and v0, v1
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    /// ACIR lowers `not` as `2^bit_size - 1 - x`; for a field that constant does not exist, and
    /// building it aborts the compiler in `power_of_two`. The frontend, the SSA interpreter and
    /// Brillig all decline `!` on a field, so the validator has to as well.
    #[test]
    #[should_panic(expected = "Cannot use `not` with field elements")]
    fn not_on_field_has_incorrect_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field):
            v1 = not v0
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn not_on_integer_is_accepted() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u8):
            v1 = not v0
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Cannot use `or` with field elements")]
    fn bitwise_or_has_incorrect_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field, v1: Field):
            v2 = or v0, v1
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Cannot use `xor` with field elements")]
    fn bitwise_xor_has_incorrect_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field, v1: Field):
            v2 = xor v0, v1
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Expected multi_scalar_mul points element types length to be 2, got: 3"
    )]
    fn msm_has_incorrect_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: [(Field, Field, Field); 3], v1: [(Field, Field); 3], v2: u1):
            v3 = call multi_scalar_mul(v0, v1, v2) -> [(Field, Field); 1]
            return v3
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Call to ACIR function 'foo f1' from unconstrained 'main f0'")]
    fn disallows_calling_acir_from_brillig() {
        let src = "
        brillig(inline) fn main f0 {
          b0(v0: u32):
            call f1(v0)
            return
        }
        acir(inline) fn foo f1 {
          b0(v0: u32):
            v4 = make_array [Field 1, Field 2, Field 3] : [Field; 3]
            v5 = array_get v4, index v0 -> Field
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Trying to call foreign function 'oracle_call' from ACIR function 'main f0'"
    )]
    fn disallows_calling_an_oracle_from_acir() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            call oracle_call()
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Trying to pass a nested reference from ACIR function 'main f0' to unconstrained 'foo f1' in argument v2: &mut &mut u32"
    )]
    fn disallows_passing_nested_refs_from_acir_to_brillig() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u32):
            v1 = allocate -> &mut u32
            store v0 at v1
            v2 = allocate -> &mut &mut u32
            store v1 at v2
            call f1(v2)
            return
        }
        brillig(inline) fn foo f1 {
          b0(v0: &mut &mut u32):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Trying to return a function value to ACIR function 'main f0' from unconstrained 'foo f1' in v2: function"
    )]
    fn disallows_returning_functions_from_brillig_to_acir() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u32):
            v1, v2 = call f1() -> (function, function)
            v3 = call v1(v0) -> u32
            return v3
        }
        brillig(inline) fn foo f1 {
          b0():
            return f2, f3
        }
        acir(inline) fn identity f2 {
          b0(v0: u32):
            return v0
        }
        brillig(inline) fn identity f3 {
          b0(v0: u32):
            return v0
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "JmpIf conditions should have boolean type")]
    fn disallows_non_boolean_jmpif_condition() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u32):
            jmpif v0 then: b1(), else: b2()
          b1():
            jmp b2()
          b2():
            return

        }

        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "StrAsBytes argument array element must be u8, not u32")]
    fn str_as_bytes_with_wrong_array_element_type() {
        let src = "
        acir(inline) fn main f0 {
            b0(v0: [u32; 3]):
              v1 = call str_as_bytes(v0) -> [u8; 3]
              return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "AsVector argument must be an array")]
    fn as_vector_length_on_vector_type() {
        let src = "
        acir(inline) fn main f0 {
            b0():
              v3 = make_array [Field 1, Field 2, Field 3] : [Field]
              v4 = call f1(v3) -> u32
              return v4
        }

        acir(inline) fn foo f1 {
            b0(v0: [Field]):
              v2, v3 = call as_vector(v0) -> (u32, [Field])
              return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "AsVector argument must be an array")]
    fn as_vector_length_on_numeric_type() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field):
            v2, v3 = call as_vector(v0) -> (u32, [Field])
            return v2
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "assertion `left == right` failed: Expected AsVector to have 1 arguments, got 0\n  left: 0\n right: 1"
    )]
    fn as_vector_wrong_number_of_arguments() {
        let src = "
        acir(inline) fn main f0 {
          b0():
            v1, v2 = call as_vector() -> (u32, [Field])
            return v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "ArrayGet/ArraySet index must be u32")]
    fn array_get_wrong_index_type() {
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: [u8; 3], v1: u64):
            v2 = array_get v0, index v1 -> u32
            return v2
        }";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "ArrayGet/ArraySet must operate on an array")]
    fn array_get_wrong_array_type() {
        let src = "
        acir(inline) predicate_pure fn main f0 {
          b0(v0: u32, v1: u32):
            v2 = array_get v0, index v1 -> u32
            return v2
        }";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn return_data_matches_return_terminator() {
        let src = "
        acir(inline) pure fn main f0 {
          return_data: v4
          b0(v0: u32, v1: u64):
            v2 = cast v0 as Field
            v3 = cast v1 as Field
            v4 = make_array [v2, v3] : [Field; 2]
            return v4
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Databus return_data does not match return terminator")]
    fn return_data_does_not_match_return_terminator() {
        let src = "
        acir(inline) pure fn main f0 {
          return_data: v4
          b0(v0: u32, v1: u64):
            v2 = cast v0 as Field
            v3 = cast v1 as Field
            v4 = make_array [v2, v3] : [Field; 2]
            return v0, v1
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn allows_return_data_does_with_unreachable_terminator() {
        let src = "
        acir(inline) pure fn main f0 {
          return_data: v4
          b0(v0: u32, v1: u64):
            v4 = make_array [Field 0, Field 0] : [Field; 2]
            unreachable
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Entry block cannot be the target of a jump")]
    fn disallows_jumping_to_entry_block() {
        // This test constructs the following function manually, which cannot be constructed using the SSA parser
        // because the parser does not support jumping to the entry block.
        //
        // brillig(inline) fn main f0 {
        //   b0(v0: u1):
        //     jmp b1()
        //   b1():
        //     jmpif v0 then: b2, else: b3
        //   b2():
        //     jmp b0(Field 0)
        //   b3():
        //     jmp b4()
        //   b4():
        //     return
        // }

        let main_id = FunctionId::new(0);
        let mut builder = FunctionBuilder::new("main".into(), main_id);
        builder.set_runtime(RuntimeType::Brillig(InlineType::default()));

        let b0 = builder.current_block();
        let b1 = builder.insert_block();
        let b2 = builder.insert_block();
        let b3 = builder.insert_block();
        let b4 = builder.insert_block();

        let v0 = builder.add_parameter(Type::bool());

        builder.terminate_with_jmp(b1, Vec::new());

        builder.switch_to_block(b1);

        builder.terminate_with_jmpif_no_args(v0, b2, b3);

        builder.switch_to_block(b2);

        let false_constant = builder.numeric_constant(false, NumericType::bool());
        builder.terminate_with_jmp(b0, vec![false_constant]);

        builder.switch_to_block(b3);
        builder.terminate_with_jmp(b4, Vec::new());

        builder.switch_to_block(b4);
        builder.terminate_with_return(Vec::new());

        let ssa = builder.finish();

        Validator::new(&ssa.functions[&main_id], &ssa, true).run();
    }

    #[test]
    #[should_panic(
        expected = "Truncate follows a signed integer-typed unchecked Sub, which may underflow. Use Field arithmetic with an explicit 2^bit_size addition before the Sub to prevent integer underflow, then Truncate the Field result."
    )]
    fn signed_unchecked_sub_before_truncate_is_rejected() {
        // An unchecked Sub on signed types whose result feeds a Truncate may underflow:
        // lhs - rhs wraps to near `p` in the field, making the Truncate output wrong.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: i8, v1: i8):
            v2 = unchecked_sub v0, v1
            v3 = truncate v2 to 8 bits, max_bit_size: 9
            return v3
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn unsigned_unchecked_sub_before_truncate_is_allowed() {
        // An unchecked Sub on unsigned types feeding a Truncate is fine:
        // checked_to_unchecked only marks a sub as unchecked when underflow
        // is proven impossible, so the truncation is safe.
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u8, v1: u8):
            v2 = unchecked_sub v0, v1
            v3 = truncate v2 to 8 bits, max_bit_size: 9
            return v3
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn field_unchecked_sub_before_truncate_is_allowed() {
        // A Sub on Field type feeding a Truncate is fine: Field arithmetic handles the
        // wrap-around, and the caller must ensure the value fits in `max_bit_size` bits
        // (e.g. by adding 2^bit_size to the lhs before subtracting).
        let src = "
        acir(inline) fn main f0 {
          b0(v0: Field, v1: Field):
            v2 = unchecked_sub v0, v1
            v3 = truncate v2 to 8 bits, max_bit_size: 9
            return v3
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "enable_side_effects condition must be u1, not u32")]
    fn enable_side_effects_with_non_bool() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u32):
            enable_side_effects v0
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn enable_side_effects_in_single_block_function_is_allowed() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u1):
            enable_side_effects v0
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "contains an enable_side_effects instruction but has 4 blocks; \
                    enable_side_effects is only valid in functions with no control flow")]
    fn enable_side_effects_in_function_with_control_flow_is_rejected() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u1):
            enable_side_effects v0
            jmpif v0 then: b1(), else: b2()
          b1():
            jmp b3()
          b2():
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "contains an enable_side_effects instruction but has 4 blocks; \
                    enable_side_effects is only valid in functions with no control flow")]
    fn enable_side_effects_inside_non_entry_block_is_rejected() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(), else: b2()
          b1():
            enable_side_effects v0
            jmp b3()
          b2():
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn multi_block_function_without_enable_side_effects_is_allowed() {
        let src = "
        acir(inline) fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(), else: b2()
          b1():
            jmp b3()
          b2():
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Number of arguments in jmp must match number of block parameters")]
    fn jmp_incorrect_block_arguments_length() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            jmp b1()
          b1(v0: u32):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument type in jmp must match block parameter type")]
    fn jmp_incorrect_block_arguments_type() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            jmp b1(u8 0)
          b1(v0: u32):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn jmp_allows_mutable_reference_argument_for_immutable_block_parameter() {
        // Reference mutability is directional at the SSA level: a `&mut u32`
        // argument is accepted by a `&u32` block parameter.
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = allocate -> &mut u32
            jmp b1(v0)
          b1(v1: &u32):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument type in jmp must match block parameter type")]
    fn jmp_rejects_immutable_reference_argument_for_mutable_block_parameter() {
        // The reverse direction is rejected: the destination block could store
        // through its `&mut u32` parameter, a write the argument's type says
        // cannot happen.
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = allocate -> &u32
            jmp b1(v0)
          b1(v1: &mut u32):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn jmp_allows_reference_mutability_mismatch_nested_in_array() {
        // Array covariance must look through composite types:
        // `[&mut Field; 1]` should be accepted by a `[&Field; 1]` block parameter.
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = make_array [v0] : [&mut Field; 1]
            jmp b1(v1)
          b1(v2: [&Field; 1]):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument type in jmp must match block parameter type")]
    fn jmp_rejects_reference_mutability_weakening_nested_under_mutable_reference() {
        // A mutable reference is invariant in its pointee (see
        // call_rejects_reference_mutability_weakening_nested_under_mutable_reference),
        // so `&mut &mut Field` must not be accepted by a `&mut &Field` block
        // parameter.
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = allocate -> &mut &mut Field
            store v0 at v1
            jmp b1(v1)
          b1(v2: &mut &Field):
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn jmpif_allows_matching_block_arguments_per_branch() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(u32 1), else: b2(Field 2)
          b1(v1: u32):
            jmp b3()
          b2(v2: Field):
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Number of arguments in jmpif then branch must match number of block parameters"
    )]
    fn jmpif_then_branch_incorrect_arguments_length() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(), else: b2()
          b1(v1: u32):
            jmp b2()
          b2():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(
        expected = "Number of arguments in jmpif else branch must match number of block parameters"
    )]
    fn jmpif_else_branch_incorrect_arguments_length() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(), else: b2()
          b1():
            jmp b3()
          b2(v1: u32):
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument type in jmpif then branch must match block parameter type")]
    fn jmpif_then_branch_incorrect_argument_type() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(u8 0), else: b2()
          b1(v1: u32):
            jmp b2()
          b2():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "Argument type in jmpif else branch must match block parameter type")]
    fn jmpif_else_branch_incorrect_argument_type() {
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u1):
            jmpif v0 then: b1(), else: b2(u8 0)
          b1():
            jmp b3()
          b2(v1: u32):
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    fn jmpif_allows_reference_mutability_mismatch() {
        // As with jmp, reference mutability is a frontend-only concern, so a
        // `&mut T` jmpif edge argument is accepted by a `&T` block parameter.
        let src = "
        acir(inline) pure fn main f0 {
          b0(v0: u1):
            v1 = allocate -> &mut u32
            jmpif v0 then: b1(v1), else: b2(v1)
          b1(v2: &u32):
            jmp b3()
          b2(v3: &mut u32):
            jmp b3()
          b3():
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "load should return Field, not u32")]
    fn disallows_load_with_wrong_type() {
        let src = "
        acir(inline) pure fn main f0 {
          b0():
            v0 = allocate -> &mut Field
            v1 = load v0 -> u32
            return
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "ArrayGet/ArraySet must operate on an array")]
    fn disallows_array_get_on_reference_to_array() {
        let src = "
        brillig(inline) fn main f0 {
          b0():
            v1 = make_array [Field 11, Field 22, Field 33] : [Field; 3]
            v2 = allocate -> &mut [Field; 3]
            store v1 at v2
            v3 = array_get v2, index u32 0 -> Field // v2 is &mut [Field; 3]
            return v3
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }

    #[test]
    #[should_panic(expected = "ArrayGet/ArraySet must operate on an array")]
    fn disallows_array_set_on_reference_to_array() {
        let src = "
        brillig(inline) fn main f0 {
          b0():
            v1 = make_array [Field 11, Field 22, Field 33] : [Field; 3]
            v2 = allocate -> &mut [Field; 3]
            store v1 at v2
            v3 = array_set v2, index u32 0, value Field 44 // v2 is &mut [Field; 3]
            return v3
        }
        ";
        let _ = Ssa::from_str(src).unwrap();
    }
}
