//! The fixtures are testdata/fixture.c built by testdata/build.sh with TI's
//! C2000 compiler, once with DWARF 3 and once with DWARF 4 type units. Both
//! must give the same answers. Expected offsets follow C28x layout: 16-bit
//! units, 32-bit values aligned to even addresses.

use tiny_hil::symbols::{Encoding, Image, Location, Scope, SymbolsError, TypeKind, Value};

const FIXTURES: [&str; 2] = ["testdata/fixture-dwarf3.out", "testdata/fixture-dwarf4.out"];

fn each_fixture(check: impl Fn(&Image)) {
    for path in FIXTURES {
        let image = Image::open(path).unwrap_or_else(|err| panic!("{path}: {err}"));
        check(&image);
    }
}

fn lookup(image: &Image, path: &str) -> Location {
    image
        .lookup(path)
        .unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// The layout listing was produced by the Go prototype from the DWARF 3
/// fixture. The DWARF 4 fixture must resolve to the same layout.
#[test]
fn layout_matches_reference() {
    let expected = std::fs::read_to_string("testdata/fixture.layout").unwrap();
    each_fixture(|image| assert_eq!(image.dump(), expected));
}

#[test]
fn variables_have_scopes() {
    each_fixture(|image| {
        assert_eq!(image.unit_bits, 16);
        assert!(image.skipped.is_empty(), "{:?}", image.skipped);
        for (name, scope) in [
            ("g_block", Scope::Global),
            ("g_shared", Scope::Global),
            (
                "fixture.c::s_counter",
                Scope::File {
                    file: "fixture.c".to_owned(),
                },
            ),
            (
                "fixture_tick::s_calls",
                Scope::Function {
                    file: "fixture.c".to_owned(),
                    function: "fixture_tick".to_owned(),
                },
            ),
        ] {
            let variable = image
                .variable(name)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(variable.scope, scope, "{name}");
            assert_eq!(variable.qualified_name, name);
        }
        // Unqualified names find a unique static.
        assert_eq!(
            image.variable("s_counter").unwrap().scope,
            Scope::File {
                file: "fixture.c".to_owned()
            }
        );
    });
}

#[test]
fn types_keep_names_and_qualifiers() {
    each_fixture(|image| {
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
        let TypeKind::Enum(enumerators) = &mode.kind else {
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
    });
}

#[test]
fn lookup_errors_explain() {
    each_fixture(|image| {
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
    });
}

#[test]
fn values_round_trip() {
    each_fixture(|image| {
        // C28x stores the low 16-bit word first.
        let gain = lookup(image, "g_block.cal[0].gain");
        let units = image.encode(&gain, Value::Float(1.5), None).unwrap();
        assert_eq!(units, [0x0000, 0x3FC0]);
        assert_eq!(image.decode(&gain, &units).unwrap(), Value::Float(1.5));

        let delta = lookup(image, "g_block.delta");
        assert_eq!(image.decode(&delta, &[0xFFFE]).unwrap(), Value::Int(-2));
        assert_eq!(
            image.encode(&delta, Value::Int(-2), None).unwrap(),
            [0xFFFE]
        );

        let stamp = lookup(image, "g_block.stamp");
        let units = image
            .encode(&stamp, Value::Uint(0x1122_3344_5566_7788), None)
            .unwrap();
        assert_eq!(units, [0x7788, 0x5566, 0x3344, 0x1122]);

        let mid = lookup(image, "g_block.bits.mid");
        let units = image.encode(&mid, Value::Int(31), Some(&[0x8007])).unwrap();
        assert_eq!(units, [0x80FF]);
        assert_eq!(image.decode(&mid, &units).unwrap(), Value::Uint(31));
        assert!(matches!(
            image.encode(&mid, Value::Int(1), None),
            Err(SymbolsError::NeedCurrent { .. })
        ));

        let mode = lookup(image, "g_block.mode");
        assert_eq!(image.decode(&mode, &[7]).unwrap(), Value::Int(7));
        let count = lookup(image, "g_block.count");
        assert_eq!(image.encode(&count, Value::Bool(true), None).unwrap(), [1]);
    });
}

#[test]
fn encode_rejects_values_that_do_not_fit() {
    each_fixture(|image| {
        let count = lookup(image, "g_block.count"); // u16
        let delta = lookup(image, "g_block.delta"); // i16
        let mid = lookup(image, "g_block.bits.mid"); // 5-bit unsigned
        let gain = lookup(image, "g_block.cal[0].gain"); // f32
        let current = Some(&[0][..]);
        for (location, value, current) in [
            (&count, Value::Uint(65_535), None),
            (&count, Value::Float(3.0), None),
            (&delta, Value::Int(-32_768), None),
            (&delta, Value::Int(32_767), None),
            (&mid, Value::Uint(31), current),
            (&gain, Value::Int(3), None),
        ] {
            image
                .encode(location, value, current)
                .unwrap_or_else(|err| panic!("{} = {value}: {err}", location.path));
        }
        for (location, value, current, want) in [
            (&count, Value::Uint(65_536), None, "out of range"),
            (&count, Value::Int(-1), None, "out of range"),
            (&count, Value::Float(1.5), None, "not an integer"),
            (&delta, Value::Int(-32_769), None, "out of range"),
            (&delta, Value::Uint(32_768), None, "out of range"),
            (&mid, Value::Uint(32), current, "out of range"),
            (&gain, Value::Float(1e39), None, "out of range"),
            (&gain, Value::Bool(true), None, "cannot store"),
        ] {
            let err = image
                .encode(location, value, current)
                .expect_err(&location.path)
                .to_string();
            assert!(err.contains(want), "{} = {value}: {err}", location.path);
        }
        let block = lookup(image, "g_block");
        let err = image
            .decode(&block, &[0])
            .expect_err("struct decode")
            .to_string();
        assert!(err.contains("not a scalar"), "{err}");
    });
}

#[test]
fn leaves_cover_every_scalar() {
    each_fixture(|image| {
        // Both union views and every bitfield.
        assert_eq!(image.leaves("g_block").unwrap().len(), 24);
        assert_eq!(image.leaves("g_block.grid[1]").unwrap().len(), 3);
    });
}
