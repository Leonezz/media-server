//! Binary input from a redirected file or pipe. The reader owns a duplicate
//! handle but never changes the parent's flags. A pipe may stay open without
//! another byte long after the pipeline reaches its frame or duration limit.

use std::io::{self, Read};
#[cfg(any(unix, windows))]
use std::{fs::File, time::Duration};

use tokio_util::sync::CancellationToken;

#[cfg(any(unix, windows))]
const STOP_CHECK: Duration = Duration::from_millis(20);

pub(super) struct MediaStdin {
    #[cfg(any(unix, windows))]
    input: File,
    #[cfg(not(any(unix, windows)))]
    input: io::Stdin,
    stop: CancellationToken,
}

// Read::read_exact retries Interrupted. Keep a distinct error so that a
// requested stop in a partial box can never be mistaken for EOF or bad input.
#[derive(Debug, thiserror::Error)]
#[error("media input stopped")]
struct ReadStopped;

pub(super) fn was_stopped(error: &(dyn std::error::Error + 'static)) -> bool {
    yams_diagnostics::find_source::<io::Error>(error)
        .and_then(io::Error::get_ref)
        .is_some_and(|e| e.is::<ReadStopped>())
}

impl MediaStdin {
    pub(super) fn open(stop: CancellationToken) -> io::Result<Self> {
        // Poll the same unbuffered handle that supplies the bytes. A StdinLock
        // can hold unread data even when the OS pipe is currently empty.
        #[cfg(unix)]
        let input = {
            use std::os::fd::AsFd;
            File::from(io::stdin().as_fd().try_clone_to_owned()?)
        };
        #[cfg(windows)]
        let input = {
            use std::os::windows::io::AsHandle;
            File::from(io::stdin().as_handle().try_clone_to_owned()?)
        };
        #[cfg(not(any(unix, windows)))]
        let input = io::stdin();
        Ok(Self { input, stop })
    }

    fn check_stop(&self) -> io::Result<()> {
        if self.stop.is_cancelled() {
            return Err(io::Error::other(ReadStopped));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn readable(&self, limit: usize) -> io::Result<usize> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(&self.input, PollFlags::IN)];
        let timeout = Timespec::try_from(STOP_CHECK).expect("short poll interval");
        loop {
            self.check_stop()?;
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(err.into()),
                // Read on HUP as well. The pipe may still contain a tail.
                Ok(_) => return Ok(limit),
            }
        }
    }

    #[cfg(windows)]
    fn readable(&self, limit: usize) -> io::Result<usize> {
        use std::{os::windows::io::AsRawHandle, ptr::null_mut};
        use windows_sys::Win32::{
            Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED},
            Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
            System::Pipes::PeekNamedPipe,
        };
        self.check_stop()?;
        let handle = self.input.as_raw_handle();
        // SAFETY: the owned file keeps the duplicated input handle alive.
        if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return Ok(limit);
        }
        loop {
            self.check_stop()?;
            let mut available = 0;
            // SAFETY: this is the only reader. Only the available-byte
            // count is requested and it lives through the synchronous call.
            if unsafe {
                PeekNamedPipe(
                    handle,
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            } == 0
            {
                let error = io::Error::last_os_error();
                return match error.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
                    _ => Err(error),
                };
            }
            if available > 0 {
                return Ok(limit.min(available as usize));
            }
            std::thread::sleep(STOP_CHECK);
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn readable(&self, limit: usize) -> io::Result<usize> {
        self.check_stop()?;
        Ok(limit)
    }
}

impl Read for MediaStdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.readable(buf.len())?;
        if n == 0 {
            return Ok(0);
        }
        self.input.read(&mut buf[..n])
    }
}
