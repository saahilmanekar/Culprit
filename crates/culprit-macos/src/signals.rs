use std::sync::mpsc::{self, Receiver};
use std::{io, mem, ptr, thread};

/// Ctrl+C, a normal request to stop, and closing the terminal window.
const STOP: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// From now on, a signal to stop only sends a message, instead of ending the program.
///
/// Call this before starting any other thread, because threads only leave the signals alone if
/// the thread that started them does.
pub fn stop_requests() -> io::Result<Receiver<()>> {
    // SAFETY: a set of signals is only bits, so zeros are fine, and `sigemptyset` fills it in.
    // The other calls only read or change it.
    let signals = unsafe {
        let mut signals: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in STOP {
            libc::sigaddset(&mut signals, signal);
        }
        match libc::pthread_sigmask(libc::SIG_BLOCK, &signals, ptr::null_mut()) {
            0 => signals,
            error => return Err(io::Error::from_raw_os_error(error)),
        }
    };

    let (sender, requests) = mpsc::channel();
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut signal = 0;
            // SAFETY: macOS writes one number into `signal`, which outlives the call.
            while unsafe { libc::sigwait(&signals, &mut signal) } == 0 {
                if sender.send(()).is_err() {
                    return;
                }
            }
        })?;
    Ok(requests)
}
