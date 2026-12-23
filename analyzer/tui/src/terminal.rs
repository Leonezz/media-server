use std::env;
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::mem;
use std::time::{Duration, Instant};

use crossterm::ExecutableCommand;
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    is_raw_mode_enabled,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};

/// Owns the interactive terminal until explicit restoration or stack unwinding.
pub(crate) struct Screen {
    terminal: Terminal<CrosstermBackend<Box<dyn Write>>>,
    active: bool,
    paste: bool,
    #[cfg(unix)]
    shutdown: unix::Shutdown,
}

impl Screen {
    pub(crate) fn enter() -> io::Result<Self> {
        let stdout = io::stdout();
        check_terminal(
            io::stdin().is_terminal(),
            stdout.is_terminal(),
            env::var_os("TERM").as_deref(),
        )?;
        if is_raw_mode_enabled()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "terminal is already in raw mode",
            ));
        }

        let output: Box<dyn Write> = Box::new(stdout);
        let mut screen = Self {
            terminal: Terminal::new(CrosstermBackend::new(output))?,
            active: false,
            paste: false,
            #[cfg(unix)]
            shutdown: unix::Shutdown::register()?,
        };
        enable_raw_mode()?;
        // Arm each rollback before writing. A failed flush can still have changed the terminal.
        screen.active = true;
        screen
            .terminal
            .backend_mut()
            .execute(EnterAlternateScreen)?;
        #[cfg(unix)]
        unix::configure_input()?;
        screen.paste = true;
        screen
            .terminal
            .backend_mut()
            .execute(EnableBracketedPaste)?;
        Ok(screen)
    }

    pub(crate) fn draw(&mut self, render: impl FnOnce(&mut Frame<'_>)) -> io::Result<()> {
        self.terminal.draw(render).map(|_| ())
    }

    pub(crate) fn read(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        let start = Instant::now();
        loop {
            #[cfg(unix)]
            self.shutdown.check()?;
            let remaining = timeout.saturating_sub(start.elapsed());
            // A signal handler may run on a worker thread and leave the event poll asleep.
            let ready = event::poll(remaining.min(Duration::from_millis(100)));
            #[cfg(unix)]
            self.shutdown.check()?;
            match ready {
                Ok(true) => return event::read().map(Some),
                Ok(false) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
            if start.elapsed() >= timeout {
                return Ok(None);
            }
        }
    }

    pub(crate) fn restore(&mut self) -> io::Result<()> {
        if !mem::take(&mut self.active) {
            return Ok(());
        }
        // A disconnected stdout must never prevent restoring the input discipline.
        let mut result = Ok(());
        let output = self.terminal.backend_mut();
        if self.paste {
            restore_step(&mut result, "paste", output.execute(DisableBracketedPaste));
        }
        restore_step(&mut result, "screen", output.execute(LeaveAlternateScreen));
        let cursor = self.terminal.show_cursor();
        if cursor.is_err() {
            // Ratatui retries a hidden cursor in Drop and eprintln!s on failure.
            // After a PTY hangup stderr can be gone too. Keep our original error
            // and prevent a second write (or panic) during destruction.
            *self.terminal.backend_mut() = CrosstermBackend::new(Box::new(io::sink()));
        }
        restore_step(&mut result, "cursor", cursor);
        restore_step(&mut result, "raw mode", disable_raw_mode());
        result
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::warn!(kind = ?error.kind(), "could not restore terminal during teardown");
        }
    }
}

fn restore_step<T>(first: &mut io::Result<()>, step: &'static str, result: io::Result<T>) {
    if let Err(error) = result {
        if first.is_ok() {
            *first = Err(error);
        } else {
            tracing::warn!(step, kind = ?error.kind(), "additional terminal restoration failure");
        }
    }
}

fn check_terminal(stdin: bool, stdout: bool, term: Option<&OsStr>) -> io::Result<()> {
    if !stdin || !stdout {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TUI requires an interactive terminal on both stdin and stdout",
        ));
    }
    if term.is_some_and(|term| term.eq_ignore_ascii_case("dumb")) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TUI requires a terminal with cursor addressing (TERM=dumb is unsupported)",
        ));
    }
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::AsFd;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::termios::{OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};
    use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
    use signal_hook::{SigId, flag, low_level};

    pub(super) fn configure_input() -> io::Result<()> {
        // Crossterm's use-dev-tty backend drains reads until zero or WouldBlock.
        // A partial paste must return to the timed poll even if the next byte
        // never arrives. disable_raw_mode restores both original settings.
        let stdin = io::stdin();
        let mut mode = tcgetattr(&stdin)?;
        mode.special_codes[SpecialCodeIndex::VMIN] = 0;
        mode.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&stdin, OptionalActions::Now, &mode)?;
        Ok(())
    }

    fn check_input(fd: &impl AsFd) -> io::Result<()> {
        // A disconnected PTY can still pass isatty and report readable EOF.
        // It need not be the controlling terminal, so SIGHUP is not guaranteed.
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        match poll(&mut fds, Some(&Timespec::default())) {
            Err(rustix::io::Errno::INTR) => return Ok(()),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let flags = fds[0].revents();
        if flags.contains(PollFlags::HUP) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if flags.intersects(PollFlags::ERR | PollFlags::NVAL) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    /// Leave terminal I/O to the owning thread, including on partial registration failure.
    #[derive(Default)]
    pub(super) struct Shutdown {
        requested: Arc<AtomicBool>,
        registrations: Vec<SigId>,
    }

    impl Shutdown {
        pub(super) fn register() -> io::Result<Self> {
            let mut shutdown = Self::default();
            for signal in [SIGINT, SIGTERM, SIGHUP, SIGQUIT] {
                let id = flag::register(signal, Arc::clone(&shutdown.requested))?;
                shutdown.registrations.push(id);
            }
            Ok(shutdown)
        }

        pub(super) fn check(&self) -> io::Result<()> {
            if self.requested.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            check_input(&io::stdin())
        }
    }

    impl Drop for Shutdown {
        fn drop(&mut self) {
            for id in self.registrations.drain(..) {
                low_level::unregister(id);
            }
        }
    }

    #[test]
    fn readable_input_is_not_a_hangup_but_eof_interrupts_without_a_signal() {
        use std::io::{Read, Write};

        let (mut input, mut writer) = io::pipe().unwrap();
        check_input(&input).unwrap();
        writer.write_all(b"q").unwrap();
        check_input(&input).unwrap();
        let mut byte = [0; 1];
        input.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"q");
        drop(writer);
        assert_eq!(
            check_input(&input).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_interactive_input_and_output() {
        for (stdin, stdout) in [(true, false), (false, true), (false, false)] {
            let error = check_terminal(stdin, stdout, Some(OsStr::new("xterm"))).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
        check_terminal(true, true, None).unwrap();
        check_terminal(true, true, Some(OsStr::new("xterm-256color"))).unwrap();
    }

    #[test]
    fn rejects_dumb_terminals_before_entering_raw_mode() {
        for term in ["dumb", "DUMB"] {
            let error = check_terminal(true, true, Some(OsStr::new(term))).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("TERM=dumb"));
        }
    }

    #[test]
    fn cleanup_preserves_the_first_io_error() {
        let mut result = Ok(());
        restore_step(
            &mut result,
            "paste",
            Err::<(), _>(io::Error::from_raw_os_error(5)),
        );
        restore_step(&mut result, "screen", Ok(()));
        restore_step(
            &mut result,
            "cursor",
            Err::<(), _>(io::ErrorKind::BrokenPipe.into()),
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
    }
}
