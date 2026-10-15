//! Resolves C variable paths in an ELF executable to target addresses and
//! types, using the executable's DWARF debug information.
//!
//! Every variable with a fixed address is visible: globals, file-scope
//! statics, function-scope statics and the locals of stackless cores (CLA).
//! Stack and register locals are not. Paths use C syntax from a variable,
//! `block.cal[2].gain`; statics that share a name are qualified by their file
//! or function, `timer.c::ticks`, `tick::calls`.
//!
//! Sizes and offsets are in target addressable units, as DWARF reports them:
//! 16-bit words on C28x, bytes elsewhere.

mod dump;
mod dwarf;
mod error;
mod path;
mod types;
mod value;

use std::path::Path as FsPath;

pub use error::SymbolsError;
pub use path::{Path, Root, Step};
pub use types::{BitField, Encoding, Enumerator, Field, Qualifiers, Type, TypeId, TypeKind};
pub use value::Value;

/// The variables and types of one executable.
#[derive(Debug)]
pub struct Image {
    /// Width of an addressable unit: 16 on C28x, otherwise 8.
    pub unit_bits: u32,
    /// Sorted by address, then qualified name.
    pub variables: Vec<Variable>,
    /// Fixed-address variables whose type could not be modelled.
    pub skipped: Vec<Skipped>,
    types: Vec<Type>,
}

/// A variable with a fixed address.
#[derive(Clone, Debug, PartialEq)]
pub struct Variable {
    pub name: String,
    pub scope: Scope,
    pub address: u64,
    pub ty: TypeId,
    /// A function-scope variable sharing its address with another. Compilers
    /// place the locals of stackless cores (such as the C2000 CLA) in an
    /// overlaid scratchpad, so the value only means something while that
    /// function runs.
    pub overlaid: bool,
}

/// Where a variable is visible in C.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Global,
    /// A file-scope static, by source file base name.
    File(String),
    /// A function-scope variable, by function name.
    Function(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// Qualified as in [`Variable::qualified_name`].
    pub name: String,
    pub reason: String,
}

/// A resolved path.
#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    pub path: String,
    pub address: u64,
    pub ty: TypeId,
    pub bits: Option<BitField>,
}

impl Variable {
    /// The name, prefixed with `owner::` for statics.
    pub fn qualified_name(&self) -> String {
        Self::qualify(&self.scope, &self.name)
    }

    fn owner(&self) -> Option<&str> {
        match &self.scope {
            Scope::Global => None,
            Scope::File(owner) | Scope::Function(owner) => Some(owner),
        }
    }

    fn qualify(scope: &Scope, name: &str) -> String {
        match scope {
            Scope::Global => name.to_owned(),
            Scope::File(owner) | Scope::Function(owner) => format!("{owner}::{name}"),
        }
    }
}

impl Image {
    /// Reads an ELF executable built with DWARF.
    pub fn open(path: impl AsRef<FsPath>) -> Result<Self, SymbolsError> {
        let path = path.as_ref();
        let data = std::fs::read(path).map_err(|source| SymbolsError::Io {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&data)
    }

    /// Reads an ELF executable from memory.
    pub fn parse(data: &[u8]) -> Result<Self, SymbolsError> {
        dwarf::parse(data)
    }

    /// Finds a variable by name or qualified name (`owner::name`). An
    /// unqualified name prefers a global, then a unique static.
    pub fn variable(&self, name: &str) -> Result<&Variable, SymbolsError> {
        let path: Path = name.parse()?;
        if !path.steps.is_empty() {
            return Err(SymbolsError::BadPath {
                path: name.to_owned(),
                reason: "expected a variable name without members",
            });
        }
        self.find(&path.root)
    }

    fn find(&self, root: &Root) -> Result<&Variable, SymbolsError> {
        let matches: Vec<&Variable> = self
            .variables
            .iter()
            .filter(|variable| variable.name == root.name)
            .filter(|variable| root.owner.is_none() || variable.owner() == root.owner.as_deref())
            .collect();
        if root.owner.is_none()
            && let Some(global) = matches
                .iter()
                .find(|variable| variable.scope == Scope::Global)
        {
            return Ok(global);
        }
        match matches.as_slice() {
            [variable] => Ok(variable),
            [] => {
                let wanted = root.to_string();
                let suffix = format!("::{}", root.name);
                let skipped = self.skipped.iter().find(|skipped| {
                    skipped.name == wanted
                        || (root.owner.is_none() && skipped.name.ends_with(&suffix))
                });
                Err(match skipped {
                    Some(skipped) => SymbolsError::Skipped {
                        name: skipped.name.clone(),
                        reason: skipped.reason.clone(),
                    },
                    None => SymbolsError::NoVariable(wanted),
                })
            }
            candidates => Err(SymbolsError::Ambiguous {
                name: root.to_string(),
                candidates: candidates
                    .iter()
                    .map(|variable| variable.qualified_name())
                    .collect(),
            }),
        }
    }

    /// Resolves a C path such as `block.cal[2].gain` or `tick::calls`.
    pub fn lookup(&self, path: &str) -> Result<Location, SymbolsError> {
        let parsed: Path = path.parse()?;
        let variable = self.find(&parsed.root)?;
        let mut location = Location {
            path: path.to_owned(),
            address: variable.address,
            ty: variable.ty,
            bits: None,
        };
        for step in &parsed.steps {
            let ty = self.ty(location.ty);
            match step {
                Step::Field(name) => {
                    let fields = match &ty.kind {
                        TypeKind::Struct(fields) | TypeKind::Union(fields) => fields,
                        _ => {
                            return Err(SymbolsError::NotAggregate {
                                path: path.to_owned(),
                                ty: self.type_name(location.ty),
                                field: name.clone(),
                            });
                        }
                    };
                    let field =
                        fields
                            .iter()
                            .find(|field| &field.name == name)
                            .ok_or_else(|| SymbolsError::NoField {
                                path: path.to_owned(),
                                ty: self.type_name(location.ty),
                                field: name.clone(),
                            })?;
                    location.address += field.offset;
                    location.ty = field.ty;
                    location.bits = field.bits;
                }
                Step::Index(index) => {
                    let TypeKind::Array { elem, len } = ty.kind else {
                        return Err(SymbolsError::NotArray {
                            path: path.to_owned(),
                            ty: self.type_name(location.ty),
                        });
                    };
                    if let Some(len) = len
                        && *index >= len
                    {
                        return Err(SymbolsError::IndexOutOfRange {
                            path: path.to_owned(),
                            index: *index,
                            len,
                        });
                    }
                    location.address += index * self.ty(elem).size;
                    location.ty = elem;
                }
            }
        }
        Ok(location)
    }

    /// Expands the value at a path into its scalar members, in declaration
    /// order. Unions contribute every view; arrays of unknown length none.
    pub fn leaves(&self, path: &str) -> Result<Vec<Location>, SymbolsError> {
        let mut leaves = Vec::new();
        self.walk(self.lookup(path)?, &mut leaves);
        Ok(leaves)
    }

    fn walk(&self, location: Location, leaves: &mut Vec<Location>) {
        match &self.ty(location.ty).kind {
            TypeKind::Struct(fields) | TypeKind::Union(fields) => {
                for field in fields {
                    self.walk(
                        Location {
                            path: format!("{}.{}", location.path, field.name),
                            address: location.address + field.offset,
                            ty: field.ty,
                            bits: field.bits,
                        },
                        leaves,
                    );
                }
            }
            &TypeKind::Array { elem, len } => {
                let stride = self.ty(elem).size;
                for index in 0..len.unwrap_or(0) {
                    self.walk(
                        Location {
                            path: format!("{}[{index}]", location.path),
                            address: location.address + index * stride,
                            ty: elem,
                            bits: None,
                        },
                        leaves,
                    );
                }
            }
            TypeKind::Base(_) | TypeKind::Enum(_) | TypeKind::Pointer(_) => leaves.push(location),
            TypeKind::Void | TypeKind::Function | TypeKind::Unknown => {}
        }
    }
}
