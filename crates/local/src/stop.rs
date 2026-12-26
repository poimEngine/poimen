//! For a command that stays in the foreground and owns other programs: learn that it was asked to
//! stop, so that it can stop them first, and take them along if it is killed outright.
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};

/// From now on Ctrl-C, SIGTERM and a closed terminal arrive here instead of ending the process.
/// Call it before starting any thread, since only threads started later inherit the block.
/// Programs inherit it as well: start them through [`ends_with_us`], which lifts it.
pub fn stop_requests() -> io::Result<Receiver<()>> {
    // SAFETY: `set` is initialised by sigemptyset before any other use, and is ours alone.
    let set = unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        match libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) {
            0 => set,
            e => return Err(io::Error::from_raw_os_error(e)),
        }
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut got = 0;
        // SAFETY: both pointers are valid for the call.
        while unsafe { libc::sigwait(&set, &mut got) } == 0 && tx.send(()).is_ok() {}
    });
    Ok(rx)
}

/// Start the program with no signal blocked, whatever we block. On Linux it also ends when the
/// thread that starts it goes away, however that happens; elsewhere, killing us with SIGKILL leaves
/// it running.
pub fn ends_with_us(command: &mut Command) -> &mut Command {
    // SAFETY: sigemptyset, pthread_sigmask and prctl may be called between fork and exec, and `none`
    // is initialised before use.
    unsafe {
        command.pre_exec(|| {
            let mut none = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut none);
            match libc::pthread_sigmask(libc::SIG_SETMASK, &none, std::ptr::null_mut()) {
                0 => {}
                e => return Err(io::Error::from_raw_os_error(e)),
            }
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    }
}
