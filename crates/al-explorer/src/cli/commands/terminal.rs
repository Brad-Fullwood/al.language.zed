//! Questions asked on the terminal of this session.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};

use super::terminal_lines;

/// Ask the terminal, not stdin, and return the line typed.
///
/// stdin can be a pipe while the process still has a controlling terminal, and
/// a pipe is what a hook or an agent's shell hands over. Reading `/dev/tty`
/// (`CONIN$` on Windows) reaches the keyboard or nothing.
pub(crate) fn ask(prompt: &str) -> std::io::Result<String> {
    let keyboard = open(if cfg!(windows) { "CONIN$" } else { "/dev/tty" })?;
    let mut screen = open(if cfg!(windows) { "CONOUT$" } else { "/dev/tty" })?;
    write!(screen, "{}", terminal_lines(prompt))?;
    screen.flush()?;
    let mut answer = String::new();
    BufReader::new(keyboard).read_line(&mut answer)?;
    Ok(answer.trim().to_string())
}

// The console APIs behind both Windows names want read and write access.
fn open(device: &str) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).open(device)
}
