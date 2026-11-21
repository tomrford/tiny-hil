//! Resolves C variable paths in an ELF executable to target addresses and
//! types, using the executable's DWARF debug information.
//!
//! Every variable with a fixed address is visible: globals, file-scope
//! statics and function-scope statics, including those of the C2000 CLA.
//! Stack and register locals are not. Paths use C syntax from a variable,
//! `block.cal[2].gain`; statics are qualified by their file or function,
//! `timer.c::ticks`, `tick::calls` (see `names.rs`).
//!
//! Sizes and offsets are in target addressable units, as DWARF reports them:
//! 16-bit words on C28x, bytes elsewhere.

mod dwarf;
mod error;
mod names;
mod path;
mod types;
mod value;

use std::path::Path as FsPath;

pub use error::SymbolsError;
pub use path::{Path, Root, Step};
pub use types::{BitField, Encoding, Enumerator, Field, Qualifiers, Type, TypeId, TypeKind};
pub use value::{Repr, Scalar, Value, Write};

/// The variables and types of one executable.
#[derive(Debug)]
pub struct Image {
    /// Width of an addressable unit: 16 on C28x, otherwise 8.
    pub unit_bits: u32,
    /// Every fixed-address variable, sorted by address, then qualified name.
    pub variables: Vec<Variable>,
    /// The sections the image places in target memory, sorted by address.
    pub sections: Vec<Section>,
    /// The names of its functions, from the ELF symbol table, sorted.
    pub functions: Vec<String>,
    types: Vec<Type>,
}

/// An allocated ELF section: code, initialised or zeroed data, the stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub address: u64,
    /// Length in addressable units.
    pub units: u64,
}

/// A variable with a fixed address.
#[derive(Clone, Debug, PartialEq)]
pub struct Variable {
    pub name: String,
    /// The compiler's own symbol, when it differs from `name`: cl2000
    /// numbers function statics, `s_hits$2`. It tells apart statics of one
    /// name in different blocks of a function.
    pub linkage_name: Option<String>,
    /// The shortest unique name in the image: `name`, `file.c::name`,
    /// `function::name` or `dir/file.c::function::name`, with the linkage
    /// name in place of `name` where only it is unique. See `names.rs`.
    pub qualified_name: String,
    pub scope: Scope,
    pub address: u64,
    /// `Err` holds why the type could not be modelled. Such variables still
    /// take part in name resolution, so a name always means the same
    /// variable.
    pub ty: Result<TypeId, String>,
}

/// Where a variable is visible in C. Files are compilation unit paths,
/// joined to the compilation directory when the compiler recorded one, with
/// `/` separators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Global,
    File { file: String },
    Function { file: String, function: String },
}

impl Scope {
    pub fn file(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::File { file } | Self::Function { file, .. } => Some(file),
        }
    }
}

/// A resolved path.
#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    pub path: String,
    pub address: u64,
    pub ty: TypeId,
    pub bits: Option<BitField>,
    /// Whether the value is `const`: its own type is, or a struct or array
    /// it sits in. Such values usually live in flash.
    pub is_const: bool,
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

    /// Finds a variable by name or by any qualified form that is unique
    /// (`file.c::name`, `function::name`, `file.c::function::name`). An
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
            .filter(|variable| {
                variable.name == root.name
                    || variable.linkage_name.as_deref() == Some(root.name.as_str())
            })
            .filter(|variable| names::owners_match(&variable.scope, &root.owners))
            .collect();
        if root.owners.is_empty()
            && let Some(global) = matches
                .iter()
                .find(|variable| variable.scope == Scope::Global)
        {
            return Ok(global);
        }
        match matches.as_slice() {
            [variable] => Ok(variable),
            [] => Err(SymbolsError::NoVariable(root.to_string())),
            candidates => Err(SymbolsError::Ambiguous {
                name: root.to_string(),
                candidates: candidates
                    .iter()
                    .map(|variable| variable.qualified_name.clone())
                    .collect(),
            }),
        }
    }

    /// Resolves a C path such as `block.cal[2].gain` or `tick::calls`.
    ///
    /// Indexing an array of unknown length (a flexible array member) is not
    /// bounds-checked, as in C.
    pub fn lookup(&self, path: &str) -> Result<Location, SymbolsError> {
        let parsed: Path = path.parse()?;
        let variable = self.find(&parsed.root)?;
        let ty = variable
            .ty
            .clone()
            .map_err(|reason| SymbolsError::Skipped {
                name: variable.qualified_name.clone(),
                reason,
            })?;
        let overflow = || SymbolsError::AddressOverflow {
            path: path.to_owned(),
        };
        let mut location = Location {
            path: path.to_owned(),
            address: variable.address,
            ty,
            bits: None,
            is_const: self.ty(ty).qualifiers.is_const,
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
                    location.address = location
                        .address
                        .checked_add(field.offset)
                        .ok_or_else(overflow)?;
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
                    location.address = index
                        .checked_mul(self.ty(elem).size)
                        .and_then(|offset| location.address.checked_add(offset))
                        .ok_or_else(overflow)?;
                    location.ty = elem;
                }
            }
            location.is_const |= self.ty(location.ty).qualifiers.is_const;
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
                            is_const: location.is_const || self.ty(field.ty).qualifiers.is_const,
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
                            is_const: location.is_const || self.ty(elem).qualifiers.is_const,
                        },
                        leaves,
                    );
                }
            }
            TypeKind::Base(_) | TypeKind::Enum { .. } | TypeKind::Pointer(_) => {
                leaves.push(location)
            }
            TypeKind::Void | TypeKind::Function | TypeKind::Unknown => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variable(name: &str, scope: Scope, ty: Result<TypeId, String>) -> Variable {
        Variable {
            name: name.to_owned(),
            linkage_name: None,
            qualified_name: String::new(),
            scope,
            address: 0x100,
            ty,
        }
    }

    fn image(variables: Vec<Variable>, types: Vec<Type>) -> Image {
        let mut variables = variables;
        names::qualify(&mut variables);
        Image {
            unit_bits: 16,
            variables,
            sections: Vec::new(),
            functions: Vec::new(),
            types,
        }
    }

    fn base(size: u64) -> Type {
        Type {
            name: Some("u16".to_owned()),
            size,
            qualifiers: Qualifiers::default(),
            kind: TypeKind::Base(Encoding::Unsigned),
        }
    }

    #[test]
    fn unsupported_variables_keep_their_names() {
        let image = image(
            vec![
                variable(
                    "shared",
                    Scope::Global,
                    Err("unsupported DWARF tag".to_owned()),
                ),
                variable(
                    "shared",
                    Scope::Function {
                        file: "a.c".to_owned(),
                        function: "f".to_owned(),
                    },
                    Ok(TypeId(0)),
                ),
            ],
            vec![base(1)],
        );
        // The unqualified name means the global, even though it cannot be used.
        let err = image.lookup("shared").expect_err("global is unsupported");
        assert!(
            matches!(err, SymbolsError::Skipped { ref name, .. } if name == "shared"),
            "{err}"
        );
        assert!(image.lookup("f::shared").is_ok());
    }

    /// `const struct cfg_t g_cfg` and `const struct cfg_t g_cfgs[2]`: DWARF
    /// puts `const` on the struct, not on its members.
    #[test]
    fn const_reaches_members_and_elements() {
        let cfg = Type {
            name: Some("cfg_t".to_owned()),
            size: 1,
            qualifiers: Qualifiers {
                is_const: true,
                is_volatile: false,
            },
            kind: TypeKind::Struct(vec![Field {
                name: "gain".to_owned(),
                offset: 0,
                ty: TypeId(0),
                bits: None,
            }]),
        };
        let cfgs = Type {
            name: None,
            size: 2,
            qualifiers: Qualifiers::default(),
            kind: TypeKind::Array {
                elem: TypeId(1),
                len: Some(2),
            },
        };
        let image = image(
            vec![
                variable("g_cfg", Scope::Global, Ok(TypeId(1))),
                variable("g_cfgs", Scope::Global, Ok(TypeId(2))),
                variable("g_var", Scope::Global, Ok(TypeId(0))),
            ],
            vec![base(1), cfg, cfgs],
        );
        for path in ["g_cfg.gain", "g_cfgs[1].gain"] {
            assert!(image.lookup(path).unwrap().is_const, "{path}");
            assert!(image.resolve(path).unwrap().is_const, "{path}");
        }
        assert!(!image.lookup("g_cfgs").unwrap().is_const);
        assert!(!image.resolve("g_var").unwrap().is_const);
        let leaves = image.leaves("g_cfgs").unwrap();
        assert_eq!(leaves.len(), 2);
        assert!(leaves.iter().all(|leaf| leaf.is_const));
    }

    #[test]
    fn unknown_lengths_index_without_overflow() {
        let flexible = Type {
            name: None,
            size: 0,
            qualifiers: Qualifiers::default(),
            kind: TypeKind::Array {
                elem: TypeId(0),
                len: None,
            },
        };
        let image = image(
            vec![variable("buf", Scope::Global, Ok(TypeId(1)))],
            vec![base(1), flexible],
        );
        assert_eq!(image.lookup("buf[5]").unwrap().address, 0x105);
        let err = image.lookup("buf[18446744073709551615]").unwrap_err();
        assert!(matches!(err, SymbolsError::AddressOverflow { .. }), "{err}");
        assert!(image.leaves("buf").unwrap().is_empty());
    }
}
