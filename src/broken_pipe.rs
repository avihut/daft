//! End quietly when whoever was reading our output has gone away.
//!
//! In `daft list | head -1`, `head` closes the pipe while daft may still be
//! writing. `println!` answers that with a panic, and release builds turn a
//! panic into an abort: a crash report for something ordinary.
//!
//! The usual cure, restoring the default SIGPIPE action, is wrong here. It
//! needs `unsafe`, and it covers every pipe and socket, so a git child or a
//! coordinator hanging up would kill daft instead of returning an error. The
//! panic hook sees only failed prints.

use std::io::{Error, ErrorKind};

/// What a shell reports for a program ended by SIGPIPE (128 + 13).
const EXIT_CODE: i32 = 141;

/// Exit with [`EXIT_CODE`] when a print fails because its reader is gone.
/// Every other panic goes on to the hook that was installed before.
///
/// Call again after `take_hook()`, which drops this along with the rest.
pub fn install_quiet_exit() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.payload_as_str().is_some_and(is_closed_pipe_print) {
            std::process::exit(EXIT_CODE);
        }
        previous(info);
    }));
}

/// Whether a panic message is `print!`/`eprint!` hitting a closed pipe, e.g.
/// `failed printing to stdout: Broken pipe (os error 32)`.
///
/// The wording after the colon and the number differ by platform, so the
/// number is turned back into an [`ErrorKind`].
fn is_closed_pipe_print(message: &str) -> bool {
    message.starts_with("failed printing to ")
        && message
            .rsplit_once("(os error ")
            .and_then(|(_, rest)| rest.strip_suffix(')')?.parse().ok())
            .is_some_and(|code| Error::from_raw_os_error(code).kind() == ErrorKind::BrokenPipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_a_print_to_a_closed_pipe() {
        let code = if cfg!(windows) { 232 } else { 32 };
        for stream in ["stdout", "stderr"] {
            let error = Error::from_raw_os_error(code);
            assert!(is_closed_pipe_print(&format!(
                "failed printing to {stream}: {error}"
            )));
        }
    }

    #[test]
    fn leaves_other_panics_alone() {
        // EIO on Unix, ERROR_BAD_LENGTH on Windows: a print that failed for
        // another reason.
        let code = if cfg!(windows) { 24 } else { 5 };
        let other = Error::from_raw_os_error(code);
        for message in [
            format!("failed printing to stdout: {other}"),
            "called `Result::unwrap()` on an `Err` value: Broken pipe (os error 32)".into(),
            "index out of bounds: the len is 0 but the index is 0".into(),
        ] {
            assert!(!is_closed_pipe_print(&message), "{message}");
        }
    }
}
