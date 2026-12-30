//! Writing to a terminal, a file or a pipe whose reader may leave early.
//!
//! `println!` panics once `| head` has read enough, which aborts the released
//! binary, in the middle of whatever it was doing.

use std::io::{self, ErrorKind, Write};

use anyhow::{Context, Result};

/// `println!` for a message: nobody left to read it is not an error.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// `eprintln!` for progress, with the same tolerance as [`say`].
macro_rules! note {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub(crate) use {note, say};

/// Write what a command was asked for. A reader that left has what it wanted; any
/// other failure (a full disk) means that the output is not whole.
pub fn print_all(text: &[u8]) -> Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e).context("failed to write the output"),
        _ => Ok(()),
    }
}
