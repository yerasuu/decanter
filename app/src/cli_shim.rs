//! `decanter-cli.exe`, the console twin of the GUI-subsystem `decanter.exe` on Windows.
//!
//! A GUI-subsystem program is started without a console, so its own CLI output never reaches
//! the terminal that ran it. This one is a console program that runs the sibling `decanter.exe`
//! with the same arguments and the terminal's standard handles, which the child writes to even
//! without a console, and exits with its status. The CLI itself lives only in `decanter`.

use std::process::{Command, ExitCode};

#[expect(
    clippy::print_stderr,
    reason = "this is a console front end: its only way to report a failure is the terminal"
)]
fn main() -> ExitCode {
    let gui = match std::env::current_exe() {
        Ok(path) => path.with_file_name("decanter.exe"),
        Err(err) => {
            eprintln!("cannot locate decanter.exe: {err}");
            return ExitCode::FAILURE;
        }
    };
    match Command::new(&gui).args(std::env::args_os().skip(1)).status() {
        Ok(status) => std::process::exit(exit_code(status.code())),
        Err(err) => {
            eprintln!("cannot run {}: {err}", gui.display());
            ExitCode::FAILURE
        }
    }
}

/// The child's code whole, since `ExitCode` holds only a byte and a Windows one is 32 bits: a crash
/// (`0xC0000005`) would otherwise reach the terminal as an ordinary failure.
fn exit_code(code: Option<i32>) -> i32 {
    code.unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::exit_code;

    #[test]
    fn a_code_past_a_byte_is_passed_through() {
        let access_violation = 0xC000_0005_u32.cast_signed();
        for code in [0, 3, 255, 256, 9009, -1, access_violation] {
            assert_eq!(exit_code(Some(code)), code);
        }
        assert_eq!(exit_code(None), 1);
    }
}
