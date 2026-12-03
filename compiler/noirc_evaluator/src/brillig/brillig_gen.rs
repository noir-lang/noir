//! The code generation logic for converting [`crate::ssa`] objects into their respective [Brillig] artifacts.
pub(crate) mod brillig_block;
pub(crate) mod brillig_block_variables;
mod brillig_call;
pub(crate) mod brillig_fn;
pub(crate) mod brillig_globals;
mod brillig_instructions;
mod coalescing;
pub(crate) mod constant_allocation;
mod live_intervals;
pub(crate) mod spill_manager;
#[cfg(test)]
mod tests;
mod variable_liveness;

use acvm::FieldElement;
use noirc_errors::call_stack::CallStack;

use self::brillig_fn::FunctionContext;
use super::{
    Brillig, BrilligOptions, BrilligVariable, ValueId,
    brillig_ir::{
        BrilligContext,
        artifact::{BrilligParameter, GeneratedBrillig},
    },
};
use crate::{
    errors::{InternalError, RuntimeError},
    ssa::ir::function::Function,
};

/// Generates a complete Brillig entry point artifact for a given SSA-level [Function], linking all dependencies.
///
/// This function is responsible for generating a final Brillig artifact corresponding to a compiled SSA [Function].
/// It sets up the entry point context, registers input/output parameters, and recursively resolves and links
/// all transitive Brillig function dependencies.
///
/// # Parameters
/// - func: The SSA [Function] to compile as the entry point.
/// - arguments: Brillig-compatible [`BrilligParameter`] inputs to the function
/// - brillig: The [context structure][Brillig] of all known Brillig artifacts for dependency resolution.
/// - options: Brillig compilation options (e.g., debug trace settings).
///
/// # Returns
/// - Ok([`GeneratedBrillig`]): Fully linked artifact for the entry point that can be executed as a Brillig program.
/// - Err([`RuntimeError`]): If the return value exceeds the witness limit or linking fails
///
/// # Panics
/// - If the global memory size for the function has not been precomputed.
pub(crate) fn gen_brillig_for(
    func: &Function,
    arguments: &[BrilligParameter],
    brillig: &Brillig,
    options: &BrilligOptions,
) -> Result<GeneratedBrillig<FieldElement>, RuntimeError> {
    let return_parameters = FunctionContext::return_values(func);

    // Check if the return value size exceeds the limit before generating the entry point.
    // This is done early to avoid the expensive entry point codegen which iterates over
    // each element in the return arrays.
    func.dfg.get_num_return_witnesses(func)?;

    // Create the entry point artifact
    let globals_memory_size = brillig
        .globals_memory_size
        .get(&func.id())
        .copied()
        .expect("Should have the globals memory size specified for an entry point");

    let options = BrilligOptions {
        enable_debug_trace: false,
        copy_site_registry: options.copy_site_registry.clone(),
        ..*options
    };

    let (mut entry_point, stack_start) = BrilligContext::new_entry_point_artifact(
        arguments,
        &return_parameters,
        func.id(),
        globals_memory_size > 0,
        globals_memory_size,
        func.name(),
        &options,
    );

    // Link the entry point with all dependencies
    while let Some(unresolved_fn_label) = entry_point.first_unresolved_function_call() {
        let artifact = &brillig.find_by_label(unresolved_fn_label.clone(), &options, stack_start);
        let Some(artifact) = artifact else {
            return Err(InternalError::General {
                message: format!("Cannot find linked fn {unresolved_fn_label}"),
                call_stack: CallStack::empty(),
            }
            .into());
        };
        entry_point.link_with(artifact);
        // Insert the range of opcode locations occupied by a procedure
        if let Some(procedure_id) = &artifact.procedure {
            let num_opcodes = entry_point.byte_code.len();
            let previous_num_opcodes = entry_point.byte_code.len() - artifact.byte_code.len();
            // We subtract one as to keep the range inclusive on both ends
            entry_point
                .procedure_locations
                .insert(procedure_id.clone(), (previous_num_opcodes, num_opcodes - 1));
        }
    }
    // Generate the final bytecode
    Ok(entry_point.finish())
}

#[cfg(test)]
mod entry_point {
    use acvm::acir::brillig::Opcode as BrilligOpcode;

    use crate::{
        assert_artifact_snapshot,
        brillig::{
            BrilligOptions,
            brillig_gen::gen_brillig_for,
            brillig_ir::{LayoutConfig, artifact::BrilligParameter, registers::MAX_SCRATCH_SPACE},
        },
        ssa::ssa_gen::Ssa,
    };

    #[test]
    fn entry_point_setup_basic() {
        let src = "
        brillig(inline) fn main f0 {
          b0(v0: u32, v1: u32):
            v2 = add v0, v1
            return v2
        }
        ";
        let ssa = Ssa::from_str(src).unwrap();
        let options = BrilligOptions::default();
        let brillig = ssa.to_brillig(&options);

        let args = vec![BrilligParameter::SingleAddr(32), BrilligParameter::SingleAddr(32)];
        let entry = gen_brillig_for(ssa.main(), &args, &brillig, &options).unwrap();

        // A simple function returning the addition of its inputs (line 16).
        // The rest is entry point overhead for handling inputs, outputs, and stack checks.
        //
        // Lines 0-2: Reserved register setup (usize_one, free_memory_pointer, stack_pointer).
        // Lines 3-9: Calldata copy — the two u32 inputs are copied and cast into sp[2] and sp[3].
        //            There is no globals init call because this function has no globals.
        // Line 10: call 15 — jumps to the function body.
        // Line 11: Moves the return value out of the function's register.
        // Lines 12-14: Return data handling — places the result in memory and stops execution.
        // Line 15: call 22 — check_max_stack_depth procedure (lines 22-27).
        // Line 16: The actual add instruction.
        // Lines 17-19: Overflow check on the addition; traps via lines 28-30 if it overflowed.
        // Line 20: Moves the result into the return register.
        // Line 21: Returns from the function body back to line 11.
        assert_artifact_snapshot!(entry, @r"
        fn main
         0: @2 = const u32 1
         1: @1 = const u32 32838
         2: @0 = const u32 70
         3: sp[4] = const u32 2
         4: sp[5] = const u32 0
         5: @67 = calldata copy [sp[5]; sp[4]]
         6: @67 = cast @67 to u32
         7: @68 = cast @68 to u32
         8: sp[2] = @67
         9: sp[3] = @68
        10: call 15
        11: @69 = sp[2]
        12: sp[3] = const u32 69
        13: sp[4] = const u32 1
        14: stop @[sp[3]; sp[4]]
        15: sp[4] = u32 add sp[2], sp[3]
        16: sp[5] = u32 lt_eq sp[2], sp[4]
        17: jump if sp[5] to 19
        18: call 21
        19: sp[2] = sp[4]
        20: return
        21: @1 = indirect const u64 14990209321349310352
        22: trap @[@1; @2]
        23: return
        ");
    }

    /// Snapshot of full entry point compiled with a small frame that forces spilling.
    /// Verifies the uniform `start_offset=2` (sp[0] = prev stack pointer, sp[1] = spill base):
    /// - Parameters placed at sp[2],sp[3]
    /// - Calldata copy targets sp[2],sp[3] (not sp[1],sp[2])
    #[test]
    fn entry_point_setup_with_spill_support() {
        let src = "
        brillig(inline) fn main f0 {
          b0(v0: u32, v1: u32):
            v2 = unchecked_add v0, v1
            v3 = unchecked_add v0, u32 2
            v4 = unchecked_add v0, u32 3
            v5 = unchecked_add v1, u32 4
            v6 = unchecked_add v1, u32 5
            v7 = unchecked_add v0, u32 6
            v8 = unchecked_add v1, u32 7
            v9 = unchecked_add v0, u32 8
            v10 = unchecked_add v1, u32 9
            v11 = unchecked_add v0, u32 10
            v12 = unchecked_add v2, v3
            v13 = unchecked_add v12, v4
            v14 = unchecked_add v13, v5
            v15 = unchecked_add v14, v6
            v16 = unchecked_add v15, v7
            v17 = unchecked_add v16, v8
            v18 = unchecked_add v17, v9
            v19 = unchecked_add v18, v10
            v20 = unchecked_add v19, v11
            return v20
        }
        ";
        let ssa = Ssa::from_str(src).unwrap();
        let layout = LayoutConfig::new(12, 16, MAX_SCRATCH_SPACE);
        let options = BrilligOptions { layout, ..Default::default() };
        let brillig = ssa.to_brillig(&options);

        let args = vec![BrilligParameter::SingleAddr(32), BrilligParameter::SingleAddr(32)];
        let entry = gen_brillig_for(ssa.main(), &args, &brillig, &options).unwrap();

        // Snapshot verifies:
        // - Parameters at sp[2],sp[3] (start_offset=2, uniform across all functions)
        // - Spill base allocation at sp[1]
        // - Correct calldata copy to sp[2],sp[3] (not sp[1],sp[2])
        assert_artifact_snapshot!(entry, @r"
        fn main
         0: @2 = const u32 1
         1: @1 = const u32 262
         2: @0 = const u32 70
         3: sp[4] = const u32 2
         4: sp[5] = const u32 0
         5: @67 = calldata copy [sp[5]; sp[4]]
         6: @67 = cast @67 to u32
         7: @68 = cast @68 to u32
         8: sp[2] = @67
         9: sp[3] = @68
        10: call 15
        11: @69 = sp[2]
        12: sp[3] = const u32 69
        13: sp[4] = const u32 1
        14: stop @[sp[3]; sp[4]]
        15: sp[1] = @1
        16: @3 = const u32 3
        17: @1 = u32 add @1, @3
        18: sp[4] = u32 add sp[2], sp[3]
        19: sp[5] = const u32 2
        20: sp[6] = u32 add sp[2], sp[5]
        21: sp[5] = const u32 3
        22: sp[7] = u32 add sp[2], sp[5]
        23: sp[5] = const u32 4
        24: sp[8] = u32 add sp[3], sp[5]
        25: sp[5] = const u32 5
        26: sp[9] = u32 add sp[3], sp[5]
        27: sp[5] = const u32 6
        28: sp[10] = u32 add sp[2], sp[5]
        29: sp[5] = const u32 7
        30: sp[11] = u32 add sp[3], sp[5]
        31: sp[5] = const u32 8
        32: store sp[4] at sp[1]
        33: sp[4] = u32 add sp[2], sp[5]
        34: sp[5] = const u32 9
        35: @4 = const u32 1
        36: @3 = u32 add sp[1], @4
        37: store sp[6] at @3
        38: sp[6] = u32 add sp[3], sp[5]
        39: sp[3] = const u32 10
        40: sp[5] = u32 add sp[2], sp[3]
        41: sp[3] = load sp[1]
        42: @4 = const u32 2
        43: @3 = u32 add sp[1], @4
        44: store sp[7] at @3
        45: @4 = const u32 1
        46: @3 = u32 add sp[1], @4
        47: sp[7] = load @3
        48: sp[2] = u32 add sp[3], sp[7]
        49: @4 = const u32 2
        50: @3 = u32 add sp[1], @4
        51: sp[7] = load @3
        52: sp[3] = u32 add sp[2], sp[7]
        53: sp[2] = u32 add sp[3], sp[8]
        54: sp[3] = u32 add sp[2], sp[9]
        55: sp[2] = u32 add sp[3], sp[10]
        56: sp[3] = u32 add sp[2], sp[11]
        57: sp[2] = u32 add sp[3], sp[4]
        58: sp[3] = u32 add sp[2], sp[6]
        59: sp[2] = u32 add sp[3], sp[5]
        60: return
        ");
    }

    /// Linking appends each function once, the first time it is called, in the order of the
    /// first calls in the bytecode linked so far, and resolves every call to a function,
    /// including repeated calls and calls from functions linked earlier, to that single copy.
    ///
    /// Here `main` calls f1, f2, f3, f1, f1 calls f3, f2, f3, and f2 calls f3, so the functions
    /// are linked in the order main, f1, f2, f3.
    #[test]
    fn linking_appends_each_function_once_in_order_of_first_call() {
        let src = "
        brillig(inline) fn main f0 {
          b0(v0: u32):
            v2 = call f1(v0) -> u32
            v3 = call f2(v2) -> u32
            v4 = call f3(v3) -> u32
            v5 = call f1(v4) -> u32
            return v5
        }
        brillig(inline) fn f1 f1 {
          b0(v0: u32):
            v2 = call f3(v0) -> u32
            v3 = call f2(v2) -> u32
            v4 = call f3(v3) -> u32
            return v4
        }
        brillig(inline) fn f2 f2 {
          b0(v0: u32):
            v2 = call f3(v0) -> u32
            return v2
        }
        brillig(inline) fn f3 f3 {
          b0(v0: u32):
            v2 = unchecked_add v0, u32 1
            return v2
        }
        ";
        let ssa = Ssa::from_str(src).unwrap();
        let options = BrilligOptions::default();
        let brillig = ssa.to_brillig(&options);

        let args = vec![BrilligParameter::SingleAddr(32)];
        let entry = gen_brillig_for(ssa.main(), &args, &brillig, &options).unwrap();

        assert_artifact_snapshot!(entry, @r"
        fn main
         0: @2 = const u32 1
         1: @1 = const u32 32837
         2: @0 = const u32 69
         3: sp[3] = const u32 1
         4: sp[4] = const u32 0
         5: @67 = calldata copy [sp[4]; sp[3]]
         6: @67 = cast @67 to u32
         7: sp[2] = @67
         8: call 13
         9: @68 = sp[2]
        10: sp[3] = const u32 68
        11: sp[4] = const u32 1
        12: stop @[sp[3]; sp[4]]
        13: sp[4] = const u32 5
        14: sp[5] = @0
        15: sp[7] = sp[2]
        16: @0 = u32 add @0, sp[4]
        17: call 42
        18: @0 = sp[0]
        19: sp[3] = sp[7]
        20: sp[4] = const u32 5
        21: sp[5] = @0
        22: sp[7] = sp[3]
        23: @0 = u32 add @0, sp[4]
        24: call 65
        25: @0 = sp[0]
        26: sp[2] = sp[7]
        27: sp[4] = const u32 5
        28: sp[5] = @0
        29: sp[7] = sp[2]
        30: @0 = u32 add @0, sp[4]
        31: call 74
        32: @0 = sp[0]
        33: sp[3] = sp[7]
        34: sp[4] = const u32 5
        35: sp[5] = @0
        36: sp[7] = sp[3]
        37: @0 = u32 add @0, sp[4]
        38: call 42
        39: @0 = sp[0]
        40: sp[2] = sp[7]
        41: return
        42: sp[4] = const u32 5
        43: sp[5] = @0
        44: sp[7] = sp[2]
        45: @0 = u32 add @0, sp[4]
        46: call 74
        47: @0 = sp[0]
        48: sp[3] = sp[7]
        49: sp[4] = const u32 5
        50: sp[5] = @0
        51: sp[7] = sp[3]
        52: @0 = u32 add @0, sp[4]
        53: call 65
        54: @0 = sp[0]
        55: sp[2] = sp[7]
        56: sp[4] = const u32 5
        57: sp[5] = @0
        58: sp[7] = sp[2]
        59: @0 = u32 add @0, sp[4]
        60: call 74
        61: @0 = sp[0]
        62: sp[3] = sp[7]
        63: sp[2] = sp[3]
        64: return
        65: sp[4] = const u32 5
        66: sp[5] = @0
        67: sp[7] = sp[2]
        68: @0 = u32 add @0, sp[4]
        69: call 74
        70: @0 = sp[0]
        71: sp[3] = sp[7]
        72: sp[2] = sp[3]
        73: return
        74: sp[3] = const u32 1
        75: sp[4] = u32 add sp[2], sp[3]
        76: sp[2] = sp[4]
        77: return
        ");
    }

    #[test]
    fn unreachable_terminator_keeps_jump_targets_in_range() {
        let src = "
        brillig(inline) fn main f0 {
          b0(v0: u32):
            constrain v0 == u32 7
            unreachable
        }
        ";
        let ssa = Ssa::from_str(src).unwrap();
        let options = BrilligOptions::default();
        let brillig = ssa.to_brillig(&options);

        let args = vec![BrilligParameter::SingleAddr(32)];
        let entry = gen_brillig_for(ssa.main(), &args, &brillig, &options).unwrap();

        let len = entry.byte_code.len();
        for (index, opcode) in entry.byte_code.iter().enumerate() {
            let target = match opcode {
                BrilligOpcode::Jump { location }
                | BrilligOpcode::JumpIf { location, .. }
                | BrilligOpcode::Call { location } => *location,
                _ => continue,
            };
            assert!(
                target < len,
                "opcode {index} ({opcode:?}) targets {target}, \
                 which is out of range for a program of {len} opcodes"
            );
        }
    }
}
