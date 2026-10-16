//! Converting between memory units and C values.
//!
//! [`Image::resolve`] checks once that a path names a value that can be read
//! and written, and returns a [`Scalar`]: the exact units to access plus how
//! to interpret them. A `Scalar` is self-contained, so the memory layer can
//! keep it without the image. `decode` turns units read from the target into
//! a [`Value`]; `encode` turns a value into a [`Write`].
//!
//! Memory is a slice of addressable units, lowest address first, one `u64`
//! per unit. Multi-unit values are little-endian in units: the low 16-bit
//! word sits at the lower address on C28x.
//!
//! Writes: a whole value is written as it is, in one access. A bitfield
//! shares its units with neighbouring fields, so it is read, merged in
//! ([`Write::apply`]) and written back. Anything the firmware writes to
//! those units in between is lost. Keeping the firmware from writing the
//! variables a test drives is up to the firmware's test build.

use std::fmt;

use super::types::{BitField, Encoding, Enumerator, TypeKind};
use super::{Image, Location, SymbolsError};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    /// A value of an enum type, with the name of the enumerator that has it.
    /// C lets an enum hold values without a name.
    Enum {
        value: i128,
        name: Option<String>,
    },
    /// An enumerator by name, to write into an enum.
    Name(String),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(value) => write!(f, "{value}"),
            Self::Int(value) => write!(f, "{value}"),
            Self::Uint(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::Enum {
                value,
                name: Some(name),
            } => write!(f, "{name} ({value})"),
            Self::Enum { value, name: None } => write!(f, "{value}"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

/// How a scalar's bits are read. Integer widths are the value's width: the
/// bitfield size, or the whole storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repr {
    Bool,
    Signed(u32),
    Unsigned(u32),
    Float32,
    Float64,
}

/// A value-sized access: `units` units at `address`, or a bit range of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Scalar {
    pub path: String,
    /// The C type, for messages.
    pub type_name: String,
    pub address: u64,
    pub units: usize,
    pub repr: Repr,
    pub bits: Option<BitField>,
    /// The enumerators of an enum type; `None` for other types.
    pub enumerators: Option<Vec<Enumerator>>,
    unit_bits: u32,
}

/// The result of encoding: units to write at `address`, and which of their
/// bits the value owns. Whole values own every bit and are written directly;
/// bitfields need a read-modify-write, `(current & !mask) | units`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
    pub address: u64,
    pub units: Vec<u64>,
    pub mask: Vec<u64>,
    partial: bool,
    path: String,
}

impl Write {
    /// A write of `units` owning the bits in `mask`, for tests elsewhere in
    /// the crate.
    #[cfg(test)]
    pub(crate) fn from_parts(address: u64, units: &[u64], mask: &[u64]) -> Self {
        Self {
            address,
            units: units.to_vec(),
            mask: mask.to_vec(),
            partial: mask.iter().any(|&mask| mask != 0xFFFF),
            path: "test".to_owned(),
        }
    }

    /// Whether neighbouring bits in the same units must be preserved.
    pub fn is_partial(&self) -> bool {
        self.partial
    }

    /// Merges the value into the units as last read.
    pub fn apply(&self, current: &[u64]) -> Result<Vec<u64>, SymbolsError> {
        if current.len() != self.units.len() {
            return Err(SymbolsError::UnitCount {
                path: self.path.clone(),
                need: self.units.len(),
                got: current.len(),
            });
        }
        Ok(current
            .iter()
            .zip(&self.units)
            .zip(&self.mask)
            .map(|((current, units), mask)| current & !mask | units)
            .collect())
    }
}

impl Image {
    /// Resolves a path to a value that can be read and written, such as
    /// `g_block.cal[2].gain`: [`Image::lookup`], then [`Image::scalar`].
    pub fn resolve(&self, path: &str) -> Result<Scalar, SymbolsError> {
        self.scalar(&self.lookup(path)?)
    }

    /// Checks that a location holds a value this codec can read and write.
    pub fn scalar(&self, location: &Location) -> Result<Scalar, SymbolsError> {
        let ty = self.ty(location.ty);
        let not_scalar = || SymbolsError::NotScalar {
            path: location.path.clone(),
            ty: self.type_name(location.ty),
        };
        let units = location.bits.map_or(ty.size, |bits| bits.storage);
        let storage_bits = units
            .checked_mul(u64::from(self.unit_bits))
            .filter(|bits| (1..=64).contains(bits))
            .ok_or_else(not_scalar)? as u32;
        let width = match location.bits {
            Some(bits) if bits.size == 0 || bits.offset + bits.size > storage_bits => {
                return Err(not_scalar());
            }
            Some(bits) => bits.size,
            None => storage_bits,
        };
        let repr = match &ty.kind {
            TypeKind::Base(Encoding::Bool) => Repr::Bool,
            TypeKind::Base(Encoding::Signed) => Repr::Signed(width),
            TypeKind::Enum { signed: true, .. } => Repr::Signed(width),
            TypeKind::Base(Encoding::Unsigned) | TypeKind::Enum { .. } | TypeKind::Pointer(_) => {
                Repr::Unsigned(width)
            }
            TypeKind::Base(Encoding::Float) if location.bits.is_none() => match width {
                32 => Repr::Float32,
                64 => Repr::Float64,
                bits => {
                    return Err(SymbolsError::FloatWidth {
                        path: location.path.clone(),
                        bits,
                    });
                }
            },
            _ => return Err(not_scalar()),
        };
        let enumerators = match &ty.kind {
            TypeKind::Enum { enumerators, .. } => Some(enumerators.clone()),
            _ => None,
        };
        Ok(Scalar {
            path: location.path.clone(),
            type_name: self.type_name(location.ty),
            address: location.address,
            units: units as usize,
            repr,
            bits: location.bits,
            enumerators,
            unit_bits: self.unit_bits,
        })
    }
}

impl Scalar {
    /// Interprets the units read at the scalar's address.
    pub fn decode(&self, units: &[u64]) -> Result<Value, SymbolsError> {
        if units.len() != self.units {
            return Err(SymbolsError::UnitCount {
                path: self.path.clone(),
                need: self.units,
                got: units.len(),
            });
        }
        let mut raw = self.assemble(units);
        if let Some(bits) = self.bits {
            raw = raw >> bits.offset & mask(bits.size);
        }
        let value = match self.repr {
            Repr::Bool => Value::Bool(raw != 0),
            Repr::Unsigned(_) => Value::Uint(raw),
            Repr::Signed(width) => {
                let shift = 64 - width;
                Value::Int((raw << shift) as i64 >> shift)
            }
            Repr::Float32 => Value::Float(f64::from(f32::from_bits(raw as u32))),
            Repr::Float64 => Value::Float(f64::from_bits(raw)),
        };
        let Some(enumerators) = &self.enumerators else {
            return Ok(value);
        };
        let value = match value {
            Value::Int(value) => i128::from(value),
            Value::Uint(value) => i128::from(value),
            other => return Ok(other),
        };
        let name = enumerators
            .iter()
            .find(|enumerator| enumerator.value == value)
            .map(|enumerator| enumerator.name.clone());
        Ok(Value::Enum { value, name })
    }

    /// Encodes a value that fits the C type: integers in range, floats into
    /// integer types only when integral. Booleans write 0 or 1 into any
    /// integer. Enums take an enumerator name or any integer in range.
    pub fn encode(&self, value: &Value) -> Result<Write, SymbolsError> {
        let named;
        let value = match value {
            Value::Name(name) => {
                named = self.enumerator(name)?;
                &named
            }
            value => value,
        };
        let mut raw = match self.repr {
            Repr::Bool => match value {
                Value::Bool(value) => u64::from(*value),
                _ => self.integer(0, 1, 1, value)?,
            },
            Repr::Signed(width) => {
                let max = (1i128 << (width - 1)) - 1;
                self.integer(-max - 1, max, width, value)?
            }
            Repr::Unsigned(width) => self.integer(0, (1i128 << width) - 1, width, value)?,
            Repr::Float32 | Repr::Float64 => self.float(value)?,
        };
        let mut owned = mask(self.units as u32 * self.unit_bits);
        if let Some(bits) = self.bits {
            owned = mask(bits.size) << bits.offset;
            raw <<= bits.offset;
        }
        Ok(Write {
            address: self.address,
            units: self.split(raw),
            mask: self.split(owned),
            partial: self.bits.is_some(),
            path: self.path.clone(),
        })
    }

    /// The enumerator with this name, as a value to encode.
    fn enumerator(&self, name: &str) -> Result<Value, SymbolsError> {
        let Some(enumerators) = &self.enumerators else {
            return Err(self.mismatch(&Value::Name(name.to_owned())));
        };
        enumerators
            .iter()
            .find(|enumerator| enumerator.name == name)
            .map(|enumerator| Value::Enum {
                value: enumerator.value,
                name: Some(enumerator.name.clone()),
            })
            .ok_or_else(|| SymbolsError::NoEnumerator {
                path: self.path.clone(),
                ty: self.type_name.clone(),
                name: name.to_owned(),
                names: enumerators
                    .iter()
                    .map(|enumerator| enumerator.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    }

    fn mismatch(&self, value: &Value) -> SymbolsError {
        SymbolsError::Mismatch {
            path: self.path.clone(),
            ty: self.type_name.clone(),
            value: value.to_string(),
        }
    }

    fn integer(
        &self,
        min: i128,
        max: i128,
        width: u32,
        value: &Value,
    ) -> Result<u64, SymbolsError> {
        let wide = match *value {
            Value::Bool(value) => i128::from(value),
            Value::Int(value) => i128::from(value),
            Value::Uint(value) => i128::from(value),
            Value::Enum { value, .. } => value,
            Value::Float(value) if value.fract() == 0.0 => value as i128,
            Value::Float(value) => {
                return Err(SymbolsError::NotInteger {
                    path: self.path.clone(),
                    value,
                });
            }
            Value::Name(_) => return Err(self.mismatch(value)),
        };
        if wide < min || wide > max {
            return Err(SymbolsError::OutOfRange {
                path: self.path.clone(),
                ty: self.type_name.clone(),
                value: value.to_string(),
                min: min.to_string(),
                max: max.to_string(),
            });
        }
        Ok(wide as u64 & mask(width))
    }

    fn float(&self, value: &Value) -> Result<u64, SymbolsError> {
        let float = match *value {
            Value::Float(value) => value,
            Value::Int(value) => value as f64,
            Value::Uint(value) => value as f64,
            Value::Bool(_) | Value::Enum { .. } | Value::Name(_) => {
                return Err(self.mismatch(value));
            }
        };
        if self.repr == Repr::Float64 {
            return Ok(float.to_bits());
        }
        if float.is_finite() && float.abs() > f64::from(f32::MAX) {
            return Err(SymbolsError::OutOfRange {
                path: self.path.clone(),
                ty: self.type_name.clone(),
                value: value.to_string(),
                min: f32::MIN.to_string(),
                max: f32::MAX.to_string(),
            });
        }
        Ok(u64::from((float as f32).to_bits()))
    }

    fn assemble(&self, units: &[u64]) -> u64 {
        let unit_mask = mask(self.unit_bits);
        units
            .iter()
            .rev()
            .fold(0, |raw, unit| raw << self.unit_bits | unit & unit_mask)
    }

    fn split(&self, raw: u64) -> Vec<u64> {
        let unit_mask = mask(self.unit_bits);
        (0..self.units)
            .map(|index| raw >> (index as u32 * self.unit_bits) & unit_mask)
            .collect()
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar(repr: Repr, units: usize, bits: Option<BitField>) -> Scalar {
        Scalar {
            path: "x".to_owned(),
            type_name: "t".to_owned(),
            address: 0,
            units,
            repr,
            bits,
            enumerators: None,
            unit_bits: 16,
        }
    }

    #[test]
    fn unsigned_enums_keep_their_full_range() {
        let wide = scalar(Repr::Unsigned(32), 2, None);
        assert_eq!(
            wide.decode(&[0xFFFF, 0xFFFF]).unwrap(),
            Value::Uint(0xFFFF_FFFF)
        );
        assert_eq!(
            wide.encode(&Value::Uint(0xFFFF_FFFF)).unwrap().units,
            [0xFFFF, 0xFFFF]
        );
        assert!(wide.encode(&Value::Int(-1)).is_err());
    }

    #[test]
    fn bitfields_use_their_own_storage() {
        // A 1-bit field in one unit of storage, whatever its declared type.
        let bits = BitField {
            offset: 4,
            size: 1,
            storage: 1,
        };
        let flag = scalar(Repr::Unsigned(1), 1, Some(bits));
        let write = flag.encode(&Value::Bool(true)).unwrap();
        assert!(write.is_partial());
        assert_eq!(
            (write.units.as_slice(), write.mask.as_slice()),
            (&[0x10][..], &[0x10][..])
        );
        assert_eq!(write.apply(&[0xFF0F]).unwrap(), [0xFF1F]);
        assert!(write.apply(&[0, 0]).is_err());
        assert_eq!(flag.decode(&[0x0010]).unwrap(), Value::Uint(1));
    }

    #[test]
    fn signed_bitfields_sign_extend() {
        let bits = BitField {
            offset: 3,
            size: 5,
            storage: 1,
        };
        let field = scalar(Repr::Signed(5), 1, Some(bits));
        let write = field.encode(&Value::Int(-16)).unwrap();
        assert_eq!(write.units, [0b1000_0000]);
        assert_eq!(field.decode(&write.units).unwrap(), Value::Int(-16));
        assert!(field.encode(&Value::Int(16)).is_err());
    }
}
