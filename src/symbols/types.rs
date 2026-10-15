//! The C type model, independent of DWARF.

use std::fmt::Write;

use super::Image;

/// Index of a type in its [`Image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeId(pub(super) usize);

/// A C type. Typedefs, qualifiers and TI's vendor wrapper tags are folded in:
/// a typedef contributes its name, `const` and `volatile` set flags.
#[derive(Clone, Debug, PartialEq)]
pub struct Type {
    pub name: Option<String>,
    /// Addressable units: 16-bit words on C28x, bytes elsewhere.
    pub size: u64,
    pub qualifiers: Qualifiers,
    pub kind: TypeKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Qualifiers {
    pub is_const: bool,
    pub is_volatile: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TypeKind {
    Void,
    Base(Encoding),
    Enum(Vec<Enumerator>),
    Pointer(TypeId),
    /// Multi-dimensional arrays are arrays of arrays. `len` is `None` for
    /// flexible or unknown bounds.
    Array {
        elem: TypeId,
        len: Option<u64>,
    },
    Struct(Vec<Field>),
    Union(Vec<Field>),
    Function,
    /// A type the reader could not model. Only reachable through pointers;
    /// variables of such a type are skipped instead.
    Unknown,
}

/// How a base type's bits are interpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Unsigned,
    Signed,
    Float,
    Bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enumerator {
    pub name: String,
    pub value: i64,
}

/// A struct or union member.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub name: String,
    /// Addressable units from the start of the aggregate.
    pub offset: u64,
    pub ty: TypeId,
    pub bits: Option<BitField>,
}

/// Position of a bitfield inside its storage unit: the `ty.size` units at the
/// field's offset, assembled little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitField {
    /// From the least significant bit.
    pub offset: u32,
    pub size: u32,
}

impl Type {
    /// Values of scalar types are read and written whole.
    pub fn is_scalar(&self) -> bool {
        matches!(
            self.kind,
            TypeKind::Base(_) | TypeKind::Enum(_) | TypeKind::Pointer(_)
        )
    }

    pub(super) fn void() -> Self {
        Self {
            name: Some("void".to_owned()),
            size: 0,
            qualifiers: Qualifiers::default(),
            kind: TypeKind::Void,
        }
    }
}

impl Image {
    pub fn ty(&self, id: TypeId) -> &Type {
        &self.types[id.0]
    }

    /// The type as C would spell it, e.g. `volatile block_t`, `const u16 *`
    /// or `f32[2][3]`.
    pub fn type_name(&self, id: TypeId) -> String {
        let ty = self.ty(id);
        let mut out = String::new();
        if ty.qualifiers.is_const {
            out.push_str("const ");
        }
        if ty.qualifiers.is_volatile {
            out.push_str("volatile ");
        }
        match (&ty.kind, &ty.name) {
            (TypeKind::Pointer(target), None) => {
                let _ = write!(out, "{} *", self.type_name(*target));
            }
            (TypeKind::Array { .. }, None) => {
                let mut inner = id;
                let mut dims = String::new();
                while let TypeKind::Array { elem, len } = &self.ty(inner).kind {
                    match len {
                        Some(len) => {
                            let _ = write!(dims, "[{len}]");
                        }
                        None => dims.push_str("[]"),
                    }
                    inner = *elem;
                }
                let _ = write!(out, "{}{dims}", self.type_name(inner));
            }
            (_, Some(name)) => out.push_str(name),
            (kind, None) => out.push_str(match kind {
                TypeKind::Void => "void",
                TypeKind::Base(_) => "base",
                TypeKind::Enum(_) => "enum",
                TypeKind::Struct(_) => "struct",
                TypeKind::Union(_) => "union",
                TypeKind::Function => "function",
                TypeKind::Pointer(_) | TypeKind::Array { .. } | TypeKind::Unknown => "?",
            }),
        }
        out
    }
}
