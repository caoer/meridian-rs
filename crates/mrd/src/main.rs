//! Process wiring for the `mrd` bin: collect argv and hand off to `mrd::run`.

use std::any::Any;
use std::panic;
use std::process::ExitCode;

/// Exit status when stdout's reader is gone (`128 + SIGPIPE`), as a shell reports it.
const EXIT_PIPE: u8 = 141;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `println!` panics when the reader has closed the pipe (`mrd sql … | head`). That is the
    // reader's choice, not a fault: say nothing and unwind, so every guard still drops.
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if !stdout_closed(info.payload()) {
            report(info);
        }
    }));
    match panic::catch_unwind(|| mrd::run(&args)) {
        Ok(code) => code,
        Err(cause) if stdout_closed(&*cause) => ExitCode::from(EXIT_PIPE),
        Err(cause) => panic::resume_unwind(cause),
    }
}

/// The panic is std's own for a `print!` into a closed pipe.
fn stdout_closed(cause: &(dyn Any + Send)) -> bool {
    cause
        .downcast_ref::<String>()
        .is_some_and(|said| said.starts_with("failed printing to stdout: Broken pipe"))
}
