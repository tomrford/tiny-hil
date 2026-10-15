//! A line-oriented listing of every variable and scalar leaf, for regression
//! tests and for comparing against other implementations.
//!
//! ```text
//! var <qualified name>  <global|file|function>  <address>  <size>[  overlaid]
//!   <leaf path>  <address>  <size>  <bit offset>:<bit size>  <class>
//! skip <qualified name>
//! ```
//!
//! Fields are tab-separated. Addresses are hex, sizes in addressable units.
//! The class is one of unsigned, signed, float, bool, enum or pointer.

use std::fmt::Write;

use super::{Encoding, Image, Location, Scope, TypeKind};

impl Image {
    pub fn dump(&self) -> String {
        let mut out = String::new();
        for variable in &self.variables {
            let Ok(ty) = variable.ty else {
                continue;
            };
            let scope = match variable.scope {
                Scope::Global => "global",
                Scope::File { .. } => "file",
                Scope::Function { .. } => "function",
            };
            let name = variable.qualified_name.clone();
            let _ = write!(
                out,
                "var {name}\t{scope}\t{:#x}\t{}",
                variable.address,
                self.ty(ty).size
            );
            out.push_str(if variable.overlaid {
                "\toverlaid\n"
            } else {
                "\n"
            });
            // Walked from the variable, not looked up by name: qualified
            // names can collide (same-named files in different directories).
            let mut leaves = Vec::new();
            let root = Location {
                path: name,
                address: variable.address,
                ty,
                bits: None,
            };
            self.walk(root, &mut leaves);
            for leaf in leaves {
                let ty = self.ty(leaf.ty);
                let class = match ty.kind {
                    TypeKind::Base(Encoding::Unsigned) => "unsigned",
                    TypeKind::Base(Encoding::Signed) => "signed",
                    TypeKind::Base(Encoding::Float) => "float",
                    TypeKind::Base(Encoding::Bool) => "bool",
                    TypeKind::Enum { .. } => "enum",
                    _ => "pointer",
                };
                let (bit_offset, bit_size) =
                    leaf.bits.map_or((0, 0), |bits| (bits.offset, bits.size));
                let _ = writeln!(
                    out,
                    "  {}\t{:#x}\t{}\t{bit_offset}:{bit_size}\t{class}",
                    leaf.path, leaf.address, ty.size
                );
            }
        }
        for variable in &self.variables {
            if variable.ty.is_err() {
                let _ = writeln!(out, "skip {}", variable.qualified_name);
            }
        }
        out
    }
}
