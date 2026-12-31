//! Items whose resolution is deferred until something asks for them.
//!
//! Function signatures, struct fields and enum variants may all mention items that a comptime
//! attribute has not generated yet, so the elaborator cannot resolve them in source order. Each
//! kind is instead *registered* up front and *resolved* lazily on first read, with whatever is
//! left drained once the attributes have run.
//!
//! All of them follow the same three rules, which is why they share one type:
//!
//! 1. Resolving a key removes it, so a re-entrant read of a key that is mid-resolution finds
//!    nothing and stops rather than looping.
//! 2. A drain takes a snapshot of what to skip. When `elaborate_items` runs recursively - from a
//!    comptime attribute that generated new items - the parent's still-pending keys live in the
//!    same map, and must stay pending for the parent's own drain.
//! 3. Order is by key, so a drain visits entries in `Id` order and inter-item dependencies that
//!    follow declaration order are respected.

use std::collections::{BTreeMap, HashSet};

use rustc_hash::FxHashMap as HashMap;

use super::{enums::UnresolvedEnumVariants, function::UnresolvedFunctionMeta};
use crate::{
    Type, TypeVariableId,
    ast::{Ident, UnresolvedType},
    elaborator::structs::UnresolvedStructFields,
    hir::def_map::LocalModuleId,
    hir_def::{traits::TraitConstraint, types::ResolvedGenerics},
    node_interner::{FuncId, TraitId, TraitImplId, TypeId},
};

/// Items of one kind registered for deferred resolution, keyed so that a lazy read can find one
/// entry and a drain can walk them all in key order.
pub(crate) struct Deferred<K, V> {
    entries: BTreeMap<K, V>,

    /// How many times [`Self::register`] has been called. Entries only leave the map otherwise,
    /// so a key seen to be absent stays absent for as long as this count is unchanged.
    registrations: u64,
}

impl<K: Ord + Copy, V> Deferred<K, V> {
    /// Records `value` as needing resolution later.
    pub(crate) fn register(&mut self, key: K, value: V) {
        self.registrations += 1;
        self.entries.insert(key, value);
    }

    /// The number of [`Self::register`] calls so far. While it is unchanged, no key has been
    /// added to the map.
    pub(crate) fn registrations(&self) -> u64 {
        self.registrations
    }

    /// Removes the entry for `key`, returning it if this is the first time it has been claimed.
    ///
    /// Returning `None` is the ordinary case for a key that was already resolved, and is also what
    /// breaks cycles: a key currently being resolved is no longer in the map, so a read of it from
    /// within its own resolution finds nothing instead of recurring.
    pub(crate) fn take(&mut self, key: &K) -> Option<V> {
        self.entries.remove(key)
    }

    /// Removes and returns the lowest-keyed entry, for draining in declaration order.
    pub(crate) fn take_first(&mut self) -> Option<V> {
        self.entries.pop_first().map(|(_, value)| value)
    }

    /// The keys registered right now, to be passed back to [`Self::keys_except`] later so that a
    /// nested drain leaves the enclosing one's entries alone.
    pub(crate) fn pending(&self) -> HashSet<K>
    where
        K: std::hash::Hash,
    {
        self.entries.keys().copied().collect()
    }

    /// The keys to drain: everything registered except `skip`, in key order.
    ///
    /// Collected rather than borrowed because resolving one entry needs `&mut Elaborator`, and may
    /// itself register or resolve entries here.
    pub(crate) fn keys_except(&self, skip: &HashSet<K>) -> Vec<K>
    where
        K: std::hash::Hash,
    {
        self.entries.keys().copied().filter(|key| !skip.contains(key)).collect()
    }
}

impl<K, V> Default for Deferred<K, V> {
    fn default() -> Self {
        Self { entries: BTreeMap::new(), registrations: 0 }
    }
}

#[derive(Default)]
pub(super) struct PendingTraitWork {
    /// Trait method declarations registered with deferred meta resolution. These need
    /// their `TraitFunction` records (in `the_trait.methods`) populated after the
    /// post-attribute drain, since the records are filled with stub types up-front so
    /// `collect_trait_impl` can do name-based matching while the real signatures are
    /// still pending. Each entry is `(trait_id, func_id, name)`.
    pub(super) records: Vec<(TraitId, FuncId, Ident)>,

    /// Trait method declarations without a body whose signature still needs the
    /// `elaborate_function` step run after their meta is defined. We can't run it at
    /// registration time because the meta is deferred.
    pub(super) no_body_func_ids: Vec<FuncId>,

    /// Pending where-clause-against-trait checks deferred from `collect_trait_impl_methods`
    /// so they run after the post-attribute drain (when both the trait method's and the
    /// impl method's metas are fully resolved).
    pub(super) where_clause_checks: Vec<PendingWhereClauseCheck>,
}

#[derive(Clone)]
pub(super) struct PendingWhereClauseCheck {
    pub(super) impl_method_func_id: FuncId,
    pub(super) trait_id: TraitId,
    pub(super) impl_id: TraitImplId,
    pub(super) module_id: LocalModuleId,
    pub(super) trait_method_name: String,
    pub(super) trait_impl_where_clause: Vec<TraitConstraint>,
    pub(super) ordered_generics: Vec<Type>,
}

/// Every kind of deferred work the elaborator owns, in one place so that handing it to a child
/// elaborator, or scoping it to one `elaborate_items` call, moves all of it or none of it.
///
/// Globals are deferred the same way but are not here: they live on the [`CheckState`] and are
/// shared by reference, because a global resolved by one elaborator must stay resolved for the next.
///
/// [`CheckState`]: crate::hir::CheckState
#[derive(Default)]
pub(super) struct DeferredItems {
    /// Function signatures registered before their bodies are elaborated. Registering up front and
    /// resolving on first read is what lets functions, globals and trait associated constants
    /// refer to each other regardless of source order.
    pub(super) function_metas: Deferred<FuncId, UnresolvedFunctionMeta>,

    /// Struct fields, whose types may name items produced by comptime attribute expansion.
    pub(super) struct_fields: Deferred<TypeId, UnresolvedStructFields>,

    /// Enum variants, deferred for the same reason as [`Self::struct_fields`].
    pub(super) enum_variants: Deferred<TypeId, UnresolvedEnumVariants>,

    /// The associated types and constants of trait impls, keyed by the type variable that stands
    /// for each item in its impl's trait generics. One impl's items may name another impl's
    /// (`let N: u32 = <[u8; 3] as C>::N;`), or another item of the same impl through a global, so
    /// each is resolved the first time something reads it, and otherwise when the impl is
    /// collected.
    pub(super) trait_impl_associated_types: Deferred<TypeVariableId, UnresolvedImplAssociatedType>,

    /// Trait bookkeeping that cannot run until the drains above have resolved the metas it reads.
    pub(super) trait_work: PendingTraitWork,

    /// For each trait whose method metas were all found resolved, the state in which they were:
    /// see [`TraitMethodMetasState`].
    pub(super) resolved_trait_method_metas: HashMap<TraitId, TraitMethodMetasState>,
}

/// What can bring an unresolved meta into the methods of a trait or of its impls.
///
/// The trait's own method ids are fixed when the trait is collected, and an impl's method ids
/// when the impl is added to the interner; a trait's impl list only grows. A function meta
/// leaves [`DeferredItems::function_metas`] when it is resolved and only enters it by being
/// registered. So once every method of a trait and of its impls is absent from that map, one is
/// pending again only after a new impl of the trait, counted by `impl_count`, or a new
/// registration, counted by `meta_registrations`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TraitMethodMetasState {
    pub(super) impl_count: usize,
    pub(super) meta_registrations: u64,
}

/// What resolving one of a trait impl's associated types or constants needs: the impl's own
/// context, and the item's written value.
pub(super) struct UnresolvedImplAssociatedType {
    pub(super) module_id: LocalModuleId,
    pub(super) self_type: Type,
    pub(super) trait_id: TraitId,
    pub(super) generics: ResolvedGenerics,
    pub(super) name: Ident,
    pub(super) typ: UnresolvedType,
}
