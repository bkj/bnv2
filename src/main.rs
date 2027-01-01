//! Binary entry point for `bn` v2.

#[cfg(unix)]
fn reset_sigpipe() {
    const SIGPIPE: i32 = 13;
    const SIG_DFL: usize = 0;
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    // SAFETY: Resetting SIGPIPE to SIG_DFL restores standard Unix pipeline semantics
    // so piping output to `head` or a closed reader terminates cleanly without panicking.
    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

fn main() {
    #[cfg(unix)]
    reset_sigpipe();
    std::process::exit(bn::cli::run());
}
