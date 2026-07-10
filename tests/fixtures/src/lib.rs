use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;

pub type FixtureResult<T> = Result<T, Box<dyn std::error::Error>>;

pub struct RawTerminal {
    fd: libc::c_int,
    original: libc::termios,
}

impl RawTerminal {
    pub fn blocking() -> FixtureResult<Self> {
        Self::new(1, 0)
    }

    pub fn polling() -> FixtureResult<Self> {
        Self::new(0, 1)
    }

    fn new(min_bytes: libc::cc_t, timeout_deciseconds: libc::cc_t) -> FixtureResult<Self> {
        let fd = io::stdin().as_raw_fd();
        let mut original = MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let original = unsafe { original.assume_init() };
        let mut raw = original;
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = min_bytes;
        raw.c_cc[libc::VTIME] = timeout_deciseconds;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { fd, original })
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

pub fn read_byte() -> FixtureResult<Option<u8>> {
    let mut byte = [0_u8; 1];
    match io::stdin().read(&mut byte)? {
        0 => Ok(None),
        _ => Ok(Some(byte[0])),
    }
}

pub fn read_until(terminator: &[u8]) -> FixtureResult<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let byte = read_byte()?.ok_or("stdin closed before terminator")?;
        bytes.push(byte);
        if bytes.ends_with(terminator) {
            bytes.truncate(bytes.len() - terminator.len());
            return Ok(bytes);
        }
    }
}

pub fn terminal_size() -> FixtureResult<(u16, u16)> {
    let mut size = MaybeUninit::<libc::winsize>::zeroed();
    if unsafe { libc::ioctl(io::stdin().as_raw_fd(), libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let size = unsafe { size.assume_init() };
    Ok((size.ws_col, size.ws_row))
}

pub fn visible_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| std::ascii::escape_default(*byte))
        .map(char::from)
        .collect()
}
