use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SymbolsError {
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("not a readable ELF file: {0}")]
    Elf(#[from] object::Error),

    #[error("malformed DWARF: {0}")]
    Dwarf(#[from] gimli::Error),

    #[error("not an ELF executable")]
    NotElf,

    #[error("big-endian targets are not supported")]
    BigEndian,

    #[error("no DWARF debug info (build with --symdebug:dwarf)")]
    NoDebugInfo,

    #[error("unsupported DWARF tag {tag} at {offset:#x}")]
    UnsupportedTag { tag: String, offset: usize },

    #[error("type at {offset:#x} contains itself")]
    CyclicType { offset: usize },

    #[error("unresolvable type reference at {offset:#x}")]
    BadTypeRef { offset: usize },

    #[error("bitfield at {offset:#x} does not fit its storage unit")]
    BadBitfield { offset: usize },

    #[error("type at {offset:#x} is too large")]
    SizeOverflow { offset: usize },

    /// A type that failed before, cached by the reader.
    #[error("{0}")]
    Unsupported(String),

    #[error("invalid path {path:?}: {reason}")]
    BadPath { path: String, reason: &'static str },

    #[error("no variable {0:?}")]
    NoVariable(String),

    #[error("{name} was skipped: {reason}")]
    Skipped { name: String, reason: String },

    #[error("{name:?} is ambiguous: {}", candidates.join(", "))]
    Ambiguous {
        name: String,
        candidates: Vec<String>,
    },

    #[error("{path}: {ty} has no field {field:?}")]
    NoField {
        path: String,
        ty: String,
        field: String,
    },

    #[error("{path}: .{field} on non-struct {ty}")]
    NotAggregate {
        path: String,
        ty: String,
        field: String,
    },

    #[error("{path}: index on non-array {ty}")]
    NotArray { path: String, ty: String },

    #[error("{path}: index {index} out of range [0,{len})")]
    IndexOutOfRange { path: String, index: u64, len: u64 },

    #[error("{path}: address overflows")]
    AddressOverflow { path: String },

    #[error("{path}: {ty} is not a scalar")]
    NotScalar { path: String, ty: String },

    #[error("{path}: need {need} units, got {got}")]
    UnitCount {
        path: String,
        need: usize,
        got: usize,
    },

    #[error("{path}: unsupported {bits}-bit float")]
    FloatWidth { path: String, bits: u32 },

    #[error("{path}: {value} out of range for {ty} ({min}..={max})")]
    OutOfRange {
        path: String,
        ty: String,
        value: String,
        min: String,
        max: String,
    },

    #[error("{path}: {value} is not an integer")]
    NotInteger { path: String, value: f64 },

    #[error("{path}: {ty} has no enumerator {name:?} (has {names})")]
    NoEnumerator {
        path: String,
        ty: String,
        name: String,
        names: String,
    },

    #[error("{path}: cannot store {value} in {ty}")]
    Mismatch {
        path: String,
        ty: String,
        value: String,
    },
}
