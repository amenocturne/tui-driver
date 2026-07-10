use std::io::{self, Write};

use tui_driver_fixtures::{FixtureResult, RawTerminal, read_byte, visible_bytes};

fn main() -> FixtureResult<()> {
    let terminal = RawTerminal::blocking()?;
    print!("prompt> ");
    io::stdout().flush()?;

    let mut input = Vec::new();
    loop {
        match read_byte()? {
            Some(b'\r' | b'\n') => break,
            Some(byte) => input.push(byte),
            None => return Err("stdin closed before input was submitted".into()),
        }
    }

    drop(terminal);
    println!("input:{}", visible_bytes(&input));
    Ok(())
}
