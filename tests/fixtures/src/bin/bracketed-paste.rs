use std::io::{self, Write};

use tui_driver_fixtures::{FixtureResult, RawTerminal, read_until, visible_bytes};

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

fn main() -> FixtureResult<()> {
    let terminal = RawTerminal::blocking()?;
    print!("\x1b[?2004hpaste:ready\r\n");
    io::stdout().flush()?;

    let prefix = read_until(PASTE_START)?;
    if !prefix.is_empty() {
        return Err(format!("unexpected bytes before paste: {}", visible_bytes(&prefix)).into());
    }
    let payload = read_until(PASTE_END)?;

    print!("\x1b[?2004l");
    io::stdout().flush()?;
    drop(terminal);
    println!("paste:{}", visible_bytes(&payload));
    Ok(())
}
