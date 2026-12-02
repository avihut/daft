//! In a process of its own: it installs signal handlers that stay.
#![cfg(unix)]

use daft::git::cancel::CancelFlag;
use nix::sys::signal::{Signal, raise};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::Ordering;

const SIGNALS: [Signal; 3] = [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP];

/// The flag is up by the time the handler returns. A handler that only wakes
/// a thread (`ctrlc`'s) leaves workers a window to begin another removal in.
#[test]
fn a_signal_cancels_the_run_before_any_thread_has_to_run() {
    for signal in SIGNALS {
        let flag = CancelFlag::new();
        let ended_by = flag.cancel_on_signals();
        assert!(!flag.is_cancelled());
        // Delivered to this thread, and handled before `raise` returns.
        raise(signal).unwrap();
        assert!(flag.is_cancelled(), "{signal}");
        assert_eq!(ended_by.load(Ordering::SeqCst), signal as usize);
    }
}

/// Not a test: what the one below runs in a process that is meant to die.
#[test]
#[ignore = "run by a_disarmed_process_dies_of_the_signal_on_the_spot"]
fn die() {
    let Ok(signal) = std::env::var("DIE_OF") else {
        return;
    };
    let signal: Signal = signal.parse().unwrap();
    // Returns, so that what follows depends on the signal alone.
    daft::interrupt::set_behavior(|| {});
    CancelFlag::new().cancel_on_signals();
    daft::interrupt::disarm();
    if std::env::var_os("REARM").is_some() {
        daft::interrupt::set_behavior(|| {});
    }
    raise(signal).unwrap();
    std::process::exit(7);
}

/// Once a table is closed a signal kills daft as it would have without one,
/// until something arms a behavior of its own.
#[test]
fn a_disarmed_process_dies_of_the_signal_on_the_spot() {
    let run = |signal: Signal, rearm: bool| {
        let mut this = std::process::Command::new(std::env::current_exe().unwrap());
        this.args(["--exact", "die", "--ignored", "--nocapture"])
            .env("DIE_OF", signal.as_str())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if rearm {
            this.env("REARM", "1");
        }
        this.status().unwrap()
    };
    for signal in SIGNALS {
        assert_eq!(run(signal, false).signal(), Some(signal as i32), "{signal}");
        assert_eq!(run(signal, true).code(), Some(7), "{signal}, rearmed");
    }
}
