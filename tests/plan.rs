//! Planning against the fixture image's real layout and sections.

use tiny_hil::plan::{Block, Planner};
use tiny_hil::symbols::Image;

fn fixture() -> Image {
    Image::open("testdata/fixture.out").unwrap()
}

/// Every readable scalar of a variable, as the units to read.
fn reads(image: &Image, name: &str) -> Vec<Block> {
    image
        .leaves(name)
        .unwrap()
        .iter()
        .filter_map(|leaf| image.scalar(leaf).ok())
        .map(|scalar| Block::new(scalar.address, scalar.units))
        .collect()
}

#[test]
fn a_struct_reads_as_one_block() {
    let image = fixture();
    let reads = reads(&image, "g_block");
    assert!(reads.len() > 20);
    let blocks = Planner::for_image(&image).reads(&reads);
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].address, image.lookup("g_block").unwrap().address);
    assert!(blocks[0].units <= 42);
}

#[test]
fn every_variable_reads_in_few_requests() {
    let image = fixture();
    let mut all = Vec::new();
    for variable in image.variables.iter().filter(|v| v.ty.is_ok()) {
        all.extend(reads(&image, &variable.qualified_name));
    }
    let blocks = Planner::for_image(&image).reads(&all);
    // .bss and .const are one span, `shared` another, 0x600 words away.
    let summary: Vec<(u64, usize)> = blocks.iter().map(|b| (b.address, b.units)).collect();
    assert!(all.len() > 60);
    assert_eq!(blocks.len(), 2, "{summary:x?}");
    assert!(blocks[1].address >= 0x9800);
}
