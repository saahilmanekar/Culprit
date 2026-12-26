use culprit::daemon;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::{env, panic};

fn main() -> ExitCode {
    // Rust's own message can have a path with the user's name in it.
    panic::set_hook(Box::new(|crash| {
        let place = crash.location().map(|place| {
            let file = Path::new(place.file()).file_name().unwrap_or_default();
            format!(" in {}, line {}", file.display(), place.line())
        });
        complain(&format!("Culprit crashed{}.", place.unwrap_or_default()));
    }));

    let arguments: Vec<_> = env::args_os().skip(1).collect();
    if arguments != ["daemon"] {
        complain(
            "Usage: culprit daemon

Records what your Mac is doing until you press Ctrl+C.",
        );
        return ExitCode::from(2);
    }
    let Some(home) = env::home_dir().filter(|home| home.is_absolute()) else {
        complain("Culprit couldn't find your home folder.");
        return ExitCode::FAILURE;
    };
    match daemon::run(&home) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            complain(&problem);
            ExitCode::FAILURE
        }
    }
}

/// Unlike `eprintln`, this doesn't crash if the terminal is gone.
fn complain(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}
