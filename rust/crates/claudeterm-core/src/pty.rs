//! Pseudo-terminal: open a PTY pair and run a program as its session leader.
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

pub struct Pty {
    master: File,
    pub child: Child,
}

fn winsize(cols: u16, rows: u16, px: (u16, u16)) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: cols.saturating_mul(px.0),
        ws_ypixel: rows.saturating_mul(px.1),
    }
}

/// What the child sees as its terminal. We speak xterm's dialect (plus the modern
/// extensions apps probe for at runtime), so the standard terminfo entry is right.
pub const TERM: &str = "xterm-256color";

impl Pty {
    /// Run `argv` on a new PTY of `cols`x`rows`; `px` is the cell size in pixels.
    pub fn spawn<S: AsRef<OsStr>>(
        argv: &[S],
        cols: u16,
        rows: u16,
        px: (u16, u16),
        cwd: Option<&std::path::Path>,
    ) -> io::Result<Pty> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
        let (mut m, mut s) = (0, 0);
        let mut ws = winsize(cols, rows, px);
        // SAFETY: out-params are valid; name/termios are optional (null).
        if unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty just gave us these fds and nobody else owns them.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        set_cloexec(master.as_raw_fd());

        let mut cmd = Command::new(prog);
        cmd.args(args)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .env("TERM", TERM)
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "claudeterm")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"))
            .env_remove("TERMINFO")
            .env_remove("TERMCAP");
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                // stdin is the slave now: make it our controlling terminal
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // undo signal dispositions a parent (e.g. a GUI) may have set
                for sig in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                    libc::SIGPIPE,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        Ok(Pty {
            master: File::from(master),
            child,
        })
    }

    /// Reader and writer handles (the same fd, duplicated) for separate threads.
    pub fn reader(&self) -> io::Result<File> {
        self.master.try_clone()
    }
    pub fn writer(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    pub fn resize(&self, cols: u16, rows: u16, px: (u16, u16)) -> io::Result<()> {
        let ws = winsize(cols, rows, px);
        // SAFETY: valid fd and winsize pointer.
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Process group in the foreground of the terminal (what the user is "running").
    pub fn foreground_pid(&self) -> Option<i32> {
        // SAFETY: plain query on a valid fd.
        let p = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        (p > 0).then_some(p)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // like closing a terminal window: the session gets SIGHUP
        // SAFETY: signalling our own child's process group.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGHUP);
        }
        let _ = self.child.try_wait();
    }
}

fn set_cloexec(fd: i32) {
    // SAFETY: fcntl on a valid fd.
    unsafe {
        let f = libc::fcntl(fd, libc::F_GETFD);
        libc::fcntl(fd, libc::F_SETFD, f | libc::FD_CLOEXEC);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn runs_with_tty_and_size() {
        let p = Pty::spawn(
            &["/bin/sh", "-c", "stty size; tty; echo $TERM"],
            91,
            27,
            (8, 16),
            None,
        )
        .unwrap();
        let mut r = p.reader().unwrap();
        let mut out = String::new();
        let mut buf = [0u8; 4096];
        // read until EOF (EIO on macOS once the child exits)
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(out.contains("27 91"), "{out}");
        assert!(out.contains("/dev/ttys"), "{out}");
        assert!(out.contains("xterm-256color"), "{out}");
    }

    #[test]
    fn echo_and_resize() {
        let p = Pty::spawn(
            &["/bin/sh", "-c", "read x; stty size; echo got:$x"],
            80,
            24,
            (8, 16),
            None,
        )
        .unwrap();
        p.resize(100, 30, (8, 16)).unwrap();
        p.writer().unwrap().write_all(b"hello\n").unwrap();
        let mut r = p.reader().unwrap();
        let mut out = String::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(out.contains("30 100") && out.contains("got:hello"), "{out}");
    }
}
