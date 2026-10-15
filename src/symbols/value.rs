//! Converting between memory units and C values.
//!
//! Memory is a slice of addressable units, lowest address first, one `u64`
//! per unit. Multi-unit values are little-endian in units: the low 16-bit
//! word sits at the lower address on C28x.

use std::fmt;

use super::types::{Encoding, TypeKind};
use super::{Image, Location, SymbolsError};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(value) => write!(f, "{value}"),
            Self::Int(value) => write!(f, "{value}"),
            Self::Uint(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
        }
    }
}

/// How a scalar's bits are read.
#[derive(Clone, Copy)]
enum Class {
    Bool,
    Signed,
    Unsigned,
    Float,
}

/// The scalar at a location: its class, value width and storage size.
struct Scalar {
    class: Class,
    bits: u32,
    units: usize,
}

impl Image {
    /// Interprets the units read at a location.
    pub fn decode(&self, location: &Location, units: &[u64]) -> Result<Value, SymbolsError> {
        let scalar = self.scalar(location)?;
        if units.len() != scalar.units {
            return Err(SymbolsError::UnitCount {
                path: location.path.clone(),
                need: scalar.units,
                got: units.len(),
            });
        }
        let mut raw = self.assemble(units);
        if let Some(bits) = location.bits {
            raw = raw >> bits.offset & mask(bits.size);
        }
        Ok(match scalar.class {
            Class::Bool => Value::Bool(raw != 0),
            Class::Unsigned => Value::Uint(raw),
            Class::Signed => {
                let shift = 64 - scalar.bits;
                Value::Int((raw << shift) as i64 >> shift)
            }
            Class::Float => match scalar.bits {
                32 => Value::Float(f64::from(f32::from_bits(raw as u32))),
                64 => Value::Float(f64::from_bits(raw)),
                bits => {
                    return Err(SymbolsError::FloatWidth {
                        path: location.path.clone(),
                        bits,
                    });
                }
            },
        })
    }

    /// The units to write for a value. Bitfields need `current`, the storage
    /// units as last read, so neighbouring fields are preserved.
    ///
    /// Values must fit the C type: integers in range, floats only into
    /// integer types when integral. Booleans write 0 or 1 into any integer.
    pub fn encode(
        &self,
        location: &Location,
        value: Value,
        current: Option<&[u64]>,
    ) -> Result<Vec<u64>, SymbolsError> {
        let scalar = self.scalar(location)?;
        let mut raw = match scalar.class {
            Class::Float => self.float_bits(location, &scalar, value)?,
            Class::Bool => match value {
                Value::Bool(value) => u64::from(value),
                _ => self.integer_bits(location, 0, 1, scalar.bits, value)?,
            },
            Class::Signed => {
                let max = (1i128 << (scalar.bits - 1)) - 1;
                self.integer_bits(location, -max - 1, max, scalar.bits, value)?
            }
            Class::Unsigned => {
                let max = (1i128 << scalar.bits) - 1;
                self.integer_bits(location, 0, max, scalar.bits, value)?
            }
        };
        if let Some(bits) = location.bits {
            let current = current
                .filter(|current| current.len() == scalar.units)
                .ok_or_else(|| SymbolsError::NeedCurrent {
                    path: location.path.clone(),
                    units: scalar.units,
                })?;
            let field = mask(bits.size) << bits.offset;
            raw = self.assemble(current) & !field | raw << bits.offset;
        }
        let unit_mask = mask(self.unit_bits);
        Ok((0..scalar.units)
            .map(|index| raw >> (index as u32 * self.unit_bits) & unit_mask)
            .collect())
    }

    fn scalar(&self, location: &Location) -> Result<Scalar, SymbolsError> {
        let ty = self.ty(location.ty);
        let class = match ty.kind {
            TypeKind::Base(Encoding::Bool) => Class::Bool,
            TypeKind::Base(Encoding::Signed) | TypeKind::Enum(_) => Class::Signed,
            TypeKind::Base(Encoding::Unsigned) | TypeKind::Pointer(_) => Class::Unsigned,
            TypeKind::Base(Encoding::Float) => Class::Float,
            _ => {
                return Err(SymbolsError::NotScalar {
                    path: location.path.clone(),
                    ty: self.type_name(location.ty),
                });
            }
        };
        let storage_bits = ty.size * u64::from(self.unit_bits);
        if storage_bits == 0 || storage_bits > 64 {
            return Err(SymbolsError::NotScalar {
                path: location.path.clone(),
                ty: self.type_name(location.ty),
            });
        }
        Ok(Scalar {
            class,
            bits: location.bits.map_or(storage_bits as u32, |bits| bits.size),
            units: ty.size as usize,
        })
    }

    fn integer_bits(
        &self,
        location: &Location,
        min: i128,
        max: i128,
        bits: u32,
        value: Value,
    ) -> Result<u64, SymbolsError> {
        let wide = match value {
            Value::Bool(value) => i128::from(value),
            Value::Int(value) => i128::from(value),
            Value::Uint(value) => i128::from(value),
            Value::Float(value) if value.fract() == 0.0 => value as i128,
            Value::Float(value) => {
                return Err(SymbolsError::NotInteger {
                    path: location.path.clone(),
                    value,
                });
            }
        };
        if wide < min || wide > max {
            return Err(SymbolsError::OutOfRange {
                path: location.path.clone(),
                ty: self.type_name(location.ty),
                value: value.to_string(),
                min: min.to_string(),
                max: max.to_string(),
            });
        }
        Ok(wide as u64 & mask(bits))
    }

    fn float_bits(
        &self,
        location: &Location,
        scalar: &Scalar,
        value: Value,
    ) -> Result<u64, SymbolsError> {
        let float = match value {
            Value::Float(value) => value,
            Value::Int(value) => value as f64,
            Value::Uint(value) => value as f64,
            Value::Bool(_) => {
                return Err(SymbolsError::Mismatch {
                    path: location.path.clone(),
                    ty: self.type_name(location.ty),
                    value: value.to_string(),
                });
            }
        };
        match scalar.bits {
            32 => {
                if float.is_finite() && float.abs() > f64::from(f32::MAX) {
                    return Err(SymbolsError::OutOfRange {
                        path: location.path.clone(),
                        ty: self.type_name(location.ty),
                        value: value.to_string(),
                        min: f32::MIN.to_string(),
                        max: f32::MAX.to_string(),
                    });
                }
                Ok(u64::from((float as f32).to_bits()))
            }
            64 => Ok(float.to_bits()),
            bits => Err(SymbolsError::FloatWidth {
                path: location.path.clone(),
                bits,
            }),
        }
    }

    fn assemble(&self, units: &[u64]) -> u64 {
        let unit_mask = mask(self.unit_bits);
        units
            .iter()
            .rev()
            .fold(0, |raw, unit| raw << self.unit_bits | unit & unit_mask)
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    }
}
