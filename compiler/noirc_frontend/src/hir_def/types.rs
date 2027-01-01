use std::{
    borrow::Cow,
    cell::Cell,
    collections::BTreeSet,
    rc::Rc,
    sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError},
};

use acvm::FieldElement;
use itertools::Itertools;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

#[cfg(test)]
use proptest_derive::Arbitrary;

use crate::{
    ast::{BinaryOpKind, IntegerBitSize, ItemVisibility, UnresolvedTypeExpression},
    elaborator::types::SELF_TYPE_NAME,
    hir::{
        comptime::Integer,
        def_map::ModuleId,
        type_check::{TypeCheckError, generics::TraitGenerics},
    },
    hir_def::types::{self},
    node_interner::{NodeInterner, TraitAssociatedTypeId, TraitId, TypeAliasId},
    recursion::TypeRecursionContext,
};
use iter_extended::vecmap;
use noirc_errors::Location;
use noirc_printable_type::PrintableType;

use crate::shared::Signedness;
use crate::{ast::Ident, node_interner::TypeId};

use super::traits::NamedType;

mod arithmetic;
pub(crate) mod recursion;
mod unification;
pub(crate) mod validity;

pub use unification::UnificationError;

/// Arbitrary recursion limit when following type variables or recurring on types some other way.
/// Types form trees but are not likely to be more deep than just a few levels in real code.
pub const TYPE_RECURSION_LIMIT: u32 = 100;

#[derive(Eq, Clone, Ord, PartialOrd)]
pub enum Type {
    /// A primitive Field type
    FieldElement,

    /// `Array(E, N)` is an array of N elements of type E. It is expected that N
    /// is either a type variable of some kind or a `Type::Constant`.
    Array(Box<Type>, Box<Type>),

    /// Vector(E) is a vector of elements of type E.
    Vector(Box<Type>),

    /// A primitive integer type with the given sign and bit count.
    /// E.g. `u32` would be `Integer(Unsigned, ThirtyTwo)`
    Integer(Signedness, IntegerBitSize),

    /// The primitive `bool` type.
    Bool,

    /// String(N) is an array of characters of length N. It is expected that N
    /// is either a type variable of some kind or a `Type::Constant`.
    String(Box<Type>),

    /// `FmtString(N, Vec<E>)` is an array of characters of length N that contains
    /// a list of fields specified inside the string by the following regular expression r"\{([\S]+)\}"
    /// and where N is either a type variable of some kind or a `Type::Constant`
    FmtString(Box<Type>, Box<Type>),

    /// The unit type `()`.
    Unit,

    /// A tuple type with the given list of fields in the order they appear in source code.
    Tuple(Vec<Type>),

    /// A user-defined struct or enum type. The `Shared<DataType>` field here refers to
    /// the shared definition for each instance of this struct or enum type. The `Vec<Type>`
    /// represents the generic arguments (if any) to this struct or enum type.
    DataType(Shared<DataType>, Vec<Type>),

    /// A user-defined alias to another type. Similar to a struct, this carries a shared
    /// reference to the definition of the alias along with any generics that may have
    /// been applied to the alias.
    Alias(Shared<TypeAlias>, Vec<Type>),

    /// `TypeVariables` are stand-in variables for some type which is not yet known.
    /// They are not to be confused with `NamedGenerics`. While the latter mostly works
    /// as with normal types (ie. for two `NamedGenerics` T and U, T != U), `TypeVariables`
    /// will be automatically rebound as necessary to satisfy any calls to unify.
    ///
    /// `TypeVariables` are often created when a generic function is instantiated. This
    /// is a process that replaces each `NamedGeneric` in a generic function with a `TypeVariable`.
    /// Doing this at each call site of a generic function is how they can be called with
    /// different argument types each time.
    TypeVariable(TypeVariable),

    /// `impl Trait` when used in a type position.
    /// These are only matched based on the `TraitId`. The trait name parameter is only
    /// used for displaying error messages using the name of the trait.
    TraitAsType(TraitId, Arc<String>, TraitGenerics),

    /// `NamedGenerics` are the 'T' or 'U' in a user-defined generic function
    /// like `fn foo<T, U>(...) {}`. Unlike `TypeVariables`, they cannot be bound over.
    NamedGeneric(NamedGeneric),

    /// A cast (to, from) that's checked at monomorphization.
    ///
    /// Simplifications on arithmetic generics are only allowed on the LHS.
    CheckedCast { from: Box<Type>, to: Box<Type> },

    /// A functions with arguments, a return type and environment.
    /// the environment should be `Unit` by default,
    /// for closures it should contain a `Tuple` type with the captured
    /// variable types.
    Function(
        Vec<Type>,
        /*return_type:*/ Box<Type>,
        /*environment:*/ Box<Type>,
        /*unconstrained*/ bool,
    ),

    /// &T
    Reference(Box<Type>, /*mutable*/ bool),

    /// A type that's generic over the given type variables.
    /// Storing both the `TypeVariableId` and `TypeVariable` isn't necessary
    /// but it makes handling them both easier. The `TypeVariableId` should
    /// never be bound over during type checking, but during monomorphization it
    /// will be and thus needs the full `TypeVariable` link.
    Forall(GenericTypeVars, Box<Type>),

    /// A type-level integer. Included to let
    /// 1. an Array's size type variable
    ///    bind to an integer without special checks to bind it to a non-type.
    /// 2. values to be used at the type level
    ///
    /// Integer literals without suffixes used in types are defaulted to `u32`.
    Constant(Integer),

    /// The type of quoted code in macros. This is always a comptime-only type
    Quoted(QuotedType),

    /// An infix expression in the form `lhs * rhs`.
    ///
    /// The `inversion` bool keeps track of whether this expression came from
    /// an expression like `4 = a / b` which was transformed to `a = 4 / b`
    /// so that if at some point a infix expression `b * (4 / b)` is created,
    /// it could be simplified back to `4`.
    InfixExpr(Box<Type>, BinaryTypeOperator, Box<Type>, bool /* inversion */),

    /// The result of some type error. Remembering type errors as their own type variant lets
    /// us avoid issuing repeat type errors for the same item. For example, a lambda with
    /// an invalid type would otherwise issue a new error each time it is called
    /// if not for this variant.
    Error,
}

#[derive(PartialEq, Eq, Clone, Ord, PartialOrd, Debug)]
pub struct NamedGeneric {
    pub type_var: TypeVariable,
    /// The name of the generic type.
    ///
    /// If this is an associated type, then it has the format `"<{object} as {trait}>::{name}"`
    /// to disambiguate from other generics in scope.
    pub name: Arc<String>,
    /// Was this named generic implicitly added?
    ///
    /// We add implicit named generics for associated types which aren't specified in trait constraints.
    pub implicit: bool,
    /// Sometimes we want to preserve the type variable of the original associated type that
    /// this one refers to, but do so without having to bind them together, which would lead
    /// to unwanted unification.
    pub original_type_var_id: Option<TypeVariableId>,
}

impl NamedGeneric {
    /// Create a [`NamedGeneric`].
    ///
    /// If an object and trait name pair is given in `as_trait`, this is assumed
    /// to be an associated type, and its name will be formatted as `"<{object} as {trait}>::{name}"`
    /// to disambiguate from other generics in scope.
    pub fn new(
        type_var: TypeVariable,
        implicit: bool,
        name: &Arc<String>,
        as_trait: Option<(&str, &str)>,
        original_type_var_id: Option<TypeVariableId>,
    ) -> Self {
        let name = match as_trait {
            // TODO(#10858): The compiler rejects `trait Foo { fn foo_bar() -> <Self as Foo>::Bar; }` (unlike Rust),
            // so in order to be able to parse back expanded code, we have to format it as `Self::Bar`.
            Some((object, _)) if object == SELF_TYPE_NAME => Arc::new(format!("{object}::{name}")),
            Some((object, trait_name)) => Arc::new(format!("<{object} as {trait_name}>::{name}")),
            None => name.clone(),
        };
        Self { type_var, name, implicit, original_type_var_id }
    }

    /// Whether this generic represents an associated-type or associated-constant projection
    /// rather than an ordinary user-written generic.
    ///
    /// Associated items are modeled as `NamedGeneric`s whose name is the projection that
    /// disambiguates them, formatted as `<{object} as {trait}>::{name}` or `Self::{name}` (see
    /// [`NamedGeneric::new`]). An ordinary generic's name is always a plain identifier, so the
    /// `::` in a projection name is a reliable marker.
    pub fn is_associated(&self) -> bool {
        self.name.contains("::")
    }

    /// Whether this is the hidden generic desugared from an `impl Trait` parameter
    /// (see `desugar_impl_trait_arg`), recognizable by its synthetic name: a user-written
    /// generic name can never contain a space.
    pub fn is_impl_trait_parameter(&self) -> bool {
        self.name.starts_with(IMPL_TRAIT_PARAMETER_NAME_PREFIX)
    }
}

/// Matches the [`Type`] variants whose nested types are all reached by [`Type::any_child`],
/// [`Type::for_each_child`], [`Type::for_each_child_mut`] and [`Type::map_children`].
///
/// The variants not listed here hold something those helpers skip:
/// - [`Type::TypeVariable`] and [`Type::NamedGeneric`]: the binding
/// - [`Type::Alias`]: the aliased type (only the generic arguments are children)
/// - [`Type::DataType`]: the fields and variants (only the generic arguments are children)
/// - [`Type::Forall`]: the bound type variables (only the body is a child)
///
/// A recursive walker over `Type` should match those variants by name and use this macro for
/// the rest instead of a `_` arm, so that the compiler asks it what to do with every skipped
/// payload, including the payload of any variant added later.
macro_rules! structural_type {
    () => {
        Type::FieldElement
            | Type::Constant(..)
            | Type::Integer(..)
            | Type::Bool
            | Type::Unit
            | Type::Error
            | Type::Quoted(_)
            | Type::Array(..)
            | Type::Vector(_)
            | Type::String(_)
            | Type::FmtString(..)
            | Type::Tuple(_)
            | Type::Function(..)
            | Type::Reference(..)
            | Type::CheckedCast { .. }
            | Type::InfixExpr(..)
            | Type::TraitAsType(..)
    };
}

/// Prefix of the synthetic name minted for the hidden generic that an `impl Trait` parameter
/// desugars to. Shared between the elaborator (which mints the name) and the HIR printer
/// (which recognizes such generics via [`NamedGeneric::is_impl_trait_parameter`]).
pub const IMPL_TRAIT_PARAMETER_NAME_PREFIX: &str = "impl ";

/// A Kind is the type of a Type. These are used since only certain kinds of types are allowed in
/// certain positions.
///
/// For example, the type of a struct field or a function parameter is expected to be
/// a type of kind * (represented here as `Normal`). Types used in positions where a number
/// is expected (such as in an array length position) are expected to be of kind `Kind::Numeric`.
#[derive(PartialEq, Eq, Clone, Hash, Debug, PartialOrd, Ord)]
pub enum Kind {
    /// Can bind to any type
    // TODO(https://github.com/noir-lang/noir/issues/6194): evaluate need for and usage of
    Any,

    /// Can bind to any type, except `Type::Constant` and `Type::InfixExpr`
    Normal,

    /// A generic integer or field type. This is a more specific kind of `TypeVariable`
    /// that can only be bound to `Type::Field`, `Type::Integer`, or other polymorphic integers.
    /// This is the type of undecorated integer literals like `46`. Typing them in this way
    /// allows them to be polymorphic over the actual integer/field type used without requiring
    /// type annotations on each integer literal.
    IntegerOrField,

    /// A generic integer type. This is a more specific kind of `TypeVariable`
    /// that can only be bound to `Type::Integer`, or other polymorphic integers.
    Integer,

    /// Can bind to a `Type::Constant` or `Type::InfixExpr` of the given kind
    Numeric(Box<Type>),
}

impl Kind {
    // Kind::Numeric constructor helper
    pub fn numeric(typ: Type) -> Kind {
        Kind::Numeric(Box::new(typ))
    }

    pub(crate) fn u32() -> Self {
        Self::numeric(Type::u32())
    }

    pub(crate) fn follow_bindings(&self) -> Self {
        match self {
            Self::Any => Self::Any,
            Self::Normal => Self::Normal,
            Self::Integer => Self::Integer,
            Self::IntegerOrField => Self::IntegerOrField,
            Self::Numeric(typ) => Self::numeric(typ.follow_bindings()),
        }
    }

    /// Returns the default type this type variable should be bound to if it is still unbound
    /// during monomorphization.
    pub(crate) fn default_type(&self) -> Option<Type> {
        match self {
            Kind::IntegerOrField => Some(Type::default_int_or_field_type()),
            Kind::Integer => Some(Type::default_int_type()),
            Kind::Numeric(typ) => {
                // Even though we have a type here, that type cannot be used as
                // the default type of a numeric generic.
                // For example, if we have `let N: u32` and we don't know
                // what `N` is, we can't assume it's `u32`.
                //
                // The one exception is `Kind::Numeric(Type::Error)`, in case of
                // error recovery when a numeric generic's annotated type failed to
                // resolve. This can avoid the panic in `check_defaultable_type_variables()`,
                // on something that is already not valid.
                if **typ == Type::Error { Some(Type::Error) } else { None }
            }
            Kind::Any | Kind::Normal => None,
        }
    }

    pub(crate) fn is_normal_or_any(&self) -> bool {
        matches!(self, Kind::Normal | Kind::Any)
    }

    fn integral_maximum_size(&self) -> Option<u128> {
        match self.follow_bindings() {
            Kind::Any | Kind::IntegerOrField | Kind::Integer | Kind::Normal => None,
            Self::Numeric(typ) => typ.integral_maximum_size(),
        }
    }

    fn integral_minimum_size(&self) -> Option<i128> {
        match self.follow_bindings() {
            Kind::Any | Kind::IntegerOrField | Kind::Integer | Kind::Normal => None,
            Self::Numeric(typ) => typ.integral_minimum_size(),
        }
    }

    /// Ensure the given integer value fits in `self.integral_maximum_size()`
    pub(crate) fn ensure_value_fits(
        &self,
        value: Integer,
        location: Location,
    ) -> Result<Integer, TypeCheckError> {
        let Kind::Numeric(typ) = self else {
            return Ok(value);
        };

        let (Some(minimum_size), Some(maximum_size)) =
            (self.integral_minimum_size(), self.integral_maximum_size())
        else {
            return Ok(value);
        };

        use IntegerBitSize::*;
        use Signedness::*;

        match (typ.as_ref(), &value) {
            // First case: exact match, integer is already of type
            (Type::FieldElement, Integer::Field(_))
            | (Type::Integer(Unsigned, Eight), Integer::U8(_))
            | (Type::Integer(Unsigned, Sixteen), Integer::U16(_))
            | (Type::Integer(Unsigned, ThirtyTwo), Integer::U32(_))
            | (Type::Integer(Unsigned, SixtyFour), Integer::U64(_))
            | (Type::Integer(Unsigned, HundredTwentyEight), Integer::U128(_))
            | (Type::Integer(Signed, Eight), Integer::I8(_))
            | (Type::Integer(Signed, Sixteen), Integer::I16(_))
            | (Type::Integer(Signed, ThirtyTwo), Integer::I32(_))
            | (Type::Integer(Signed, SixtyFour), Integer::I64(_)) => Ok(value),
            // Otherwise, to keep this working with the existing system, treat `Integer::Field` as
            // a stand-in for an inferred type integer and attempt to cast it into the correct slot
            // as long as it is within range.
            (other, Integer::Field(value)) => {
                if let Some(integer) = Integer::try_from_type(*value, other) {
                    Ok(integer)
                } else {
                    Err(TypeCheckError::OverflowingConstant {
                        value: Integer::Field(*value),
                        kind: self.clone(),
                        maximum_size,
                        minimum_size,
                        location,
                    })
                }
            }
            _ => Err(TypeCheckError::OverflowingConstant {
                value,
                kind: self.clone(),
                maximum_size,
                minimum_size,
                location,
            }),
        }
    }

    /// If this is a `Kind::Numeric`, grab the inner type.
    /// Return `Type::Error` if this is not a numeric Kind.
    pub(crate) fn into_numeric_type_or_error(self) -> Box<Type> {
        match self {
            Kind::Numeric(typ) => typ,
            _ => Box::new(Type::Error),
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Kind::Any => write!(f, "any"),
            Kind::Normal => write!(f, "normal"),
            Kind::Integer => write!(f, "int"),
            Kind::IntegerOrField => write!(f, "intOrField"),
            Kind::Numeric(typ) => write!(f, "{typ}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Copy, Clone, Hash, PartialOrd, Ord, strum_macros::EnumIter)]
pub enum QuotedType {
    Expr,
    Quoted,
    Type,
    TypedExpr,
    TypeDefinition,
    TraitConstraint,
    TraitDefinition,
    TraitImpl,
    UnresolvedType,
    FunctionDefinition,
    Module,
    CtString,
    Location,
}

/// A list of (`TypeVariableId`, Kind)'s to bind to a type. The `TypeVariable` is stored alongside
/// its `TypeVariableId` so that type checking can commit the bindings to it
/// ([`Type::apply_type_bindings`]); passes over an elaborated program apply them with
/// [`Type::substitute`] instead.
pub type TypeBindings = HashMap<TypeVariableId, (TypeVariable, Kind, Type)>;

/// Resolve all indirections in a set of type bindings by calling
/// `follow_bindings` on every kind and type in the map.
pub fn resolve_type_bindings(bindings: &mut TypeBindings) {
    for (_type_var, kind, binding) in bindings.values_mut() {
        *kind = kind.follow_bindings();
        *binding = binding.follow_bindings();
    }
}

/// Adds `var := typ` to the bindings a unification has not committed yet.
///
/// Unification keeps these bindings idempotent: no replacement mentions a type variable that the
/// bindings replace. A single [`Type::substitute`] then resolves a type all the way through them,
/// which the self-binding and occurs checks in `try_bind_to` and `try_bind_to_polymorphic_int`
/// rely on: a check against a partly resolved type can bind a variable to itself through a chain,
/// or replace a binding and lose the equality it records. So `typ` must already be substituted
/// against `bindings`, and each replacement that mentions `var` is substituted with `typ`.
fn insert_pending_binding(bindings: &mut TypeBindings, var: &TypeVariable, kind: Kind, typ: Type) {
    let id = var.id();
    assert!(
        !bindings.contains_key(&id),
        "type variable {id:?} already has a pending binding; binding it again to {typ:?} would lose an equality",
    );
    assert!(!typ.occurs(id), "pending binding of {id:?} to {typ:?} is cyclic");
    assert!(
        bindings.keys().all(|key| !typ.occurs(*key)),
        "pending binding of {id:?} to {typ:?} mentions a type variable with a pending binding",
    );

    let new_binding = TypeBindings::from_iter([(id, (var.clone(), kind, typ))]);
    for (_, _, replacement) in bindings.values_mut() {
        if replacement.occurs(id) {
            *replacement = replacement.substitute(&new_binding);
        }
    }
    bindings.extend(new_binding);
}

/// Checks, in debug builds, that no replacement in `bindings` mentions a type variable that
/// `bindings` replaces.
///
/// [`Type::substitute`] uses each replacement as it is, so it resolves a type all the way through
/// `bindings` only when they are idempotent. Code that substitutes or commits bindings built by
/// unification relies on that.
pub(crate) fn debug_assert_bindings_idempotent(bindings: &TypeBindings) {
    if cfg!(debug_assertions) {
        for (id, (_, _, replacement)) in bindings {
            for key in bindings.keys() {
                assert!(
                    !replacement.occurs(*key),
                    "type bindings are not idempotent: the replacement {replacement:?} of {id:?} mentions {key:?}, which is also replaced",
                );
            }
        }
    }
}

/// Represents a struct or enum type in the type system. Each instance of this
/// rust struct will be shared across all `Type::DataType` variants that represent
/// the same struct or enum type.
pub struct DataType {
    /// A unique id representing this type. Used to check if two types are equal.
    pub id: TypeId,

    pub name: Ident,
    pub visibility: ItemVisibility,
    pub comptime: bool,

    /// A type's body is private to force struct fields or enum variants to only be
    /// accessed through `get_field()`, `get_fields()`, `instantiate()`, or similar functions
    /// since these will handle applying generic arguments to fields as well.
    body: TypeBody,

    pub generics: ResolvedGenerics,
    pub location: Location,

    pub must_use: MustUse,
}

/// Convenience enum to avoid using `Option<Option<String>>` to indicate
/// whether `#[must_use]` is present (outer option) and the optional message (inner option).
#[derive(Clone)]
pub enum MustUse {
    NoMustUse,
    MustUse(Option<String>),
}

enum TypeBody {
    /// A struct whose fields have not yet been resolved.
    StructWithUnknownFields,
    /// An enum whose variants have not yet been resolved.
    EnumWithUnknownVariants,
    Struct(Vec<StructField>),

    Enum(Vec<EnumVariant>),
}

#[derive(Clone, Debug)]
pub struct StructField {
    pub visibility: ItemVisibility,
    pub name: Ident,
    pub typ: Type,
}

#[derive(Clone)]
pub struct EnumVariant {
    pub name: Ident,
    pub params: Vec<Type>,

    /// True if this variant was declared as a function.
    /// Required to distinguish `Foo::Bar` from `Foo::Bar()`
    /// for zero-parameter variants. Only required for printing.
    pub is_function: bool,
}

impl EnumVariant {
    pub fn new(name: Ident, params: Vec<Type>, is_function: bool) -> EnumVariant {
        Self { name, params, is_function }
    }
}

/// Corresponds to generic lists such as `<T, U>` in the source program.
/// Used mainly for resolved types which no longer need information such
/// as names or kinds
pub type GenericTypeVars = Vec<TypeVariable>;

/// Corresponds to generic lists such as `<T, U>` with additional
/// information gathered during name resolution that is necessary
/// correctly resolving types.
pub type ResolvedGenerics = Vec<ResolvedGeneric>;

/// A single generic parameter (e.g. one `T` from a `<T, U>` list) after name resolution:
/// its name, the type variable it binds, and where it was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGeneric {
    pub name: Arc<String>,
    pub type_var: TypeVariable,
    pub location: Location,
}

impl ResolvedGeneric {
    /// Create a [`Type::NamedGeneric`] from this [`ResolvedGeneric`].
    pub fn into_named_generic(self, as_trait: Option<(&str, &str)>) -> Type {
        Type::NamedGeneric(NamedGeneric::new(self.type_var, false, &self.name, as_trait, None))
    }

    pub fn kind(&self) -> Cow<'_, Kind> {
        self.type_var.kind()
    }
}

impl std::hash::Hash for DataType {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl Eq for DataType {}

impl PartialEq for DataType {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl PartialOrd for DataType {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DataType {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.id.cmp(&other.id)
    }
}

impl DataType {
    pub fn new(
        id: TypeId,
        name: Ident,
        location: Location,
        generics: ResolvedGenerics,
        visibility: ItemVisibility,
        comptime: bool,
        is_struct: bool,
    ) -> DataType {
        DataType {
            id,
            name,
            location,
            generics,
            body: if is_struct {
                TypeBody::StructWithUnknownFields
            } else {
                TypeBody::EnumWithUnknownVariants
            },
            visibility,
            comptime,
            must_use: MustUse::NoMustUse,
        }
    }

    /// To account for cyclic references between structs, a struct's
    /// fields are resolved strictly after the struct itself is initially
    /// created. Therefore, this method is used to set the fields once they
    /// become known.
    pub fn set_fields(&mut self, fields: Vec<StructField>) {
        self.body = TypeBody::Struct(fields);
    }

    pub(crate) fn init_variants(&mut self) {
        match &mut self.body {
            TypeBody::EnumWithUnknownVariants => {
                self.body = TypeBody::Enum(vec![]);
            }
            _ => panic!("Called init_variants but body was not EnumWithUnknownVariants"),
        }
    }

    pub(crate) fn push_variant(&mut self, variant: EnumVariant) {
        match &mut self.body {
            TypeBody::Enum(variants) => variants.push(variant),
            _ => panic!("Called push_variant on {self} but body wasn't an enum"),
        }
    }

    pub fn is_struct(&self) -> bool {
        matches!(&self.body, TypeBody::StructWithUnknownFields | TypeBody::Struct(_))
    }

    pub fn is_enum(&self) -> bool {
        matches!(&self.body, TypeBody::EnumWithUnknownVariants | TypeBody::Enum(_))
    }

    /// Retrieve the fields of this type with no modifications.
    /// Returns None if this is not a struct type.
    pub fn fields_raw(&self) -> Option<&[StructField]> {
        match &self.body {
            TypeBody::Struct(fields) => Some(fields),
            _ => None,
        }
    }

    /// Retrieve the variants of this type with no modifications.
    /// Panics if this is not an enum type.
    fn variants_raw(&self) -> Option<&[EnumVariant]> {
        match &self.body {
            TypeBody::Enum(variants) => Some(variants),
            _ => None,
        }
    }

    /// Return the generics on this type as a vector of types
    pub fn generic_types(&self) -> Vec<Type> {
        vecmap(&self.generics, |generic| generic.clone().into_named_generic(None))
    }

    /// Returns the field matching the given field name, as well as its visibility and field index.
    /// Always returns None if this is not a struct type.
    pub fn get_field(
        &self,
        field_name: &str,
        generic_args: &[Type],
    ) -> Option<(Type, ItemVisibility, usize)> {
        assert_eq!(self.generics.len(), generic_args.len());

        let mut fields = self.fields_raw()?.iter().enumerate();
        fields.find(|(_, field)| field.name.as_str() == field_name).map(|(i, field)| {
            let generics = self.generics.iter().zip_eq(generic_args);
            let substitutions = generics
                .map(|(old, new)| {
                    (
                        old.type_var.id(),
                        (old.type_var.clone(), old.type_var.kind().into_owned(), new.clone()),
                    )
                })
                .collect();

            (field.typ.substitute(&substitutions), field.visibility, i)
        })
    }

    /// Returns all the fields of this type, after being applied to the given generic arguments.
    /// Returns None if this is not a struct type.
    pub fn get_fields_with_visibility(
        &self,
        generic_args: &[Type],
    ) -> Option<Vec<(String, ItemVisibility, Type)>> {
        let substitutions = self.get_fields_substitutions(generic_args);

        Some(vecmap(self.fields_raw()?, |field| {
            let name = field.name.to_string();
            (name, field.visibility, field.typ.substitute(&substitutions))
        }))
    }

    /// Retrieve the fields of this type. Returns None if this is not a field type
    pub fn get_fields(&self, generic_args: &[Type]) -> Option<Vec<(String, Type, ItemVisibility)>> {
        let substitutions = self.get_fields_substitutions(generic_args);

        Some(vecmap(self.fields_raw()?, |field| {
            let name = field.name.to_string();
            (name, field.typ.substitute(&substitutions), field.visibility)
        }))
    }

    /// Retrieve the variants of this type. Returns None if this is not an enum type
    pub fn get_variants(&self, generic_args: &[Type]) -> Option<Vec<(String, Vec<Type>)>> {
        let substitutions = self.get_fields_substitutions(generic_args);

        Some(vecmap(self.variants_raw()?, |variant| {
            let name = variant.name.to_string();
            let args = vecmap(&variant.params, |param| param.substitute(&substitutions));
            (name, args)
        }))
    }

    fn get_fields_substitutions(
        &self,
        generic_args: &[Type],
    ) -> HashMap<TypeVariableId, (TypeVariable, Kind, Type)> {
        assert_eq!(
            self.generics.len(),
            generic_args.len(),
            "get_fields_substitutions: expected the number of generics to equal the number of generic_args"
        );

        self.generics
            .iter()
            .zip_eq(generic_args)
            .map(|(old, new)| {
                (
                    old.type_var.id(),
                    (old.type_var.clone(), old.type_var.kind().into_owned(), new.clone()),
                )
            })
            .collect()
    }

    /// Returns the name and raw types of each field of this type.
    /// This will not substitute any generic arguments so a generic field like `x`
    /// in `struct Foo<T> { x: T }` will return a `("x", T)` pair.
    ///
    /// This method is almost never what is wanted for type checking or monomorphization,
    /// prefer to use `get_fields` whenever possible.
    ///
    /// Returns None if this is not a struct type.
    pub fn get_fields_as_written(&self) -> Option<Vec<StructField>> {
        Some(self.fields_raw()?.to_vec())
    }

    /// Returns the name and raw parameters of each variant of this type.
    /// This will not substitute any generic arguments so a generic variant like `X`
    /// in `enum Foo<T> { X(T) }` will return a `("X", Vec<T>)` pair.
    ///
    /// Returns None if this is not an enum type.
    pub fn get_variants_as_written(&self) -> Option<Vec<EnumVariant>> {
        Some(self.variants_raw()?.to_vec())
    }

    /// Returns the name and raw parameters of the variant at the given variant index.
    /// This will not substitute any generic arguments so a generic variant like `X`
    /// in `enum Foo<T> { X(T) }` will return a `("X", Vec<T>)` pair.
    ///
    /// Returns None if this is not an enum type or the given variant index is out of bounds.
    pub fn get_variant_as_written(&self, variant_index: usize) -> Option<&EnumVariant> {
        self.variants_raw()?.get(variant_index)
    }

    /// Returns the field at the given index. Panics if no field exists at the given index or this
    /// is not a struct type.
    pub fn field_at(&self, index: usize) -> &StructField {
        &self.fields_raw().unwrap()[index]
    }

    /// Returns the enum variant at the given index. Panics if no field exists at the given index
    /// or this is not an enum type.
    pub fn variant_at(&self, index: usize) -> &EnumVariant {
        &self.variants_raw().unwrap()[index]
    }

    /// Returns each of this type's field names. Returns None if this is not a struct type.
    pub fn field_names(&self) -> Option<BTreeSet<Ident>> {
        Some(self.fields_raw()?.iter().map(|field| field.name.clone()).collect())
    }

    /// Instantiate this struct type, returning a Vec of the new generic args (in
    /// the same order as self.generics)
    pub fn instantiate(&self, interner: &mut NodeInterner) -> Vec<Type> {
        vecmap(&self.generics, |generic| {
            interner.next_type_variable_with_kind(generic.kind().into_owned())
        })
    }

    /// Returns the function type of the variant at the given index of this enum.
    /// Requires the `Shared<DataType>` handle of self to create the given function type.
    /// Panics if this is not an enum.
    ///
    /// The function type uses the variant "as written" ie. no generic substitutions.
    /// Although the returned function is technically generic, `Type::Function` is returned
    /// instead of `Type::Forall`.
    pub fn variant_function_type(&self, variant_index: usize, this: Shared<DataType>) -> Type {
        let variant = self.variant_at(variant_index);
        let args = variant.params.clone();
        assert_eq!(this.borrow().id, self.id);
        let generics = self.generic_types();
        let ret = Box::new(Type::DataType(this, generics));
        Type::Function(args, ret, Box::new(Type::Unit), false)
    }

    /// Returns the function type of the variant at the given index of this enum.
    /// Requires the `Shared<DataType>` handle of self to create the given function type.
    /// Panics if this is not an enum.
    pub fn variant_function_type_with_forall(
        &self,
        variant_index: usize,
        this: Shared<DataType>,
    ) -> Type {
        let function_type = self.variant_function_type(variant_index, this);
        let typevars = vecmap(&self.generics, |generic| generic.type_var.clone());
        Type::Forall(typevars, Box::new(function_type))
    }
}

impl std::fmt::Display for DataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

/// Wrap around an unsolved type
#[derive(Debug, Clone, Eq)]
pub struct TypeAlias {
    pub name: Ident,
    pub id: TypeAliasId,
    pub typ: Type,
    pub generics: ResolvedGenerics,
    pub visibility: ItemVisibility,
    pub comptime: bool,
    pub location: Location,
    /// Optional expression, used by type aliases to numeric generics
    pub numeric_expr: Option<UnresolvedTypeExpression>,
    pub module_id: ModuleId,
}

impl std::hash::Hash for TypeAlias {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialEq for TypeAlias {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Ord for TypeAlias {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.id.cmp(&other.id)
    }
}

impl PartialOrd for TypeAlias {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for TypeAlias {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl TypeAlias {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: TypeAliasId,
        name: Ident,
        location: Location,
        typ: Type,
        generics: ResolvedGenerics,
        visibility: ItemVisibility,
        comptime: bool,
        module_id: ModuleId,
    ) -> TypeAlias {
        TypeAlias {
            id,
            typ,
            name,
            location,
            generics,
            visibility,
            comptime,
            module_id,
            numeric_expr: None,
        }
    }

    pub fn set_type_and_generics(
        &mut self,
        new_typ: Type,
        new_generics: ResolvedGenerics,
        num_expr: Option<UnresolvedTypeExpression>,
    ) {
        assert_eq!(self.typ, Type::Error);
        self.typ = new_typ;
        self.generics = new_generics;
        self.numeric_expr = num_expr;
    }

    /// Bind the generics of the aliased [Type] to the given generic arguments.
    ///
    /// Panics if the number of arguments do not meet expectations.
    pub fn get_type(&self, generic_args: &[Type]) -> Type {
        assert_eq!(self.generics.len(), generic_args.len());

        let substitutions = self
            .generics
            .iter()
            .zip_eq(generic_args)
            .map(|(old, new)| {
                (
                    old.type_var.id(),
                    (old.type_var.clone(), old.type_var.kind().into_owned(), new.clone()),
                )
            })
            .collect();

        self.typ.substitute(&substitutions)
    }

    pub fn instantiate(&self, interner: &NodeInterner) -> Type {
        let args = vecmap(&self.generics, |_| interner.next_type_variable());
        self.get_type(&args)
    }
}

#[derive(Debug, Clone)]
pub struct TraitAssociatedType {
    pub id: TraitAssociatedTypeId,
    pub trait_id: TraitId,
    pub name: Ident,
}

/// A shared, mutable reference to some T.
///
/// Borrowing follows `RefCell`'s rules: any number of shared borrows or one mutable borrow at a
/// time. Borrows never wait: a conflicting borrow panics, so a borrow bug shows up as a panic with
/// a backtrace and a re-entrant read can never deadlock behind a queued writer. The value sits
/// behind an `RwLock` so that `Shared<T>` is `Send + Sync` whenever `T` is.
pub struct Shared<T>(Arc<RwLock<T>>);

impl<T: std::fmt::Debug> std::fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Shared").field(&*self.borrow()).finish()
    }
}

impl<T: std::hash::Hash> std::hash::Hash for Shared<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.borrow().hash(state);
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        *self.borrow() == *other.borrow()
    }
}

impl<T: Eq> Eq for Shared<T> {}

impl<T: PartialOrd> PartialOrd for Shared<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.borrow().partial_cmp(&*other.borrow())
    }
}

impl<T: Ord> Ord for Shared<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.borrow().cmp(&*other.borrow())
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<T> From<T> for Shared<T> {
    fn from(thing: T) -> Shared<T> {
        Shared::new(thing)
    }
}

impl<T> Shared<T> {
    pub fn new(thing: T) -> Shared<T> {
        Shared(Arc::new(RwLock::new(thing)))
    }

    /// Borrow the value. Panics if it is currently mutably borrowed.
    #[track_caller]
    pub fn borrow(&self) -> RwLockReadGuard<'_, T> {
        match self.0.try_read() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => panic!("Shared value already mutably borrowed"),
        }
    }

    /// Mutably borrow the value. Panics if it is currently borrowed.
    #[track_caller]
    pub fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        match self.0.try_write() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => panic!("Shared value already borrowed"),
        }
    }

    /// Takes the value, cloning it only if other handles to it remain.
    pub(crate) fn unwrap_or_clone(self) -> T
    where
        T: Clone,
    {
        match Arc::try_unwrap(self.0) {
            Ok(lock) => lock.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner()),
            Err(arc) => Shared(arc).borrow().clone(),
        }
    }
}

/// A restricted subset of binary operators useable on
/// type level integers for use in the array length positions of types.
#[cfg_attr(test, derive(Arbitrary))]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum BinaryTypeOperator {
    Addition,
    Subtraction,
    Multiplication,
    Division,
    Modulo,
}

impl BinaryTypeOperator {
    pub fn operator_to_binary_op_kind_helper(&self) -> BinaryOpKind {
        match self {
            BinaryTypeOperator::Addition => BinaryOpKind::Add,
            BinaryTypeOperator::Subtraction => BinaryOpKind::Subtract,
            BinaryTypeOperator::Multiplication => BinaryOpKind::Multiply,
            BinaryTypeOperator::Division => BinaryOpKind::Divide,
            BinaryTypeOperator::Modulo => BinaryOpKind::Modulo,
        }
    }
}

/// A `TypeVariable` is a handle on a binding shared by every clone of it: either bound to some
/// type, or unbound with a given `TypeVariableId`.
///
/// A binding is written at most once. Type checking binds a variable when it solves it, and every
/// `Type` holding a clone of the variable sees that binding from then on; nothing unbinds or
/// rebinds it afterwards.
#[derive(PartialEq, Eq, Clone, Hash, PartialOrd, Ord)]
pub struct TypeVariable(TypeVariableId, Arc<BindingCell>);

/// The binding behind a [`TypeVariable`]: `unbound` until the single write that sets `bound`.
///
/// Compares, orders and hashes by the binding it currently holds, as a `TypeVariable` does.
struct BindingCell {
    unbound: TypeBinding,
    bound: OnceLock<TypeBinding>,
}

impl BindingCell {
    fn new(unbound: TypeBinding, bound: OnceLock<TypeBinding>) -> Arc<Self> {
        Arc::new(BindingCell { unbound, bound })
    }

    fn get(&self) -> &TypeBinding {
        self.bound.get().unwrap_or(&self.unbound)
    }

    /// Bind the cell to `typ`. Panics if it is already bound.
    fn set(&self, typ: Type) {
        if self.bound.set(TypeBinding::Bound(typ)).is_err() {
            unreachable!("type variable bound twice");
        }
    }
}

impl PartialEq for BindingCell {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Eq for BindingCell {}

impl PartialOrd for BindingCell {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BindingCell {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.get().cmp(other.get())
    }
}

impl std::hash::Hash for BindingCell {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.get().hash(state);
    }
}

impl TypeVariable {
    pub fn unbound(id: TypeVariableId, type_var_kind: Kind) -> Self {
        TypeVariable(id, BindingCell::new(TypeBinding::Unbound(id, type_var_kind), OnceLock::new()))
    }

    /// A type variable that is bound to `typ` from the start.
    ///
    /// Its kind is `typ`'s kind, as for any bound type variable.
    pub fn bound(id: TypeVariableId, typ: Type) -> Self {
        assert!(!typ.occurs(id), "type variable {} occurs within {typ:?}", id.0);
        let unbound = TypeBinding::Unbound(id, typ.kind().into_owned());
        TypeVariable(id, BindingCell::new(unbound, OnceLock::from(TypeBinding::Bound(typ))))
    }

    pub fn id(&self) -> TypeVariableId {
        self.0
    }

    /// Bind this type variable to a value.
    ///
    /// Panics if this `TypeVariable` is already Bound.
    /// Also Panics if the ID of this `TypeVariable` occurs within the given
    /// binding, as that would cause an infinitely recursive type.
    ///
    /// This is type checking's binding: it commits, and it refuses to overwrite a binding that is
    /// already there, so each type variable is written at most once. A pass over an
    /// already-elaborated program does not write type variables at all; it applies its own
    /// substitution with [`Type::substitute`].
    pub(crate) fn bind(&self, typ: Type) {
        let id = match self.1.get() {
            TypeBinding::Bound(binding) => {
                unreachable!("TypeVariable::bind, cannot bind bound var {} to {}", binding, typ)
            }
            TypeBinding::Unbound(id, _) => *id,
        };

        assert!(!typ.occurs(id), "{self:?} occurs within {typ:?}");
        self.1.set(typ);
    }

    pub(crate) fn try_bind(
        &self,
        binding: Type,
        kind: &Kind,
        location: Location,
    ) -> Result<(), TypeCheckError> {
        if !binding.kind().unifies(kind) {
            return Err(TypeCheckError::TypeKindMismatch {
                expected_kind: kind.clone(),
                expr_kind: binding.kind().into_owned(),
                expr_location: location,
            });
        }

        let id = match self.1.get() {
            TypeBinding::Bound(binding) => {
                unreachable!("Expected unbound, found bound to {binding}")
            }
            TypeBinding::Unbound(id, _) => *id,
        };

        if binding.occurs(id) {
            Err(TypeCheckError::CyclicType { location, typ: binding })
        } else {
            self.1.set(binding);
            Ok(())
        }
    }

    /// The binding this `TypeVariable` currently holds, to (e.g.) manually match on.
    pub fn binding(&self) -> &TypeBinding {
        self.1.get()
    }

    /// This variable's kind: the kind it was created with while unbound, and its binding's kind
    /// once bound. Borrowed wherever the kind is stored rather than computed.
    pub fn kind(&self) -> Cow<'_, Kind> {
        match self.binding() {
            TypeBinding::Bound(binding) => binding.kind(),
            TypeBinding::Unbound(_, type_var_kind) => Cow::Borrowed(type_var_kind),
        }
    }

    /// Check that if bound, it's an integer
    /// and if unbound, that it's a `Kind::Integer`
    pub fn is_integer(&self) -> bool {
        match self.binding() {
            TypeBinding::Bound(binding) => {
                matches!(binding.follow_bindings_shallow().as_ref(), Type::Integer(..))
            }
            TypeBinding::Unbound(_, type_var_kind) => {
                matches!(type_var_kind, Kind::Integer)
            }
        }
    }

    /// Check that if bound, it's an integer or field
    /// and if unbound, that it's a `Kind::IntegerOrField`
    pub fn is_integer_or_field(&self) -> bool {
        match self.binding() {
            TypeBinding::Bound(binding) => {
                matches!(
                    binding.follow_bindings_shallow().as_ref(),
                    Type::Integer(..) | Type::FieldElement
                )
            }
            TypeBinding::Unbound(_, type_var_kind) => {
                matches!(type_var_kind, Kind::IntegerOrField)
            }
        }
    }

    /// Check that if bound, it's a signed integer
    pub fn is_signed(&self) -> bool {
        match self.binding() {
            TypeBinding::Bound(binding) => {
                matches!(
                    binding.follow_bindings_shallow().as_ref(),
                    Type::Integer(Signedness::Signed, _)
                )
            }
            TypeBinding::Unbound(..) => false,
        }
    }

    /// Check that if bound, it's an unsigned integer
    pub fn is_unsigned(&self) -> bool {
        match self.binding() {
            TypeBinding::Bound(binding) => {
                matches!(
                    binding.follow_bindings_shallow().as_ref(),
                    Type::Integer(Signedness::Unsigned, _)
                )
            }
            TypeBinding::Unbound(..) => false,
        }
    }

    /// Create a [`Type::NamedGeneric`].
    ///
    /// If an object and trait name pair is given in `as_trait`, this is assumed
    /// to be an associated type, and its name will be formatted as `"<{object} as {trait}>::{name}"`
    /// to disambiguate from other generics in scope.
    pub(crate) fn into_named_generic(
        self,
        name: &Arc<String>,
        as_trait: Option<(&str, &str)>,
    ) -> Type {
        Type::NamedGeneric(NamedGeneric::new(self, false, name, as_trait, None))
    }

    /// Create a implicit [`Type::NamedGeneric`].
    ///
    /// If an object and trait name pair is given in `as_trait`, this is assumed
    /// to be an associated type, and its name will be formatted as `"<{object} as {trait}>::{name}"`
    /// to disambiguate from other generics in scope.
    pub(crate) fn into_implicit_named_generic(
        self,
        name: &Arc<String>,
        as_trait: Option<(&str, &str)>,
        original_type_var_id: TypeVariableId,
    ) -> Type {
        Type::NamedGeneric(NamedGeneric::new(
            self,
            true,
            name,
            as_trait,
            Some(original_type_var_id),
        ))
    }
}

/// The binding a `TypeVariable` holds: either bound to some type, or unbound.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TypeBinding {
    Bound(Type),
    Unbound(TypeVariableId, Kind),
}

impl TypeBinding {
    pub fn is_unbound(&self) -> bool {
        matches!(self, TypeBinding::Unbound(_, _))
    }
}

/// A unique ID used to differentiate different type variables
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeVariableId(pub usize);

impl std::fmt::Display for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Type::FieldElement => {
                write!(f, "Field")
            }
            Type::Array(typ, len) => {
                write!(f, "[{typ}; {len}]")
            }
            Type::Vector(typ) => {
                write!(f, "[{typ}]")
            }
            Type::Integer(sign, num_bits) => match sign {
                Signedness::Signed => write!(f, "i{num_bits}"),
                Signedness::Unsigned => write!(f, "u{num_bits}"),
            },
            Type::TypeVariable(var) => match var.binding() {
                TypeBinding::Unbound(_, type_var_kind) => match type_var_kind {
                    Kind::Any | Kind::Normal => write!(f, "{}", var.binding()),
                    Kind::Integer => write!(f, "{}", Type::default_int_type()),
                    Kind::IntegerOrField => write!(f, "Field"),
                    Kind::Numeric(_typ) => write!(f, "_"),
                },
                TypeBinding::Bound(binding) => {
                    write!(f, "{binding}")
                }
            },
            Type::DataType(s, args) => {
                let args = vecmap(args, |arg| arg.to_string());
                if args.is_empty() {
                    write!(f, "{}", s.borrow())
                } else {
                    write!(f, "{}<{}>", s.borrow(), args.join(", "))
                }
            }
            Type::Alias(alias, args) => {
                let args = vecmap(args, |arg| arg.to_string());
                if args.is_empty() {
                    write!(f, "{}", alias.borrow())
                } else {
                    write!(f, "{}<{}>", alias.borrow(), args.join(", "))
                }
            }
            Type::TraitAsType(_id, name, generics) => {
                write!(f, "impl {name}{generics}")
            }
            Type::Tuple(elements) => {
                let elements = vecmap(elements, ToString::to_string);
                if elements.len() == 1 {
                    write!(f, "({},)", elements[0])
                } else {
                    write!(f, "({})", elements.join(", "))
                }
            }
            Type::Bool => write!(f, "bool"),
            Type::String(len) => write!(f, "str<{len}>"),
            Type::FmtString(len, elements) => {
                write!(f, "fmtstr<{len}, {elements}>")
            }
            Type::Unit => write!(f, "()"),
            Type::Error => write!(f, "error"),
            Type::NamedGeneric(NamedGeneric { type_var, name, .. }) => match type_var.binding() {
                TypeBinding::Bound(type_var)
                    if !type_var.follow_bindings_shallow().is_bindable() =>
                {
                    // If the generic is bound to an unbound type variable, show its name instead.
                    type_var.fmt(f)
                }
                _ if name.is_empty() => write!(f, "_"),
                _ => write!(f, "{name}"),
            },
            Type::CheckedCast { to, .. } => write!(f, "{to}"),
            Type::Constant(x) => write!(f, "{x}"),
            Type::Forall(typevars, typ) => {
                let typevars = vecmap(typevars, |var| var.id().to_string());
                write!(f, "forall {}. {}", typevars.join(" "), typ)
            }
            Type::Function(args, ret, env, unconstrained) => {
                if *unconstrained {
                    write!(f, "unconstrained ")?;
                }

                let closure_env_text = match **env {
                    Type::Unit => "".to_string(),
                    _ => format!("[{env}]"),
                };

                let args = vecmap(args.iter(), ToString::to_string);

                write!(f, "fn{closure_env_text}({}) -> {ret}", args.join(", "))
            }
            Type::Reference(element, mutable) if *mutable => {
                write!(f, "&mut {element}")
            }
            Type::Reference(element, _) => {
                write!(f, "&{element}")
            }
            Type::Quoted(quoted) => write!(f, "{quoted}"),
            Type::InfixExpr(lhs, op, rhs, _) => {
                let this = self.canonicalize_checked();

                // Prevent infinite recursion
                if this != *self { write!(f, "{this}") } else { write!(f, "({lhs} {op} {rhs})") }
            }
        }
    }
}

impl std::fmt::Display for BinaryTypeOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BinaryTypeOperator::Addition => write!(f, "+"),
            BinaryTypeOperator::Subtraction => write!(f, "-"),
            BinaryTypeOperator::Multiplication => write!(f, "*"),
            BinaryTypeOperator::Division => write!(f, "/"),
            BinaryTypeOperator::Modulo => write!(f, "%"),
        }
    }
}

impl std::fmt::Display for TypeVariableId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "_")
    }
}

impl std::fmt::Display for TypeBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeBinding::Bound(typ) => typ.fmt(f),
            TypeBinding::Unbound(id, _) => id.fmt(f),
        }
    }
}

impl std::fmt::Debug for TypeBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeBinding::Bound(typ) => typ.fmt(f),
            TypeBinding::Unbound(id, _) => id.fmt(f),
        }
    }
}

impl std::fmt::Display for QuotedType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuotedType::Expr => write!(f, "Expr"),
            QuotedType::Quoted => write!(f, "Quoted"),
            QuotedType::Type => write!(f, "Type"),
            QuotedType::TypedExpr => write!(f, "TypedExpr"),
            QuotedType::TypeDefinition => write!(f, "TypeDefinition"),
            QuotedType::TraitDefinition => write!(f, "TraitDefinition"),
            QuotedType::TraitConstraint => write!(f, "TraitConstraint"),
            QuotedType::TraitImpl => write!(f, "TraitImpl"),
            QuotedType::UnresolvedType => write!(f, "UnresolvedType"),
            QuotedType::FunctionDefinition => write!(f, "FunctionDefinition"),
            QuotedType::Module => write!(f, "Module"),
            QuotedType::CtString => write!(f, "CtString"),
            QuotedType::Location => write!(f, "Location"),
        }
    }
}

impl Type {
    pub fn default_int_or_field_type() -> Type {
        Type::FieldElement
    }

    pub fn default_int_type() -> Type {
        Self::u32()
    }

    pub fn u32() -> Type {
        Type::Integer(Signedness::Unsigned, IntegerBitSize::ThirtyTwo)
    }

    pub fn type_variable_with_kind(interner: &NodeInterner, type_var_kind: Kind) -> Type {
        let id = interner.next_type_variable_id();
        let var = TypeVariable::unbound(id, type_var_kind);
        Type::TypeVariable(var)
    }

    pub fn type_variable(id: TypeVariableId) -> Type {
        let var = TypeVariable::unbound(id, Kind::Any);
        Type::TypeVariable(var)
    }

    pub fn polymorphic_integer_or_field(interner: &NodeInterner) -> Type {
        let type_var_kind = Kind::IntegerOrField;
        Self::type_variable_with_kind(interner, type_var_kind)
    }

    pub fn polymorphic_integer(interner: &NodeInterner) -> Type {
        let type_var_kind = Kind::Integer;
        Self::type_variable_with_kind(interner, type_var_kind)
    }

    pub fn constant_field(value: FieldElement) -> Type {
        Type::Constant(Integer::Field(value))
    }

    pub fn constant_u32(value: u32) -> Type {
        Type::Constant(Integer::U32(value))
    }

    /// A bit of an awkward name for this function - this function returns
    /// true for type variables or polymorphic integers which are unbound.
    /// `NamedGenerics` will always be false as although they are bindable,
    /// they shouldn't be bound over until monomorphization.
    pub fn is_bindable(&self) -> bool {
        match self {
            Type::TypeVariable(binding) => match binding.binding() {
                TypeBinding::Bound(binding) => binding.is_bindable(),
                TypeBinding::Unbound(_, _) => true,
            },
            Type::Alias(alias, args) => alias.borrow().get_type(args).is_bindable(),
            _ => false,
        }
    }

    pub fn is_field(&self) -> bool {
        matches!(self.follow_bindings_shallow().as_ref(), Type::FieldElement)
    }

    pub fn is_bool(&self) -> bool {
        matches!(self.follow_bindings_shallow().as_ref(), Type::Bool)
    }

    pub fn is_integer(&self) -> bool {
        matches!(self.follow_bindings_shallow().as_ref(), Type::Integer(_, _))
    }

    pub fn is_signed(&self) -> bool {
        match self.follow_bindings_shallow().as_ref() {
            Type::Integer(Signedness::Signed, _) => true,
            Type::TypeVariable(var) => var.is_signed(),
            _ => false,
        }
    }

    pub fn is_unsigned(&self) -> bool {
        match self.follow_bindings_shallow().as_ref() {
            Type::Integer(Signedness::Unsigned, _) => true,
            Type::TypeVariable(var) => var.is_unsigned(),
            _ => false,
        }
    }

    /// While `Kind::is_numeric` refers to numeric _types_,
    /// this method checks for numeric _values_
    pub fn is_numeric_value(&self) -> bool {
        use Kind as K;
        use Type::*;
        match self.follow_bindings() {
            FieldElement => true,
            Integer(..) => true,
            Bool => true,
            TypeVariable(var) => match var.binding() {
                TypeBinding::Bound(typ) => typ.is_numeric_value(),
                TypeBinding::Unbound(_, type_var_kind) => {
                    matches!(type_var_kind, K::Integer | K::IntegerOrField)
                }
            },
            _ => false,
        }
    }

    pub fn is_constant(&self) -> bool {
        matches!(self.follow_bindings_shallow().as_ref(), Type::Constant(..))
    }

    pub fn is_primitive(&self) -> bool {
        match self.follow_bindings() {
            Type::FieldElement
            | Type::Array(_, _)
            | Type::Vector(_)
            | Type::Integer(..)
            | Type::Bool
            | Type::String(_)
            | Type::FmtString(_, _)
            | Type::Unit
            | Type::Function(..)
            | Type::Tuple(..)
            | Type::Quoted(..) => true,
            Type::Alias(alias_type, generics) => {
                alias_type.borrow().get_type(&generics).is_primitive()
            }
            Type::Reference(typ, _) => typ.is_primitive(),
            Type::DataType(..)
            | Type::TypeVariable(..)
            | Type::TraitAsType(..)
            | Type::NamedGeneric(..)
            | Type::CheckedCast { .. }
            | Type::Forall(..)
            | Type::Constant(..)
            | Type::InfixExpr(..)
            | Type::Error => false,
        }
    }

    pub fn is_function(&self) -> bool {
        match self.follow_bindings_shallow().as_ref() {
            Type::Function(..) => true,
            Type::Alias(alias_type, _) => alias_type.borrow().typ.is_function(),
            _ => false,
        }
    }

    pub(crate) fn is_mutable_ref(&self) -> bool {
        matches!(self.follow_bindings_shallow().as_ref(), Type::Reference(_, true))
    }

    pub(crate) fn is_ref(&self) -> bool {
        matches!(self.follow_bindings_shallow().as_ref(), Type::Reference(_, _))
    }

    /// Returns `true` if a type is allowed to appear in an assertion message.
    ///
    /// This should try filter out types which would cause a panic in `abi_gen::abi_type_from_hir_type`,
    /// but it has to be more permissive, as we don't have all information yet; some only become apparent
    /// after monomorphization.
    pub(crate) fn is_message_compatible(&self, is_monomorphized: bool) -> bool {
        match self {
            Type::FieldElement | Type::Integer(_, _) | Type::Bool | Type::String(_) => true,

            Type::Array(item, _) => item.is_message_compatible(is_monomorphized),
            Type::TypeVariable(binding) => match binding.binding() {
                TypeBinding::Bound(typ) => typ.is_message_compatible(is_monomorphized),
                TypeBinding::Unbound(_, kind) => {
                    !is_monomorphized || matches!(kind, Kind::Integer | Kind::IntegerOrField)
                }
            },
            Type::DataType(def, args) => {
                let struct_type = def.borrow();
                let fields = struct_type.get_fields(args).unwrap_or_default();
                fields.iter().all(|(_, typ, _)| typ.is_message_compatible(is_monomorphized))
            }
            Type::Alias(def, args) => {
                let alias_type = def.borrow();
                alias_type.get_type(args).is_message_compatible(is_monomorphized)
            }
            Type::CheckedCast { to, .. } => to.is_message_compatible(is_monomorphized),
            Type::Tuple(fields) => {
                fields.iter().all(|typ| typ.is_message_compatible(is_monomorphized))
            }
            Type::Error
            | Type::Unit
            | Type::Constant(..)
            | Type::InfixExpr(..)
            | Type::TraitAsType(..)
            | Type::Forall(..)
            | Type::Vector(_)
            | Type::Function(_, _, _, _)
            | Type::FmtString(_, _)
            | Type::Quoted(_)
            | Type::Reference(..) => false,

            // A generic would cause a panic in ABI generation, but if we don't allow it
            // here then we reject all functions which are generic over the message type.
            // Since we don't have a marker trait to show what can be turned into into a message,
            // we have to delay this check to monomorphization.
            Type::NamedGeneric(..) => !is_monomorphized,
        }
    }

    /// Takes a monomorphic type and generalizes it over each of the type variables in the
    /// given type bindings, ignoring what each type variable is bound to in the `TypeBindings`
    /// and their Kind's
    pub(crate) fn generalize_from_substitutions(self, type_bindings: TypeBindings) -> Type {
        let polymorphic_type_vars = vecmap(type_bindings, |(_, (type_var, _kind, _))| type_var);
        Type::Forall(polymorphic_type_vars, Box::new(self))
    }

    /// Return this type as a monomorphic type - without a [`Type::Forall`] if there is one.
    /// This is only a shallow check since Noir's type system prohibits [`Type::Forall`] anywhere
    /// inside other types.
    pub fn as_monotype(&self) -> &Type {
        match self {
            Type::Forall(_, typ) => typ.as_ref(),
            other => other,
        }
    }

    /// Return the generics and type within this [`Type::Forall`].
    ///
    /// Returns an empty list of type variables and the type itself if it's not a [`Type::Forall`].
    pub fn unwrap_forall(&self) -> (Cow<GenericTypeVars>, &Type) {
        match self {
            Type::Forall(generics, typ) => (Cow::Borrowed(generics), typ.as_ref()),
            other => (Cow::Owned(GenericTypeVars::new()), other),
        }
    }

    /// This type's kind. Borrowed when it comes from a type variable's stored kind, which is the
    /// case that would otherwise copy a numeric kind's `Box<Type>`.
    pub fn kind(&self) -> Cow<'_, Kind> {
        match self {
            Type::CheckedCast { to, .. } => to.kind(),
            Type::NamedGeneric(NamedGeneric { type_var, .. }) => type_var.kind(),
            Type::Constant(int) => Cow::Owned(Kind::Numeric(Box::new(int.get_type()))),
            Type::TypeVariable(var) => match var.binding() {
                TypeBinding::Bound(typ) => typ.kind(),
                TypeBinding::Unbound(_, type_var_kind) => Cow::Borrowed(type_var_kind),
            },
            Type::InfixExpr(lhs, _op, rhs, _) => Cow::Owned(lhs.infix_kind(rhs)),
            Type::Alias(def, generics) => {
                Cow::Owned(def.borrow().get_type(generics).kind().into_owned())
            }
            // This is a concrete FieldElement, not an IntegerOrField
            Type::FieldElement
            | Type::Integer(..)
            | Type::Array(..)
            | Type::Vector(..)
            | Type::Bool
            | Type::String(..)
            | Type::FmtString(..)
            | Type::Unit
            | Type::Tuple(..)
            | Type::DataType(..)
            | Type::TraitAsType(..)
            | Type::Function(..)
            | Type::Reference(..)
            | Type::Forall(..)
            | Type::Quoted(..) => Cow::Owned(Kind::Normal),
            Type::Error => Cow::Owned(Kind::Any),
        }
    }

    /// Determines if a type contains a self-referring alias by tracking active aliases along each
    /// expansion path while evaluating generic arguments in the lexical scope of their caller.
    pub fn has_cyclic_alias(&self) -> bool {
        #[derive(Clone, Default)]
        struct AliasCheckEnv {
            bindings: Option<Rc<AliasBinding>>,
            active_aliases: Option<Rc<ActiveIdNode<TypeAliasId>>>,
            active_data_types: Option<Rc<ActiveIdNode<TypeId>>>,
            depth: u32,
        }

        struct AliasBinding {
            id: TypeVariableId,
            thunk: Rc<AliasThunk>,
            prev: Option<Rc<AliasBinding>>,
        }

        struct AliasThunk {
            typ: Type,
            env: AliasCheckEnv,
            verified_safe: Cell<bool>,
        }

        struct ActiveIdNode<T> {
            id: T,
            prev: Option<Rc<ActiveIdNode<T>>>,
        }

        fn contains_id<T: PartialEq>(mut list: Option<&ActiveIdNode<T>>, target: T) -> bool {
            while let Some(node) = list {
                if node.id == target {
                    return true;
                }
                list = node.prev.as_deref();
            }
            false
        }

        impl AliasCheckEnv {
            fn lookup_binding(&self, target: TypeVariableId) -> Option<Rc<AliasThunk>> {
                let mut current = self.bindings.as_deref();
                while let Some(binding) = current {
                    if binding.id == target {
                        return Some(binding.thunk.clone());
                    }
                    current = binding.prev.as_deref();
                }
                None
            }

            fn bind_generics(
                &self,
                generics: &ResolvedGenerics,
                thunks: &[Rc<AliasThunk>],
            ) -> Self {
                let mut bindings = None;
                for (param, thunk) in generics.iter().zip(thunks.iter()) {
                    bindings = Some(Rc::new(AliasBinding {
                        id: param.type_var.id(),
                        thunk: thunk.clone(),
                        prev: bindings,
                    }));
                }
                Self {
                    bindings,
                    active_aliases: self.active_aliases.clone(),
                    active_data_types: self.active_data_types.clone(),
                    depth: self.depth + 1,
                }
            }

            fn with_alias(&self, id: TypeAliasId) -> Self {
                Self {
                    bindings: self.bindings.clone(),
                    active_aliases: Some(Rc::new(ActiveIdNode {
                        id,
                        prev: self.active_aliases.clone(),
                    })),
                    active_data_types: self.active_data_types.clone(),
                    depth: self.depth,
                }
            }

            fn with_data_type(&self, id: TypeId) -> Self {
                Self {
                    bindings: self.bindings.clone(),
                    active_aliases: self.active_aliases.clone(),
                    active_data_types: Some(Rc::new(ActiveIdNode {
                        id,
                        prev: self.active_data_types.clone(),
                    })),
                    depth: self.depth,
                }
            }
        }

        struct State<'a> {
            safe_zero_arg_aliases: &'a mut HashSet<TypeAliasId>,
            hit_data_type_cycle: bool,
        }

        fn make_thunks(args: &[Type], env: &AliasCheckEnv) -> Vec<Rc<AliasThunk>> {
            args.iter()
                .map(|arg| {
                    Rc::new(AliasThunk {
                        typ: arg.clone(),
                        env: env.clone(),
                        verified_safe: Cell::new(false),
                    })
                })
                .collect()
        }

        fn check_thunk(thunk: &AliasThunk, state: &mut State<'_>) -> bool {
            if thunk.verified_safe.get() {
                return false;
            }
            if check_type(&thunk.typ, &thunk.env, state) {
                return true;
            }
            thunk.verified_safe.set(true);
            false
        }

        fn check_var(var: &TypeVariable, env: &AliasCheckEnv, state: &mut State<'_>) -> bool {
            match var.binding() {
                TypeBinding::Bound(bound) => check_type(bound, env, state),
                TypeBinding::Unbound(id, _) => {
                    if let Some(thunk) = env.lookup_binding(*id) {
                        check_thunk(&thunk, state)
                    } else {
                        false
                    }
                }
            }
        }

        fn check_type(typ: &Type, env: &AliasCheckEnv, state: &mut State<'_>) -> bool {
            const MAX_ALIAS_CHECK_DEPTH: u32 = 1024;
            if env.depth >= MAX_ALIAS_CHECK_DEPTH {
                return false;
            }

            match typ {
                Type::NamedGeneric(NamedGeneric { type_var, .. })
                | Type::TypeVariable(type_var) => check_var(type_var, env, state),
                Type::Alias(def, args) => {
                    let (alias_id, def_generics, body) = {
                        let borrowed = def.borrow();
                        (borrowed.id, borrowed.generics.clone(), borrowed.typ.clone())
                    };

                    if contains_id(env.active_aliases.as_deref(), alias_id) {
                        return true;
                    }

                    let is_zero_arg = args.is_empty() && def_generics.is_empty();
                    if is_zero_arg && state.safe_zero_arg_aliases.contains(&alias_id) {
                        return false;
                    }

                    let thunks = make_thunks(args, env);
                    if thunks.iter().any(|thunk| check_thunk(thunk, state)) {
                        return true;
                    }

                    let body_env = env.with_alias(alias_id).bind_generics(&def_generics, &thunks);
                    let mut body_state = State {
                        safe_zero_arg_aliases: state.safe_zero_arg_aliases,
                        hit_data_type_cycle: false,
                    };
                    let is_cyclic = check_type(&body, &body_env, &mut body_state);
                    state.hit_data_type_cycle |= body_state.hit_data_type_cycle;
                    if !is_cyclic && is_zero_arg && !body_state.hit_data_type_cycle {
                        state.safe_zero_arg_aliases.insert(alias_id);
                    }
                    is_cyclic
                }
                Type::DataType(def, args) => {
                    let (data_id, def_generics, fields, variants) = {
                        let borrowed = def.borrow();
                        (
                            borrowed.id,
                            borrowed.generics.clone(),
                            borrowed.get_fields_as_written(),
                            borrowed.get_variants_as_written(),
                        )
                    };

                    let thunks = make_thunks(args, env);
                    if thunks.iter().any(|thunk| check_thunk(thunk, state)) {
                        return true;
                    }

                    if contains_id(env.active_data_types.as_deref(), data_id) {
                        state.hit_data_type_cycle = true;
                        return false;
                    }

                    let body_env =
                        env.with_data_type(data_id).bind_generics(&def_generics, &thunks);
                    fields
                        .unwrap_or_default()
                        .iter()
                        .any(|field| check_type(&field.typ, &body_env, state))
                        || variants.unwrap_or_default().iter().any(|variant| {
                            variant.params.iter().any(|param| check_type(param, &body_env, state))
                        })
                }
                Type::Forall(typevars, body) => {
                    typevars.iter().any(|typevar| check_var(typevar, env, state))
                        || check_type(body, env, state)
                }
                structural_type!() => {
                    let mut next_env = env.clone();
                    next_env.depth += 1;
                    typ.any_child(|child| check_type(child, &next_env, state))
                }
            }
        }

        let mut safe_zero_arg_aliases = HashSet::default();
        let mut state =
            State { safe_zero_arg_aliases: &mut safe_zero_arg_aliases, hit_data_type_cycle: false };
        check_type(self, &AliasCheckEnv::default(), &mut state)
    }

    /// Unifies self and other kinds or fails with a Kind error
    fn infix_kind(&self, other: &Self) -> Kind {
        let self_kind = self.kind();
        let other_kind = other.kind();
        if self_kind.unifies(&other_kind) {
            self_kind.into_owned()
        } else {
            Kind::numeric(Type::Error)
        }
    }

    /// Creates an `InfixExpr`.
    pub fn infix_expr(lhs: Box<Type>, op: BinaryTypeOperator, rhs: Box<Type>) -> Type {
        Self::new_infix_expr(lhs, op, rhs, false)
    }

    /// Creates an `InfixExpr` that results from the compiler trying to unify something like
    /// `4 = a * b` into `a = 4 / b` (where `4 / b` is the "inverted" expression).
    pub fn inverted_infix_expr(lhs: Box<Type>, op: BinaryTypeOperator, rhs: Box<Type>) -> Type {
        Self::new_infix_expr(lhs, op, rhs, true)
    }

    pub fn new_infix_expr(
        lhs: Box<Type>,
        op: BinaryTypeOperator,
        rhs: Box<Type>,
        inversion: bool,
    ) -> Type {
        // If this infix expression contains an error then it is eventually an error itself.
        if matches!(*lhs, Type::Error) || matches!(*rhs, Type::Error) {
            return Type::Error;
        }

        // If an InfixExpr like this is tried to be created:
        //
        // a * (b / a)
        //
        // where `b / a` resulted from the compiler creating an inverted InfixExpr from a previous
        // unification (that is, the compiler had `b = a / y` and ended up doing `y = b / a` where
        // `y` is `rhs` here) then we can simplify this to just `b` because there wasn't an actual
        // division in the original expression, so multiplying it back is just going back to the
        // original `y`
        //
        // `N op (M op' N)` cancels to `M` only for the pairs `(+, -)` and `(*, /)`, which is why
        // this matches on the operator pair instead of testing `op.approx_inverse()`: that test
        // is symmetric and would also admit the mirrored directions, where the identity is a
        // different one — `N - (M + N)` is `-M`, and `N / (M * N)` is `1 / M`.
        if let Type::InfixExpr(rhs_lhs, rhs_op, rhs_rhs, true) = &*rhs
            && matches!(
                (op, *rhs_op),
                (BinaryTypeOperator::Addition, BinaryTypeOperator::Subtraction)
                    | (BinaryTypeOperator::Multiplication, BinaryTypeOperator::Division)
            )
            && lhs == *rhs_rhs
        {
            return *rhs_lhs.clone();
        }

        // Same thing but on the other side. Here every pair `op.approx_inverse()` admits does
        // cancel: `(M - N) + N`, `(M + N) - N`, `(M / N) * N` and `(M * N) / N` are all `M`.
        if let Type::InfixExpr(lhs_lhs, lhs_op, lhs_rhs, true) = &*lhs
            && op.approx_inverse() == Some(*lhs_op)
            && rhs == *lhs_rhs
        {
            return *lhs_lhs.clone();
        }

        Self::InfixExpr(lhs, op, rhs, inversion)
    }

    /// Check whether this type is an array or vector, and contains a nested vector in its element type.
    pub(crate) fn is_nested_vector(&self) -> bool {
        self.is_nested_vector_helper(TypeRecursionContext::default())
    }

    fn is_nested_vector_helper(&self, mut type_recursion_context: TypeRecursionContext) -> bool {
        match self {
            Type::Vector(elem) => elem.as_ref().contains_vector(),
            Type::Array(elem, _) => elem.as_ref().contains_vector(),

            Type::Alias(alias, generics) => {
                if type_recursion_context.insert_alias(alias.borrow().id, generics.clone()) {
                    alias
                        .borrow()
                        .get_type(generics)
                        .is_nested_vector_helper(type_recursion_context.recur())
                } else {
                    false
                }
            }
            Type::FmtString(_size, elem) => {
                elem.as_ref().is_nested_vector_helper(type_recursion_context.recur())
            }
            Type::DataType(typ, generics) => {
                let typ = typ.borrow();
                if type_recursion_context.insert_data_type(typ.id, generics.clone()) {
                    if let Some(fields) = typ.get_fields(generics) {
                        if fields.iter().any(|(_, field, _)| {
                            field.is_nested_vector_helper(type_recursion_context.clone().recur())
                        }) {
                            return true;
                        }
                    } else if let Some(variants) = typ.get_variants(generics)
                        && variants.iter().flat_map(|(_, args)| args).any(|typ| {
                            typ.is_nested_vector_helper(type_recursion_context.clone().recur())
                        })
                    {
                        return true;
                    }
                }
                false
            }
            Type::Tuple(types) => {
                for typ in types {
                    if typ.is_nested_vector_helper(type_recursion_context.clone().recur()) {
                        return true;
                    }
                }
                false
            }
            Type::TypeVariable(type_variable)
            | Type::NamedGeneric(NamedGeneric { type_var: type_variable, .. }) => {
                match type_variable.binding() {
                    TypeBinding::Bound(binding) => {
                        binding.is_nested_vector_helper(type_recursion_context.recur())
                    }
                    TypeBinding::Unbound(_, _) => false,
                }
            }
            Type::CheckedCast { from, to } => {
                from.is_nested_vector_helper(type_recursion_context.clone().recur())
                    || to.is_nested_vector_helper(type_recursion_context.recur())
            }
            Type::Reference(element, _) => {
                element.is_nested_vector_helper(type_recursion_context.recur())
            }
            Type::Forall(_, typ) => typ.is_nested_vector_helper(type_recursion_context.recur()),

            Type::FieldElement
            | Type::Integer(..)
            | Type::Bool
            | Type::String(..)
            | Type::Unit
            | Type::TraitAsType(..)
            | Type::Function(..)
            | Type::Constant(..)
            | Type::Quoted(..)
            | Type::InfixExpr(..)
            | Type::Error => false,
        }
    }

    /// Check whether this type is itself a vector, or a struct/enum/tuple/array which contains a vector.
    pub(crate) fn contains_vector(&self) -> bool {
        self.contains_matching(|typ| matches!(typ, Type::Vector(_)))
    }

    /// Check whether this type is a vector that contains a nested array-like type in its element type:
    /// strings, arrays or other vectors.
    pub(crate) fn contains_vector_with_nested_array(&self) -> bool {
        self.contains_vector_with_nested_array_helper(false, TypeRecursionContext::default())
    }

    fn contains_vector_with_nested_array_helper(
        &self,
        in_vector: bool,
        mut type_recursion_context: TypeRecursionContext,
    ) -> bool {
        match self {
            Type::Vector(elem) => {
                in_vector
                    || elem.contains_vector_with_nested_array_helper(true, type_recursion_context)
            }
            Type::Array(elem, _) => {
                in_vector
                    || elem.as_ref().contains_vector_with_nested_array_helper(
                        in_vector,
                        type_recursion_context.recur(),
                    )
            }
            Type::Alias(alias, generics) => {
                if type_recursion_context.insert_alias(alias.borrow().id, generics.clone()) {
                    alias.borrow().get_type(generics).contains_vector_with_nested_array_helper(
                        in_vector,
                        type_recursion_context.recur(),
                    )
                } else {
                    false
                }
            }
            Type::DataType(typ, generics) => {
                let typ = typ.borrow();
                if type_recursion_context.insert_data_type(typ.id, generics.clone()) {
                    if let Some(fields) = typ.get_fields(generics) {
                        if fields.iter().any(|(_, field, _)| {
                            field.contains_vector_with_nested_array_helper(
                                in_vector,
                                type_recursion_context.clone().recur(),
                            )
                        }) {
                            return true;
                        }
                    } else if let Some(variants) = typ.get_variants(generics)
                        && variants.iter().flat_map(|(_, args)| args).any(|typ| {
                            typ.contains_vector_with_nested_array_helper(
                                in_vector,
                                type_recursion_context.clone().recur(),
                            )
                        })
                    {
                        return true;
                    }
                }
                false
            }
            Type::Tuple(types) => types.iter().any(|typ| {
                typ.contains_vector_with_nested_array_helper(
                    in_vector,
                    type_recursion_context.clone().recur(),
                )
            }),
            Type::FmtString(_size, elem) => {
                in_vector
                    || elem.contains_vector_with_nested_array_helper(
                        in_vector,
                        type_recursion_context.recur(),
                    )
            }
            Type::TypeVariable(type_variable)
            | Type::NamedGeneric(NamedGeneric { type_var: type_variable, .. }) => {
                match type_variable.binding() {
                    TypeBinding::Bound(binding) => binding
                        .contains_vector_with_nested_array_helper(
                            in_vector,
                            type_recursion_context.recur(),
                        ),
                    TypeBinding::Unbound(_, _) => false,
                }
            }
            Type::CheckedCast { from, to } => {
                from.contains_vector_with_nested_array_helper(
                    in_vector,
                    type_recursion_context.clone().recur(),
                ) || to.contains_vector_with_nested_array_helper(
                    in_vector,
                    type_recursion_context.recur(),
                )
            }
            Type::Reference(element, _) => element.contains_vector_with_nested_array_helper(
                in_vector,
                type_recursion_context.recur(),
            ),
            Type::Forall(_, typ) => typ.contains_vector_with_nested_array_helper(
                in_vector,
                type_recursion_context.recur(),
            ),
            Type::String(_) => in_vector,
            Type::FieldElement
            | Type::Integer(..)
            | Type::Bool
            | Type::Unit
            | Type::TraitAsType(..)
            | Type::Function(..)
            | Type::Constant(..)
            | Type::Quoted(..)
            | Type::InfixExpr(..)
            | Type::Error => false,
        }
    }

    pub(crate) fn contains_reference(&self) -> bool {
        self.contains_matching(|typ| matches!(typ, Type::Reference(..)))
    }

    /// Returns true if this type contains a mutable reference anywhere in its structure.
    /// Immutable references are not counted.
    pub(crate) fn contains_mutable_reference(&self) -> bool {
        self.contains_matching(|typ| matches!(typ, Type::Reference(_, true)))
    }

    pub(crate) fn contains_function(&self) -> bool {
        self.contains_matching(|typ| matches!(typ, Type::Function(..)))
    }

    /// Returns true if this type is, or contains anywhere in its structure, an enum.
    pub(crate) fn contains_enum(&self) -> bool {
        self.contains_matching(
            |typ| matches!(typ, Type::DataType(definition, _) if definition.borrow().is_enum()),
        )
    }

    pub(crate) fn contains_type_variable(&self) -> bool {
        self.contains_type_variable_helper(true)
    }

    /// True if the type contains an unbound [`Type::TypeVariable`] (an inference variable that
    /// unification may still bind). Unlike [`Self::contains_type_variable`], an unbound
    /// [`Type::NamedGeneric`] does not count: named generics are rigid until monomorphization,
    /// so a type built only from them cannot be changed by unification. A type for which this
    /// returns false is "rigid" in that sense.
    pub(crate) fn contains_unbound_type_variable(&self) -> bool {
        self.contains_type_variable_helper(false)
    }

    /// `self.substitute(type_bindings).contains_unbound_type_variable()`, without building the
    /// substituted type.
    ///
    /// A bound type variable or named generic is substituted as its binding, so the check
    /// continues into the binding. One that `type_bindings` replaces is replaced by its
    /// replacement as it is, so only the replacement is checked. A quantified type counts as
    /// containing a type variable, whatever it quantifies over.
    pub(crate) fn substituted_contains_unbound_type_variable(
        &self,
        type_bindings: &TypeBindings,
    ) -> bool {
        match self {
            Type::TypeVariable(var) | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) => {
                match var.binding() {
                    TypeBinding::Bound(binding) => {
                        binding.substituted_contains_unbound_type_variable(type_bindings)
                    }
                    TypeBinding::Unbound(id, _) => match type_bindings.get(id) {
                        Some((_, kind, replacement)) => {
                            assert!(
                                kind.unifies(&replacement.kind()),
                                "while substituting (unbound): expected kind of unbound TypeVariable ({:?}) to match the kind of its binding ({:?})",
                                kind,
                                replacement.kind()
                            );
                            replacement.contains_unbound_type_variable()
                        }
                        None => matches!(self, Type::TypeVariable(_)),
                    },
                }
            }
            Type::Forall(..) => true,
            Type::Alias(..) | Type::DataType(..) | structural_type!() => self
                .any_child(|child| child.substituted_contains_unbound_type_variable(type_bindings)),
        }
    }

    /// The unbound type variables (not named generics) in this type.
    pub(crate) fn unbound_type_variables(&self, variables: &mut Vec<TypeVariable>) {
        let mut add = |typ: &Type| typ.unbound_type_variables(variables);
        match self {
            Type::Integer(..)
            | Type::Bool
            | Type::Unit
            | Type::FieldElement
            | Type::Constant(..)
            | Type::Quoted(..)
            | Type::Error
            | Type::Forall(..) => (),
            Type::Array(typ, length) => {
                add(length);
                add(typ);
            }
            Type::Vector(typ) | Type::String(typ) | Type::Reference(typ, _) => add(typ),
            Type::FmtString(length, typ) => {
                add(length);
                add(typ);
            }
            Type::Tuple(items) | Type::DataType(_, items) | Type::Alias(_, items) => {
                items.iter().for_each(add);
            }
            Type::TypeVariable(type_var) => match type_var.binding() {
                TypeBinding::Bound(binding) => add(binding),
                TypeBinding::Unbound(..) => variables.push(type_var.clone()),
            },
            Type::NamedGeneric(NamedGeneric { type_var, .. }) => {
                if let TypeBinding::Bound(binding) = type_var.binding() {
                    add(binding);
                }
            }
            Type::TraitAsType(_, _, generics) => {
                generics.ordered.iter().for_each(&mut add);
                generics.named.iter().for_each(|named| add(&named.typ));
            }
            Type::CheckedCast { from, to } | Type::InfixExpr(from, _, to, _) => {
                add(from);
                add(to);
            }
            Type::Function(args, ret, env, _) => {
                args.iter().for_each(&mut add);
                add(ret);
                add(env);
            }
        }
    }

    fn contains_type_variable_helper(&self, unbound_named_generic_counts: bool) -> bool {
        match self {
            Type::Forall(..) => true,
            Type::TypeVariable(type_var) => match type_var.binding() {
                TypeBinding::Bound(binding) => {
                    binding.contains_type_variable_helper(unbound_named_generic_counts)
                }
                TypeBinding::Unbound(_, _) => true,
            },
            Type::NamedGeneric(NamedGeneric { type_var, .. }) => match type_var.binding() {
                TypeBinding::Bound(binding) => {
                    binding.contains_type_variable_helper(unbound_named_generic_counts)
                }
                TypeBinding::Unbound(_, _) => unbound_named_generic_counts,
            },
            // An alias or data type contains a type variable only through its generic arguments.
            Type::Alias(..) | Type::DataType(..) | structural_type!() => self.any_child(|child| {
                child.contains_type_variable_helper(unbound_named_generic_counts)
            }),
        }
    }

    /// Try to bind a `PolymorphicInt` variable to self, succeeding if self is an integer, field,
    /// other `PolymorphicInt` type, or type variable. If successful, the binding is placed in the
    /// given `TypeBindings` map rather than linked immediately.
    fn try_bind_to_polymorphic_int(
        &self,
        var: &TypeVariable,
        bindings: &mut TypeBindings,
        only_integer: bool,
    ) -> Result<(), UnificationError> {
        let target_id = match var.binding() {
            TypeBinding::Bound(_) => unreachable!(),
            TypeBinding::Unbound(id, _) => *id,
        };

        if !self.kind().unifies(&Kind::IntegerOrField) {
            return Err(UnificationError);
        }

        let this = self.substitute(bindings).follow_bindings();
        match &this {
            Type::Integer(..) => {
                insert_pending_binding(bindings, var, Kind::Integer, this);
                Ok(())
            }
            Type::FieldElement if !only_integer => {
                insert_pending_binding(bindings, var, Kind::IntegerOrField, this);
                Ok(())
            }
            Type::TypeVariable(self_var) => {
                let borrow = self_var.binding();
                match borrow {
                    TypeBinding::Bound(typ) => {
                        typ.try_bind_to_polymorphic_int(var, bindings, only_integer)
                    }
                    // Avoid infinitely recursive bindings
                    TypeBinding::Unbound(id, _) if *id == target_id => Ok(()),
                    TypeBinding::Unbound(_, Kind::IntegerOrField) => {
                        let type_var_kind = Kind::IntegerOrField;
                        if only_integer {
                            let var_clone = var.clone();
                            Kind::Integer.unify(&type_var_kind)?;
                            // Integer is more specific than IntegerOrField so we bind the type
                            // variable to Integer instead.
                            let clone = Type::TypeVariable(var_clone);
                            insert_pending_binding(bindings, self_var, type_var_kind, clone);
                        } else {
                            insert_pending_binding(
                                bindings,
                                var,
                                Kind::IntegerOrField,
                                this.clone(),
                            );
                        }
                        Ok(())
                    }
                    TypeBinding::Unbound(_, Kind::Integer) => {
                        Kind::Integer.unify(&Kind::Integer)?;
                        insert_pending_binding(bindings, var, Kind::Integer, this.clone());
                        Ok(())
                    }
                    TypeBinding::Unbound(_, type_var_kind) => {
                        let var_clone = var.clone();
                        // Bind to the most specific type variable kind
                        let clone_kind =
                            if only_integer { Kind::Integer } else { Kind::IntegerOrField };
                        clone_kind.unify(type_var_kind)?;
                        let clone = Type::TypeVariable(var_clone);
                        insert_pending_binding(bindings, self_var, clone_kind, clone);
                        Ok(())
                    }
                }
            }
            _ => Err(UnificationError),
        }
    }

    /// Try to bind the given type variable to self. Although the given type variable
    /// is expected to be of `Kind::Normal`, this binding can still fail
    /// if the given type variable occurs within `self` as that would create a recursive type.
    ///
    /// If successful, the binding is placed in the
    /// given `TypeBindings` map rather than linked immediately.
    fn try_bind_to(
        &self,
        var: &TypeVariable,
        bindings: &mut TypeBindings,
        kind: &Kind,
    ) -> Result<(), UnificationError> {
        let target_id = match var.binding() {
            TypeBinding::Bound(_) => unreachable!(),
            TypeBinding::Unbound(id, _) => *id,
        };

        if !self.kind().unifies(kind) {
            return Err(UnificationError);
        }

        let this = self.substitute(bindings).follow_bindings();
        if let Some(inner) = this.get_inner_type_variable() {
            match inner.binding() {
                TypeBinding::Bound(typ) => return typ.try_bind_to(var, bindings, &typ.kind()),
                // Don't recursively bind the same id to itself
                TypeBinding::Unbound(id, _) if *id == target_id => return Ok(()),
                TypeBinding::Unbound(..) => (),
            }
        }

        // Check if the target id occurs within `this` before binding. Otherwise this could
        // cause infinitely recursive types
        if this.occurs(target_id) {
            Err(UnificationError)
        } else {
            let kind = this.kind().into_owned();
            insert_pending_binding(bindings, var, kind, this);
            Ok(())
        }
    }

    fn get_inner_type_variable(&self) -> Option<&TypeVariable> {
        match self {
            Type::TypeVariable(var) => Some(var),
            Type::NamedGeneric(NamedGeneric { type_var, .. }) => Some(type_var),
            Type::CheckedCast { to, .. } => to.get_inner_type_variable(),
            _ => None,
        }
    }

    /// Apply the given type bindings, making them permanently visible for each
    /// clone of each type variable bound.
    ///
    /// Permanently is the operative word: this is for type checking, where solving a constraint
    /// commits the inference variables it resolved and the elaborated program is meant to carry
    /// that. A pass reading an already-elaborated program applies bindings with
    /// [`Type::substitute`] instead.
    pub fn apply_type_bindings(bindings: TypeBindings) {
        debug_assert_bindings_idempotent(&bindings);
        for (type_variable, _kind, binding) in bindings.into_values() {
            type_variable.bind(binding);
        }
    }

    /// If this type is a `Type::Constant` (used in array lengths), or is bound
    /// to a `Type::Constant`, return the constant as a u32.
    pub fn evaluate_to_u32(&self, location: Location) -> Result<u32, TypeCheckError> {
        self.evaluate_to_integer(&Kind::u32(), location).map(|int| match int {
            Integer::U32(value) => value,
            _ => panic!("ICE: size should have already been checked by evaluate_to_field_element"),
        })
    }

    // TODO(https://github.com/noir-lang/noir/issues/6260): remove
    // the unifies checks once all kinds checks are implemented?
    pub(crate) fn evaluate_to_integer(
        &self,
        target_kind: &Kind,
        location: Location,
    ) -> Result<Integer, TypeCheckError> {
        let run_simplifications = true;
        self.evaluate_to_integer_helper(target_kind, location, run_simplifications)
    }

    /// `evaluate_to_field_element` with optional generic arithmetic simplifications
    pub(crate) fn evaluate_to_integer_helper(
        &self,
        target_kind: &Kind,
        location: Location,
        run_simplifications: bool,
    ) -> Result<Integer, TypeCheckError> {
        let this = self.follow_bindings_shallow();

        match this.canonicalize_with_simplifications(run_simplifications) {
            Type::Constant(x) => {
                if target_kind.unifies(&x.numeric_kind()) {
                    target_kind.ensure_value_fits(x, location)
                } else {
                    Err(TypeCheckError::TypeKindMismatch {
                        expected_kind: x.numeric_kind(),
                        expr_kind: target_kind.clone(),
                        expr_location: location,
                    })
                }
            }
            Type::InfixExpr(lhs, op, rhs, _) => {
                let infix_kind = lhs.infix_kind(&rhs);
                if target_kind.unifies(&infix_kind) {
                    let lhs_value =
                        lhs.evaluate_to_integer_helper(&infix_kind, location, run_simplifications)?;
                    let rhs_value =
                        rhs.evaluate_to_integer_helper(&infix_kind, location, run_simplifications)?;
                    op.function(lhs_value, rhs_value, location)
                } else {
                    Err(TypeCheckError::TypeKindMismatch {
                        expected_kind: target_kind.clone(),
                        expr_kind: infix_kind,
                        expr_location: location,
                    })
                }
            }
            Type::CheckedCast { from, to } => {
                let to_value = to.evaluate_to_integer(target_kind, location)?;

                // Evaluate `from` without simplifications so that arithmetic errors in
                // intermediate steps (which simplification may have removed from `to`)
                // are still caught.
                let run_simplifications = false;
                match from.evaluate_to_integer_helper(target_kind, location, run_simplifications) {
                    // If both `to` and `from` evaluate to a constant they must match
                    Ok(from_value) if from_value == to_value => Ok(to_value),
                    Ok(from_value) => Err(TypeCheckError::TypeCanonicalizationMismatch {
                        to: *to,
                        from: *from,
                        to_value,
                        from_value,
                        location,
                    }),
                    // A definite arithmetic failure (e.g. underflow) in the unsimplified
                    // expression must be reported even though `to` evaluated successfully.
                    Err(err) if err.is_constant_arithmetic_failure() => Err(err),
                    // `from` may contain type variables that were simplified out of `to`,
                    // in which case it cannot be evaluated to a constant - that is fine.
                    Err(_) => Ok(to_value),
                }
            }
            other => Err(TypeCheckError::NonConstantEvaluated { typ: other, location }),
        }
    }

    /// Retrieves the [Type] and [`ItemVisibility`] of the given field name:
    /// * for structs, it finds a member with a matching name
    /// * for tuples, it find the item by index, treating indexes as names "0", "1", ...
    /// * otherwise returns `None`
    pub fn get_field_type_and_visibility(
        &self,
        field_name: &str,
    ) -> Option<(Type, ItemVisibility)> {
        match self.follow_bindings() {
            Type::DataType(def, args) => def
                .borrow()
                .get_field(field_name, &args)
                .map(|(typ, visibility, _)| (typ, visibility)),
            Type::Tuple(fields) => {
                let mut fields = fields.into_iter().enumerate();
                fields
                    .find(|(i, _)| i.to_string() == *field_name)
                    .map(|(_, typ)| (typ, ItemVisibility::Public))
            }
            _ => None,
        }
    }

    /// Instantiate this type with the given type bindings.
    /// If any type variables which would be instantiated are contained in the
    /// given type bindings instead, the value from the type bindings is used.
    pub fn instantiate_with_bindings(
        &self,
        mut bindings: TypeBindings,
        interner: &NodeInterner,
    ) -> (Type, TypeBindings) {
        match self {
            Type::Forall(typevars, typ) => {
                for var in typevars {
                    bindings.entry(var.id()).or_insert_with(|| {
                        (
                            var.clone(),
                            var.kind().into_owned(),
                            interner.next_type_variable_with_kind(var.kind().into_owned()),
                        )
                    });
                }
                let instantiated = typ.substitute(&bindings);
                (instantiated, bindings)
            }
            other => (other.clone(), bindings),
        }
    }

    /// Instantiate this type, replacing any type variables it is quantified
    /// over with fresh type variables. If this type is not a `Type::Forall`,
    /// it is unchanged.
    pub fn instantiate(&self, interner: &NodeInterner) -> (Type, TypeBindings) {
        match self {
            Type::Forall(typevars, typ) => {
                typ.substitute_type_vars_with_fresh_type_vars(typevars, interner)
            }
            other => (other.clone(), HashMap::default()),
        }
    }

    /// Replaces the given type variables with fresh type variables, if those happen inside `self`.
    pub fn substitute_type_vars_with_fresh_type_vars(
        &self,
        typevars: &[TypeVariable],
        interner: &NodeInterner,
    ) -> (Type, TypeBindings) {
        let replacements = typevars
            .iter()
            .map(|var| {
                let kind = var.kind().into_owned();
                let new = interner.next_type_variable_with_kind(kind.clone());
                (var.id(), (var.clone(), kind, new))
            })
            .collect();

        let instantiated = self.substitute(&replacements);
        (instantiated, replacements)
    }

    /// Instantiates a type with the given types.
    /// This differs from substitute in that only the quantified type variables
    /// are matched against the type list and are eligible for substitution - similar
    /// to normal instantiation. This function is used when the turbofish operator
    /// is used and generic substitutions are provided manually by users.
    ///
    /// Expects the given type vector to be the same length as the Forall type variables.
    /// `direct_generic_ids` lists the type variable ids of the function's user-declared
    /// generics, in the same order the turbofish provides them. Any typevar in the `Forall`
    /// quantifier whose id is not in that list is treated as an implicit generic (e.g. from
    /// `impl Trait` desugaring or an enclosing generic impl) and receives a fresh type
    /// variable of the matching kind.
    pub fn instantiate_with_bindings_and_turbofish(
        &self,
        bindings: TypeBindings,
        turbofish_types: Vec<Type>,
        interner: &NodeInterner,
        direct_generic_ids: &[TypeVariableId],
    ) -> (Type, TypeBindings) {
        match self {
            Type::Forall(typevars, typ) => {
                let direct_count =
                    typevars.iter().filter(|var| direct_generic_ids.contains(&var.id())).count();
                assert_eq!(
                    turbofish_types.len(),
                    direct_count,
                    "Turbofish operator used with incorrect generic count which was not caught by name resolution"
                );

                let mut turbofish_iter = turbofish_types.into_iter();
                let mut replacements: TypeBindings = typevars
                    .iter()
                    .map(|var| {
                        let kind = var.kind().into_owned();
                        let binding = if direct_generic_ids.contains(&var.id()) {
                            turbofish_iter.next().expect("direct_count == turbofish_types.len()")
                        } else {
                            interner.next_type_variable_with_kind(kind.clone())
                        };
                        (var.id(), (var.clone(), kind, binding))
                    })
                    .collect();

                for (binding_key, binding_value) in bindings {
                    replacements.insert(binding_key, binding_value);
                }

                let instantiated = typ.substitute(&replacements);
                (instantiated, replacements)
            }
            other => (other.clone(), HashMap::default()),
        }
    }

    /// Replaces each type variable that `type_bindings` maps with its replacement, in one pass:
    /// a replacement is used as it is.
    ///
    /// A type variable that is already bound is followed rather than looked up in
    /// `type_bindings`. Only type checking binds type variables, and it never binds a generic
    /// that is later instantiated, so a bound variable is never one `type_bindings` replaces.
    pub fn substitute(&self, type_bindings: &TypeBindings) -> Type {
        if type_bindings.is_empty() {
            return self.clone();
        }

        let substitute_binding = |type_var: &TypeVariable| match type_var.binding() {
            TypeBinding::Bound(binding) => {
                debug_assert!(
                    !type_bindings.contains_key(&type_var.id()),
                    "while substituting: type variable {:?} is bound to {binding:?} but also has a replacement in the substitution; substitute follows the binding and ignores the replacement",
                    type_var.id(),
                );
                binding.substitute(type_bindings)
            }
            TypeBinding::Unbound(id, _) => match type_bindings.get(id) {
                Some((_, kind, replacement)) => {
                    assert!(
                        kind.unifies(&replacement.kind()),
                        "while substituting (unbound): expected kind of unbound TypeVariable ({:?}) to match the kind of its binding ({:?})",
                        kind,
                        replacement.kind()
                    );
                    replacement.clone()
                }
                None => self.clone(),
            },
        };

        match self {
            Type::NamedGeneric(NamedGeneric { type_var, .. }) | Type::TypeVariable(type_var) => {
                substitute_binding(type_var)
            }
            Type::Forall(typevars, _) => {
                // Trying to substitute a variable within a nested Forall
                // is usually impossible and indicative of an error in the type checker somewhere.
                for var in typevars {
                    assert!(!type_bindings.contains_key(&var.id()));
                }
                self.map_children(|child| child.substitute(type_bindings))
            }
            // Only the generic arguments of a data type or alias are substituted, not its fields
            // or aliased type: substituting fields can lead to infinite recursion, and fields are
            // not matched when type checking.
            Type::Alias(..) | Type::DataType(..) | structural_type!() => {
                self.map_children(|child| child.substitute(type_bindings))
            }
        }
    }

    /// `self.substitute(type_bindings).follow_bindings()`, in one walk that builds no intermediate
    /// type.
    ///
    /// The walk visits `self` the way [`Self::substitute`] does and builds what
    /// [`Self::follow_bindings`] would make of each part of the substituted type:
    /// - a bound type variable stands for its binding, which `substitute` substitutes in turn, so
    ///   the walk continues into the binding with the same substitution;
    /// - a type variable that `type_bindings` replaces stands for its replacement as it is, so the
    ///   replacement is only followed, not substituted;
    /// - an alias is substituted in its generic arguments only, and following expands it, so it is
    ///   substituted and then followed (as is a quantified type, which following rejects);
    /// - every other type is rebuilt from its children.
    ///
    /// So a type variable bound to `[?g]`, where `type_bindings` replaces `?g` with `?h`, gives
    /// `[?h]` followed, even if `type_bindings` also replaces `?h`.
    ///
    /// The recursion depth is counted at the same types as in `follow_bindings`, so this panics on
    /// the same types too.
    pub fn substitute_and_follow_bindings(&self, type_bindings: &TypeBindings) -> Type {
        fn helper(this: &Type, type_bindings: &TypeBindings, depth: u32) -> Type {
            if let Type::TypeVariable(var)
            | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) = this
            {
                match var.binding() {
                    TypeBinding::Bound(binding) => {
                        debug_assert!(
                            !type_bindings.contains_key(&var.id()),
                            "while substituting: type variable {:?} is bound to {binding:?} but also has a replacement in the substitution; substitute follows the binding and ignores the replacement",
                            var.id(),
                        );
                        return helper(binding, type_bindings, depth);
                    }
                    TypeBinding::Unbound(id, _) => {
                        if let Some((_, kind, replacement)) = type_bindings.get(id) {
                            assert!(
                                kind.unifies(&replacement.kind()),
                                "while substituting (unbound): expected kind of unbound TypeVariable ({:?}) to match the kind of its binding ({:?})",
                                kind,
                                replacement.kind()
                            );
                            return follow_bindings_from_depth(replacement, depth);
                        }
                    }
                }
            }

            match this {
                Type::Alias(..) | Type::Forall(..) => {
                    follow_bindings_from_depth(&this.substitute(type_bindings), depth)
                }
                Type::TypeVariable(..) | Type::NamedGeneric(..) => {
                    follow_bindings_from_depth(this, depth)
                }
                Type::DataType(..) | structural_type!() => {
                    if depth >= TYPE_RECURSION_LIMIT {
                        panic!("Type recursion limit reached - types are too large")
                    }
                    this.map_children(|child| helper(child, type_bindings, depth + 1))
                }
            }
        }

        if type_bindings.is_empty() {
            return self.follow_bindings();
        }
        helper(self, type_bindings, 0)
    }

    /// Like [`Self::substitute`], but also substitutes inside each replacement, so a type variable
    /// mapped to another one mapped to `Field` gives `Field`.
    ///
    /// Bindings built by unification are idempotent, so for them this gives the same result as
    /// [`Self::substitute`]. It stops after one pass more than there are bindings, so it also ends
    /// on bindings that hold a cycle (`?A -> W<?A>`), with a type variable left inside.
    pub fn substitute_fully(&self, type_bindings: &TypeBindings) -> Type {
        let mut typ = self.clone();
        for _ in 0..=type_bindings.len() {
            let next = typ.substitute(type_bindings);
            if next == typ {
                break;
            }
            typ = next;
        }
        typ
    }

    /// True if the given `TypeVariableId` is free anywhere within self
    pub fn occurs(&self, target_id: TypeVariableId) -> bool {
        match self {
            Type::NamedGeneric(NamedGeneric { type_var, .. }) | Type::TypeVariable(type_var) => {
                match type_var.binding() {
                    TypeBinding::Bound(binding) => {
                        type_var.id() == target_id || binding.occurs(target_id)
                    }
                    TypeBinding::Unbound(id, _) => *id == target_id,
                }
            }
            Type::Forall(typevars, typ) => {
                !typevars.iter().any(|var| var.id() == target_id) && typ.occurs(target_id)
            }
            // The fields of a data type and the aliased type of an alias can only mention
            // type variables through the generic arguments.
            Type::Alias(..) | Type::DataType(..) | structural_type!() => {
                self.any_child(|child| child.occurs(target_id))
            }
        }
    }

    /// Follow any `TypeVariable` bindings within this type. Doing so ensures
    /// that if the bindings are rebound or unbound from under the type then the
    /// returned type will not change (because it will no longer contain the
    /// links that may be unbound).
    ///
    /// Expected to be called on an instantiated type (with no `Type::Foralls`)
    pub fn follow_bindings(&self) -> Type {
        follow_bindings_from_depth(self, 0)
    }

    /// Follow bindings if this is a type variable or generic to the first non-type-variable
    /// type. Unlike `follow_bindings`, this won't recursively follow any bindings on any
    /// fields or arguments of this type.
    ///
    /// Borrows from `self` unless it has to expand a type alias on the way, since a bound type
    /// variable's binding can be read in place.
    pub fn follow_bindings_shallow(&self) -> Cow<'_, Type> {
        /// One step of following: the type this one stands for, if it stands for another.
        fn step(typ: &Type) -> Option<Cow<'_, Type>> {
            match typ {
                Type::TypeVariable(var)
                | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) => match var.binding() {
                    TypeBinding::Bound(bound) => Some(Cow::Borrowed(bound)),
                    TypeBinding::Unbound(..) => None,
                },
                Type::Alias(alias_def, generics) => {
                    Some(Cow::Owned(alias_def.borrow().get_type(generics)))
                }
                _ => None,
            }
        }

        let mut this = Cow::Borrowed(self);
        for _ in 0..TYPE_RECURSION_LIMIT {
            let next = match &this {
                Cow::Borrowed(typ) => step(typ),
                // A type reached through an alias expansion is owned, so what it stands for has to
                // be owned too.
                Cow::Owned(typ) => step(typ).map(|next| Cow::Owned(next.into_owned())),
            };
            match next {
                Some(next) => this = next,
                None => return this,
            }
        }
        panic!("Type recursion limit reached - types are too large")
    }

    /// Replace any [`Type::NamedGeneric`] in this type with a [`Type::TypeVariable`]
    /// if it's unbound, and the type it's bound to if it's bound.
    ///
    /// Also replaces bound [`Type::TypeVariable`]s and [`Type::Alias`]es with
    /// their target types.
    ///
    /// This is used during monomorphization to bind to named generics since
    /// they are unbindable during type checking.
    pub fn replace_named_generics_with_type_variables(&mut self) {
        match self {
            Type::Alias(alias, generics) => {
                let mut typ = alias.borrow().get_type(generics);
                typ.replace_named_generics_with_type_variables();
                *self = typ;
            }
            Type::TypeVariable(var) => {
                if let TypeBinding::Bound(binding) = var.binding() {
                    *self = binding.clone();
                }
            }
            Type::NamedGeneric(NamedGeneric { type_var, .. }) => {
                if let TypeBinding::Bound(binding) = type_var.binding() {
                    let mut binding = binding.clone();
                    binding.replace_named_generics_with_type_variables();
                    *self = binding;
                } else {
                    *self = Type::TypeVariable(type_var.clone());
                }
            }
            Type::DataType(..) | Type::Forall(..) | structural_type!() => {
                self.for_each_child_mut(Type::replace_named_generics_with_type_variables);
            }
        }
    }

    /// Returns true if `f` returns true for any type directly nested in this one.
    ///
    /// The children of a type are the types written inside it: the element and length of an
    /// array, the generic arguments of a data type, alias or trait, the parameters, return type
    /// and environment of a function, and so on. Type variable bindings, alias targets and data
    /// type fields are not children; callers handle those variants themselves and match the
    /// rest with `structural_type!()`.
    pub(crate) fn any_child(&self, mut f: impl FnMut(&Type) -> bool) -> bool {
        match self {
            Type::FieldElement
            | Type::Constant(..)
            | Type::Integer(..)
            | Type::Bool
            | Type::Unit
            | Type::Error
            | Type::Quoted(_)
            | Type::TypeVariable(_)
            | Type::NamedGeneric(_) => false,
            Type::Vector(elem) | Type::String(elem) | Type::Reference(elem, _) => f(elem),
            Type::Forall(_, typ) => f(typ),
            Type::Array(elem, len) => f(len) || f(elem),
            Type::FmtString(len, captures) => f(len) || f(captures),
            Type::CheckedCast { from, to } => f(from) || f(to),
            Type::InfixExpr(lhs, _op, rhs, _) => f(lhs) || f(rhs),
            Type::Tuple(items) | Type::DataType(_, items) | Type::Alias(_, items) => {
                items.iter().any(f)
            }
            Type::TraitAsType(_, _, generics) => {
                generics.ordered.iter().any(&mut f) || generics.named.iter().any(|n| f(&n.typ))
            }
            Type::Function(args, ret, env, _unconstrained) => {
                args.iter().any(&mut f) || f(ret) || f(env)
            }
        }
    }

    /// Calls `f` on each type directly nested in this one. See [`Type::any_child`] for what
    /// counts as a child.
    pub(crate) fn for_each_child(&self, mut f: impl FnMut(&Type)) {
        self.any_child(|child| {
            f(child);
            false
        });
    }

    /// Calls `f` on each type directly nested in this one, allowing it to be modified in place.
    /// See [`Type::any_child`] for what counts as a child.
    pub(crate) fn for_each_child_mut(&mut self, mut f: impl FnMut(&mut Type)) {
        match self {
            Type::FieldElement
            | Type::Constant(..)
            | Type::Integer(..)
            | Type::Bool
            | Type::Unit
            | Type::Error
            | Type::Quoted(_)
            | Type::TypeVariable(_)
            | Type::NamedGeneric(_) => (),
            Type::Vector(elem) | Type::String(elem) | Type::Reference(elem, _) => f(elem),
            Type::Forall(_, typ) => f(typ),
            Type::Array(elem, len) => {
                f(len);
                f(elem);
            }
            Type::FmtString(len, captures) => {
                f(len);
                f(captures);
            }
            Type::CheckedCast { from, to } => {
                f(from);
                f(to);
            }
            Type::InfixExpr(lhs, _op, rhs, _) => {
                f(lhs);
                f(rhs);
            }
            Type::Tuple(items) | Type::DataType(_, items) | Type::Alias(_, items) => {
                items.iter_mut().for_each(f);
            }
            Type::TraitAsType(_, _, generics) => {
                generics.ordered.iter_mut().for_each(&mut f);
                generics.named.iter_mut().for_each(|named| f(&mut named.typ));
            }
            Type::Function(args, ret, env, _unconstrained) => {
                args.iter_mut().for_each(&mut f);
                f(ret);
                f(env);
            }
        }
    }

    /// Returns a copy of this type with `f` applied to each type directly nested in it.
    /// See [`Type::any_child`] for what counts as a child.
    pub(crate) fn map_children(&self, f: impl FnMut(&Type) -> Type) -> Type {
        let mut f = f;
        let mut map = |typ: &Type| Box::new(f(typ));
        match self {
            Type::FieldElement
            | Type::Constant(..)
            | Type::Integer(..)
            | Type::Bool
            | Type::Unit
            | Type::Error
            | Type::Quoted(_)
            | Type::TypeVariable(_)
            | Type::NamedGeneric(_) => self.clone(),
            Type::Vector(elem) => Type::Vector(map(elem)),
            Type::String(len) => Type::String(map(len)),
            Type::Reference(elem, mutable) => Type::Reference(map(elem), *mutable),
            Type::Forall(typevars, typ) => Type::Forall(typevars.clone(), map(typ)),
            Type::Array(elem, len) => {
                let len = map(len);
                Type::Array(map(elem), len)
            }
            Type::FmtString(len, captures) => {
                let len = map(len);
                Type::FmtString(len, map(captures))
            }
            Type::CheckedCast { from, to } => {
                let from = map(from);
                Type::CheckedCast { from, to: map(to) }
            }
            Type::InfixExpr(lhs, op, rhs, inversion) => {
                let lhs = map(lhs);
                Type::InfixExpr(lhs, *op, map(rhs), *inversion)
            }
            Type::Tuple(items) => Type::Tuple(vecmap(items, |item| *map(item))),
            Type::DataType(def, args) => Type::DataType(def.clone(), vecmap(args, |a| *map(a))),
            Type::Alias(def, args) => Type::Alias(def.clone(), vecmap(args, |a| *map(a))),
            Type::TraitAsType(id, name, generics) => {
                let ordered = vecmap(&generics.ordered, |arg| *map(arg));
                let named = vecmap(&generics.named, |arg| NamedType {
                    name: arg.name.clone(),
                    typ: *map(&arg.typ),
                });
                Type::TraitAsType(*id, name.clone(), TraitGenerics { ordered, named })
            }
            Type::Function(args, ret, env, unconstrained) => {
                let args = vecmap(args, |arg| *map(arg));
                let ret = map(ret);
                Type::Function(args, ret, map(env), *unconstrained)
            }
        }
    }

    /// Visit each [Type], passing them to a function `f`.
    /// If `f` returns `true`, visit their children, otherwise stop.
    pub fn visit(&self, f: &mut impl FnMut(&Type) -> bool) {
        fn go(typ: &Type, f: &mut impl FnMut(&Type) -> bool, mut limit: u32) {
            if limit == 0 {
                panic!("Type recursion limit reached - types are too large");
            }
            limit -= 1;
            if !f(typ) {
                return;
            }
            match typ {
                Type::TypeVariable(var)
                | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) => {
                    if let TypeBinding::Bound(binding) = var.binding() {
                        go(binding, f, limit);
                    }
                }
                Type::Alias(alias, _) => {
                    typ.for_each_child(|child| go(child, f, limit));
                    go(&alias.borrow().typ, f, limit);
                }
                Type::DataType(..) | Type::Forall(..) | structural_type!() => {
                    typ.for_each_child(|child| go(child, f, limit));
                }
            }
        }
        go(self, f, TYPE_RECURSION_LIMIT);
    }

    pub fn vector_element_type(&self) -> Option<&Type> {
        match self {
            Type::Vector(element) => Some(element),
            _ => None,
        }
    }

    pub(crate) fn integral_maximum_size(&self) -> Option<u128> {
        match self {
            Type::FieldElement => None,
            Type::Integer(sign, num_bits) => {
                let mut max_bit_size = num_bits.bit_size();
                if sign == &Signedness::Signed {
                    max_bit_size -= 1;
                }
                let max = if max_bit_size == 128 { u128::MAX } else { (1u128 << max_bit_size) - 1 };
                Some(max)
            }
            Type::Bool => Some(1),
            Type::TypeVariable(var) => match var.binding() {
                TypeBinding::Unbound(_, type_var_kind) => match type_var_kind {
                    Kind::Any | Kind::Normal | Kind::Integer | Kind::IntegerOrField => None,
                    Kind::Numeric(typ) => typ.integral_maximum_size(),
                },
                TypeBinding::Bound(typ) => typ.integral_maximum_size(),
            },
            Type::Alias(alias, args) => alias.borrow().get_type(args).integral_maximum_size(),
            Type::CheckedCast { to, .. } => to.integral_maximum_size(),
            Type::NamedGeneric(NamedGeneric { type_var, .. }) => match type_var.binding() {
                TypeBinding::Bound(typ) => typ.integral_maximum_size(),
                TypeBinding::Unbound(_, kind) => kind.integral_maximum_size(),
            },
            Type::Reference(typ, _) => typ.integral_maximum_size(),
            Type::InfixExpr(lhs, _op, rhs, _) => lhs.infix_kind(rhs).integral_maximum_size(),
            Type::Constant(int) => int.get_type().integral_maximum_size(),

            Type::Array(..)
            | Type::Vector(..)
            | Type::String(..)
            | Type::FmtString(..)
            | Type::Unit
            | Type::Tuple(..)
            | Type::DataType(..)
            | Type::TraitAsType(..)
            | Type::Function(..)
            | Type::Forall(..)
            | Type::Quoted(..)
            | Type::Error => None,
        }
    }

    /// Returns the minimum value of this type.
    ///
    /// This function returns a `i128` instead of a `FieldElement` to avoid confusion with negative
    /// field values being equal to large field values.
    pub(crate) fn integral_minimum_size(&self) -> Option<i128> {
        match self.follow_bindings_shallow().as_ref() {
            Type::FieldElement => None,
            Type::Integer(sign, num_bits) => {
                if *sign == Signedness::Unsigned {
                    return Some(0);
                }

                let max_bit_size = num_bits.bit_size() - 1;
                Some(-(1i128 << max_bit_size))
            }
            Type::Bool => Some(0),
            Type::TypeVariable(var) => match var.binding() {
                TypeBinding::Unbound(_, type_var_kind) => match type_var_kind {
                    Kind::Any | Kind::Normal | Kind::Integer | Kind::IntegerOrField => None,
                    Kind::Numeric(typ) => typ.integral_minimum_size(),
                },
                TypeBinding::Bound(typ) => typ.integral_minimum_size(),
            },
            _ => None,
        }
    }

    pub fn integer_bit_size(&self) -> Option<u32> {
        use {IntegerBitSize::*, Signedness::*};
        match self.follow_bindings_shallow().as_ref() {
            Type::Integer(Signed, Eight) => Some(8),
            Type::Integer(Signed, Sixteen) => Some(16),
            Type::Integer(Signed, ThirtyTwo) => Some(32),
            Type::Integer(Signed, SixtyFour) => Some(64),
            Type::Integer(Signed, HundredTwentyEight) => Some(128),
            Type::Integer(Unsigned, Eight) => Some(8),
            Type::Integer(Unsigned, Sixteen) => Some(16),
            Type::Integer(Unsigned, ThirtyTwo) => Some(32),
            Type::Integer(Unsigned, SixtyFour) => Some(64),
            Type::Integer(Unsigned, HundredTwentyEight) => Some(128),
            _ => None,
        }
    }
}

impl BinaryTypeOperator {
    /// Perform the actual rust numeric operation associated with this operator
    pub fn function(
        self,
        a: Integer,
        b: Integer,
        location: Location,
    ) -> Result<Integer, TypeCheckError> {
        let make_error =
            || TypeCheckError::OverflowingBinaryOp { op: self, lhs: a, rhs: b, location };

        match self {
            BinaryTypeOperator::Addition => (a + b).ok_or_else(make_error),
            BinaryTypeOperator::Subtraction => (a - b).ok_or_else(make_error),
            BinaryTypeOperator::Multiplication => (a * b).ok_or_else(make_error),
            BinaryTypeOperator::Division => {
                (a / b).ok_or_else(|| TypeCheckError::DivisionByZero { lhs: a, rhs: b, location })
            }
            BinaryTypeOperator::Modulo => {
                if let (Integer::Field(lhs), Integer::Field(rhs)) = (a, b) {
                    Err(TypeCheckError::ModuloOnFields { lhs, rhs, location })
                } else if b.is_zero() {
                    Err(TypeCheckError::ModuloByZero { lhs: a, rhs: b, location })
                } else {
                    (a % b).ok_or_else(make_error)
                }
            }
        }
    }

    fn is_commutative(self) -> bool {
        matches!(self, BinaryTypeOperator::Addition | BinaryTypeOperator::Multiplication)
    }

    /// Return the operator that will "undo" this operation if applied to the rhs
    fn inverse(self) -> Option<BinaryTypeOperator> {
        match self {
            BinaryTypeOperator::Addition => Some(BinaryTypeOperator::Subtraction),
            BinaryTypeOperator::Subtraction => Some(BinaryTypeOperator::Addition),
            BinaryTypeOperator::Multiplication => None,
            BinaryTypeOperator::Division => None,
            BinaryTypeOperator::Modulo => None,
        }
    }

    /// Return the operator that will "undo" this operation if applied to the rhs
    fn approx_inverse(self) -> Option<BinaryTypeOperator> {
        match self {
            BinaryTypeOperator::Addition => Some(BinaryTypeOperator::Subtraction),
            BinaryTypeOperator::Subtraction => Some(BinaryTypeOperator::Addition),
            BinaryTypeOperator::Multiplication => Some(BinaryTypeOperator::Division),
            BinaryTypeOperator::Division => Some(BinaryTypeOperator::Multiplication),
            BinaryTypeOperator::Modulo => None,
        }
    }
}

impl From<Type> for PrintableType {
    fn from(value: Type) -> Self {
        Self::from(&value)
    }
}

impl From<&Type> for PrintableType {
    fn from(value: &Type) -> Self {
        // Note; use strict_eq instead of partial_eq when comparing field types
        // in this method, you most likely want to distinguish between public and private
        match value {
            Type::FieldElement => PrintableType::Field,
            Type::Array(typ, size) => {
                let dummy_location = Location::dummy();
                let length = size
                    .evaluate_to_u32(dummy_location)
                    .expect("Cannot print variable sized arrays");
                let typ = typ.as_ref();
                PrintableType::Array { length, typ: Box::new(typ.into()) }
            }
            Type::Vector(typ) => {
                let typ = typ.as_ref();
                PrintableType::Vector { typ: Box::new(typ.into()) }
            }
            Type::Integer(sign, bit_width) => match sign {
                Signedness::Unsigned => {
                    PrintableType::UnsignedInteger { width: (*bit_width).into() }
                }
                Signedness::Signed => PrintableType::SignedInteger { width: (*bit_width).into() },
            },
            Type::TypeVariable(binding) => match binding.binding() {
                TypeBinding::Bound(typ) => typ.into(),
                TypeBinding::Unbound(_, Kind::Integer) => Type::default_int_type().into(),
                TypeBinding::Unbound(_, Kind::IntegerOrField) => {
                    Type::default_int_or_field_type().into()
                }
                TypeBinding::Unbound(_, Kind::Numeric(typ)) => (*typ.clone()).into(),
                TypeBinding::Unbound(_, Kind::Any | Kind::Normal) => unreachable!(),
            },
            Type::Bool => PrintableType::Boolean,
            Type::String(size) => {
                let dummy_location = Location::dummy();
                let size = size
                    .evaluate_to_u32(dummy_location)
                    .expect("Cannot print variable sized strings");
                PrintableType::String { length: size }
            }
            Type::FmtString(size, typ) => {
                let dummy_location = Location::dummy();
                let size = size
                    .evaluate_to_u32(dummy_location)
                    .expect("Cannot print variable sized strings");
                PrintableType::FmtString { length: size, typ: Box::new(typ.as_ref().into()) }
            }
            Type::Error => unreachable!(),
            Type::Unit => PrintableType::Unit,
            Type::Constant(_) => unreachable!(),
            Type::DataType(def, args) => {
                let data_type = def.borrow();
                let name = data_type.name.to_string();

                if let Some(fields) = data_type.get_fields(args) {
                    let fields = vecmap(fields, |(name, typ, _)| (name, typ.into()));
                    PrintableType::Struct { fields, name }
                } else if let Some(variants) = data_type.get_variants(args) {
                    let variants =
                        vecmap(variants, |(name, args)| (name, vecmap(args, Into::into)));
                    PrintableType::Enum { name, variants }
                } else {
                    unreachable!()
                }
            }
            Type::Alias(alias, args) => alias.borrow().get_type(args).into(),
            Type::TraitAsType(..) => unreachable!(),
            Type::Tuple(types) => PrintableType::Tuple { types: vecmap(types, |typ| typ.into()) },
            Type::CheckedCast { to, .. } => to.as_ref().into(),
            Type::NamedGeneric(..) => unreachable!(),
            Type::Forall(..) => unreachable!(),
            Type::Function(arguments, return_type, env, _unconstrained) => {
                // Mimicking `Monomorphizer::convert_type_helper`: functions are represented as a tuple of constrained and unconstrained version.
                let make_function = |unconstrained| PrintableType::Function {
                    arguments: arguments.iter().map(|arg| arg.into()).collect(),
                    return_type: Box::new(return_type.as_ref().into()),
                    env: Box::new(env.as_ref().into()),
                    unconstrained,
                };
                PrintableType::Tuple { types: vecmap([false, true], make_function) }
            }
            Type::Reference(typ, mutable) => {
                PrintableType::Reference { typ: Box::new(typ.as_ref().into()), mutable: *mutable }
            }
            Type::Quoted(_) => unreachable!(),
            Type::InfixExpr(..) => unreachable!(),
        }
    }
}

impl std::fmt::Debug for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Type::FieldElement => {
                write!(f, "Field")
            }
            Type::Array(typ, len) => {
                write!(f, "[{typ:?}; {len:?}]")
            }
            Type::Vector(typ) => {
                write!(f, "[{typ:?}]")
            }
            Type::Integer(sign, num_bits) => match sign {
                Signedness::Signed => write!(f, "i{num_bits}"),
                Signedness::Unsigned => write!(f, "u{num_bits}"),
            },
            Type::TypeVariable(var) => {
                let binding = var.binding();
                if let TypeBinding::Unbound(_, type_var_kind) = binding {
                    match type_var_kind {
                        Kind::Any | Kind::Normal => write!(f, "{var:?}"),
                        Kind::IntegerOrField => write!(f, "IntOrField{binding:?}"),
                        Kind::Integer => write!(f, "Int{binding:?}"),
                        Kind::Numeric(typ) => write!(f, "Numeric({binding:?}: {typ:?})"),
                    }
                } else {
                    write!(f, "{binding:?}")
                }
            }
            Type::DataType(s, args) => {
                let args = vecmap(args, |arg| format!("{arg:?}"));
                if args.is_empty() {
                    write!(f, "{}", s.borrow())
                } else {
                    write!(f, "{}<{}>", s.borrow(), args.join(", "))
                }
            }
            Type::Alias(alias, args) => {
                let args = vecmap(args, |arg| format!("{arg:?}"));
                if args.is_empty() {
                    write!(f, "{}", alias.borrow())
                } else {
                    write!(f, "{}<{}>", alias.borrow(), args.join(", "))
                }
            }
            Type::TraitAsType(_id, name, generics) => write!(f, "impl {name}{generics:?}"),
            Type::Tuple(elements) => {
                let elements = vecmap(elements, |arg| format!("{arg:?}"));
                if elements.len() == 1 {
                    write!(f, "({},)", elements[0])
                } else {
                    write!(f, "({})", elements.join(", "))
                }
            }
            Type::Bool => write!(f, "bool"),
            Type::String(len) => write!(f, "str<{len:?}>"),
            Type::FmtString(len, elements) => {
                write!(f, "fmtstr<{len:?}, {elements:?}>")
            }
            Type::Unit => write!(f, "()"),
            Type::Error => write!(f, "error"),
            Type::CheckedCast { to, .. } => write!(f, "{to:?}"),
            Type::NamedGeneric(NamedGeneric { type_var, name, original_type_var_id, .. }) => {
                match &*type_var.kind() {
                    Kind::Any | Kind::Normal | Kind::Integer | Kind::IntegerOrField => {
                        write!(f, "{name}{type_var:?}")?;
                    }
                    Kind::Numeric(typ) => {
                        write!(f, "({name} : {typ}){type_var:?}")?;
                    }
                }
                if let Some(original) = original_type_var_id {
                    write!(f, " ~> {original:?}")?;
                }
                Ok(())
            }
            Type::Constant(x) => write!(f, "{x:?}"),
            Type::Forall(typevars, typ) => {
                let typevars = vecmap(typevars, |var| format!("{var:?}"));
                write!(f, "forall {}. {:?}", typevars.join(" "), typ)
            }
            Type::Function(args, ret, env, unconstrained) => {
                if *unconstrained {
                    write!(f, "unconstrained ")?;
                }

                let closure_env_text = match **env {
                    Type::Unit => "".to_string(),
                    _ => format!(" with env {env:?}"),
                };

                let args = vecmap(args.iter(), |arg| format!("{arg:?}"));

                write!(f, "fn({}) -> {ret:?}{closure_env_text}", args.join(", "))
            }
            Type::Reference(element, false) => {
                write!(f, "&{element:?}")
            }
            Type::Reference(element, true) => {
                write!(f, "&mut {element:?}")
            }
            Type::Quoted(quoted) => write!(f, "{quoted}"),
            Type::InfixExpr(lhs, op, rhs, _) => write!(f, "({lhs:?} {op} {rhs:?})"),
        }
    }
}

impl std::fmt::Debug for TypeVariableId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}", self.0)
    }
}

impl std::fmt::Debug for TypeVariable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.id())?;

        if let TypeBinding::Bound(typ) = self.binding() {
            write!(f, " -> {typ:?}")?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for DataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl std::hash::Hash for Type {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // `Type::eq` compares a `CheckedCast` against its `to` type and ignores the wrapper, so the
        // hash has to ignore it as well: equal types must hash equally, or a `HashMap` keyed by
        // `Type` misses on keys it considers equal.
        if let Type::CheckedCast { to, .. } = self {
            return to.hash(state);
        }

        // A bound type variable compares equal to the type it is bound to, so it hashes as that
        // type too.
        if let Some(variable) = self.get_inner_type_variable() {
            match variable.binding() {
                TypeBinding::Bound(typ) => return typ.hash(state),
                TypeBinding::Unbound(_, kind) => kind.hash(state),
            }
        }

        if !matches!(self, Type::TypeVariable(..) | Type::NamedGeneric(..)) {
            std::mem::discriminant(self).hash(state);
        }

        match self {
            Type::FieldElement | Type::Bool | Type::Unit | Type::Error => (),
            Type::Array(elem, len) => {
                len.hash(state);
                elem.hash(state);
            }
            Type::Vector(elem) => elem.hash(state),
            Type::Integer(sign, bits) => {
                sign.hash(state);
                bits.hash(state);
            }
            Type::String(len) => len.hash(state),
            Type::FmtString(len, env) => {
                len.hash(state);
                env.hash(state);
            }
            Type::Tuple(elements) => elements.hash(state),
            Type::DataType(def, args) => {
                def.hash(state);
                args.hash(state);
            }
            Type::Alias(alias, args) => {
                alias.hash(state);
                args.hash(state);
            }
            Type::TypeVariable(var) | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) => {
                var.hash(state);
            }
            Type::TraitAsType(trait_id, _, args) => {
                trait_id.hash(state);
                args.hash(state);
            }
            Type::Function(args, ret, env, is_unconstrained) => {
                args.hash(state);
                ret.hash(state);
                env.hash(state);
                is_unconstrained.hash(state);
            }
            Type::Reference(elem, mutable) => {
                elem.hash(state);
                mutable.hash(state);
            }
            Type::Forall(vars, typ) => {
                vars.hash(state);
                typ.hash(state);
            }
            Type::CheckedCast { .. } => {
                unreachable!("`CheckedCast` is hashed through its `to` type above")
            }
            Type::Constant(value) => value.hash(state),
            Type::Quoted(typ) => typ.hash(state),
            Type::InfixExpr(lhs, op, rhs, _) => {
                lhs.hash(state);
                op.hash(state);
                rhs.hash(state);
            }
        }
    }
}

impl PartialEq for Type {
    fn eq(&self, other: &Self) -> bool {
        if let Some(variable) = self.get_inner_type_variable() {
            match variable.binding() {
                TypeBinding::Bound(typ) => return typ.kind() == other.kind() && typ == other,
                TypeBinding::Unbound(_, kind) => {
                    if *kind != *other.kind() {
                        return false;
                    }
                }
            }
        }

        if let Some(variable) = other.get_inner_type_variable() {
            match variable.binding() {
                TypeBinding::Bound(typ) => return self.kind() == typ.kind() && self == typ,
                TypeBinding::Unbound(_, other_kind) => {
                    if *self.kind() != *other_kind {
                        return false;
                    }
                }
            }
        }

        use Type::*;
        match (self, other) {
            (FieldElement, FieldElement) | (Bool, Bool) | (Unit, Unit) | (Error, Error) => true,
            (Array(lhs_elem, lhs_len), Array(rhs_elem, rhs_len)) => {
                lhs_len == rhs_len && lhs_elem == rhs_elem
            }
            (Vector(lhs_elem), Vector(rhs_elem)) => lhs_elem == rhs_elem,
            (Integer(lhs_sign, lhs_bits), Integer(rhs_sign, rhs_bits)) => {
                lhs_sign == rhs_sign && lhs_bits == rhs_bits
            }
            (String(lhs_len), String(rhs_len)) => lhs_len == rhs_len,
            (FmtString(lhs_len, lhs_env), FmtString(rhs_len, rhs_env)) => {
                lhs_len == rhs_len && lhs_env == rhs_env
            }
            (Tuple(lhs_types), Tuple(rhs_types)) => lhs_types == rhs_types,
            (DataType(lhs_struct, lhs_generics), DataType(rhs_struct, rhs_generics)) => {
                lhs_struct == rhs_struct && lhs_generics == rhs_generics
            }
            (Alias(lhs_alias, lhs_generics), Alias(rhs_alias, rhs_generics)) => {
                lhs_alias == rhs_alias && lhs_generics == rhs_generics
            }
            (TraitAsType(lhs_trait, _, lhs_generics), TraitAsType(rhs_trait, _, rhs_generics)) => {
                lhs_trait == rhs_trait && lhs_generics == rhs_generics
            }
            (
                Function(lhs_args, lhs_ret, lhs_env, lhs_unconstrained),
                Function(rhs_args, rhs_ret, rhs_env, rhs_unconstrained),
            ) => {
                let args_and_ret_eq = lhs_args == rhs_args && lhs_ret == rhs_ret;
                args_and_ret_eq && lhs_env == rhs_env && lhs_unconstrained == rhs_unconstrained
            }
            (Reference(lhs_elem, lhs_mut), Reference(rhs_elem, rhs_mut)) => {
                lhs_elem == rhs_elem && lhs_mut == rhs_mut
            }
            (Forall(lhs_vars, lhs_type), Forall(rhs_vars, rhs_type)) => {
                lhs_vars == rhs_vars && lhs_type == rhs_type
            }
            (CheckedCast { to, .. }, other) | (other, CheckedCast { to, .. }) => **to == *other,
            (Constant(lhs), Constant(rhs)) => lhs == rhs,
            (Quoted(lhs), Quoted(rhs)) => lhs == rhs,
            (InfixExpr(l_lhs, l_op, l_rhs, _), InfixExpr(r_lhs, r_op, r_rhs, _)) => {
                l_lhs == r_lhs && l_op == r_op && l_rhs == r_rhs
            }
            // Special case: we consider unbound named generics and type variables to be equal to each
            // other if their type variable ids match. This is important for some corner cases in
            // monomorphization where we call `replace_named_generics_with_type_variables` but
            // still want them to be equal for canonicalization checks in arithmetic generics.
            // Without this we'd fail the `serialize` test.
            (
                NamedGeneric(types::NamedGeneric { type_var: lhs_var, .. }) | TypeVariable(lhs_var),
                NamedGeneric(types::NamedGeneric { type_var: rhs_var, .. }) | TypeVariable(rhs_var),
            ) => lhs_var.id() == rhs_var.id(),
            _ => false,
        }
    }
}

/// [`Type::follow_bindings`] of `typ`, found `depth` types deep into the type being followed.
fn follow_bindings_from_depth(typ: &Type, mut depth: u32) -> Type {
    if depth >= TYPE_RECURSION_LIMIT {
        panic!("Type recursion limit reached - types are too large")
    }
    depth += 1;
    let recur = |typ: &Type| follow_bindings_from_depth(typ, depth);

    match typ {
        // We don't need to map the alias' generics since `recur` follows
        // every binding in the type it expands to.
        Type::Alias(def, args) => recur(&def.borrow().get_type(args)),
        Type::TypeVariable(var) | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) => {
            if let TypeBinding::Bound(binding) = var.binding() {
                return recur(binding);
            }
            typ.clone()
        }
        // Expect that this function should only be called on instantiated types
        Type::Forall(..) => unreachable!(),
        Type::DataType(..) | structural_type!() => typ.map_children(recur),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A substitution that maps a type variable which is already bound would be silently ignored
    /// for that variable, so debug builds reject it.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "also has a replacement in the substitution")]
    fn substituting_a_bound_type_variable_panics() {
        let type_var = TypeVariable::unbound(TypeVariableId(0), Kind::Normal);
        type_var.bind(Type::FieldElement);

        let mut bindings = TypeBindings::default();
        bindings.insert(type_var.id(), (type_var.clone(), Kind::Normal, Type::Bool));

        Type::TypeVariable(type_var).substitute(&bindings);
    }

    /// Unifying `(n, bool)` with `(3, Field)` fails, so it must leave no binding behind. Binding
    /// the numeric generic `n` to `3` unifies their kinds, and with `n`'s kind over an unbound
    /// type variable that would bind it. Kinds are unified in the middle of the outer unification,
    /// whose bindings are dropped when it fails, so kind unification must not commit anything.
    /// A numeric kind's type is `Field` or an integer type, so a numeric kind that would need a
    /// binding is rejected.
    #[test]
    #[should_panic(expected = "unifying numeric kinds needs no type bindings")]
    fn failed_unification_leaves_no_numeric_kind_binding() {
        let kind_type = TypeVariable::unbound(TypeVariableId(0), Kind::Normal);
        let kind = Kind::numeric(Type::TypeVariable(kind_type));
        let n = Type::TypeVariable(TypeVariable::unbound(TypeVariableId(1), kind));

        let lhs = Type::Tuple(vec![n, Type::Bool]);
        let rhs = Type::Tuple(vec![Type::constant_u32(3), Type::FieldElement]);
        let _ = lhs.unify(&rhs);
    }

    /// `Type::eq` unwraps a `CheckedCast` and compares its `to` type, so any type that is equal to
    /// a `CheckedCast` must also hash the same as it. Monomorphization keys its function cache on
    /// `Type`, so a mismatch here silently duplicates instantiations.
    #[test]
    fn checked_cast_hashes_as_its_target_type() {
        fn hash_of(typ: &Type) -> u64 {
            use std::hash::{DefaultHasher, Hash, Hasher};

            let mut hasher = DefaultHasher::new();
            typ.hash(&mut hasher);
            hasher.finish()
        }

        fn checked_cast(typ: Type) -> Type {
            Type::CheckedCast { from: Box::new(typ.clone()), to: Box::new(typ) }
        }

        let type_variable =
            Type::TypeVariable(TypeVariable::unbound(TypeVariableId(0), Kind::u32()));

        for typ in [Type::FieldElement, Type::constant_u32(3), type_variable] {
            let cast = checked_cast(typ.clone());
            assert_eq!(typ, cast);
            assert_eq!(hash_of(&typ), hash_of(&cast), "{typ:?} and {cast:?} hash differently");

            // A `CheckedCast` produced by an arithmetic-generic solve can wrap another one.
            let nested = checked_cast(cast);
            assert_eq!(typ, nested);
            assert_eq!(hash_of(&typ), hash_of(&nested), "{typ:?} and {nested:?} hash differently");
        }
    }

    /// `follow_bindings_shallow` stops only at a type that stands for no other type: never at a
    /// bound type variable or named generic, and never at an alias. `bind_function_type` relies on
    /// this: it treats a type variable it gets back as unbound and binds it.
    #[test]
    fn follow_bindings_shallow_stops_only_at_a_type_standing_for_no_other() {
        fn alias_of(typ: Type) -> Type {
            let mut modules = noirc_arena::Arena::default();
            let module_id = ModuleId {
                krate: crate::graph::CrateId::Root(0),
                local_id: crate::hir::def_map::LocalModuleId::new(modules.insert(())),
            };
            let name = Ident::new("Alias".to_string(), Location::dummy());
            let alias = TypeAlias::new(
                TypeAliasId(0),
                name,
                Location::dummy(),
                typ,
                Vec::new(),
                ItemVisibility::Public,
                false,
                module_id,
            );
            Type::Alias(Shared::new(alias), Vec::new())
        }

        fn stops_at_a_type_standing_for_no_other(typ: &Type) -> bool {
            match typ {
                Type::TypeVariable(var)
                | Type::NamedGeneric(NamedGeneric { type_var: var, .. }) => {
                    var.binding().is_unbound()
                }
                Type::Alias(..) => false,
                _ => true,
            }
        }

        let unbound = TypeVariable::unbound(TypeVariableId(0), Kind::Normal);
        let named = |var: TypeVariable| {
            Type::NamedGeneric(NamedGeneric::new(
                var,
                false,
                &Arc::new("T".to_string()),
                None,
                None,
            ))
        };
        let bound = |id, typ| Type::TypeVariable(TypeVariable::bound(TypeVariableId(id), typ));

        let chains = [
            Type::TypeVariable(unbound.clone()),
            bound(1, Type::FieldElement),
            bound(2, bound(3, Type::TypeVariable(unbound.clone()))),
            named(TypeVariable::bound(TypeVariableId(4), Type::Bool)),
            alias_of(bound(5, Type::FieldElement)),
            bound(6, alias_of(named(TypeVariable::bound(TypeVariableId(7), Type::Unit)))),
            bound(8, alias_of(Type::TypeVariable(unbound))),
        ];
        for typ in chains {
            let followed = typ.follow_bindings_shallow();
            assert!(
                stops_at_a_type_standing_for_no_other(&followed),
                "follow_bindings_shallow stopped at {followed:?} for {typ:?}"
            );
        }
    }

    /// A bound type variable is equal to the type it is bound to, so it must hash the same as that
    /// type, for the same reason as `checked_cast_hashes_as_its_target_type`.
    #[test]
    fn bound_type_variable_hashes_as_its_binding() {
        fn hash_of(typ: &Type) -> u64 {
            use std::hash::{DefaultHasher, Hash, Hasher};

            let mut hasher = DefaultHasher::new();
            typ.hash(&mut hasher);
            hasher.finish()
        }

        let unbound = Type::TypeVariable(TypeVariable::unbound(TypeVariableId(0), Kind::Normal));
        for typ in [Type::FieldElement, Type::constant_u32(3), Type::Vector(Box::new(unbound))] {
            let bound = Type::TypeVariable(TypeVariable::bound(TypeVariableId(1), typ.clone()));
            assert_eq!(typ, bound);
            assert_eq!(hash_of(&typ), hash_of(&bound), "{typ:?} and {bound:?} hash differently");
        }
    }

    /// Creates a tuple type nested to the specified depth.
    /// For example, depth 3 creates: (((Field,),),)
    /// `any_child`, `for_each_child_mut` and `map_children` each spell out the children of every
    /// variant, so they must agree on which types those are and in which order.
    #[test]
    fn child_helpers_agree_on_children() {
        let var = Type::TypeVariable(TypeVariable::unbound(TypeVariableId(0), Kind::Normal));
        let numbered = Type::constant_u32;
        let types = [
            Type::FieldElement,
            var,
            Type::Array(Box::new(numbered(0)), Box::new(numbered(1))),
            Type::Vector(Box::new(numbered(0))),
            Type::String(Box::new(numbered(0))),
            Type::FmtString(Box::new(numbered(0)), Box::new(numbered(1))),
            Type::Tuple(vec![numbered(0), numbered(1), numbered(2)]),
            Type::Function(
                vec![numbered(0), numbered(1)],
                Box::new(numbered(2)),
                Box::new(numbered(3)),
                false,
            ),
            Type::Reference(Box::new(numbered(0)), true),
            Type::CheckedCast { from: Box::new(numbered(0)), to: Box::new(numbered(1)) },
            Type::InfixExpr(
                Box::new(numbered(0)),
                BinaryTypeOperator::Addition,
                Box::new(numbered(1)),
                false,
            ),
            Type::Forall(GenericTypeVars::default(), Box::new(numbered(0))),
        ];

        for typ in types {
            let mut children = Vec::new();
            typ.for_each_child(|child| children.push(child.clone()));

            let mut mut_children = Vec::new();
            typ.clone().for_each_child_mut(|child| mut_children.push(child.clone()));
            assert_eq!(children, mut_children, "for_each_child_mut disagrees on {typ:?}");

            let mut mapped_children = Vec::new();
            let mapped = typ.map_children(|child| {
                mapped_children.push(child.clone());
                child.clone()
            });
            assert_eq!(children, mapped_children, "map_children disagrees on {typ:?}");
            assert_eq!(mapped, typ, "map_children with the identity changed {typ:?}");

            assert_eq!(typ.any_child(|_| true), !children.is_empty());
        }
    }

    fn create_nested_tuple(depth: usize) -> Type {
        let mut typ = Type::FieldElement;
        for _ in 0..depth {
            typ = Type::Tuple(vec![typ]);
        }
        typ
    }

    #[test]
    fn follow_bindings_on_shallow_tuple() {
        // Depth 99 is within the limit
        let typ = create_nested_tuple((TYPE_RECURSION_LIMIT - 1) as usize);
        let result = typ.follow_bindings();
        assert!(matches!(result, Type::Tuple(_)));
    }

    #[test]
    #[should_panic(expected = "Type recursion limit reached - types are too large")]
    fn follow_bindings_on_deeply_nested_tuple() {
        // Depth 100 hits the limit
        let typ = create_nested_tuple(TYPE_RECURSION_LIMIT as usize);
        let _ = typ.follow_bindings();
    }

    /// Creates an array type nested to the specified depth.
    /// For example, depth 3 creates: [[[Field; 1]; 1]; 1]
    fn create_nested_array(depth: usize) -> Type {
        let mut typ = Type::FieldElement;
        for _ in 0..depth {
            typ = Type::Array(Box::new(typ), Box::new(Type::constant_u32(1)));
        }
        typ
    }

    #[test]
    fn numeric_kind_with_error_inner_type_is_defaultable_to_error() {
        // Recovery path: a numeric generic whose annotated type failed to resolve
        // (so its kind wraps Type::Error) can still be defaulted, to Type::Error.
        // This keeps `check_defaultable_type_variables` from panicking on tracked
        // variables that were created during error recovery.
        let kind = Kind::Numeric(Box::new(Type::Error));
        assert_eq!(kind.default_type(), Some(Type::Error));
    }

    #[test]
    fn numeric_kind_with_concrete_inner_type_has_no_default() {
        // Outside of error recovery, `Kind::Numeric(T)` deliberately has no default:
        // we should not silently bind an unsolved numeric generic to its declared type.
        let kind = Kind::Numeric(Box::new(Type::default_int_type()));
        assert_eq!(kind.default_type(), None);
    }

    #[test]
    fn follow_bindings_on_shallow_array() {
        // Depth 99 is within the limit (siblings share depth)
        let typ = create_nested_array((TYPE_RECURSION_LIMIT - 1) as usize);
        let result = typ.follow_bindings();
        assert!(matches!(result, Type::Array(_, _)));
    }

    #[test]
    #[should_panic(expected = "Type recursion limit reached - types are too large")]
    fn follow_bindings_on_deeply_nested_array() {
        // Depth 100 hits the limit
        let typ = create_nested_array(TYPE_RECURSION_LIMIT as usize);
        let _ = typ.follow_bindings();
    }

    #[test]
    fn implicit_named_generics_with_the_same_name_are_distinct() {
        // The name of an implicit named generic is a diagnostic label: `where T: a::Tr, T: b::Tr`
        // gives both of the associated constants it desugars the name `<T as Tr>::N`. They are
        // separate unknowns, and equality (and so hashing) must go by type variable instead,
        // or the arithmetic simplifier cancels one against the other.
        let name = Arc::new("N".to_owned());
        let as_trait = Some(("T", "Tr"));
        let associated_constant = TypeVariableId(0);

        let make = |id| {
            TypeVariable::unbound(TypeVariableId(id), Kind::u32()).into_implicit_named_generic(
                &name,
                as_trait,
                associated_constant,
            )
        };
        let first = make(1);
        let second = make(2);

        assert_eq!(first.to_string(), second.to_string());
        assert_ne!(first, second);
        assert_eq!(first, make(1));

        let mut map = HashMap::default();
        map.insert(first, "a::Tr");
        map.insert(second, "b::Tr");
        assert_eq!(map.len(), 2);
    }

    fn unbound_var(id: usize, kind: Kind) -> Type {
        Type::TypeVariable(TypeVariable::unbound(TypeVariableId(id), kind))
    }

    /// Unifying `(b, c, a)` with `(a, b, c)` makes `a`, `b` and `c` the same type, whichever side
    /// the rotation is on.
    #[test_case::test_case(Kind::Normal, false ; "normal")]
    #[test_case::test_case(Kind::Normal, true ; "normal_mirrored")]
    #[test_case::test_case(Kind::IntegerOrField, false ; "integer_or_field")]
    #[test_case::test_case(Kind::IntegerOrField, true ; "integer_or_field_mirrored")]
    fn unifying_type_variables_in_rotation_makes_them_one_type(kind: Kind, mirrored: bool) {
        let [a, b, c] = [0, 1, 2].map(|id| unbound_var(id, kind.clone()));
        let rotated = Type::Tuple(vec![b.clone(), c.clone(), a.clone()]);
        let in_order = Type::Tuple(vec![a.clone(), b.clone(), c.clone()]);
        let (lhs, rhs) = if mirrored { (in_order, rotated) } else { (rotated, in_order) };

        assert!(lhs.unify(&rhs).is_ok(), "{lhs:?} does not unify with {rhs:?}");

        assert!(a.unify(&Type::FieldElement).is_ok());
        assert_eq!(b.follow_bindings(), Type::FieldElement);
        assert_eq!(c.follow_bindings(), Type::FieldElement);
    }

    /// Unifying `(p, q, t)` with `(q, r, p)` makes `p`, `q`, `r` and the numeric `t` one type, so
    /// `q` and `r` cannot afterwards be given different types.
    #[test_case::test_case(false ; "in_order")]
    #[test_case::test_case(true ; "mirrored")]
    fn unifying_a_rotation_with_a_numeric_variable_keeps_every_equality(mirrored: bool) {
        let [p, q, r] = [0, 1, 2].map(|id| unbound_var(id, Kind::Normal));
        let t = unbound_var(3, Kind::IntegerOrField);
        let lhs = Type::Tuple(vec![p.clone(), q.clone(), t]);
        let rhs = Type::Tuple(vec![q.clone(), r.clone(), p]);
        let (lhs, rhs) = if mirrored { (rhs, lhs) } else { (lhs, rhs) };

        assert!(lhs.unify(&rhs).is_ok(), "{lhs:?} does not unify with {rhs:?}");

        let u8 = Type::Integer(Signedness::Unsigned, IntegerBitSize::Eight);
        assert!(r.unify(&u8).is_ok());
        assert_eq!(q.follow_bindings(), u8);
        assert!(q.unify(&Type::FieldElement).is_err());
    }

    /// `substitute_and_follow_bindings` is `substitute` followed by `follow_bindings`, done in
    /// one walk, and `substituted_contains_unbound_type_variable` is `substitute` followed by
    /// `contains_unbound_type_variable`. The cases are the ones where the order of the two steps
    /// matters.
    #[test]
    fn substitute_and_follow_bindings_matches_substitute_then_follow_bindings() {
        fn var(id: usize) -> TypeVariable {
            TypeVariable::unbound(TypeVariableId(id), Kind::Normal)
        }
        fn generic(type_var: TypeVariable) -> Type {
            Type::NamedGeneric(NamedGeneric::new(
                type_var,
                false,
                &Arc::new("T".into()),
                None,
                None,
            ))
        }
        fn alias_of(typ: Type) -> Type {
            let mut modules = noirc_arena::Arena::default();
            let module_id = ModuleId {
                krate: crate::graph::CrateId::Root(0),
                local_id: crate::hir::def_map::LocalModuleId::new(modules.insert(())),
            };
            let name = Ident::new("Alias".to_string(), Location::dummy());
            let alias = TypeAlias::new(
                TypeAliasId(0),
                name,
                Location::dummy(),
                typ,
                Vec::new(),
                ItemVisibility::Public,
                false,
                module_id,
            );
            Type::Alias(Shared::new(alias), Vec::new())
        }

        // `g` and `h` are replaced by the substitution, `free` is not.
        let g = var(0);
        let h = var(1);
        let free = Type::TypeVariable(var(2));
        // `bound_to_g` is bound to a type that mentions `g`.
        let bound_to_g = var(3);
        bound_to_g.bind(Type::Array(
            Box::new(Type::TypeVariable(g.clone())),
            Box::new(Type::constant_u32(2)),
        ));
        // `bound_to_field` is a replacement that is itself a bound type variable.
        let bound_to_field = var(4);
        bound_to_field.bind(Type::FieldElement);

        let mut bindings = TypeBindings::default();
        // A replacement is used as it is: the `h` inside `g`'s replacement stays.
        let g_replacement =
            Type::Tuple(vec![Type::TypeVariable(h.clone()), Type::TypeVariable(bound_to_field)]);
        bindings.insert(g.id(), (g.clone(), Kind::Normal, g_replacement));
        bindings.insert(h.id(), (h.clone(), Kind::Normal, Type::Bool));

        let cases = [
            Type::TypeVariable(g.clone()),
            generic(g.clone()),
            Type::TypeVariable(h.clone()),
            generic(h.clone()),
            generic(var(5)),
            Type::Tuple(vec![Type::TypeVariable(h.clone()), generic(var(5))]),
            free.clone(),
            Type::TypeVariable(bound_to_g.clone()),
            generic(bound_to_g.clone()),
            Type::Vector(Box::new(Type::TypeVariable(bound_to_g.clone()))),
            // An alias's aliased type is not substituted, only followed.
            alias_of(Type::TypeVariable(g)),
            alias_of(Type::TypeVariable(bound_to_g.clone())),
            Type::Function(
                vec![Type::TypeVariable(h.clone()), free],
                Box::new(Type::TypeVariable(bound_to_g.clone())),
                Box::new(Type::Unit),
                false,
            ),
            Type::FieldElement,
        ];

        let mut with_unbound_type_variables = 0;
        for typ in &cases {
            for bindings in [&bindings, &TypeBindings::default()] {
                let expected = typ.substitute(bindings).follow_bindings();
                let actual = typ.substitute_and_follow_bindings(bindings);
                assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "for {typ:?}");

                let expected = typ.substitute(bindings).contains_unbound_type_variable();
                let actual = typ.substituted_contains_unbound_type_variable(bindings);
                assert_eq!(actual, expected, "contains_unbound_type_variable for {typ:?}");
                with_unbound_type_variables += usize::from(expected);
            }
        }
        // Both answers occur, under the substitution and without it.
        assert!(with_unbound_type_variables > 0);
        assert!(with_unbound_type_variables < cases.len() * 2);

        // `[g; 2]` under `bound_to_g` resolves to `[(h, Field); 2]`, not `[(bool, Field); 2]`.
        let expected = Type::Array(
            Box::new(Type::Tuple(vec![Type::TypeVariable(h), Type::FieldElement])),
            Box::new(Type::constant_u32(2)),
        );
        let actual = Type::TypeVariable(bound_to_g).substitute_and_follow_bindings(&bindings);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }

    #[test]
    fn has_cyclic_alias_handles_deep_diamond_aliases_linearly() {
        let mut modules = noirc_arena::Arena::default();
        let module_id = ModuleId {
            krate: crate::graph::CrateId::Root(0),
            local_id: crate::hir::def_map::LocalModuleId::new(modules.insert(())),
        };
        let mut current = Type::FieldElement;
        for i in 0..40 {
            let name = Ident::new(format!("D{i}"), Location::dummy());
            let body = Type::Tuple(vec![current.clone(), current]);
            let alias = TypeAlias::new(
                TypeAliasId(i),
                name,
                Location::dummy(),
                body,
                Vec::new(),
                ItemVisibility::Public,
                false,
                module_id,
            );
            current = Type::Alias(Shared::new(alias), Vec::new());
        }
        assert!(!current.has_cyclic_alias());
    }
}
