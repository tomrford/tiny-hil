//! The fixture is testdata/fixture.c built by testdata/build.sh with TI's
//! C2000 compiler and DWARF 4, so types come from type units. Expected offsets follow C28x layout: 16-bit
//! units, 32-bit values aligned to even addresses.

use tiny_hil::symbols::{Encoding, Image, Repr, Scalar, Scope, TypeKind, Value};

const FIXTURE: &str = "testdata/fixture.out";

fn fixture() -> Image {
    Image::open(FIXTURE).unwrap_or_else(|err| panic!("{FIXTURE}: {err}"))
}

fn lookup(image: &Image, path: &str) -> tiny_hil::symbols::Location {
    image
        .lookup(path)
        .unwrap_or_else(|err| panic!("{path}: {err}"))
}

fn scalar(image: &Image, path: &str) -> Scalar {
    image
        .resolve(path)
        .unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// Offsets from the start of the variable, in 16-bit units; bit ranges from
/// the least significant bit.
#[test]
fn layout_follows_c28x_rules() {
    let image = &fixture();
    let block = lookup(image, "g_block");
    assert_eq!(image.ty(block.ty).size, 42);
    for (path, offset, size, bits) in [
        ("g_block.count", 0, 1, None),
        ("g_block.total", 2, 2, None),
        ("g_block.delta", 4, 1, None),
        ("g_block.stamp", 6, 4, None),
        ("g_block.cal[2].offset", 20, 2, None),
        ("g_block.grid[1][2]", 32, 2, None),
        ("g_block.bits.low", 34, 1, Some((0, 3))),
        ("g_block.bits.mid", 34, 1, Some((3, 5))),
        ("g_block.bits.high", 34, 1, Some((8, 8))),
        ("g_block.bits.word", 35, 1, None),
        ("g_block.word.raw", 36, 2, None),
        ("g_block.word.value", 36, 2, None),
        ("g_block.mode", 38, 1, None),
        ("g_block.ptr", 40, 2, None),
    ] {
        let location = lookup(image, path);
        assert_eq!(location.address - block.address, offset, "{path}");
        assert_eq!(image.ty(location.ty).size, size, "{path}");
        let got = location.bits.map(|bits| (bits.offset, bits.size));
        assert_eq!(got, bits, "{path}");
    }
}

/// C11 anonymous members are reached by their own names, at their offsets
/// inside the parent.
#[test]
fn anonymous_members_belong_to_the_parent() {
    let image = &fixture();
    let anon = lookup(image, "g_anon");
    assert_eq!(image.ty(anon.ty).size, 4);
    for (path, offset, bits) in [
        ("g_anon.tag", 0, None),
        ("g_anon.raw", 2, None),
        ("g_anon.lo", 2, Some((0, 8))),
        ("g_anon.hi", 2, Some((8, 8))),
        ("g_anon.next", 3, None),
    ] {
        let location = lookup(image, path);
        assert_eq!(location.address - anon.address, offset, "{path}");
        let got = location.bits.map(|bits| (bits.offset, bits.size));
        assert_eq!(got, bits, "{path}");
    }
    let paths: Vec<String> = image
        .leaves("g_anon")
        .unwrap()
        .into_iter()
        .map(|leaf| leaf.path)
        .collect();
    assert_eq!(
        paths,
        [
            "g_anon.tag",
            "g_anon.raw",
            "g_anon.lo",
            "g_anon.hi",
            "g_anon.next"
        ]
    );
}

#[test]
fn recursive_and_flexible_types() {
    let image = &fixture();
    // A struct that points to its own type.
    let nodes = lookup(image, "g_nodes");
    assert_eq!(image.type_name(nodes.ty), "node_t[2]");
    let next = lookup(image, "g_nodes[1].next");
    assert_eq!(next.address - nodes.address, 4);
    assert_eq!(image.type_name(next.ty), "node *");
    assert_eq!(image.leaves("g_nodes").unwrap().len(), 4);

    // A flexible array member has no leaves and indexes without a bound.
    let log = lookup(image, "g_log");
    assert_eq!(image.type_name(lookup(image, "g_log.data").ty), "u16[]");
    assert_eq!(image.leaves("g_log").unwrap().len(), 1);
    assert_eq!(lookup(image, "g_log.data[3]").address - log.address, 4);
}

#[test]
fn signed_bitfields_and_wide_values() {
    let image = &fixture();
    let delta = scalar(image, "g_sbits.delta");
    assert_eq!((delta.units, delta.repr), (1, Repr::Signed(5)));
    assert_eq!(delta.decode(&[0xFFFF]).unwrap(), Value::Int(-1));
    let write = delta.encode(&Value::Int(-16)).unwrap();
    assert_eq!((write.units, write.mask), (vec![0x10], vec![0x1F]));
    let rest = lookup(image, "g_sbits.rest");
    assert_eq!(
        rest.bits.map(|bits| (bits.offset, bits.size)),
        Some((5, 11))
    );

    let toggle = scalar(image, "g_toggle");
    assert_eq!((toggle.units, toggle.repr), (2, Repr::Unsigned(32)));
    assert_eq!(
        toggle.decode(&[0xFFFF, 0x0000]).unwrap(),
        Value::Uint(0xFFFF)
    );
}

/// Statics of one name in two blocks of one function are told apart by
/// cl2000's linkage names, which the map file also shows.
#[test]
fn block_statics_use_linkage_names() {
    let image = &fixture();
    let hits: Vec<_> = image
        .variables
        .iter()
        .filter(|variable| variable.name == "s_hits")
        .collect();
    assert_eq!(hits.len(), 2);
    assert_ne!(hits[0].address, hits[1].address);
    for (variable, linkage) in hits.iter().zip(["s_hits$2", "s_hits$3"]) {
        let name = format!("fixture_blocks::{linkage}");
        assert_eq!(variable.qualified_name, name);
        assert_eq!(lookup(image, &name).address, variable.address);
        assert_eq!(lookup(image, linkage).address, variable.address);
    }
    // Unique names keep their short form.
    assert_eq!(
        image
            .variable("fixture_tick::s_calls")
            .unwrap()
            .qualified_name,
        "fixture_tick::s_calls"
    );
    for name in ["s_hits", "fixture_blocks::s_hits"] {
        let err = image.lookup(name).expect_err(name).to_string();
        assert!(err.contains("fixture_blocks::s_hits$2"), "{name}: {err}");
    }
}

#[test]
fn variables_have_scopes() {
    let image = &fixture();
    assert_eq!(image.unit_bits, 16);
    let unsupported: Vec<_> = image.variables.iter().filter(|v| v.ty.is_err()).collect();
    assert!(unsupported.is_empty(), "{unsupported:?}");
    // Files are joined to the directory build.sh compiled them in, so the
    // full path depends on the build machine.
    let in_fixture = |scope: &Scope| {
        scope
            .file()
            .is_some_and(|file| file.ends_with("/testdata/fixture.c"))
    };
    for (name, kind) in [
        ("g_block", "global"),
        ("g_shared", "global"),
        ("fixture.c::s_counter", "file"),
        ("fixture_tick::s_calls", "function"),
    ] {
        let variable = image
            .variable(name)
            .unwrap_or_else(|err| panic!("{name}: {err}"));
        let scope = &variable.scope;
        match kind {
            "global" => assert_eq!(*scope, Scope::Global, "{name}"),
            "file" => assert!(
                matches!(scope, Scope::File { .. }) && in_fixture(scope),
                "{scope:?}"
            ),
            _ => assert!(
                matches!(scope, Scope::Function { function, .. } if function == "fixture_tick")
                    && in_fixture(scope),
                "{scope:?}"
            ),
        }
        assert_eq!(variable.qualified_name, name);
    }
    // Unqualified names find a unique static, and any path suffix selects it.
    for name in ["s_counter", "testdata/fixture.c::s_counter"] {
        assert_eq!(
            image.variable(name).unwrap().qualified_name,
            "fixture.c::s_counter"
        );
    }
}

#[test]
fn types_keep_names_and_qualifiers() {
    let image = &fixture();
    // volatile is applied through TI's vendor tag 0x4080.
    for (path, name) in [
        ("g_block", "volatile block_t"),
        ("g_plain", "block_t"),
        ("g_plain.ptr", "const u16 *"),
        ("g_plain.grid", "f32[2][3]"),
        ("g_plain.cal", "cal_t[3]"),
        ("g_table", "const u16[4]"),
    ] {
        assert_eq!(image.type_name(lookup(image, path).ty), name, "{path}");
    }
    let mode = image.ty(lookup(image, "g_block.mode").ty);
    let TypeKind::Enum {
        signed: true,
        enumerators,
    } = &mode.kind
    else {
        panic!("mode is {mode:?}");
    };
    let values: Vec<_> = enumerators
        .iter()
        .map(|e| (e.name.as_str(), e.value))
        .collect();
    assert_eq!(
        values,
        [("FIXTURE_OFF", 0), ("FIXTURE_ON", 1), ("FIXTURE_FAULT", 7)]
    );
    let gain = image.ty(lookup(image, "g_shared.gain").ty);
    assert_eq!(gain.kind, TypeKind::Base(Encoding::Float));
    // const is on the elements of g_table; a pointer to const is not
    // itself const.
    for (path, is_const) in [
        ("g_table[3]", true),
        ("g_block.count", false),
        ("g_plain.ptr", false),
    ] {
        assert_eq!(lookup(image, path).is_const, is_const, "{path}");
    }
    assert!(scalar(image, "g_table[0]").is_const);
}

#[test]
fn lookup_errors_explain() {
    let image = &fixture();
    for (path, want) in [
        ("g_block.nope", "no field"),
        ("g_block.cal[3]", "out of range"),
        ("g_block.count.x", "non-struct"),
        ("g_block.count[0]", "non-array"),
        ("missing", "no variable"),
        ("other.c::s_counter", "no variable"),
        ("g_block..count", "invalid path"),
    ] {
        let err = image.lookup(path).expect_err(path).to_string();
        assert!(err.contains(want), "{path}: {err}");
    }
}

#[test]
fn values_round_trip() {
    let image = &fixture();
    // C28x stores the low 16-bit word first.
    let gain = scalar(image, "g_block.cal[0].gain");
    assert_eq!((gain.units, gain.repr), (2, Repr::Float32));
    let write = gain.encode(&Value::Float(1.5)).unwrap();
    assert_eq!(write.units, [0x0000, 0x3FC0]);
    assert_eq!(write.mask, [0xFFFF, 0xFFFF]);
    assert_eq!(gain.decode(&write.units).unwrap(), Value::Float(1.5));

    let delta = scalar(image, "g_block.delta");
    assert_eq!(delta.decode(&[0xFFFE]).unwrap(), Value::Int(-2));
    assert_eq!(delta.encode(&Value::Int(-2)).unwrap().units, [0xFFFE]);

    let stamp = scalar(image, "g_block.stamp");
    let write = stamp.encode(&Value::Uint(0x1122_3344_5566_7788)).unwrap();
    assert_eq!(write.units, [0x7788, 0x5566, 0x3344, 0x1122]);

    // Bitfields only own their bits: neighbours survive the merge.
    let mid = scalar(image, "g_block.bits.mid");
    assert_eq!((mid.units, mid.repr), (1, Repr::Unsigned(5)));
    let write = mid.encode(&Value::Int(31)).unwrap();
    assert_eq!((write.units[0], write.mask[0]), (0xF8, 0xF8));
    let merged = 0x8007 & !write.mask[0] | write.units[0];
    assert_eq!(merged, 0x80FF);
    assert_eq!(mid.decode(&[merged]).unwrap(), Value::Uint(31));

    let count = scalar(image, "g_block.count");
    let write = count.encode(&Value::Bool(true)).unwrap();
    assert_eq!((write.address, write.units), (count.address, vec![1]));
}

#[test]
fn enums_read_and_write_by_name() {
    let image = &fixture();
    let mode = scalar(image, "g_block.mode");
    let fault = Value::Enum {
        value: 7,
        name: Some("FIXTURE_FAULT".to_owned()),
    };
    assert_eq!(mode.decode(&[7]).unwrap(), fault);
    assert_eq!(fault.to_string(), "FIXTURE_FAULT (7)");
    // C allows values without an enumerator.
    let unnamed = mode.decode(&[3]).unwrap();
    assert_eq!(
        unnamed,
        Value::Enum {
            value: 3,
            name: None
        }
    );
    for value in [
        Value::Name("FIXTURE_FAULT".to_owned()),
        Value::Int(7),
        fault.clone(),
    ] {
        assert_eq!(mode.encode(&value).unwrap().units, [7], "{value}");
    }
    assert_eq!(mode.encode(&unnamed).unwrap().units, [3]);

    let err = mode
        .encode(&Value::Name("FIXTURE_ONN".to_owned()))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("FIXTURE_OFF, FIXTURE_ON, FIXTURE_FAULT"),
        "{err}"
    );
    let count = scalar(image, "g_block.count");
    let err = count.encode(&Value::Name("FIXTURE_ON".to_owned()));
    assert!(err.unwrap_err().to_string().contains("cannot store"));
}

#[test]
fn encode_rejects_values_that_do_not_fit() {
    let image = &fixture();
    let count = scalar(image, "g_block.count"); // u16
    let delta = scalar(image, "g_block.delta"); // i16
    let mid = scalar(image, "g_block.bits.mid"); // 5-bit unsigned
    let gain = scalar(image, "g_block.cal[0].gain"); // f32
    for (scalar, value) in [
        (&count, Value::Uint(65_535)),
        (&count, Value::Float(3.0)),
        (&delta, Value::Int(-32_768)),
        (&delta, Value::Int(32_767)),
        (&mid, Value::Uint(31)),
        (&gain, Value::Int(3)),
    ] {
        scalar
            .encode(&value)
            .unwrap_or_else(|err| panic!("{} = {value}: {err}", scalar.path));
    }
    for (scalar, value, want) in [
        (&count, Value::Uint(65_536), "out of range"),
        (&count, Value::Int(-1), "out of range"),
        (&count, Value::Float(1.5), "not an integer"),
        (&delta, Value::Int(-32_769), "out of range"),
        (&delta, Value::Uint(32_768), "out of range"),
        (&mid, Value::Uint(32), "out of range"),
        (&gain, Value::Float(1e39), "out of range"),
        (&gain, Value::Bool(true), "cannot store"),
    ] {
        let err = scalar.encode(&value).expect_err(&scalar.path).to_string();
        assert!(err.contains(want), "{} = {value}: {err}", scalar.path);
    }
    let err = image
        .scalar(&lookup(image, "g_block"))
        .expect_err("struct scalar")
        .to_string();
    assert!(err.contains("not a scalar"), "{err}");
}

#[test]
fn leaves_cover_every_scalar() {
    let image = &fixture();
    // Both union views and every bitfield.
    assert_eq!(image.leaves("g_block").unwrap().len(), 24);
    assert_eq!(image.leaves("g_sbits").unwrap().len(), 2);
    assert_eq!(image.leaves("g_block.grid[1]").unwrap().len(), 3);
}

/// Section addresses are in words and sizes converted from bytes: the
/// linker places .stack (0x100 words), .bss, .const and `shared` as
/// testdata/fixture.cmd says, and every variable lies inside one.
#[test]
fn sections_cover_the_variables() {
    let image = &fixture();
    let find = |name: &str| {
        image
            .sections
            .iter()
            .find(|section| section.name == name)
            .unwrap_or_else(|| panic!("no section {name}: {:?}", image.sections))
    };
    let stack = find(".stack");
    assert_eq!((stack.address, stack.units), (0x9000, 0x100));
    assert_eq!(find("shared").address, 0x9800);
    assert!(find(".text").address >= 0x8000);
    assert!(
        image.sections.iter().all(|s| !s.name.starts_with(".debug")),
        "{:?}",
        image.sections
    );
    for variable in &image.variables {
        let size = image.ty(variable.ty.clone().unwrap()).size;
        let inside = image.sections.iter().any(|section| {
            variable.address >= section.address
                && variable.address + size <= section.address + section.units
        });
        assert!(
            inside,
            "{} at {:#x}",
            variable.qualified_name, variable.address
        );
    }
}

/// `run_to` labels are checked against these.
#[test]
fn functions_come_from_the_symbol_table() {
    let image = fixture();
    for name in ["main", "fixture_init"] {
        assert!(
            image.functions.binary_search(&name.to_owned()).is_ok(),
            "{name} in {:?}",
            image.functions
        );
    }
    assert!(
        image
            .functions
            .binary_search(&"g_block".to_owned())
            .is_err()
    );
}
