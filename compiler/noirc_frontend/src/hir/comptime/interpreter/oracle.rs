//! Calls to oracles which the interpreter does not handle itself, forwarded to the
//! [`ComptimeOracleExecutor`](crate::hir::comptime::ComptimeOracleExecutor) the interpreter was
//! given.
//!
//! Values are converted to and from the layout Brillig uses for foreign calls, so the executor sees
//! the same inputs, and must return the same outputs, as when the program is compiled and run.
use acvm::{AcirField, FieldElement, acir::brillig::ForeignCallParam};
use noirc_errors::Location;

use crate::{
    Type,
    ast::IntegerBitSize,
    hir::comptime::{InterpreterError, Value, errors::IResult, value::StructFields},
    shared::Signedness,
};

use super::Interpreter;

impl Interpreter<'_, '_> {
    /// Runs `oracle` through the oracle executor. Without an executor this is an
    /// `Unimplemented` error, since there is nothing which could answer the call.
    pub(super) fn call_oracle(
        &mut self,
        oracle: &str,
        arguments: Vec<(Value, Location)>,
        return_type: &Type,
        location: Location,
    ) -> IResult<Value> {
        if self.elaborator.oracle_executor.is_none() {
            let item = format!("Comptime evaluation for oracle functions like '{oracle}'");
            return Err(InterpreterError::Unimplemented { item, location });
        }

        let mut inputs = Vec::with_capacity(arguments.len());
        for (argument, argument_location) in arguments {
            let argument = self.apply_runtime_solves(argument);
            flatten_argument(&argument, argument_location, &mut inputs)?;
        }

        let executor = self.elaborator.oracle_executor.as_deref_mut().expect("checked above");
        let fail = |message: String| InterpreterError::OracleCallFailed {
            oracle: oracle.to_string(),
            message,
            location,
        };

        let outputs = executor.execute(oracle, inputs).map_err(fail)?;
        let to_interpreter_error = |error| match error {
            OutputError::Malformed(message) => fail(message),
            OutputError::Interpreter(error) => error,
        };

        // Brillig rejects a result with a different number of values than the destinations it
        // writes them to. The message is the same so that `should_fail_with` tests see the same
        // failure.
        let Some(expected_count) = output_count(return_type) else {
            return Err(to_interpreter_error(unsupported_return(return_type, location)));
        };
        if outputs.len() != expected_count {
            return Err(fail(format!(
                "{} output values were provided as a foreign call result for {expected_count} destination slots",
                outputs.len()
            )));
        }

        unflatten_output(&mut outputs.into_iter(), return_type, location)
            .map_err(to_interpreter_error)
    }
}

/// How many params an oracle returning `typ` answers with, or `None` if values of this type
/// cannot be returned from an oracle.
fn output_count(typ: &Type) -> Option<usize> {
    match typ.follow_bindings() {
        Type::Unit => Some(0),
        Type::Bool | Type::FieldElement | Type::Integer(..) | Type::String(_) | Type::Array(..) => {
            Some(1)
        }
        Type::Vector(_) => Some(2),
        Type::Tuple(types) => types.iter().map(output_count).sum(),
        typ @ Type::DataType(..) => {
            let fields = declared_fields(&typ, Location::dummy()).ok()?;
            fields.iter().map(|(_, typ)| output_count(typ)).sum()
        }
        _ => None,
    }
}

/// How many fields a value of type `typ` takes up as an element of an array, or `None` if values
/// of this type cannot be returned from an oracle.
fn field_count(typ: &Type) -> Option<usize> {
    match typ.follow_bindings() {
        Type::Unit => Some(0),
        Type::Bool | Type::FieldElement | Type::Integer(..) => Some(1),
        typ @ (Type::String(_) | Type::Array(..)) => {
            let length = evaluate_length(&typ, Location::dummy()).ok()? as usize;
            let element_count = match &typ {
                Type::Array(element, _) => field_count(element)?,
                _ => 1,
            };
            Some(length * element_count)
        }
        Type::Tuple(types) => types.iter().map(field_count).sum(),
        typ @ Type::DataType(..) => {
            let fields = declared_fields(&typ, Location::dummy()).ok()?;
            fields.iter().map(|(_, typ)| field_count(typ)).sum()
        }
        _ => None,
    }
}

/// Why an oracle's outputs could not be turned into a [`Value`].
enum OutputError {
    /// The outputs do not have the shape of the oracle's return type.
    Malformed(String),
    /// The return type is one the interpreter cannot build from oracle outputs.
    Interpreter(InterpreterError),
}

impl From<InterpreterError> for OutputError {
    fn from(error: InterpreterError) -> Self {
        OutputError::Interpreter(error)
    }
}

/// Appends the params `value` is passed to an oracle as: none for unit, one per scalar, array or
/// string, two (length, then elements) per vector, and those of each field in turn for tuples and
/// structs.
fn flatten_argument(
    value: &Value,
    location: Location,
    params: &mut Vec<ForeignCallParam<FieldElement>>,
) -> IResult<()> {
    match value {
        Value::Unit => (),
        Value::Bool(_) | Value::Integer(_) => {
            params.push(ForeignCallParam::Single(scalar_to_field(value)));
        }
        Value::String(_) | Value::Array(..) => {
            let mut fields = Vec::new();
            flatten_fields(value, location, &mut fields)?;
            params.push(ForeignCallParam::Array(fields));
        }
        Value::Vector(elements, _) => {
            let mut fields = Vec::new();
            for element in elements {
                flatten_fields(element, location, &mut fields)?;
            }
            params.push(ForeignCallParam::Single(FieldElement::from(elements.len())));
            params.push(ForeignCallParam::Array(fields));
        }
        Value::Tuple(elements) => {
            for element in elements {
                flatten_argument(&element.borrow(), location, params)?;
            }
        }
        Value::Struct(fields, typ) => {
            for field in struct_fields_in_order(fields, typ, location)? {
                flatten_argument(&field, location, params)?;
            }
        }
        _ => return Err(unsupported_argument(value, location)),
    }
    Ok(())
}

/// Appends the fields `value` occupies as an element of an array passed to an oracle.
fn flatten_fields(
    value: &Value,
    location: Location,
    fields: &mut Vec<FieldElement>,
) -> IResult<()> {
    match value {
        Value::Unit => (),
        Value::Bool(_) | Value::Integer(_) => fields.push(scalar_to_field(value)),
        Value::String(bytes) => fields.extend(bytes.iter().map(|byte| FieldElement::from(*byte))),
        Value::Array(elements, _) => {
            for element in elements {
                flatten_fields(element, location, fields)?;
            }
        }
        Value::Tuple(elements) => {
            for element in elements {
                flatten_fields(&element.borrow(), location, fields)?;
            }
        }
        Value::Struct(struct_fields, typ) => {
            for field in struct_fields_in_order(struct_fields, typ, location)? {
                flatten_fields(&field, location, fields)?;
            }
        }
        _ => return Err(unsupported_argument(value, location)),
    }
    Ok(())
}

fn scalar_to_field(value: &Value) -> FieldElement {
    match value {
        Value::Bool(value) => FieldElement::from(*value),
        Value::Integer(integer) => integer.as_field_twos_complement(),
        _ => unreachable!("only called on scalars"),
    }
}

fn unsupported_argument(value: &Value, location: Location) -> InterpreterError {
    let item = format!("Passing a value of type `{}` to an oracle", value.get_type());
    InterpreterError::Unimplemented { item, location }
}

/// The values of a struct's fields, in declaration order.
fn struct_fields_in_order(
    fields: &StructFields,
    typ: &Type,
    location: Location,
) -> IResult<Vec<Value>> {
    let Type::DataType(def, generics) = typ.follow_bindings() else {
        let item = format!("Passing a value of type `{typ}` to an oracle");
        return Err(InterpreterError::Unimplemented { item, location });
    };
    let Some(declared) = def.borrow().get_fields(&generics) else {
        let item = format!("Passing a value of type `{typ}` to an oracle");
        return Err(InterpreterError::Unimplemented { item, location });
    };
    declared
        .into_iter()
        .map(|(name, _, _)| match fields.get(&name) {
            Some(field) => Ok(field.borrow().clone()),
            None => Err(InterpreterError::ExpectedStructToHaveField {
                typ: typ.clone(),
                field_name: name,
                location,
            }),
        })
        .collect()
}

/// Builds a value of type `typ` from the next params in `outputs`, the inverse of
/// [`flatten_argument`].
fn unflatten_output(
    outputs: &mut impl Iterator<Item = ForeignCallParam<FieldElement>>,
    typ: &Type,
    location: Location,
) -> Result<Value, OutputError> {
    match typ.follow_bindings() {
        Type::Unit => Ok(Value::Unit),
        typ @ (Type::Bool | Type::FieldElement | Type::Integer(..)) => {
            let field = match next_output(outputs, &typ)? {
                ForeignCallParam::Single(field) => field,
                ForeignCallParam::Array(_) => {
                    return Err(OutputError::Malformed(format!(
                        "returned an array where a single value of type `{typ}` was expected"
                    )));
                }
            };
            scalar_from_field(field, &typ)
        }
        typ @ (Type::String(_) | Type::Array(..)) => {
            let fields = next_array(outputs, &typ)?;
            let mut fields = fields.into_iter();
            let value = unflatten_fields(&mut fields, &typ, location)?;
            if fields.next().is_some() {
                return Err(OutputError::Malformed(format!(
                    "returned more elements than `{typ}` holds"
                )));
            }
            Ok(value)
        }
        typ @ Type::Vector(_) => {
            let Type::Vector(element_type) = &typ else { unreachable!() };
            let semantic_length = match next_output(outputs, &typ)? {
                ForeignCallParam::Single(length) => length,
                ForeignCallParam::Array(_) => {
                    return Err(OutputError::Malformed(format!(
                        "returned an array where the length of a `{typ}` was expected"
                    )));
                }
            };
            let semantic_length = semantic_length.try_to_u32().ok_or_else(|| {
                OutputError::Malformed(format!(
                    "returned an invalid length {semantic_length} for `{typ}`"
                ))
            })?;
            let fields = next_array(outputs, &typ)?;
            let element_size = field_count(element_type)
                .ok_or_else(|| unsupported_return(element_type, location))?;

            // The same rules as Brillig: a zero-sized element type has only the semantic length
            // to go by, and otherwise the data must hold a whole number of elements, which is the
            // length. A semantic length of 0 is taken to mean the oracle did not set it.
            let length = match fields.len().checked_div(element_size) {
                None if !fields.is_empty() => {
                    return Err(OutputError::Malformed(
                        "Returned non-empty data for zero vector element size".to_string(),
                    ));
                }
                None => semantic_length,
                Some(_) if fields.len() % element_size != 0 => {
                    return Err(OutputError::Malformed(
                        "Returned data does not match vector element size".to_string(),
                    ));
                }
                Some(calculated_length) => {
                    let calculated_length = calculated_length as u32;
                    if semantic_length != 0 && semantic_length != calculated_length {
                        return Err(OutputError::Malformed(
                            "semantic length returned from oracle does not match data".to_string(),
                        ));
                    }
                    calculated_length
                }
            };

            let mut fields = fields.into_iter();
            let elements = (0..length)
                .map(|_| unflatten_fields(&mut fields, element_type, location))
                .collect::<Result<_, _>>()?;
            Ok(Value::Vector(elements, typ.clone()))
        }
        Type::Tuple(types) => {
            let elements = types
                .iter()
                .map(|typ| unflatten_output(outputs, typ, location))
                .collect::<Result<_, _>>()?;
            Ok(Value::tuple(elements))
        }
        typ @ Type::DataType(..) => {
            let fields = declared_fields(&typ, location)?;
            let fields = fields
                .into_iter()
                .map(|(name, field_type)| {
                    Ok((name, unflatten_output(outputs, &field_type, location)?))
                })
                .collect::<Result<Vec<_>, OutputError>>()?;
            Ok(Value::struct_from_fields(fields, typ))
        }
        typ => Err(unsupported_return(&typ, location)),
    }
}

/// Builds a value of type `typ` from the next fields of an array returned by an oracle, the inverse
/// of [`flatten_fields`].
fn unflatten_fields(
    fields: &mut impl Iterator<Item = FieldElement>,
    typ: &Type,
    location: Location,
) -> Result<Value, OutputError> {
    let mut next_field = |typ: &Type| {
        fields
            .next()
            .ok_or_else(|| OutputError::Malformed(format!("returned too few elements for `{typ}`")))
    };
    match typ.follow_bindings() {
        Type::Unit => Ok(Value::Unit),
        typ @ (Type::Bool | Type::FieldElement | Type::Integer(..)) => {
            let field = next_field(&typ)?;
            scalar_from_field(field, &typ)
        }
        typ @ Type::String(_) => {
            let length = evaluate_length(&typ, location)?;
            let bytes = (0..length)
                .map(|_| {
                    let field = next_field(&typ)?;
                    field.try_to_u32().and_then(|byte| u8::try_from(byte).ok()).ok_or_else(|| {
                        OutputError::Malformed(format!("returned {field}, which is not a byte"))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::String(bytes.into()))
        }
        typ @ Type::Array(..) => {
            let Type::Array(element_type, _) = &typ else { unreachable!() };
            let length = evaluate_length(&typ, location)?;
            let elements = (0..length)
                .map(|_| unflatten_fields(fields, element_type, location))
                .collect::<Result<_, _>>()?;
            Ok(Value::Array(elements, typ.clone()))
        }
        Type::Tuple(types) => {
            let elements = types
                .iter()
                .map(|typ| unflatten_fields(fields, typ, location))
                .collect::<Result<_, _>>()?;
            Ok(Value::tuple(elements))
        }
        typ @ Type::DataType(..) => {
            let declared = declared_fields(&typ, location)?;
            let values = declared
                .into_iter()
                .map(|(name, field_type)| {
                    Ok((name, unflatten_fields(fields, &field_type, location)?))
                })
                .collect::<Result<Vec<_>, OutputError>>()?;
            Ok(Value::struct_from_fields(values, typ))
        }
        typ => Err(unsupported_return(&typ, location)),
    }
}

fn next_output(
    outputs: &mut impl Iterator<Item = ForeignCallParam<FieldElement>>,
    typ: &Type,
) -> Result<ForeignCallParam<FieldElement>, OutputError> {
    outputs.next().ok_or_else(|| {
        OutputError::Malformed(format!("returned too few values: missing one for `{typ}`"))
    })
}

fn next_array(
    outputs: &mut impl Iterator<Item = ForeignCallParam<FieldElement>>,
    typ: &Type,
) -> Result<Vec<FieldElement>, OutputError> {
    match next_output(outputs, typ)? {
        ForeignCallParam::Array(fields) => Ok(fields),
        ForeignCallParam::Single(_) => Err(OutputError::Malformed(format!(
            "returned a single value where an array for `{typ}` was expected"
        ))),
    }
}

/// The name and type of each field of the struct `typ`, in declaration order.
fn declared_fields(typ: &Type, location: Location) -> Result<Vec<(String, Type)>, OutputError> {
    let Type::DataType(def, generics) = typ else { unreachable!("called on data types") };
    let Some(fields) = def.borrow().get_fields(generics) else {
        return Err(unsupported_return(typ, location));
    };
    Ok(fields.into_iter().map(|(name, typ, _)| (name, typ)).collect())
}

fn evaluate_length(typ: &Type, location: Location) -> Result<u32, OutputError> {
    let (Type::String(length) | Type::Array(_, length)) = typ else {
        unreachable!("called on strings and arrays")
    };
    length.evaluate_to_u32(location).map_err(|err| {
        OutputError::Interpreter(InterpreterError::InvalidArrayLength {
            err: Box::new(err),
            location,
        })
    })
}

fn scalar_from_field(field: FieldElement, typ: &Type) -> Result<Value, OutputError> {
    let out_of_range =
        || OutputError::Malformed(format!("returned {field}, which does not fit in `{typ}`"));
    let raw = || field.try_into_u128().ok_or_else(out_of_range);
    let value = match typ {
        Type::Bool if field.is_zero() => Value::Bool(false),
        Type::Bool if field.is_one() => Value::Bool(true),
        Type::Bool => return Err(out_of_range()),
        Type::FieldElement => Value::field(field),
        Type::Integer(signedness, bit_size) => {
            let raw = raw()?;
            // A shift by 128 overflows a `u128`, and every `u128` fits in 128 bits anyway.
            if raw.checked_shr(bit_size.bit_size().into()).is_some_and(|high_bits| high_bits != 0) {
                return Err(out_of_range());
            }
            // Signed integers are passed in two's complement form, like in Brillig.
            match (signedness, bit_size) {
                (Signedness::Unsigned, IntegerBitSize::Eight) => Value::u8(raw as u8),
                (Signedness::Unsigned, IntegerBitSize::Sixteen) => Value::u16(raw as u16),
                (Signedness::Unsigned, IntegerBitSize::ThirtyTwo) => Value::u32(raw as u32),
                (Signedness::Unsigned, IntegerBitSize::SixtyFour) => Value::u64(raw as u64),
                (Signedness::Unsigned, IntegerBitSize::HundredTwentyEight) => Value::u128(raw),
                (Signedness::Signed, IntegerBitSize::Eight) => Value::i8(raw as u8 as i8),
                (Signedness::Signed, IntegerBitSize::Sixteen) => Value::i16(raw as u16 as i16),
                (Signedness::Signed, IntegerBitSize::ThirtyTwo) => Value::i32(raw as u32 as i32),
                (Signedness::Signed, IntegerBitSize::SixtyFour) => Value::i64(raw as u64 as i64),
                (Signedness::Signed, IntegerBitSize::HundredTwentyEight) => {
                    return Err(out_of_range());
                }
            }
        }
        _ => unreachable!("called on scalars"),
    };
    Ok(value)
}

fn unsupported_return(typ: &Type, location: Location) -> OutputError {
    let item = format!("Returning a value of type `{typ}` from an oracle");
    OutputError::Interpreter(InterpreterError::Unimplemented { item, location })
}
