use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use tui_driver_fixtures::FixtureResult;

fn main() -> FixtureResult<()> {
    for frame in 0..=3 {
        print!("\r\x1b[2Kframe:{frame}");
        io::stdout().flush()?;
        thread::sleep(Duration::from_millis(40));
    }
    println!("\r\x1b[2Kanimation:complete");
    Ok(())
}
