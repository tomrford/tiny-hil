//! Planning against the fixture image's real layout and sections.

use tiny_hil::plan::{Block, Planner};
use tiny_hil::symbols::{Image, Scalar, Value};

fn fixture() -> Image {
    Image::open("testdata/fixture.out").unwrap()
}

/// Every readable scalar of a variable.
fn scalars(image: &Image, name: &str) -> Vec<Scalar> {
    image
        .leaves(name)
        .unwrap()
        .iter()
        .filter_map(|leaf| image.scalar(leaf).ok())
        .collect()
}

#[test]
fn a_struct_reads_as_one_block() {
    let image = fixture();
    let planner = Planner::for_image(&image);
    let scalars = scalars(&image, "g_block");
    assert!(scalars.len() > 20);
    let reads: Vec<Block> = scalars
        .iter()
        .map(|scalar| Block::new(scalar.address, scalar.units))
        .collect();
    let plan = planner.reads(&reads);
    let block = image.lookup("g_block").unwrap();
    assert_eq!(plan.blocks.len(), 1, "{:?}", plan.blocks);
    assert_eq!(plan.blocks[0].address, block.address);
    assert!(plan.blocks[0].units <= 42);

    // Zeroed memory decodes as zero, through the plan.
    let replies: Vec<Vec<u64>> = plan.blocks.iter().map(|b| vec![0; b.units]).collect();
    for (scalar, units) in scalars.iter().zip(plan.split(&replies).unwrap()) {
        let value = scalar.decode(units).unwrap();
        assert!(
            matches!(
                value,
                Value::Uint(0) | Value::Int(0) | Value::Bool(false) | Value::Enum { value: 0, .. }
            ) || value == Value::Float(0.0),
            "{}: {value}",
            scalar.path
        );
    }
}

#[test]
fn every_variable_reads_in_few_requests() {
    let image = fixture();
    let planner = Planner::for_image(&image);
    let mut reads = Vec::new();
    for variable in image.variables.iter().filter(|v| v.ty.is_ok()) {
        for scalar in scalars(&image, &variable.qualified_name) {
            reads.push(Block::new(scalar.address, scalar.units));
        }
    }
    let plan = planner.reads(&reads);
    // .bss and .const are one span, `shared` another, 0x600 words away.
    let summary: Vec<(u64, usize)> = plan.blocks.iter().map(|b| (b.address, b.units)).collect();
    println!("{} reads -> {summary:x?}", reads.len());
    assert_eq!(plan.blocks.len(), 2, "{summary:x?}");
    assert!(plan.blocks[1].address >= 0x9800);
}
