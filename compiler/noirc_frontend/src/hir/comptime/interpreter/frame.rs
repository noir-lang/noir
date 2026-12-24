use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use crate::{Kind, Type, TypeBindings, TypeVariable, TypeVariableId};

/// The types the function being interpreted sees: the bindings of its generics (a call's
/// instantiation and impl bindings, or the ones a closure was created under) plus the types
/// solved while it runs, such as a macro call's result type. Every type the interpreter reads
/// from the HIR of that function goes through [`Frame::substitute`].
///
/// A value keeps the types it was built with, so a value built before one of its types was solved
/// only resolves against a frame that holds the solution. A frame therefore starts from its
/// caller's bindings, and on return hands back what it solved that its caller can see. See
/// `design/comptime.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    bindings: TypeBindings,
    /// The type variables in `bindings` that were solved while interpreting, rather than bound as
    /// generics. While there are none, every value's types are already as resolved as this frame
    /// can make them.
    runtime_solves: HashSet<TypeVariableId>,
}

impl Frame {
    pub(crate) fn bindings(&self) -> &TypeBindings {
        &self.bindings
    }

    pub(crate) fn has_runtime_solves(&self) -> bool {
        !self.runtime_solves.is_empty()
    }

    pub(crate) fn substitute(&self, typ: &Type) -> Type {
        typ.substitute(&self.bindings)
    }
}

/// The [`Frame`] of the function being interpreted, together with what it takes to turn it back
/// into the frame of each caller.
///
/// A call extends its caller's frame in place and records the caller's state of each type
/// variable it changes, which is put back when the call returns. A call therefore costs only what
/// it changes, even though the frame it inherits holds the bindings of every caller up the stack.
/// Creating a closure is the exception: it copies the whole current frame (see
/// [`FrameStack::snapshot`]), and a call to the closure applies that copy over the caller's frame.
#[derive(Debug, Default)]
pub(crate) struct FrameStack {
    frame: Frame,
    /// One entry per call in progress, innermost last: the state in the caller's frame of each
    /// type variable the call has changed so far.
    saved: Vec<HashMap<TypeVariableId, SavedVariable>>,
}

/// A type variable's binding and whether it was solved while interpreting, as a caller's frame
/// held them.
#[derive(Debug)]
struct SavedVariable {
    binding: Option<(TypeVariable, Kind, Type)>,
    runtime_solve: bool,
}

impl FrameStack {
    pub(crate) fn bindings(&self) -> &TypeBindings {
        self.frame.bindings()
    }

    pub(crate) fn has_runtime_solves(&self) -> bool {
        self.frame.has_runtime_solves()
    }

    pub(crate) fn substitute(&self, typ: &Type) -> Type {
        self.frame.substitute(typ)
    }

    /// A copy of the current frame, for a closure to be called under later.
    pub(crate) fn snapshot(&self) -> Frame {
        self.frame.clone()
    }

    /// Enters a call made from the current frame. The callee's own instantiation and impl
    /// bindings take precedence, which keeps each recursive call's generics its own.
    pub(crate) fn enter_call(&mut self, own_bindings: &TypeBindings) {
        self.saved.push(HashMap::default());
        for (var_id, binding) in own_bindings {
            self.set(*var_id, Some(binding.clone()), false);
        }
    }

    /// Enters a call made from the current frame to a closure created in `created_in`, whose
    /// bindings take precedence.
    ///
    /// `created_in` holds the bindings of every caller up the stack where the closure was
    /// created, so only the variables whose state differs from the current frame's are set. A
    /// closure called in the frame that created it changes nothing.
    pub(crate) fn enter_closure(&mut self, created_in: &Frame) {
        self.saved.push(HashMap::default());
        for (var_id, binding) in &created_in.bindings {
            let runtime_solve = created_in.runtime_solves.contains(var_id);
            if self.frame.bindings.get(var_id) == Some(binding)
                && self.frame.runtime_solves.contains(var_id) == runtime_solve
            {
                continue;
            }
            self.set(*var_id, Some(binding.clone()), runtime_solve);
        }
    }

    /// Leaves the innermost call, restoring its caller's frame. Copies into the caller's frame
    /// each type variable the call solved that occurs in one of `visible`, and returns them.
    ///
    /// A callee can only solve its own body's variables or ones that reached it through the types
    /// its caller can see, so `visible` is the types its generics were instantiated with, or a
    /// closure's own type (which includes its captures). A variable only the callee's body
    /// mentions stays behind, so a recursive call that solves it differently cannot overwrite its
    /// caller's solution.
    pub(crate) fn exit(&mut self, visible: &[&Type]) -> Vec<TypeVariableId> {
        let saved = self.saved.pop().expect("exit must match an enter_call or enter_closure");

        // A variable the call did not change holds the same solve in the caller already.
        let mut handed_back = Vec::new();
        for (var_id, in_caller) in &saved {
            if !self.frame.runtime_solves.contains(var_id) {
                continue;
            }
            let (var, kind, typ) = &self.frame.bindings[var_id];
            if in_caller.binding.as_ref().is_some_and(|(_, _, own)| own == typ)
                || !visible.iter().any(|visible| visible.occurs(*var_id))
            {
                continue;
            }
            let typ = self.frame.substitute(typ);
            handed_back.push((*var_id, (var.clone(), kind.clone(), typ)));
        }

        for (var_id, in_caller) in saved {
            match in_caller.binding {
                Some(binding) => self.frame.bindings.insert(var_id, binding),
                None => self.frame.bindings.remove(&var_id),
            };
            if in_caller.runtime_solve {
                self.frame.runtime_solves.insert(var_id);
            } else {
                self.frame.runtime_solves.remove(&var_id);
            }
        }

        let solved = handed_back.iter().map(|(var_id, _)| *var_id).collect();
        for (var_id, binding) in handed_back {
            self.set(var_id, Some(binding), true);
        }
        solved
    }

    /// Records types solved while interpreting.
    pub(crate) fn solve(&mut self, bindings: TypeBindings) {
        for (var_id, binding) in bindings {
            self.set(var_id, Some(binding), true);
        }
    }

    /// Takes back solved types so that they can be solved again, possibly differently.
    pub(crate) fn forget(&mut self, var_ids: &[TypeVariableId]) {
        for var_id in var_ids {
            if self.frame.runtime_solves.contains(var_id) {
                self.set(*var_id, None, false);
            }
        }
    }

    /// Sets the binding of `var_id` and whether it was solved while interpreting, first saving
    /// its state in the caller's frame if this is the innermost call's first change to it.
    fn set(
        &mut self,
        var_id: TypeVariableId,
        binding: Option<(TypeVariable, Kind, Type)>,
        runtime_solve: bool,
    ) {
        let previous_binding = match binding {
            Some(binding) => self.frame.bindings.insert(var_id, binding),
            None => self.frame.bindings.remove(&var_id),
        };
        let previous_runtime_solve = if runtime_solve {
            !self.frame.runtime_solves.insert(var_id)
        } else {
            self.frame.runtime_solves.remove(&var_id)
        };
        if let Some(saved) = self.saved.last_mut() {
            saved.entry(var_id).or_insert(SavedVariable {
                binding: previous_binding,
                runtime_solve: previous_runtime_solve,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Kind, Type, TypeBindings, TypeVariable, TypeVariableId};

    use super::FrameStack;

    fn var(id: usize) -> TypeVariable {
        TypeVariable::unbound(TypeVariableId(id), Kind::Normal)
    }

    fn binding(id: usize, typ: Type) -> TypeBindings {
        let mut bindings = TypeBindings::default();
        bindings.insert(TypeVariableId(id), (var(id), Kind::Normal, typ));
        bindings
    }

    fn bound(frames: &FrameStack, id: usize) -> Option<&Type> {
        frames.bindings().get(&TypeVariableId(id)).map(|(_, _, typ)| typ)
    }

    #[test]
    fn forgetting_every_runtime_solve_leaves_none() {
        let mut frames = FrameStack::default();
        frames.solve(binding(0, Type::Bool));
        assert!(frames.has_runtime_solves());

        frames.forget(&[TypeVariableId(0)]);
        assert!(!frames.has_runtime_solves());
        assert!(frames.bindings().is_empty());
    }

    #[test]
    fn forgetting_a_generic_keeps_its_binding() {
        let mut frames = FrameStack::default();
        frames.enter_call(&binding(0, Type::Bool));
        frames.forget(&[TypeVariableId(0)]);
        assert!(!frames.has_runtime_solves());
        assert_eq!(frames.bindings().len(), 1);
    }

    #[test]
    fn a_callees_generic_shadowing_a_solve_is_not_a_solve() {
        let mut frames = FrameStack::default();
        frames.solve(binding(0, Type::Bool));
        frames.enter_call(&binding(0, Type::FieldElement));
        assert!(!frames.has_runtime_solves());
    }

    #[test]
    fn exiting_a_call_restores_every_binding_the_callee_changed() {
        let mut frames = FrameStack::default();
        frames.enter_call(&binding(0, Type::Bool));
        frames.solve(binding(1, Type::Bool));
        let caller = frames.snapshot();

        frames.enter_call(&binding(0, Type::FieldElement));
        frames.forget(&[TypeVariableId(1)]);
        frames.solve(binding(2, Type::Unit));
        frames.solve(binding(2, Type::Bool));
        assert!(frames.exit(&[]).is_empty());

        assert_eq!(frames.snapshot(), caller);
    }

    #[test]
    fn exiting_a_call_hands_back_only_the_visible_solves_it_changed() {
        let visible_var = Type::TypeVariable(var(1));
        let mut frames = FrameStack::default();
        frames.solve(binding(0, Type::Bool));
        frames.enter_call(&binding(3, visible_var.clone()));
        frames.solve(binding(1, Type::FieldElement));
        frames.solve(binding(2, Type::FieldElement));

        // Variable 0 is a solve the callee inherited unchanged; variable 2 is not visible.
        assert_eq!(frames.exit(&[&visible_var]), vec![TypeVariableId(1)]);
        assert_eq!(bound(&frames, 0), Some(&Type::Bool));
        assert_eq!(bound(&frames, 1), Some(&Type::FieldElement));
        assert_eq!(bound(&frames, 2), None);
        assert_eq!(bound(&frames, 3), None);
    }

    #[test]
    fn a_solve_handed_back_to_a_caller_is_undone_when_that_caller_exits() {
        let visible_var = Type::TypeVariable(var(1));
        let mut frames = FrameStack::default();
        frames.enter_call(&TypeBindings::default());
        frames.enter_call(&binding(3, visible_var.clone()));
        frames.solve(binding(1, Type::FieldElement));
        assert_eq!(frames.exit(&[&visible_var]), vec![TypeVariableId(1)]);
        assert_eq!(bound(&frames, 1), Some(&Type::FieldElement));

        // The outer call's generics do not mention variable 1, so its caller does not see it.
        assert!(frames.exit(&[]).is_empty());
        assert!(frames.bindings().is_empty());
        assert!(!frames.has_runtime_solves());
    }

    #[test]
    fn a_closure_call_puts_the_creation_frame_on_top_and_restores_the_caller() {
        let mut frames = FrameStack::default();
        frames.enter_call(&binding(0, Type::Bool));
        frames.solve(binding(1, Type::Bool));
        let created_in = frames.snapshot();
        frames.exit(&[]);

        frames.enter_call(&binding(0, Type::FieldElement));
        let caller = frames.snapshot();
        frames.enter_closure(&created_in);
        assert_eq!(frames.snapshot(), created_in);
        assert!(frames.exit(&[]).is_empty());
        assert_eq!(frames.snapshot(), caller);
    }

    #[test]
    fn a_closure_called_in_its_creation_frame_saves_nothing() {
        let mut frames = FrameStack::default();
        frames.enter_call(&binding(0, Type::Bool));
        frames.solve(binding(1, Type::Bool));
        let created_in = frames.snapshot();

        frames.enter_closure(&created_in);
        assert_eq!(frames.saved.last().map(|saved| saved.len()), Some(0));
        assert!(frames.exit(&[]).is_empty());
        assert_eq!(frames.snapshot(), created_in);
    }

    #[test]
    fn a_closure_call_saves_and_restores_only_what_differs_from_the_caller() {
        let mut frames = FrameStack::default();
        frames.enter_call(&binding(0, Type::Bool));
        frames.solve(binding(1, Type::Bool));
        frames.solve(binding(2, Type::Unit));
        let created_in = frames.snapshot();

        // Variable 0 is unchanged, variable 1 is bound differently, and variable 2 is the same
        // type but a generic rather than a solve.
        frames.solve(binding(1, Type::FieldElement));
        frames.enter_call(&binding(2, Type::Unit));
        let caller = frames.snapshot();

        frames.enter_closure(&created_in);
        assert_eq!(frames.saved.last().map(|saved| saved.len()), Some(2));
        assert_eq!(frames.snapshot(), created_in);
        frames.solve(binding(3, Type::Unit));
        assert!(frames.exit(&[]).is_empty());
        assert_eq!(frames.snapshot(), caller);
    }
}
