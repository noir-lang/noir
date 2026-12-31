use acvm::acir::brillig::Opcode as BrilligOpcode;
use acvm::acir::brillig::lengths::SemanticLength;
use acvm::acir::circuit::ErrorSelector;
use iter_extended::vecmap;
use noirc_errors::call_stack::CallStackId;
use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};

use super::procedures::ProcedureId;
use crate::ErrorType;
use crate::brillig::assert_usize;
use crate::ssa::ir::{basic_block::BasicBlockId, function::FunctionId};

/// Represents a parameter or a return value of an entry point function.
#[derive(Debug, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub(crate) enum BrilligParameter {
    /// A single address parameter or return value. Holds the bit size of the parameter.
    SingleAddr(u32),
    /// An array parameter or return value. Holds the type of an array item and its size.
    Array(Vec<BrilligParameter>, SemanticLength),
    /// A vector parameter or return value. Holds the type of a vector item.
    /// Only known-length vectors can be passed to brillig entry points, so the size is available as well.
    Vector(Vec<BrilligParameter>, SemanticLength),
}

impl BrilligParameter {
    /// Computes the size of a parameter if it was flattened
    pub(crate) fn flattened_size(&self) -> usize {
        match self {
            BrilligParameter::SingleAddr(_) => 1,
            BrilligParameter::Array(item_types, item_count)
            | BrilligParameter::Vector(item_types, item_count) => {
                let size_of_item: usize =
                    item_types.iter().map(|param| param.flattened_size()).sum();
                assert_usize(item_count.0) * size_of_item
            }
        }
    }
}

/// The result of compiling and linking brillig artifacts.
/// This is ready to run bytecode with attached metadata.
#[derive(Debug, Default, Clone)]
pub(crate) struct GeneratedBrillig<F> {
    pub(crate) byte_code: Vec<BrilligOpcode<F>>,
    pub(crate) locations: BTreeMap<OpcodeLocation, CallStackId>,
    pub(crate) error_types: BTreeMap<ErrorSelector, ErrorType>,
    pub(crate) name: String,
    pub(crate) procedure_locations: BTreeMap<ProcedureId, (OpcodeLocation, OpcodeLocation)>,
}

impl<F: std::fmt::Display> std::fmt::Display for GeneratedBrillig<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "fn {}", self.name)?;
        let width = self.byte_code.len().to_string().len();
        for (index, opcode) in self.byte_code.iter().enumerate() {
            writeln!(f, "{index:>width$}: {opcode}")?;
        }
        Ok(())
    }
}

#[derive(Default, Debug, Clone)]
/// Artifacts resulting from the compilation of a function into brillig byte code.
/// It includes the bytecode of the function and all the metadata that allows linking with other functions.
pub struct BrilligArtifact<F> {
    pub(crate) byte_code: Vec<BrilligOpcode<F>>,
    pub(crate) error_types: BTreeMap<ErrorSelector, ErrorType>,
    /// The set of jumps that need to have their locations
    /// resolved.
    unresolved_jumps: Vec<(JumpInstructionPosition, UnresolvedJumpLocation)>,
    /// A map of labels to their position in byte code.
    pub(crate) labels: HashMap<Label, OpcodeLocation>,
    /// The keys of [`Self::labels`] in the order they were placed.
    ///
    /// Labels are only ever placed at the next opcode, so their positions are non-decreasing in
    /// this order, and the labels at any given position are a contiguous run of it.
    labels_in_placement_order: Vec<Label>,
    /// Set of labels which are external to the bytecode.
    ///
    /// This will most commonly contain the labels of functions
    /// which are defined in other bytecode, that this bytecode has called.
    /// TODO: perhaps we should combine this with the `unresolved_jumps` field
    /// TODO: and have an enum which indicates whether the jump is internal or external
    unresolved_external_call_labels: Vec<(JumpInstructionPosition, Label)>,
    /// Maps the opcodes that are associated with a callstack to it.
    locations: BTreeMap<OpcodeLocation, CallStackId>,
    /// The current call stack. All opcodes that are pushed will be associated with this call stack.
    call_stack_id: CallStackId,
    /// Name of the function, only used for debugging purposes.
    pub(crate) name: String,

    /// Positions of the 3 placeholder no-op opcodes emitted in the function prologue for
    /// the per-frame spill region allocation. If the function actually spills, these are
    /// overwritten with real allocation instructions after a function's code generation is complete.
    /// If no spilling occurs, the no-ops remain harmless.
    unresolved_spill_prologue: Option<[OpcodeLocation; 3]>,

    /// This field contains the given procedure id if this artifact originates from as procedure
    pub(crate) procedure: Option<ProcedureId>,
    /// Procedure ID mapped to the range of its opcode locations
    /// This is created as artifacts are linked together and allows us to determine
    /// which opcodes originate from reusable procedures.s
    /// The range is inclusive for both start and end opcode locations.
    pub(crate) procedure_locations: BTreeMap<ProcedureId, (OpcodeLocation, OpcodeLocation)>,
}

impl<F: std::fmt::Display> std::fmt::Display for BrilligArtifact<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // If we have unresolved jumps, show a comment with the destination, instead of just 0.
        let unresolved_jumps = self
            .unresolved_jumps
            .iter()
            .chain(self.unresolved_external_call_labels.iter())
            .map(|(loc, label)| (*loc, label))
            .collect::<HashMap<_, _>>();

        let unresolved_jump_destinations = unresolved_jumps.values().collect::<HashSet<_>>();

        // Show where the labels actually are. There can be multiple at the same position.
        let mut labels_by_loc: HashMap<usize, Vec<&Label>> = HashMap::new();
        for (label, loc) in &self.labels {
            // We could show labels for every block, but for now just for jump destinations.
            if !unresolved_jump_destinations.contains(&label) {
                continue;
            }
            let labels = labels_by_loc.entry(*loc).or_default();
            labels.push(label);
        }
        // self.labels has a non-deterministic iteration order, which could affect the concat of labels.
        labels_by_loc.values_mut().for_each(|v| v.sort());

        // The default label format is a bit verbose.
        fn short_label(label: &&Label) -> String {
            let typ = match &label.label_type {
                LabelType::Entrypoint => "entry".to_string(),
                LabelType::Function(id, Some(block_id)) => format!("{id}/{block_id}"),
                LabelType::Function(id, None) => format!("{id}"),
                LabelType::Procedure(procedure_id) => format!("{procedure_id}"),
                LabelType::GlobalInit(id) => format!("global init {id}"),
            };
            label.section.map(|s| format!("{typ}/{s}")).unwrap_or(typ)
        }

        let get_comment = |index| {
            // Only annotate if there are jumps. We could show labels anyway if we wanted.
            if unresolved_jumps.is_empty() {
                return String::new();
            }
            let destination = unresolved_jumps.get(&index).map(|label| {
                let short = short_label(label);
                if let Some(loc) = self.labels.get(label) {
                    format!("-> {loc}: {short}")
                } else {
                    format!("-> {short}")
                }
            });
            let labels =
                labels_by_loc.get(&index).map(|labels| vecmap(labels, short_label).join(", "));
            destination.or(labels).map_or_default(|s| format!(" // {s}"))
        };

        writeln!(f, "fn {}", self.name)?;
        let width = self.byte_code.len().to_string().len();
        for (index, opcode) in self.byte_code.iter().enumerate() {
            let comment = get_comment(index);
            writeln!(f, "{index:>width$}: {opcode}{comment}")?;
        }
        Ok(())
    }
}

/// A pointer to a location in the opcode.
pub(crate) type OpcodeLocation = usize;

#[derive(Debug, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub(crate) enum LabelType {
    /// Labels for the entry point bytecode
    Entrypoint,
    /// Labels for user defined functions
    Function(FunctionId, Option<BasicBlockId>),
    /// Labels for intrinsic procedures
    Procedure(ProcedureId),
    /// Label for initialization of globals
    /// Stores a function ID referencing the entry point
    GlobalInit(FunctionId),
}

impl std::fmt::Display for LabelType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            LabelType::Function(function_id, block_id) => {
                if let Some(block_id) = block_id {
                    write!(f, "Function({function_id}, {block_id})")
                } else {
                    write!(f, "Function({function_id})")
                }
            }
            LabelType::Entrypoint => write!(f, "Entrypoint"),
            LabelType::Procedure(procedure_id) => write!(f, "Procedure({procedure_id})"),
            LabelType::GlobalInit(function_id) => {
                write!(f, "Globals Initialization({function_id})")
            }
        }
    }
}

/// An identifier for a location in the code.
///
/// It is assumed that an entity will keep a map
/// of labels to Opcode locations.
#[derive(Debug, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub(crate) struct Label {
    pub(crate) label_type: LabelType,
    pub(crate) section: Option<usize>,
}

impl Label {
    pub(crate) fn with_section(&self, section: usize) -> Self {
        Label { label_type: self.label_type.clone(), section: Some(section) }
    }

    pub(crate) fn function(func_id: FunctionId) -> Self {
        Label { label_type: LabelType::Function(func_id, None), section: None }
    }

    pub(crate) fn block(func_id: FunctionId, block_id: BasicBlockId) -> Self {
        Label { label_type: LabelType::Function(func_id, Some(block_id)), section: None }
    }

    pub(crate) fn entrypoint() -> Self {
        Label { label_type: LabelType::Entrypoint, section: None }
    }

    pub(crate) fn procedure(procedure_id: ProcedureId) -> Self {
        Label { label_type: LabelType::Procedure(procedure_id), section: None }
    }

    pub(crate) fn globals_init(function_id: FunctionId) -> Self {
        Label { label_type: LabelType::GlobalInit(function_id), section: None }
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if let Some(section) = self.section {
            write!(f, "{} / {}", self.label_type, section)
        } else {
            write!(f, "{}", self.label_type)
        }
    }
}
/// Pointer to a unresolved Jump instruction in
/// the bytecode.
pub(crate) type JumpInstructionPosition = OpcodeLocation;

/// When constructing the bytecode, there may be instructions
/// which require one to jump to a specific region of code (function)
///
/// The position of a function cannot always be known
/// at this point in time, so Jumps are unresolved
/// until all functions/all of the bytecode has been processed.
/// `Label` is used as the jump location and once all of the bytecode
/// has been processed, the jumps are resolved using a map from Labels
/// to their position in the bytecode.
pub(crate) type UnresolvedJumpLocation = Label;

impl<F: Clone + std::fmt::Debug> BrilligArtifact<F> {
    /// Resolves all jumps and generates the final bytecode
    pub(crate) fn finish(mut self) -> GeneratedBrillig<F> {
        self.resolve_jumps();
        GeneratedBrillig {
            byte_code: self.byte_code,
            locations: self.locations,
            error_types: self.error_types,
            name: self.name,
            procedure_locations: self.procedure_locations,
        }
    }

    /// Gets the first unresolved function call of this artifact.
    pub(crate) fn first_unresolved_function_call(&self) -> Option<Label> {
        self.unresolved_external_call_labels.first().map(|(_, label)| label.clone())
    }

    /// Link with an external brillig artifact called from this artifact.
    ///
    /// This method will offset the positions in the Brillig artifact to
    /// account for the fact that it is being appended to the end of this
    /// Brillig artifact (self).
    pub(crate) fn link_with(&mut self, obj: &BrilligArtifact<F>) {
        // Add the unresolved jumps of the linked function to this artifact.
        self.add_unresolved_jumps_and_calls(obj);

        for (error_selector, error_type) in &obj.error_types {
            self.error_types.insert(*error_selector, error_type.clone());
        }

        self.byte_code.append(&mut obj.byte_code.clone());

        // Remove all resolved external calls and transform them to jumps
        let is_resolved = |label: &Label| self.labels.contains_key(label);

        let resolved_external_calls = self
            .unresolved_external_call_labels
            .iter()
            .filter(|(_, label)| is_resolved(label))
            .cloned()
            .collect::<Vec<_>>();

        for resolved_external_call in resolved_external_calls {
            self.unresolved_jumps.push(resolved_external_call);
        }

        self.unresolved_external_call_labels.retain(|(_, label)| !is_resolved(label));
    }

    /// Adds unresolved jumps & function calls from another artifact offset by the current opcode count in the artifact.
    fn add_unresolved_jumps_and_calls(&mut self, obj: &BrilligArtifact<F>) {
        let offset = self.index_of_next_opcode();
        for (jump_position, jump_location) in &obj.unresolved_jumps {
            self.unresolved_jumps.push((jump_position + offset, jump_location.clone()));
        }

        for (label_id, position_in_bytecode) in &obj.labels {
            let old_value = self.labels.insert(label_id.clone(), position_in_bytecode + offset);
            assert!(old_value.is_none(), "overwriting label {label_id} {old_value:?}");
        }
        // Every label of `obj` is at or after `offset`, which is past every label of `self`.
        self.labels_in_placement_order.extend(obj.labels_in_placement_order.iter().cloned());

        for (position_in_bytecode, label_id) in &obj.unresolved_external_call_labels {
            self.unresolved_external_call_labels
                .push((position_in_bytecode + offset, label_id.clone()));
        }

        for (position_in_bytecode, call_stack) in &obj.locations {
            self.locations.insert(position_in_bytecode + offset, *call_stack);
        }
    }

    /// Adds a brillig instruction to the brillig byte code
    pub(crate) fn push_opcode(&mut self, opcode: BrilligOpcode<F>) {
        if !self.call_stack_id.is_root() {
            self.locations.insert(self.index_of_next_opcode(), self.call_stack_id);
        }
        self.byte_code.push(opcode);
    }

    /// Adds a unresolved jump to be fixed at the end of bytecode processing.
    pub(crate) fn add_unresolved_jump(
        &mut self,
        jmp_instruction: BrilligOpcode<F>,
        destination: UnresolvedJumpLocation,
    ) {
        assert!(
            Self::is_jmp_instruction(&jmp_instruction),
            "expected a jump instruction, but found {jmp_instruction:?}"
        );

        self.unresolved_jumps.push((self.index_of_next_opcode(), destination));
        self.push_opcode(jmp_instruction);
    }

    /// Removes trailing jumps whose destination is the next opcode, given that `label` is
    /// about to be placed there.
    ///
    /// A `Jump` or `JumpIf` to the next opcode continues there whichever way it goes, so it can
    /// be dropped. Its destination is the next opcode if it is `label` itself, or a label that
    /// is already placed at the next opcode (that of a context which emitted no opcodes).
    /// Removing one jump can make the jump before it target the next opcode, so this repeats
    /// until the last opcode is not such a jump.
    pub(crate) fn remove_trailing_jumps_to(&mut self, label: &Label) {
        while let Some(jump_position) = self.trailing_jump_to_next_opcode(label) {
            self.remove_trailing_jump(jump_position);
        }
    }

    /// The position of the last opcode, if it is a jump to `label` or to a label placed at the
    /// next opcode.
    fn trailing_jump_to_next_opcode(&self, label: &Label) -> Option<OpcodeLocation> {
        let next_opcode = self.index_of_next_opcode();
        let (jump_position, destination) = self.unresolved_jumps.last()?;
        let is_last_opcode = *jump_position + 1 == next_opcode;
        let targets_next_opcode =
            destination == label || self.labels.get(destination) == Some(&next_opcode);
        (is_last_opcode && targets_next_opcode).then_some(*jump_position)
    }

    /// Removes the jump at `jump_position`, which must be the last opcode, along with the
    /// bookkeeping [`Self::add_unresolved_jump`] and [`Self::push_opcode`] recorded for it.
    ///
    /// Labels placed after the jump mark the next opcode, which is then at `jump_position`,
    /// so they are moved there. They are the last labels placed, so only those are visited.
    fn remove_trailing_jump(&mut self, jump_position: OpcodeLocation) {
        let next_opcode = self.index_of_next_opcode();
        assert_eq!(jump_position + 1, next_opcode, "only the last opcode can be removed");
        assert!(Self::is_jmp_instruction(&self.byte_code[jump_position]));

        self.unresolved_jumps.pop();
        self.byte_code.pop();
        self.locations.remove(&jump_position);
        for label in self.labels_in_placement_order.iter().rev() {
            let position = self.labels.get_mut(label).expect("every placed label has a position");
            if *position != next_opcode {
                break;
            }
            *position = jump_position;
        }
    }

    /// Adds a unresolved external call that will be fixed once linking has been done.
    pub(crate) fn add_unresolved_external_call(
        &mut self,
        call_instruction: BrilligOpcode<F>,
        destination: UnresolvedJumpLocation,
    ) {
        assert!(
            matches!(call_instruction, BrilligOpcode::Call { .. }),
            "expected a call instruction, but found {call_instruction:?}"
        );

        self.unresolved_external_call_labels.push((self.index_of_next_opcode(), destination));
        self.push_opcode(call_instruction);
    }

    /// Returns true if the opcode is a jump instruction
    fn is_jmp_instruction(instruction: &BrilligOpcode<F>) -> bool {
        matches!(instruction, BrilligOpcode::JumpIf { .. } | BrilligOpcode::Jump { .. })
    }

    /// Adds a label at the next opcode, to specify where a block's opcodes will start.
    pub(crate) fn add_label_at_next_opcode(&mut self, label: Label) {
        let position = self.index_of_next_opcode();
        match self.labels.entry(label) {
            Entry::Occupied(entry) => {
                panic!(
                    "overwriting label {}. old_value = {:?}, new_value = {position}",
                    entry.key(),
                    entry.get()
                );
            }
            Entry::Vacant(entry) => {
                self.labels_in_placement_order.push(entry.key().clone());
                entry.insert(position);
            }
        }
    }

    /// Returns the index of the next opcode.
    ///
    /// This is useful for labeling regions of code
    /// before we start generating the opcodes for the region.
    pub(crate) fn index_of_next_opcode(&self) -> OpcodeLocation {
        self.byte_code.len()
    }

    /// Resolves all of the unresolved jumps in the program.
    ///
    /// Note: This should only be called once all blocks are processed and
    /// linkage with other bytecode has happened.
    fn resolve_jumps(&mut self) {
        for (location_of_jump, unresolved_location) in &self.unresolved_jumps {
            let resolved_location = self.labels[unresolved_location];

            let jump_instruction = self.byte_code[*location_of_jump].clone();
            match jump_instruction {
                BrilligOpcode::Jump { location } => {
                    assert_eq!(
                        location, 0,
                        "location is not zero, which means that the jump label does not need resolving"
                    );

                    self.byte_code[*location_of_jump] =
                        BrilligOpcode::Jump { location: resolved_location };
                }
                BrilligOpcode::JumpIf { condition, location } => {
                    assert_eq!(
                        location, 0,
                        "location is not zero, which means that the jump label does not need resolving"
                    );

                    self.byte_code[*location_of_jump] =
                        BrilligOpcode::JumpIf { condition, location: resolved_location };
                }
                BrilligOpcode::Call { location } => {
                    assert_eq!(
                        location, 0,
                        "location is not zero, which means that the call label does not need resolving"
                    );

                    self.byte_code[*location_of_jump] =
                        BrilligOpcode::Call { location: resolved_location };
                }
                _ => unreachable!(
                    "all jump labels should point to a jump instruction in the bytecode"
                ),
            }
        }
    }

    pub(crate) fn set_call_stack(&mut self, call_stack: CallStackId) {
        self.call_stack_id = call_stack;
    }

    pub(crate) fn current_call_stack_id(&self) -> CallStackId {
        self.call_stack_id
    }

    /// Record the positions of 3 placeholder no-op opcodes for the spill prologue.
    pub(crate) fn set_unresolved_spill_prologue(&mut self, positions: [OpcodeLocation; 3]) {
        self.unresolved_spill_prologue = Some(positions);
    }

    /// Get the recorded spill prologue positions, consuming them.
    pub(crate) fn take_unresolved_spill_prologue(&mut self) -> Option<[OpcodeLocation; 3]> {
        self.unresolved_spill_prologue.take()
    }

    #[cfg(test)]
    pub(crate) fn take_labels(&mut self) -> HashMap<Label, usize> {
        self.labels_in_placement_order.clear();
        std::mem::take(&mut self.labels)
    }
}
