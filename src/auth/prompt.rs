use super::{AuthRequest, Password, PasswordReply};
use crate::runner::Cancellation;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use zeroize::{Zeroize, Zeroizing};

/// Production plain-mode consumer. Terminal state and all input buffers have one owner.
pub struct PlainPrompt {
    tty: Option<File>,
}

impl Default for PlainPrompt {
    fn default() -> Self {
        Self::new()
    }
}

impl PlainPrompt {
    pub fn new() -> Self {
        Self {
            tty: if std::io::stdin().is_terminal() {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                    .ok()
            } else {
                None
            },
        }
    }

    pub fn respond(&mut self, request: AuthRequest, cancellation: &Cancellation) {
        let reply = self
            .read(&request, cancellation)
            .unwrap_or(PasswordReply::Cancel);
        request.one_use_reply.respond(reply);
    }

    fn read(
        &mut self,
        request: &AuthRequest,
        cancellation: &Cancellation,
    ) -> io::Result<PasswordReply> {
        let Some(tty) = &mut self.tty else {
            return Ok(PasswordReply::Cancel);
        };
        if !request.is_active() || cancellation.is_cancelled() {
            return Ok(PasswordReply::Cancel);
        }
        let original = nix::sys::termios::tcgetattr(&*tty).map_err(io::Error::other)?;
        let mut mode = original.clone();
        mode.local_flags
            .remove(nix::sys::termios::LocalFlags::ECHO | nix::sys::termios::LocalFlags::ICANON);
        mode.control_chars[nix::sys::termios::SpecialCharacterIndices::VMIN as usize] = 0;
        mode.control_chars[nix::sys::termios::SpecialCharacterIndices::VTIME as usize] = 0;
        nix::sys::termios::tcsetattr(&*tty, nix::sys::termios::SetArg::TCSANOW, &mode)
            .map_err(io::Error::other)?;
        let terminal = PromptTerminal { tty, original };
        write!(
            terminal.tty,
            "[{}] {} (Escape cancels): ",
            request.registered_job, request.sanitized_prompt
        )?;
        terminal.tty.flush()?;
        let mut password = Password::new();
        let mut scratch = Zeroizing::new([0; 1]);
        loop {
            if !request.is_active() || cancellation.is_cancelled() {
                return Ok(PasswordReply::Cancel);
            }
            let mut fd = libc::pollfd {
                fd: terminal.tty.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `fd` points to the live tty descriptor and is valid for this poll call.
            let ready = unsafe { libc::poll(&mut fd, 1, 20) };
            if ready == -1 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(io::Error::last_os_error());
            }

            if fd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                return Ok(PasswordReply::Cancel);
            }
            if ready == 0 {
                continue;
            }
            if terminal.tty.read(&mut scratch[..])? == 0 {
                continue;
            }
            match scratch[0] {
                b'\r' | b'\n' => return Ok(PasswordReply::Submit(password)),
                27 => return Ok(PasswordReply::Cancel),
                3 => {
                    cancellation.cancel();
                    return Ok(PasswordReply::Cancel);
                }
                8 | 127 => password.backspace(),
                byte => {
                    password.push(byte).map_err(io::Error::other)?;
                }
            }

            scratch.zeroize();
        }
    }
}

struct PromptTerminal<'a> {
    tty: &'a mut File,
    original: nix::sys::termios::Termios,
}

impl Drop for PromptTerminal<'_> {
    fn drop(&mut self) {
        if nix::sys::termios::tcflush(&*self.tty, nix::sys::termios::FlushArg::TCIFLUSH).is_err() {
            // Restoration continues even when flushing an already-closed tty fails.
        }
        if nix::sys::termios::tcsetattr(
            &*self.tty,
            nix::sys::termios::SetArg::TCSANOW,
            &self.original,
        )
        .is_err()
        {
            // This is the last restoration attempt during Drop.
        }
        if writeln!(self.tty).is_err() {
            // A closed tty cannot accept the visual newline.
        }
    }
}
