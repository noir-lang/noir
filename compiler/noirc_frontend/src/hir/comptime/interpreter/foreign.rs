//! The foreign function counterpart to `interpreter/builtin.rs`, defines how to call
//! all foreign functions available to the interpreter.
use acvm::{
    BlackBoxResolutionError, FieldElement, acir::BlackBoxFunc,
    blackbox_solver::BlackBoxFunctionSolver,
};
use bn254_blackbox_solver::Bn254BlackBoxSolver; // Currently locked to only bn254!
use imbl::{Vector, vector};
use noirc_errors::Location;

use crate::{
    Type,
    hir::comptime::{
        InterpreterError, Value,
        errors::IResult,
        interpreter::{
            builtin::builtin_helpers::to_byte_array, builtin_helpers::check_argument_count,
        },
    },
    shared::Builtin,
};

use super::{
    Interpreter,
    builtin::builtin_helpers::{
        check_arguments, check_return_type_shape, get_array_map, get_field, get_fixed_array_map,
        get_struct_field, get_struct_fields, get_u8, get_u32, get_u64, to_struct, type_shape,
    },
};

impl Interpreter<'_, '_> {
    pub(super) fn call_foreign(
        &self,
        foreign: Builtin,
        arguments: Vec<(Value, Location)>,
        return_type: Type,
        location: Location,
    ) -> IResult<Value> {
        call_foreign(foreign, arguments, return_type, location)
    }
}

/// Calls the given foreign function.
///
/// Similar to `evaluate_black_box` in `brillig_vm`.
fn call_foreign(
    foreign: Builtin,
    args: Vec<(Value, Location)>,
    return_type: Type,
    location: Location,
) -> IResult<Value> {
    let expected_return_shape = type_shape(&return_type);
    let result = match foreign {
        Builtin::BlackBox(BlackBoxFunc::AES128Encrypt) => aes_encrypt(
            args,
            location,
            BlackBoxFunc::AES128Encrypt,
            acvm::blackbox_solver::aes128_encrypt,
        ),
        Builtin::BlackBox(BlackBoxFunc::AES256Encrypt) => aes_encrypt(
            args,
            location,
            BlackBoxFunc::AES256Encrypt,
            acvm::blackbox_solver::aes256_encrypt,
        ),
        Builtin::BlackBox(BlackBoxFunc::Blake2s) => {
            blake_hash(args, location, acvm::blackbox_solver::blake2s)
        }
        Builtin::BlackBox(BlackBoxFunc::Blake3) => {
            blake_hash(args, location, acvm::blackbox_solver::blake3)
        }
        Builtin::BlackBox(BlackBoxFunc::EcdsaSecp256k1) => {
            ecdsa_secp256_verify(args, location, acvm::blackbox_solver::ecdsa_secp256k1_verify)
        }
        Builtin::BlackBox(BlackBoxFunc::EcdsaSecp256r1) => {
            ecdsa_secp256_verify(args, location, acvm::blackbox_solver::ecdsa_secp256r1_verify)
        }
        Builtin::BlackBox(BlackBoxFunc::EmbeddedCurveAdd) => {
            embedded_curve_add(args, return_type, location)
        }
        Builtin::BlackBox(BlackBoxFunc::MultiScalarMul) => {
            multi_scalar_mul(args, return_type, location)
        }
        Builtin::BlackBox(BlackBoxFunc::Poseidon2Permutation) => {
            poseidon2_permutation(args, location)
        }
        Builtin::Poseidon2ConfigStateSize => poseidon2_config_state_size(&args, location),
        Builtin::BlackBox(BlackBoxFunc::Keccakf1600) => keccakf1600(args, location),
        Builtin::BlackBox(BlackBoxFunc::Sha256Compression) => sha256_compression(args, location),
        Builtin::BlackBox(BlackBoxFunc::RecursiveAggregation) => {
            let item = format!("Attempting to evaluate foreign function '{foreign}'");
            let explanation = "A proof cannot be verified at comptime.".into();
            Err(InterpreterError::InvalidInComptimeContext { item, location, explanation })
        }
        _ => {
            let item = format!("Comptime evaluation for foreign function '{foreign}'");
            Err(InterpreterError::Unimplemented { item, location })
        }
    }?;

    check_return_type_shape(&result, expected_return_shape, location)?;
    Ok(result)
}

type AesEncryptFn<const KEY_LEN: usize> =
    fn(&[u8], [u8; 16], [u8; KEY_LEN]) -> Result<Vec<u8>, BlackBoxResolutionError>;

/// `fn aes128_encrypt_padded_input<let N: u32>(input: [u8; N], iv: [u8; 16], key: [u8; 16]) -> [u8; N]`
/// `fn aes256_encrypt_padded_input<let N: u32>(input: [u8; N], iv: [u8; 16], key: [u8; 32]) -> [u8; N]`
fn aes_encrypt<const KEY_LEN: usize>(
    arguments: Vec<(Value, Location)>,
    location: Location,
    func: BlackBoxFunc,
    encrypt: AesEncryptFn<KEY_LEN>,
) -> IResult<Value> {
    let [inputs_arg, iv_arg, key_arg] = check_arguments(arguments, location)?;
    let inputs_location = inputs_arg.1;
    let iv_location = iv_arg.1;
    let key_location = key_arg.1;

    let (inputs, _) = get_array_map(inputs_arg, get_u8)?;
    if !inputs.len().is_multiple_of(16) {
        return Err(aes_error(
            func,
            format!("input length {} is not a multiple of 16", inputs.len()),
            inputs_location,
        ));
    }

    let iv = get_aes_bytes(func, iv_arg, "iv", iv_location)?;
    let key = get_aes_bytes(func, key_arg, "key", key_location)?;

    let output = encrypt(&inputs, iv, key)
        .map_err(|e| InterpreterError::BlackBoxError(e, inputs_location))?;

    Ok(to_byte_array(&output))
}

/// Reads an AES `iv` or `key` argument as a `[u8; N]`, reporting an AES-tagged
/// diagnostic at the argument location if its length is wrong. This mirrors the
/// per-argument validation done by the Brillig VM's blackbox handler.
fn get_aes_bytes<const N: usize>(
    func: BlackBoxFunc,
    argument: (Value, Location),
    name: &str,
    location: Location,
) -> IResult<[u8; N]> {
    let (values, _) = get_array_map(argument, get_u8)?;
    let len = values.len();
    values.try_into().map_err(|_| {
        aes_error(func, format!("Invalid {name} length {len}, expected {N}"), location)
    })
}

fn aes_error(func: BlackBoxFunc, reason: String, location: Location) -> InterpreterError {
    InterpreterError::BlackBoxError(BlackBoxResolutionError::Failed(func, reason), location)
}

/// Run one of the Blake hash functions.
/// ```text
/// pub fn blake2s<let N: u32>(input: [u8; N]) -> [u8; 32]
/// pub fn blake3<let N: u32>(input: [u8; N]) -> [u8; 32]
/// ```
fn blake_hash(
    arguments: Vec<(Value, Location)>,
    location: Location,
    f: impl Fn(&[u8]) -> Result<[u8; 32], BlackBoxResolutionError>,
) -> IResult<Value> {
    let [inputs] = check_arguments(arguments, location)?;

    let (inputs, _) = get_array_map(inputs, get_u8)?;
    let output = f(&inputs).map_err(|e| InterpreterError::BlackBoxError(e, location))?;

    Ok(to_byte_array(&output))
}

// cSpell:disable-next-line
/// Run one of the Secp256 signature verifications.
/// ```text
/// pub fn _verify_signature(
///     public_key_x: [u8; 32],
///     public_key_y: [u8; 32],
///     signature: [u8; 64],
///     message_hash: [u8; 32],
///     predicate: bool,
/// ) -> bool
// cSpell:disable-next-line
fn ecdsa_secp256_verify(
    arguments: Vec<(Value, Location)>,
    location: Location,
    f: impl Fn(&[u8; 32], &[u8; 32], &[u8; 32], &[u8; 64]) -> Result<bool, BlackBoxResolutionError>,
) -> IResult<Value> {
    let [pub_key_x, pub_key_y, sig, msg_hash, predicate] = check_arguments(arguments, location)?;
    assert_eq!(predicate.0, Value::Bool(true), "verify_signature predicate should be true");

    let (pub_key_x, _) = get_fixed_array_map(pub_key_x, get_u8)?;
    let (pub_key_y, _) = get_fixed_array_map(pub_key_y, get_u8)?;
    let (sig, _) = get_fixed_array_map(sig, get_u8)?;
    let (msg_hash, _) = get_fixed_array_map(msg_hash, get_u8)?;

    let is_valid = f(&msg_hash, &pub_key_x, &pub_key_y, &sig)
        .map_err(|e| InterpreterError::BlackBoxError(e, location))?;

    Ok(Value::Bool(is_valid))
}

/// ```text
/// fn embedded_curve_add(
///     point1: EmbeddedCurvePoint,
///     point2: EmbeddedCurvePoint,
/// ) -> [EmbeddedCurvePoint; 1]
/// ```
fn embedded_curve_add(
    arguments: Vec<(Value, Location)>,
    return_type: Type,
    location: Location,
) -> IResult<Value> {
    let [point1, point2, predicate] = check_arguments(arguments, location)?;
    assert_eq!(predicate.0, Value::Bool(true), "ec_add predicate should be true");

    let embedded_curve_point_typ = point1.0.get_type().into_owned();

    let (p1x, p1y) = get_embedded_curve_point(point1)?;
    let (p2x, p2y) = get_embedded_curve_point(point2)?;

    let (x, y) = Bn254BlackBoxSolver
        .ec_add(
            &p1x, &p1y, &p2x, &p2y,
            true, // Predicate is always true as interpreter has control flow to handle false case
        )
        .map_err(|e| InterpreterError::BlackBoxError(e, location))?;

    Ok(Value::Array(vector![to_embedded_curve_point(x, y, embedded_curve_point_typ)], return_type))
}

/// ```text
/// pub fn multi_scalar_mul<let N: u32>(
///     points: [EmbeddedCurvePoint; N],
///     scalars: [EmbeddedCurveScalar; N],
///     predicate: bool,
/// ) -> [EmbeddedCurvePoint; 1]
/// ```
fn multi_scalar_mul(
    arguments: Vec<(Value, Location)>,
    return_type: Type,
    location: Location,
) -> IResult<Value> {
    let [points, scalars, predicate] = check_arguments(arguments, location)?;
    assert_eq!(predicate.0, Value::Bool(true), "multi_scalar_mul predicate should be true");

    let (points, _) = get_array_map(points, get_embedded_curve_point)?;
    let (scalars, _) = get_array_map(scalars, get_embedded_curve_scalar)?;

    let points: Vec<_> = points.into_iter().flat_map(|(x, y)| [x, y]).collect();
    let mut scalars_lo = Vec::new();
    let mut scalars_hi = Vec::new();
    for (lo, hi) in scalars {
        scalars_lo.push(lo);
        scalars_hi.push(hi);
    }

    let (x, y) = Bn254BlackBoxSolver
        .multi_scalar_mul(
            &points,
            &scalars_lo,
            &scalars_hi,
            true, // Predicate is always true as interpreter has control flow to handle false case
        )
        .map_err(|e| InterpreterError::BlackBoxError(e, location))?;

    let embedded_curve_point_typ = match &return_type {
        Type::Array(item_type, _) => item_type.as_ref().clone(),
        _ => {
            return Err(InterpreterError::TypeMismatch {
                expected: "[EmbeddedCurvePoint; 1]".to_string(),
                actual: return_type.clone(),
                location,
            });
        }
    };

    Ok(Value::Array(vector![to_embedded_curve_point(x, y, embedded_curve_point_typ)], return_type))
}

/// `poseidon2_permutation<let N: u32>(_input: [Field; N], _state_length: u32) -> [Field; N]`
fn poseidon2_permutation(arguments: Vec<(Value, Location)>, location: Location) -> IResult<Value> {
    let [input] = check_arguments(arguments, location)?;

    let (input, typ) = get_array_map(input, get_field)?;

    let fields = Bn254BlackBoxSolver
        .poseidon2_permutation(&input)
        .map_err(|error| InterpreterError::BlackBoxError(error, location))?;

    let array = fields.into_iter().map(Value::field).collect();
    Ok(Value::Array(array, typ))
}

fn poseidon2_config_state_size(
    arguments: &[(Value, Location)],
    location: Location,
) -> IResult<Value> {
    check_argument_count(0, arguments, location)?;
    let size = bn254_blackbox_solver::poseidon2_config_state_size();
    Ok(Value::u32(size))
}

/// `fn keccakf1600(input: [u64; 25]) -> [u64; 25] {}`
fn keccakf1600(arguments: Vec<(Value, Location)>, location: Location) -> IResult<Value> {
    let [input] = check_arguments(arguments, location)?;

    let (state, typ) = get_fixed_array_map(input, get_u64)?;

    let result_lanes = acvm::blackbox_solver::keccakf1600(state)
        .map_err(|error| InterpreterError::BlackBoxError(error, location))?;

    let array: Vector<Value> = result_lanes.into_iter().map(Value::u64).collect();
    Ok(Value::Array(array, typ))
}

/// `pub fn sha256_compression(input: [u32; 16], state: [u32; 8]) -> [u32; 8]`
fn sha256_compression(arguments: Vec<(Value, Location)>, location: Location) -> IResult<Value> {
    let [input, state] = check_arguments(arguments, location)?;

    let (input, _) = get_fixed_array_map(input, get_u32)?;
    let (mut state, typ) = get_fixed_array_map(state, get_u32)?;

    acvm::blackbox_solver::sha256_compression(&mut state, &input);

    let state = state.into_iter().map(Value::u32).collect();
    Ok(Value::Array(state, typ))
}

/// Decode an `EmbeddedCurvePoint` struct.
///
/// Returns `(x, y)`.
fn get_embedded_curve_point(
    (value, location): (Value, Location),
) -> IResult<(FieldElement, FieldElement)> {
    let (fields, typ) = get_struct_fields("EmbeddedCurvePoint", (value, location))?;
    let x = get_struct_field("x", &fields, &typ, location, get_field)?;
    let y = get_struct_field("y", &fields, &typ, location, get_field)?;
    Ok((x, y))
}

/// Decode an `EmbeddedCurveScalar` struct.
///
/// Returns `(lo, hi)`.
fn get_embedded_curve_scalar(
    (value, location): (Value, Location),
) -> IResult<(FieldElement, FieldElement)> {
    let (fields, typ) = get_struct_fields("EmbeddedCurveScalar", (value, location))?;
    let lo = get_struct_field("lo", &fields, &typ, location, get_field)?;
    let hi = get_struct_field("hi", &fields, &typ, location, get_field)?;
    Ok((lo, hi))
}

fn to_embedded_curve_point(x: FieldElement, y: FieldElement, typ: Type) -> Value {
    to_struct([("x", Value::field(x)), ("y", Value::field(y))], typ)
}

#[cfg(test)]
mod tests {
    use acvm::acir::BlackBoxFunc;
    use noirc_errors::Location;
    use strum::IntoEnumIterator;

    use crate::Type;
    use crate::hir::comptime::InterpreterError::{
        ArgumentCountMismatch, InvalidInComptimeContext, Unimplemented,
    };

    use super::call_foreign;

    /// Check that all `BlackBoxFunc` are covered by `call_foreign`.
    #[test]
    fn test_blackbox_implemented() {
        let no_location = Location::dummy();
        let mut not_implemented = Vec::new();

        for blackbox in BlackBoxFunc::iter() {
            // AND, XOR and RANGE are not callable functions — the compiler emits their
            // opcodes from binary operations, casts and range checks — so they have no
            // `Builtin` variant and cannot reach `call_foreign`.
            if matches!(blackbox, BlackBoxFunc::AND | BlackBoxFunc::XOR | BlackBoxFunc::RANGE) {
                continue;
            }

            let name = blackbox.name();
            let builtin = crate::shared::Builtin::lookup(name)
                .unwrap_or_else(|| panic!("`{name}` has no `Builtin` variant"));
            match call_foreign(builtin, Vec::new(), Type::Unit, no_location) {
                Ok(_) => {
                    // Exists and works with no args (unlikely)
                }
                Err(ArgumentCountMismatch { .. }) => {
                    // Exists but doesn't work with no args (expected)
                }
                Err(InvalidInComptimeContext { .. }) => {}
                Err(Unimplemented { .. }) => not_implemented.push(name),
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }

        assert!(
            not_implemented.is_empty(),
            "unimplemented blackbox functions: {not_implemented:?}"
        );
    }
}
