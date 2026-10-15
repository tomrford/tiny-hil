//! Builds an [`Image`] from an ELF executable's DWARF.
//!
//! Types are built into an arena on demand, starting from each variable.
//! Value edges (members, array elements, typedef targets) are built
//! immediately; they cannot form cycles in C. Pointer targets are only
//! allocated an id and built afterwards, which is what lets self-referential
//! structs terminate.

use std::collections::HashMap;

use gimli::{
    AttributeValue, DebugTypeSignature, DebuggingInformationEntry, EndianSlice, LittleEndian, Unit,
    UnitOffset, UnitType, constants as dw,
};
use object::read::elf::FileHeader;
use object::{Object, ObjectSection};

use super::types::{BitField, Encoding, Enumerator, Field, Qualifiers, Type, TypeId, TypeKind};
use super::{Image, Scope, Skipped, SymbolsError, Variable, names};

type Reader<'data> = EndianSlice<'data, LittleEndian>;
type Entry<'data> = DebuggingInformationEntry<Reader<'data>>;

/// A type entry: index into the unit list, offset within that unit.
type Key = (usize, UnitOffset);

/// First tag in the DWARF vendor range. TI uses vendor tags (0x4080) to wrap
/// a real type like a qualifier, e.g. for CLA message RAM.
const DW_TAG_LO_USER: u16 = 0x4080;

pub(super) fn parse(data: &[u8]) -> Result<Image, SymbolsError> {
    let file = object::File::parse(data)?;
    let machine = match &file {
        object::File::Elf32(elf) => elf.elf_header().e_machine(elf.endian()),
        object::File::Elf64(elf) => elf.elf_header().e_machine(elf.endian()),
        _ => return Err(SymbolsError::NotElf),
    };
    if !file.is_little_endian() {
        return Err(SymbolsError::BigEndian);
    }
    if file.section_by_name(".debug_info").is_none() {
        return Err(SymbolsError::NoDebugInfo);
    }
    let unit_bits = if machine == object::elf::EM_TI_C2000 {
        16
    } else {
        8
    };
    let dwarf = gimli::Dwarf::load(|id| -> Result<Reader<'_>, SymbolsError> {
        let data = match file.section_by_name(id.name()) {
            Some(section) => section.data()?,
            None => &[],
        };
        Ok(EndianSlice::new(data, LittleEndian))
    })?;

    // Compilation units first, then DWARF 4 type units (.debug_types). TI's
    // cl2000 emits type units for --symdebug:dwarf_version=4, and its
    // precompiled runtime library uses them even in DWARF 3 images.
    let mut units = Vec::new();
    let mut headers = dwarf.units();
    while let Some(header) = headers.next()? {
        units.push(dwarf.unit(header)?);
    }
    let mut headers = dwarf.type_units();
    while let Some(header) = headers.next()? {
        units.push(dwarf.unit(header)?);
    }
    let mut signatures = HashMap::new();
    for (index, unit) in units.iter().enumerate() {
        if let UnitType::Type {
            type_signature,
            type_offset,
        } = unit.header.type_()
        {
            signatures.insert(type_signature, (index, type_offset));
        }
    }

    let mut builder = Builder::new(&dwarf, &units, signatures, unit_bits);
    let mut variables = Vec::new();
    let mut skipped = Vec::new();
    for candidate in builder.candidates()? {
        let unit = &units[candidate.unit];
        let entry = unit.entry(candidate.offset)?;
        let Some(name) = builder.name(candidate.unit, &entry)? else {
            continue;
        };
        let Some(address) = fixed_address(&entry, unit.header.address_size()) else {
            continue;
        };
        match builder.type_of(candidate.unit, &entry) {
            Ok(ty) => variables.push(Variable {
                name,
                qualified_name: String::new(),
                scope: candidate.scope,
                address,
                ty,
                overlaid: false,
            }),
            Err(err) => skipped.push(Skipped {
                name,
                qualified_name: String::new(),
                scope: candidate.scope,
                reason: err.to_string(),
            }),
        }
    }
    builder.finish();
    names::qualify(&mut variables, &mut skipped);

    let mut sharing: HashMap<u64, usize> = HashMap::new();
    for variable in &variables {
        *sharing.entry(variable.address).or_default() += 1;
    }
    for variable in &mut variables {
        variable.overlaid =
            matches!(variable.scope, Scope::Function { .. }) && sharing[&variable.address] > 1;
    }
    variables.sort_by(|a, b| {
        a.address
            .cmp(&b.address)
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
    });

    Ok(Image {
        unit_bits,
        variables,
        skipped,
        types: builder.types,
    })
}

struct Candidate {
    unit: usize,
    offset: UnitOffset,
    scope: Scope,
}

/// The address of a `DW_OP_addr <address>` location. Stack, register and
/// location-list variables have no stable address and return `None`.
fn fixed_address(entry: &Entry<'_>, address_size: u8) -> Option<u64> {
    let Some(AttributeValue::Exprloc(expression)) = entry.attr_value(dw::DW_AT_location) else {
        return None;
    };
    let bytes = expression.0.slice();
    let (&op, address) = bytes.split_first()?;
    if op != dw::DW_OP_addr.0 || address.len() != usize::from(address_size) {
        return None;
    }
    Some(
        address
            .iter()
            .rev()
            .fold(0, |value, &byte| value << 8 | u64::from(byte)),
    )
}

/// A compilation unit path with `/` separators; TI writes backslashes on
/// Windows.
fn unit_path(path: &str) -> String {
    path.replace('\\', "/")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Pending,
    Building,
    Done,
}

struct Builder<'a, 'data> {
    dwarf: &'a gimli::Dwarf<Reader<'data>>,
    units: &'a [Unit<Reader<'data>>],
    signatures: HashMap<DebugTypeSignature, Key>,
    unit_bits: u32,
    types: Vec<Type>,
    states: Vec<State>,
    ids: HashMap<Key, TypeId>,
    /// Allocated but not yet built: pointer targets, and types whose build
    /// failed.
    queue: Vec<(Key, TypeId)>,
    void: TypeId,
}

impl<'a, 'data> Builder<'a, 'data> {
    fn new(
        dwarf: &'a gimli::Dwarf<Reader<'data>>,
        units: &'a [Unit<Reader<'data>>],
        signatures: HashMap<DebugTypeSignature, Key>,
        unit_bits: u32,
    ) -> Self {
        Self {
            dwarf,
            units,
            signatures,
            unit_bits,
            types: vec![Type::void()],
            states: vec![State::Done],
            ids: HashMap::new(),
            queue: Vec::new(),
            void: TypeId(0),
        }
    }

    /// Builds the queued types. Those that still fail become
    /// [`TypeKind::Unknown`]: they are only reachable through pointers.
    fn finish(&mut self) {
        while let Some((key, id)) = self.queue.pop() {
            if self.states[id.0] == State::Pending && self.build(key).is_err() {
                self.types[id.0] = Type {
                    name: None,
                    size: 0,
                    qualifiers: Qualifiers::default(),
                    kind: TypeKind::Unknown,
                };
                self.states[id.0] = State::Done;
            }
        }
    }

    /// Every `DW_TAG_variable` in the compilation units, with its C scope.
    fn candidates(&self) -> Result<Vec<Candidate>, SymbolsError> {
        let mut found = Vec::new();
        for (index, unit) in self.units.iter().enumerate() {
            if !matches!(unit.header.type_(), UnitType::Compilation) {
                continue;
            }
            let file = match &unit.name {
                Some(name) => unit_path(&name.to_string_lossy()),
                None => String::new(),
            };
            // Enclosing entries with children, innermost last: (depth, function name).
            let mut enclosing: Vec<(isize, Option<String>)> = Vec::new();
            let mut cursor = unit.entries();
            while let Some(entry) = cursor.next_dfs()? {
                let depth = entry.depth();
                while enclosing.last().is_some_and(|(d, _)| *d >= depth) {
                    enclosing.pop();
                }
                if entry.tag() == dw::DW_TAG_variable {
                    let function = enclosing
                        .iter()
                        .rev()
                        .find_map(|(_, function)| function.clone());
                    let external = matches!(
                        entry.attr_value(dw::DW_AT_external),
                        Some(AttributeValue::Flag(true))
                    );
                    let scope = match function {
                        Some(function) => Scope::Function {
                            file: file.clone(),
                            function,
                        },
                        None if external => Scope::Global,
                        None => Scope::File { file: file.clone() },
                    };
                    found.push(Candidate {
                        unit: index,
                        offset: entry.offset(),
                        scope,
                    });
                }
                if entry.has_children() {
                    let function = if entry.tag() == dw::DW_TAG_subprogram {
                        Some(self.name(index, entry)?.unwrap_or_default())
                    } else {
                        None
                    };
                    enclosing.push((depth, function));
                }
            }
        }
        Ok(found)
    }

    fn name(&self, unit: usize, entry: &Entry<'data>) -> Result<Option<String>, SymbolsError> {
        let Some(value) = entry.attr_value(dw::DW_AT_name) else {
            return Ok(None);
        };
        let name = self.dwarf.attr_string(&self.units[unit], value)?;
        Ok(Some(name.to_string_lossy().into_owned()))
    }

    /// Resolves `DW_AT_type`; `None` means void.
    fn reference(&self, unit: usize, entry: &Entry<'data>) -> Result<Option<Key>, SymbolsError> {
        let bad = || SymbolsError::BadTypeRef {
            offset: self.section_offset((unit, entry.offset())),
        };
        match entry.attr_value(dw::DW_AT_type) {
            None => Ok(None),
            Some(AttributeValue::UnitRef(offset)) => Ok(Some((unit, offset))),
            Some(AttributeValue::DebugInfoRef(offset)) => self
                .units
                .iter()
                .enumerate()
                .find_map(|(index, unit)| Some((index, offset.to_unit_offset(&unit.header)?)))
                .map(Some)
                .ok_or_else(bad),
            Some(AttributeValue::DebugTypesRef(signature)) => self
                .signatures
                .get(&signature)
                .copied()
                .map(Some)
                .ok_or_else(bad),
            Some(_) => Err(bad()),
        }
    }

    fn type_of(&mut self, unit: usize, entry: &Entry<'data>) -> Result<TypeId, SymbolsError> {
        match self.reference(unit, entry)? {
            None => Ok(self.void),
            Some(key) => self.build(key),
        }
    }

    /// The id for key, allocating and queueing it on first sight.
    fn id(&mut self, key: Key) -> TypeId {
        if let Some(&id) = self.ids.get(&key) {
            return id;
        }
        let id = self.push(Type::void(), State::Pending);
        self.ids.insert(key, id);
        self.queue.push((key, id));
        id
    }

    fn push(&mut self, ty: Type, state: State) -> TypeId {
        self.types.push(ty);
        self.states.push(state);
        TypeId(self.types.len() - 1)
    }

    fn build(&mut self, key: Key) -> Result<TypeId, SymbolsError> {
        let id = self.id(key);
        match self.states[id.0] {
            State::Done => return Ok(id),
            State::Building => {
                return Err(SymbolsError::CyclicType {
                    offset: self.section_offset(key),
                });
            }
            State::Pending => {}
        }
        self.states[id.0] = State::Building;
        match self.make(key) {
            Ok(ty) => {
                self.types[id.0] = ty;
                self.states[id.0] = State::Done;
                Ok(id)
            }
            Err(err) => {
                self.states[id.0] = State::Pending;
                Err(err)
            }
        }
    }

    fn make(&mut self, key: Key) -> Result<Type, SymbolsError> {
        let (unit, offset) = key;
        let units = self.units;
        let entry = units[unit].entry(offset)?;
        let name = self.name(unit, &entry)?;
        let size = entry
            .attr_value(dw::DW_AT_byte_size)
            .and_then(|value| value.udata_value());
        let mut ty = Type {
            name,
            size: size.unwrap_or(0),
            qualifiers: Qualifiers::default(),
            kind: TypeKind::Void,
        };
        let tag = entry.tag();
        match tag {
            dw::DW_TAG_base_type => {
                ty.kind = TypeKind::Base(match entry.attr_value(dw::DW_AT_encoding) {
                    Some(AttributeValue::Encoding(dw::DW_ATE_boolean)) => Encoding::Bool,
                    Some(AttributeValue::Encoding(dw::DW_ATE_float)) => Encoding::Float,
                    Some(AttributeValue::Encoding(dw::DW_ATE_signed | dw::DW_ATE_signed_char)) => {
                        Encoding::Signed
                    }
                    _ => Encoding::Unsigned,
                });
            }
            dw::DW_TAG_typedef
            | dw::DW_TAG_const_type
            | dw::DW_TAG_volatile_type
            | dw::DW_TAG_restrict_type => {
                let inner = self.type_of(unit, &entry)?;
                let name = ty.name;
                ty = self.types[inner.0].clone();
                match tag {
                    dw::DW_TAG_typedef => ty.name = name,
                    dw::DW_TAG_const_type => ty.qualifiers.is_const = true,
                    dw::DW_TAG_volatile_type => ty.qualifiers.is_volatile = true,
                    _ => {}
                }
            }
            _ if tag.0 >= DW_TAG_LO_USER => {
                let inner = self.type_of(unit, &entry)?;
                ty = self.types[inner.0].clone();
            }
            dw::DW_TAG_pointer_type => {
                let target = match self.reference(unit, &entry)? {
                    None => self.void,
                    Some(key) => self.id(key),
                };
                ty.kind = TypeKind::Pointer(target);
                if size.is_none() {
                    // TI's compilers omit DW_AT_byte_size on pointers.
                    let bits = u64::from(units[unit].header.address_size()) * 8;
                    ty.size = bits / u64::from(self.unit_bits);
                }
            }
            dw::DW_TAG_structure_type | dw::DW_TAG_union_type => {
                let mut fields = Vec::new();
                for child in self.children(key)? {
                    if child.tag() == dw::DW_TAG_member {
                        fields.push(self.field(unit, &child)?);
                    }
                }
                ty.kind = if tag == dw::DW_TAG_union_type {
                    TypeKind::Union(fields)
                } else {
                    TypeKind::Struct(fields)
                };
            }
            dw::DW_TAG_array_type => {
                let mut elem = self.type_of(unit, &entry)?;
                let mut dims = Vec::new();
                for child in self.children(key)? {
                    if child.tag() == dw::DW_TAG_subrange_type {
                        dims.push(subrange_len(&child));
                    }
                }
                if dims.is_empty() {
                    dims.push(None);
                }
                // Innermost dimension first, so a[i][j] is an array of arrays.
                for &len in dims[1..].iter().rev() {
                    let size = len.unwrap_or(0) * self.types[elem.0].size;
                    elem = self.push(
                        Type {
                            name: None,
                            size,
                            qualifiers: Qualifiers::default(),
                            kind: TypeKind::Array { elem, len },
                        },
                        State::Done,
                    );
                }
                ty.size = dims[0].unwrap_or(0) * self.types[elem.0].size;
                ty.kind = TypeKind::Array { elem, len: dims[0] };
            }
            dw::DW_TAG_enumeration_type => {
                let mut enumerators = Vec::new();
                for child in self.children(key)? {
                    if child.tag() == dw::DW_TAG_enumerator {
                        enumerators.push(Enumerator {
                            name: self.name(unit, &child)?.unwrap_or_default(),
                            value: child
                                .attr_value(dw::DW_AT_const_value)
                                .and_then(|value| value.sdata_value())
                                .unwrap_or(0),
                        });
                    }
                }
                ty.kind = TypeKind::Enum(enumerators);
            }
            dw::DW_TAG_subroutine_type => ty.kind = TypeKind::Function,
            dw::DW_TAG_unspecified_type => ty.kind = TypeKind::Void,
            _ => {
                return Err(SymbolsError::UnsupportedTag {
                    tag: tag.to_string(),
                    offset: self.section_offset(key),
                });
            }
        }
        Ok(ty)
    }

    fn field(&mut self, unit: usize, entry: &Entry<'data>) -> Result<Field, SymbolsError> {
        let at = self.section_offset((unit, entry.offset()));
        let name = self.name(unit, entry)?.unwrap_or_default();
        let mut offset = match entry.attr_value(dw::DW_AT_data_member_location) {
            None => 0,
            Some(AttributeValue::Udata(offset)) => offset,
            // DWARF 2 style: DW_OP_plus_uconst <uleb128>.
            Some(AttributeValue::Exprloc(expression)) => match expression.0.slice() {
                [op, uleb @ ..] if *op == dw::DW_OP_plus_uconst.0 => uleb128(uleb),
                _ => return Err(SymbolsError::BadTypeRef { offset: at }),
            },
            Some(_) => return Err(SymbolsError::BadTypeRef { offset: at }),
        };
        let ty = self.type_of(unit, entry)?;
        let constant = |name| entry.attr_value(name).and_then(|value| value.udata_value());
        let Some(bit_size) = constant(dw::DW_AT_bit_size) else {
            return Ok(Field {
                name,
                offset,
                ty,
                bits: None,
            });
        };
        let unit_bits = u64::from(self.unit_bits);
        let storage_units = constant(dw::DW_AT_byte_size).unwrap_or(self.types[ty.0].size);
        let storage_bits = storage_units * unit_bits;
        if storage_bits == 0 {
            return Err(SymbolsError::StraddlingBitfield { offset: at });
        }
        let lsb = if let Some(data_bit_offset) = constant(dw::DW_AT_data_bit_offset) {
            // DWARF 4: bits from the start of the aggregate. Normalised to
            // the storage unit holding the field.
            let storage = data_bit_offset / storage_bits;
            offset = storage * storage_units;
            data_bit_offset - storage * storage_bits
        } else if let Some(bit_offset) = constant(dw::DW_AT_bit_offset) {
            // DWARF 2/3: bits from the most significant bit of the storage.
            storage_bits
                .checked_sub(bit_offset + bit_size)
                .ok_or(SymbolsError::StraddlingBitfield { offset: at })?
        } else {
            0
        };
        if lsb + bit_size > storage_bits {
            return Err(SymbolsError::StraddlingBitfield { offset: at });
        }
        Ok(Field {
            name,
            offset,
            ty,
            bits: Some(BitField {
                offset: lsb as u32,
                size: bit_size as u32,
            }),
        })
    }

    /// The direct children of a type entry.
    fn children(&self, (unit, offset): Key) -> Result<Vec<Entry<'data>>, SymbolsError> {
        let mut tree = self.units[unit].entries_tree(Some(offset))?;
        let mut children = tree.root()?.children();
        let mut entries = Vec::new();
        while let Some(child) = children.next()? {
            entries.push(child.entry().clone());
        }
        Ok(entries)
    }

    fn section_offset(&self, (unit, offset): Key) -> usize {
        offset.to_unit_section_offset(&self.units[unit].header).0
    }
}

/// Length of an array dimension: `DW_AT_count`, or `DW_AT_upper_bound` + 1
/// (C arrays start at 0). `None` for flexible or unknown bounds.
fn subrange_len(entry: &Entry<'_>) -> Option<u64> {
    if let Some(count) = entry
        .attr_value(dw::DW_AT_count)
        .and_then(|value| value.udata_value())
    {
        return Some(count);
    }
    let upper = entry.attr_value(dw::DW_AT_upper_bound)?;
    match upper {
        AttributeValue::Sdata(value) => u64::try_from(value).ok().map(|value| value + 1),
        other => other.udata_value().map(|value| value + 1),
    }
}

fn uleb128(bytes: &[u8]) -> u64 {
    let mut value = 0;
    for (index, byte) in bytes.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            break;
        }
    }
    value
}
