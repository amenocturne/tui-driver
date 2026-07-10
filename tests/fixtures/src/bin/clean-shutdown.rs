use std::io::{self, Write};

use tui_driver_fixtures::{FixtureResult, RawTerminal, read_byte};

fn main() -> FixtureResult<()> {
    let terminal = RawTerminal::blocking()?;
    println!("shutdown:ready");
    io::stdout().flush()?;

    loop {
        match read_byte()? {
            Some(b'q' | 3) => break,
            Some(_) => {}
            None => return Err("stdin closed before shutdown request".into()),
        }
    }

    drop(terminal);
    println!("shutdown:clean");
    Ok(())
}
