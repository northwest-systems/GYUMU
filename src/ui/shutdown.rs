use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub(super) struct Shutdown;

impl Shutdown {
    pub(super) fn requested(&self) -> bool {
        INTERRUPTED.load(Ordering::Relaxed)
    }

    pub(super) fn stop(&self) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }
}

pub(super) fn install() -> io::Result<Shutdown> {
    INTERRUPTED.store(false, Ordering::Relaxed);
    register()?;
    Ok(Shutdown)
}

#[cfg(unix)]
fn register() -> io::Result<()> {
    use std::ffi::{c_int, c_void};

    unsafe extern "C" {
        fn signal(number: c_int, handler: *const c_void) -> *const c_void;
    }

    extern "C" fn interrupt(_: c_int) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }

    // The handler only stores to a lock-free atomic.
    for number in [libc::SIGINT, libc::SIGTERM] {
        let previous = unsafe { signal(number, interrupt as *const c_void) };
        if previous.addr() == usize::MAX {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn register() -> io::Result<()> {
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }

    extern "system" fn interrupt(event: u32) -> i32 {
        // CTRL_C_EVENT and CTRL_BREAK_EVENT.
        if event <= 1 {
            INTERRUPTED.store(true, Ordering::Relaxed);
            return 1;
        }
        0
    }

    // The handler is a static function with the Windows console callback ABI.
    if unsafe { SetConsoleCtrlHandler(interrupt, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
