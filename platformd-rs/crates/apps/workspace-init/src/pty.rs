// pty — the small slab of unsafe FFI behind a PTY-backed launch.
//
// Contained here so process.rs stays about plumbing, not ioctls. We hand
// the child a real controlling terminal (so it line-buffers, echoes, and
// honours job-control signals) and keep the master fd on our side for
// merged read + stdin write + resize.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use anyhow::{anyhow, Result};

/// The two ends of a freshly-opened pseudoterminal. The master is the
/// parent's side (non-blocking + close-on-exec so it never leaks into the
/// child); the slave becomes the child's controlling terminal.
pub struct PtyPair {
    pub master: OwnedFd,
    pub slave: OwnedFd,
}

/// openpty(3) with an initial window size. cols/rows of 0 are clamped to 1
/// so a caller that didn't set a size still gets a sane terminal.
pub fn open(cols: u16, rows: u16) -> Result<PtyPair> {
    let (mut m, mut s): (RawFd, RawFd) = (-1, -1);
    let ws = winsize(cols, rows);
    // SAFETY: m/s are valid out-params; a null termp means default termios.
    let rc = unsafe {
        libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws)
    };
    if rc != 0 {
        return Err(anyhow!("openpty: {}", io::Error::last_os_error()));
    }
    // SAFETY: openpty just minted these fds; we take sole ownership.
    let master = unsafe { OwnedFd::from_raw_fd(m) };
    let slave = unsafe { OwnedFd::from_raw_fd(s) };
    set_nonblocking(master.as_raw_fd())?;
    set_cloexec(master.as_raw_fd())?;
    Ok(PtyPair { master, slave })
}

/// Resize a PTY by ioctl on the master fd. The kernel then delivers
/// SIGWINCH to the foreground process group.
pub fn set_winsize(fd: RawFd, cols: u16, rows: u16) -> Result<()> {
    let ws = winsize(cols, rows);
    // SAFETY: fd is our live master; &ws outlives the call.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) } != 0 {
        return Err(anyhow!("TIOCSWINSZ: {}", io::Error::last_os_error()));
    }
    Ok(())
}

/// Make `slave_fd` the child's controlling terminal and wire it onto
/// stdin/stdout/stderr. Runs inside the post-fork / pre-exec window, so it
/// stays minimal and touches only async-signal-safe syscalls. Order is
/// deliberate and self-contained (we dup2 ourselves rather than leaning on
/// Command's stdio wiring) so it's independent of when the runtime sets up
/// the child's fds.
///
/// # Safety
/// Must only be called from a `Command::pre_exec` closure (single-threaded
/// child between fork and exec), with `slave_fd` open.
pub unsafe fn make_controlling_tty(slave_fd: RawFd) -> io::Result<()> {
    // New session → we become session leader with no controlling tty.
    if libc::setsid() < 0 {
        return Err(io::Error::last_os_error());
    }
    // Best-effort: claim the slave as controlling tty (job control / signal
    // delivery). Don't fail the spawn if a sandbox forbids it — plain PTY
    // I/O works regardless.
    libc::ioctl(slave_fd, libc::TIOCSCTTY, 0);
    for target in 0..3 {
        if libc::dup2(slave_fd, target) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if slave_fd > 2 {
        libc::close(slave_fd);
    }
    Ok(())
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn set_nonblocking(fd: RawFd) -> Result<()> {
    // SAFETY: fd is live; F_GETFL/F_SETFL take no pointers.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(anyhow!("fcntl F_GETFL: {}", io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(anyhow!("fcntl F_SETFL O_NONBLOCK: {}", io::Error::last_os_error()));
    }
    Ok(())
}

fn set_cloexec(fd: RawFd) -> Result<()> {
    // SAFETY: fd is live; F_GETFD/F_SETFD take no pointers.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(anyhow!("fcntl F_GETFD: {}", io::Error::last_os_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(anyhow!("fcntl F_SETFD FD_CLOEXEC: {}", io::Error::last_os_error()));
    }
    Ok(())
}
