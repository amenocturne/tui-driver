use std::io::{self, Write};

use tui_driver_fixtures::{FixtureResult, RawTerminal, read_byte, terminal_size};

fn report_size(size: (u16, u16)) -> FixtureResult<()> {
    println!("size:{}x{}", size.0, size.1);
    io::stdout().flush()?;
    Ok(())
}

fn main() -> FixtureResult<()> {
    let terminal = RawTerminal::polling()?;
    let mut last_size = terminal_size()?;
    report_size(last_size)?;

    loop {
        if let Some(b'q') = read_byte()? {
            break;
        }
        let size = terminal_size()?;
        if size != last_size {
            last_size = size;
            report_size(size)?;
        }
    }

    drop(terminal);
    println!("resize:stopped");
    Ok(())
}
