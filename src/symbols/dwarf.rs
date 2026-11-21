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
use object::{Object, ObjectSection, ObjectSymbol, SymbolKind};

use super::types::{BitField, Encoding, Enumerator, Field, Qualifiers, Type, TypeId, TypeKind};
use super::{Image, Scope, Section, SymbolsError, Variable, names};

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
    for candidate in builder.candidates()? {
        let unit = &units[candidate.unit];
        let entry = unit.entry(candidate.offset)?;
        let Some(name) = builder.name(candidate.unit, &entry)? else {
            continue;
        };
        let linkage_name = builder.string(candidate.unit, &entry, dw::DW_AT_linkage_name)?;
        // cl2000 gives every function static a linkage name (`calls$1`).
        // Function-scope variables without one are the locals and arguments
        // of a stackless core (the CLA), placed in a scratchpad that other
        // functions overlay: only meaningful while their function runs.
        if matches!(candidate.scope, Scope::Function { .. }) && linkage_name.is_none() {
            continue;
        }
        let linkage_name = linkage_name.filter(|linkage| *linkage != name);
        let Some(address) = fixed_address(&entry, unit.header.address_size()) else {
            continue;
        };
        variables.push(Variable {
            name,
            linkage_name,
            qualified_name: String::new(),
            scope: candidate.scope,
            address,
            ty: builder
                .type_of(candidate.unit, &entry)
                .map_err(|err| err.to_string()),
        });
    }
    let types = builder.finish();
    names::qualify(&mut variables);
    variables.sort_by(|a, b| {
        a.address
            .cmp(&b.address)
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
    });

    Ok(Image {
        unit_bits,
        variables,
        sections: sections(&file, unit_bits)?,
        functions: functions(&file),
        types,
    })
}

/// Function names from the ELF symbol table.
fn functions(file: &object::File<'_>) -> Vec<String> {
    let mut names: Vec<String> = file
        .symbols()
        .filter(|symbol| symbol.kind() == SymbolKind::Text)
        .filter_map(|symbol| symbol.name().ok().map(str::to_owned))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Allocated, non-empty sections. ELF section addresses are in addressable
/// units but sizes are in bytes, also on C28x.
fn sections(file: &object::File<'_>, unit_bits: u32) -> Result<Vec<Section>, SymbolsError> {
    let unit_bytes = u64::from(unit_bits / 8);
    let mut sections = Vec::new();
    for section in file.sections() {
        let object::SectionFlags::Elf { sh_flags, .. } = section.flags() else {
            continue;
        };
        let units = section.size() / unit_bytes;
        if sh_flags.0 & object::elf::SHF_ALLOC.0 == 0 || units == 0 {
            continue;
        }
        sections.push(Section {
            name: section.name()?.to_owned(),
            address: section.address(),
            units,
        });
    }
    sections.sort_by_key(|section| section.address);
    Ok(sections)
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

/// A compilation unit's source file: its name joined to the compilation
/// directory unless already absolute, with `.` and `..` resolved and `/`
/// separators (TI writes backslashes on Windows). The same file name
/// compiled from two directories stays two files.
fn unit_file(comp_dir: Option<&str>, name: &str) -> String {
    let name = name.replace('\\', "/");
    let absolute = name.starts_with('/') || name.as_bytes().get(1) == Some(&b':');
    let path = match comp_dir {
        Some(dir) if !absolute && !dir.is_empty() => format!("{}/{name}", dir.replace('\\', "/")),
        _ => name,
    };
    let mut components: Vec<&str> = Vec::new();
    for (index, component) in path.split('/').enumerate() {
        match component {
            // A leading empty component is the root.
            "" if index == 0 => components.push(component),
            "" | "." => {}
            ".." if components
                .last()
                .is_some_and(|last| !matches!(*last, "" | "..")) =>
            {
                components.pop();
            }
            _ => components.push(component),
        }
    }
    components.join("/")
}

/// A type in the arena while it is being built.
enum Slot {
    /// Allocated, e.g. as a pointer target, but not built yet.
    Pending,
    /// Being built: meeting it again means the type contains itself.
    Building,
    Ready(Type),
    /// Cached so a shared unsupported type is not rebuilt per variable.
    Failed(String),
}

struct Builder<'a, 'data> {
    dwarf: &'a gimli::Dwarf<Reader<'data>>,
    units: &'a [Unit<Reader<'data>>],
    signatures: HashMap<DebugTypeSignature, Key>,
    unit_bits: u32,
    slots: Vec<Slot>,
    ids: HashMap<Key, TypeId>,
    /// Allocated but possibly not built: pointer targets.
    queue: Vec<Key>,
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
            slots: vec![Slot::Ready(Type::void())],
            ids: HashMap::new(),
            queue: Vec::new(),
            void: TypeId(0),
        }
    }

    /// Builds the queued pointer targets and returns the arena. Types that
    /// failed become [`TypeKind::Unknown`]: variables of those types already
    /// hold the failure, so only pointers can still reach them.
    fn finish(mut self) -> Vec<Type> {
        while let Some(key) = self.queue.pop() {
            let _ = self.build(key);
        }
        self.slots
            .into_iter()
            .map(|slot| match slot {
                Slot::Ready(ty) => ty,
                Slot::Pending | Slot::Building | Slot::Failed(_) => Type {
                    name: None,
                    size: 0,
                    qualifiers: Qualifiers::default(),
                    kind: TypeKind::Unknown,
                },
            })
            .collect()
    }

    /// Every `DW_TAG_variable` in the compilation units, with its C scope.
    fn candidates(&self) -> Result<Vec<Candidate>, SymbolsError> {
        let mut found = Vec::new();
        for (index, unit) in self.units.iter().enumerate() {
            if !matches!(unit.header.type_(), UnitType::Compilation) {
                continue;
            }
            let file = match &unit.name {
                Some(name) => unit_file(
                    unit.comp_dir.map(|dir| dir.to_string_lossy()).as_deref(),
                    &name.to_string_lossy(),
                ),
                None => String::new(),
            };
            enum Enclosing {
                Other,
                Subprogram(Option<String>),
            }
            // Enclosing entries with children, innermost last.
            let mut enclosing: Vec<(isize, Enclosing)> = Vec::new();
            let mut cursor = unit.entries();
            while let Some(entry) = cursor.next_dfs()? {
                let depth = entry.depth();
                while enclosing.last().is_some_and(|(d, _)| *d >= depth) {
                    enclosing.pop();
                }
                if entry.tag() == dw::DW_TAG_variable {
                    let subprogram = enclosing.iter().rev().find_map(|(_, kind)| match kind {
                        Enclosing::Subprogram(name) => Some(name.as_deref()),
                        Enclosing::Other => None,
                    });
                    let external = matches!(
                        entry.attr_value(dw::DW_AT_external),
                        Some(AttributeValue::Flag(true))
                    );
                    let scope = match subprogram {
                        Some(Some(function)) => Scope::Function {
                            file: file.clone(),
                            function: function.to_owned(),
                        },
                        // Inside an unnamed subprogram: cannot be named as
                        // `function::var`, and must not leak as a file static.
                        Some(None) => continue,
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
                    let kind = if entry.tag() == dw::DW_TAG_subprogram {
                        Enclosing::Subprogram(
                            self.name(index, entry)?.filter(|name| !name.is_empty()),
                        )
                    } else {
                        Enclosing::Other
                    };
                    enclosing.push((depth, kind));
                }
            }
        }
        Ok(found)
    }

    fn name(&self, unit: usize, entry: &Entry<'data>) -> Result<Option<String>, SymbolsError> {
        self.string(unit, entry, dw::DW_AT_name)
    }

    fn string(
        &self,
        unit: usize,
        entry: &Entry<'data>,
        attr: gimli::DwAt,
    ) -> Result<Option<String>, SymbolsError> {
        let Some(value) = entry.attr_value(attr) else {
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
        let id = self.push(Slot::Pending);
        self.ids.insert(key, id);
        self.queue.push(key);
        id
    }

    fn push(&mut self, slot: Slot) -> TypeId {
        self.slots.push(slot);
        TypeId(self.slots.len() - 1)
    }

    /// A type that [`Self::build`] returned.
    fn built(&self, id: TypeId) -> &Type {
        match &self.slots[id.0] {
            Slot::Ready(ty) => ty,
            _ => unreachable!("type {id:?} used before it was built"),
        }
    }

    fn build(&mut self, key: Key) -> Result<TypeId, SymbolsError> {
        let id = self.id(key);
        match &self.slots[id.0] {
            Slot::Ready(_) => return Ok(id),
            Slot::Failed(reason) => return Err(SymbolsError::Unsupported(reason.clone())),
            Slot::Building => {
                return Err(SymbolsError::CyclicType {
                    offset: self.section_offset(key),
                });
            }
            Slot::Pending => {}
        }
        self.slots[id.0] = Slot::Building;
        match self.make(key) {
            Ok(ty) => {
                self.slots[id.0] = Slot::Ready(ty);
                Ok(id)
            }
            Err(err) => {
                self.slots[id.0] = Slot::Failed(err.to_string());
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
                ty = self.built(inner).clone();
                match tag {
                    dw::DW_TAG_typedef => ty.name = name,
                    dw::DW_TAG_const_type => ty.qualifiers.is_const = true,
                    dw::DW_TAG_volatile_type => ty.qualifiers.is_volatile = true,
                    _ => {}
                }
            }
            _ if tag.0 >= DW_TAG_LO_USER => {
                let inner = self.type_of(unit, &entry)?;
                ty = self.built(inner).clone();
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
                    if child.tag() != dw::DW_TAG_member {
                        continue;
                    }
                    let Some(field) = self.field(unit, &child, size)? else {
                        continue;
                    };
                    // C11 anonymous members: their fields are the parent's.
                    // Nested ones were already promoted when their type was
                    // built.
                    let promoted = match &self.built(field.ty).kind {
                        TypeKind::Struct(inner) | TypeKind::Union(inner)
                            if is_anonymous(&field.name) =>
                        {
                            Some(inner.clone())
                        }
                        _ => None,
                    };
                    let Some(inner) = promoted else {
                        fields.push(field);
                        continue;
                    };
                    for member in inner {
                        let offset = field.offset.checked_add(member.offset).ok_or(
                            SymbolsError::SizeOverflow {
                                offset: self.section_offset(key),
                            },
                        )?;
                        fields.push(Field { offset, ..member });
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
                let overflow = SymbolsError::SizeOverflow {
                    offset: self.section_offset(key),
                };
                for &len in dims[1..].iter().rev() {
                    let Some(size) = array_size(len, self.built(elem).size) else {
                        return Err(overflow);
                    };
                    elem = self.push(Slot::Ready(Type {
                        name: None,
                        size,
                        qualifiers: Qualifiers::default(),
                        kind: TypeKind::Array { elem, len },
                    }));
                }
                ty.size = array_size(dims[0], self.built(elem).size).ok_or(overflow)?;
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
                                .map_or(0, constant_value),
                        });
                    }
                }
                // C++ and newer DWARF may name the underlying integer type.
                let declared = match self.reference(unit, &entry)? {
                    Some(key) => {
                        let id = self.build(key)?;
                        match self.built(id).kind {
                            TypeKind::Base(encoding) => Some(encoding == Encoding::Signed),
                            _ => None,
                        }
                    }
                    None => None,
                };
                let bits = u32::try_from(ty.size * u64::from(self.unit_bits)).unwrap_or(u32::MAX);
                let signed = enum_signedness(declared, bits, &mut enumerators);
                ty.kind = TypeKind::Enum {
                    signed,
                    enumerators,
                };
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

    /// A struct or union member. Zero-width bitfields only pad, so they are
    /// dropped.
    fn field(
        &mut self,
        unit: usize,
        entry: &Entry<'data>,
        aggregate_units: Option<u64>,
    ) -> Result<Option<Field>, SymbolsError> {
        let at = self.section_offset((unit, entry.offset()));
        let name = self.name(unit, entry)?.unwrap_or_default();
        let offset = member_location(entry.attr_value(dw::DW_AT_data_member_location))
            .ok_or(SymbolsError::BadTypeRef { offset: at })?;
        let ty = self.type_of(unit, entry)?;
        let constant = |name| entry.attr_value(name).and_then(|value| value.udata_value());
        let Some(bit_size) = constant(dw::DW_AT_bit_size) else {
            return Ok(Some(Field {
                name,
                offset,
                ty,
                bits: None,
            }));
        };
        if bit_size == 0 {
            return Ok(None);
        }
        let unit_bits = u64::from(self.unit_bits);
        let bad = || SymbolsError::BadBitfield { offset: at };
        let (offset, lsb, storage_units) =
            if let Some(data_bit_offset) = constant(dw::DW_AT_data_bit_offset) {
                data_bit_layout(data_bit_offset, bit_size, unit_bits, aggregate_units)
                    .ok_or_else(bad)?
            } else {
                let storage_units = constant(dw::DW_AT_byte_size).unwrap_or(self.built(ty).size);
                let storage_bits = storage_units * unit_bits;
                if storage_bits == 0 || storage_bits > 64 {
                    return Err(bad());
                }
                let lsb = match constant(dw::DW_AT_bit_offset) {
                    // DWARF 2/3: bits from the most significant bit of the storage.
                    Some(bit_offset) => storage_bits
                        .checked_sub(bit_offset.saturating_add(bit_size))
                        .ok_or_else(bad)?,
                    None => 0,
                };
                if lsb + bit_size > storage_bits
                    || aggregate_units.is_some_and(|agg| {
                        offset
                            .checked_add(storage_units)
                            .is_none_or(|end| end > agg)
                    })
                {
                    return Err(bad());
                }
                (offset, lsb, storage_units)
            };
        // Both fit in 64 bits, checked above.
        Ok(Some(Field {
            name,
            offset,
            ty,
            bits: Some(BitField {
                offset: lsb as u32,
                size: bit_size as u32,
                storage: storage_units,
            }),
        }))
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

/// Whether a member is an anonymous struct or union. GCC leaves it unnamed;
/// cl2000 names it after its generated type, `$P$T0`.
fn is_anonymous(name: &str) -> bool {
    name.is_empty() || name.starts_with("$P$T")
}

/// Length of an array dimension: `DW_AT_count`, or `DW_AT_upper_bound` + 1
/// (C arrays start at 0). `None` for flexible, zero-length or unknown bounds.
fn subrange_len(entry: &Entry<'_>) -> Option<u64> {
    let len = match entry.attr_value(dw::DW_AT_count) {
        Some(count) => count.udata_value(),
        None => match entry.attr_value(dw::DW_AT_upper_bound)? {
            AttributeValue::Sdata(value) => u64::try_from(value)
                .ok()
                .and_then(|value| value.checked_add(1)),
            other => other.udata_value().and_then(|value| value.checked_add(1)),
        },
    };
    len.filter(|&len| len > 0)
}

/// Units in an array; unknown lengths count as zero.
fn array_size(len: Option<u64>, elem_size: u64) -> Option<u64> {
    len.unwrap_or(0).checked_mul(elem_size)
}

/// An enumerator's value. `DW_FORM_sdata` is signed; the `dataN` forms are
/// raw bits, read unsigned here and sign-corrected by [`enum_signedness`].
fn constant_value(value: AttributeValue<Reader<'_>>) -> i128 {
    match value {
        AttributeValue::Sdata(value) => i128::from(value),
        other => other.udata_value().map_or(0, i128::from),
    }
}

/// Whether an enum of `bits` bits is signed. Without a declared type it is
/// signed, as C makes enums `int`, unless a value only fits unsigned. With a
/// declared signed type, raw values above its signed maximum are negative.
fn enum_signedness(declared: Option<bool>, bits: u32, enumerators: &mut [Enumerator]) -> bool {
    if bits == 0 || bits > 64 {
        return declared.unwrap_or(true);
    }
    let signed_max = (1i128 << (bits - 1)) - 1;
    let signed = declared.unwrap_or_else(|| enumerators.iter().all(|e| e.value <= signed_max));
    if signed {
        for enumerator in enumerators {
            if enumerator.value > signed_max && enumerator.value < 1i128 << bits {
                enumerator.value -= 1i128 << bits;
            }
        }
    }
    signed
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

/// Where a member starts, in units from the start of its aggregate.
fn member_location(value: Option<AttributeValue<Reader<'_>>>) -> Option<u64> {
    match value {
        None => Some(0),
        // DWARF 2 style: DW_OP_plus_uconst <uleb128>.
        Some(AttributeValue::Exprloc(expression)) => match expression.0.slice() {
            [op, uleb @ ..] if *op == dw::DW_OP_plus_uconst.0 => Some(uleb128(uleb)),
            _ => None,
        },
        Some(value) => value.udata_value(),
    }
}

/// A DWARF 4 bitfield, placed by bits from the start of its aggregate, as
/// (offset, lsb, storage units) over the fewest whole units holding its
/// bits. `DW_AT_byte_size` may be absent here, and the declared type's size
/// can reach past the end of the aggregate, so neither is used. When the
/// aggregate declares a size, the covered units must stay within it.
fn data_bit_layout(
    data_bit_offset: u64,
    bit_size: u64,
    unit_bits: u64,
    aggregate_units: Option<u64>,
) -> Option<(u64, u64, u64)> {
    let first = data_bit_offset / unit_bits;
    let last = (data_bit_offset.checked_add(bit_size)? - 1) / unit_bits;
    let storage = last - first + 1;
    if aggregate_units.is_some_and(|agg| last >= agg) {
        return None;
    }
    let lsb = data_bit_offset - first * unit_bits;
    let storage_bits = storage.checked_mul(unit_bits).filter(|&bits| bits <= 64)?;
    (lsb + bit_size <= storage_bits).then_some((first, lsb, storage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enumerators(values: &[i128]) -> Vec<Enumerator> {
        values
            .iter()
            .map(|&value| Enumerator {
                name: String::new(),
                value,
            })
            .collect()
    }

    fn values(enumerators: &[Enumerator]) -> Vec<i128> {
        enumerators.iter().map(|e| e.value).collect()
    }

    #[test]
    fn enum_signedness_follows_declared_type_then_values() {
        // C default: int.
        let mut small = enumerators(&[0, 1, 7]);
        assert!(enum_signedness(None, 16, &mut small));
        // A value that only fits unsigned makes the enum unsigned.
        let mut wide = enumerators(&[0, 0xFFFF_FFFF]);
        assert!(!enum_signedness(None, 32, &mut wide));
        assert_eq!(values(&wide), [0, 0xFFFF_FFFF]);
        // sdata negatives stay negative.
        let mut negative = enumerators(&[-1, 3]);
        assert!(enum_signedness(None, 16, &mut negative));
        assert_eq!(values(&negative), [-1, 3]);
        // A declared signed type turns raw dataN bits back into negatives.
        let mut raw = enumerators(&[0xFFFF, 1]);
        assert!(enum_signedness(Some(true), 16, &mut raw));
        assert_eq!(values(&raw), [-1, 1]);
        let mut unsigned = enumerators(&[0xFFFF]);
        assert!(!enum_signedness(Some(false), 16, &mut unsigned));
        assert_eq!(values(&unsigned), [0xFFFF]);
    }

    #[test]
    fn unit_files_join_the_compilation_directory() {
        // Compiled from inside each directory: the name alone is ambiguous.
        assert_eq!(
            unit_file(Some("/build/motor"), "control.c"),
            "/build/motor/control.c"
        );
        assert_eq!(
            unit_file(Some("/build/pfc"), "control.c"),
            "/build/pfc/control.c"
        );
        // CCS builds from a configuration directory beside the sources.
        assert_eq!(
            unit_file(Some(r"C:\ws\app\Debug"), r"..\src\main.c"),
            "C:/ws/app/src/main.c"
        );
        assert_eq!(unit_file(Some("/build"), "./a/../b.c"), "/build/b.c");
        // Absolute names ignore the directory.
        assert_eq!(unit_file(Some("/build"), "/src/a.c"), "/src/a.c");
        assert_eq!(unit_file(Some("/build"), r"D:\src\a.c"), "D:/src/a.c");
        // Without a directory, what the compiler recorded.
        assert_eq!(unit_file(None, "../src/a.c"), "../src/a.c");
        assert_eq!(unit_file(None, "a.c"), "a.c");
    }

    #[test]
    fn member_locations_take_any_unsigned_form() {
        for value in [
            AttributeValue::Data1(4),
            AttributeValue::Data2(4),
            AttributeValue::Data4(4),
            AttributeValue::Data8(4),
            AttributeValue::Udata(4),
            AttributeValue::Exprloc(gimli::Expression(EndianSlice::new(
                &[dw::DW_OP_plus_uconst.0, 4],
                LittleEndian,
            ))),
        ] {
            assert_eq!(member_location(Some(value)), Some(4), "{value:?}");
        }
        assert_eq!(member_location(None), Some(0));
        assert_eq!(member_location(Some(AttributeValue::Sdata(-1))), None);
    }

    #[test]
    fn data_bit_offsets_cover_only_the_field() {
        // C2000, 16-bit units. A `long : 4` in the last word of a 3-word
        // struct: its declared type's two words would reach past the end.
        assert_eq!(data_bit_layout(36, 4, 16, Some(3)), Some((2, 4, 1)));
        // Crossing past the end of the 3-word struct (bits 47..49) is rejected.
        assert_eq!(data_bit_layout(47, 2, 16, Some(3)), None);
        // Same check on 8-bit units (bits 23..25 in a 3-byte struct).
        assert_eq!(data_bit_layout(23, 2, 8, Some(3)), None);
        assert_eq!(data_bit_layout(22, 2, 8, Some(3)), Some((2, 6, 1)));
        // Packed across a word boundary.
        assert_eq!(data_bit_layout(12, 8, 16, Some(2)), Some((0, 12, 2)));
        assert_eq!(data_bit_layout(0, 64, 16, Some(4)), Some((0, 0, 4)));
        // More than 64 bits of storage, or past the end of the address space.
        assert_eq!(data_bit_layout(8, 64, 16, None), None);
        assert_eq!(data_bit_layout(u64::MAX, 1, 16, None), None);
    }

    #[test]
    fn subrange_lengths_reject_overflow() {
        assert_eq!(array_size(Some(u64::MAX), 2), None);
        assert_eq!(array_size(None, 2), Some(0));
        assert_eq!(array_size(Some(3), 2), Some(6));
    }
}
