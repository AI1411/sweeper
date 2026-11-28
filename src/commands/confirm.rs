use std::io::{self, BufRead, Write};

use crate::style;

/// Shown when a kill or reclaim prompt would read a pipe, file, or other non-terminal.
pub const NON_TTY_CONFIRM_MSG: &str = "\
refusing to read a confirmation from non-terminal stdin. Piped answers are ignored. \
Pass --yes to confirm without a prompt (--yes does not send SIGKILL; pass --force for that)";

pub fn stdin_is_terminal() -> bool {
    std::io::IsTerminal::is_terminal(&io::stdin())
}

/// Read a yes/no answer.
///
/// `--yes` (`assume_yes`) affirms without reading. A non-terminal stdin is an
/// error and is not read, so `yes | sw …` cannot accept a kill.
pub fn confirm_read(
    prompt: &str,
    assume_yes: bool,
    is_terminal: bool,
    reader: &mut dyn BufRead,
) -> io::Result<bool> {
    if assume_yes {
        eprintln!("{} {} yes (--yes)", prompt, style::dim("[y/N]"));
        return Ok(true);
    }
    if !is_terminal {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            NON_TTY_CONFIRM_MSG,
        ));
    }
    print!("{} {} ", prompt, style::dim("[y/N]"));
    io::stdout().flush()?;
    let mut buf = String::new();
    reader.read_line(&mut buf)?;
    Ok(is_affirmative(&buf))
}

pub fn confirm(prompt: &str, assume_yes: bool) -> io::Result<bool> {
    let stdin = io::stdin();
    let is_terminal = std::io::IsTerminal::is_terminal(&stdin);
    let mut reader = stdin.lock();
    confirm_read(prompt, assume_yes, is_terminal, &mut reader)
}

/// Read one interactive line. Non-terminal stdin is refused and not read.
pub fn read_terminal_line(prompt: &str, deny_message: &str) -> io::Result<String> {
    let stdin = io::stdin();
    let is_terminal = std::io::IsTerminal::is_terminal(&stdin);
    if !is_terminal {
        return Err(io::Error::new(io::ErrorKind::Unsupported, deny_message));
    }
    print!("{prompt} ");
    io::stdout().flush()?;
    let mut buf = String::new();
    stdin.lock().read_line(&mut buf)?;
    Ok(buf)
}

fn is_affirmative(line: &str) -> bool {
    matches!(line.trim(), "y" | "Y" | "yes" | "YES")
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;

    #[test]
    fn piped_yes_is_not_read() {
        let mut input = Cursor::new(&b"y\nyes\n"[..]);
        let err = confirm_read("Kill this process?", false, false, &mut input).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("non-terminal"), "{err}");
        assert!(err.to_string().contains("--yes"), "{err}");
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "y\nyes\n");
    }

    #[test]
    fn assume_yes_does_not_read_a_decline() {
        let mut input = Cursor::new(&b"n\n"[..]);
        let answer = confirm_read("Kill this process?", true, false, &mut input).unwrap();
        assert!(answer);
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "n\n");
    }

    #[test]
    fn terminal_reads_only_an_explicit_yes() {
        let mut yes = Cursor::new(&b"y\n"[..]);
        assert!(confirm_read("Kill?", false, true, &mut yes).unwrap());
        let mut no = Cursor::new(&b"n\n"[..]);
        assert!(!confirm_read("Kill?", false, true, &mut no).unwrap());
        let mut empty = Cursor::new(&b"\n"[..]);
        assert!(!confirm_read("Kill?", false, true, &mut empty).unwrap());
    }
}
