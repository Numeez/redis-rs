use std::{
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIG_ERR: usize = usize::MAX;

pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);
pub static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
    fn write(fd: i32, buf: *const u8, count: usize) -> isize;
}

extern "C" fn on_signal(_signum: i32) {
    SHUTDOWN.store(true, Ordering::SeqCst);
    let fd = WAKE_FD.load(Ordering::SeqCst);
    let byte: u8 = 1;
    if fd >= 0 {
        unsafe {
            write(fd, &byte as *const u8, 1);
        }
    }
}

pub fn setup() -> std::io::Result<(UnixStream, UnixStream)> {
    let (read_stream, write_stream) = UnixStream::pair()?;
    read_stream.set_nonblocking(true)?;
    write_stream.set_nonblocking(true)?;
    WAKE_FD.store(write_stream.as_raw_fd(), Ordering::SeqCst);
    for signum in [SIGINT, SIGTERM] {
        let result = unsafe { signal(signum, on_signal as extern "C" fn(i32) as usize) };
        if result == SIG_ERR {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((read_stream, write_stream))
}
