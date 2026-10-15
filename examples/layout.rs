//! Prints the layout listing of an executable (see `Image::dump`), for
//! comparing implementations on images that are not in the repository.
//!
//!     cargo run --example layout -- app.out

use std::process::ExitCode;

use tiny_hil::symbols::Image;

fn main() -> ExitCode {
    let Some(path) = std::env::args_os().nth(1) else {
        eprintln!("usage: layout <executable.out>");
        return ExitCode::from(2);
    };
    match Image::open(&path) {
        Ok(image) => {
            print!("{}", image.dump());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("layout: {err}");
            ExitCode::FAILURE
        }
    }
}
