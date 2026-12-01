#![cfg(test)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod sessions;

const SECRET: &[u8] = b"[]ique-fixture-secret42\n";

#[test]
fn final_job_completion_overlay_precedes_terminal_exit() {
    for (code, overlay) in [(0, "✓ succeeded"), (7, "✗ failed")] {
        let fixture = Fixture::new();
        fixture.jobs(&job(
            "last",
            "none",
            &format!("['/bin/sh', '-c', 'printf done; exit {code}']"),
        ));
        let started = Instant::now();
        let mut run = PtyRun::spawn(&mut fixture.ui_command());
        let status = run.finish(&[], Duration::from_secs(5));
        assert_eq!(status.success(), code == 0);
        assert!(started.elapsed() >= Duration::from_millis(500));
        let output = String::from_utf8_lossy(&run.output);
        assert!(output.contains(overlay), "{output}");
        assert_eq!(output.contains("last (last) · exit 7"), code != 0);
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let bin = directory.path().join("bin");
        let config = directory.path().join("fixture.toml");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&bin).unwrap();
        executable(&bin.join("sudo"), include_str!("../fixtures/auth-sudo.sh"));
        executable(&bin.join("brew"), include_str!("../fixtures/auth-brew.sh"));
        Self {
            directory,
            home,
            bin,
            config,
        }
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn jobs(&self, text: &str) {
        fs::write(&self.config, format!("version = 1\n{text}")).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sup"));
        command
            .arg("--config")
            .arg(&self.config)
            .arg("--no-tui")
            .arg("run")
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_CACHE_HOME", self.root().join("cache"))
            .env("PATH", &self.bin)
            .env("TERM", "xterm-256color")
            .env("FIXTURE_ROOT", self.root())
            .current_dir(&self.home);
        command
    }

    fn ui_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sup"));
        command
            .arg("--config")
            .arg(&self.config)
            .arg("run")
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_CACHE_HOME", self.root().join("cache"))
            .env("PATH", &self.bin)
            .env("FIXTURE_ROOT", self.root())
            .current_dir(&self.home);
        command
    }

    fn trace(&self) -> String {
        fs::read_to_string(self.root().join("trace")).unwrap_or_default()
    }

    fn assert_no_secret(&self, output: &[u8]) {
        let secret = &SECRET[..SECRET.len() - 1];
        assert!(
            !output.windows(secret.len()).any(|bytes| bytes == secret),
            "secret echoed"
        );
        let mut directories = vec![self.root().to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    directories.push(entry.path());
                } else {
                    let bytes = fs::read(entry.path()).unwrap();
                    assert!(
                        !bytes.windows(secret.len()).any(|bytes| bytes == secret),
                        "secret persisted in {:?}",
                        entry.path()
                    );
                }
            }
        }
    }

    fn assert_socket_removed(&self) {
        if let Ok(coordinates) = fs::read_to_string(self.root().join("coordinates")) {
            let socket = Path::new(coordinates.lines().next().unwrap());
            assert!(!socket.exists(), "socket leaked");
            assert!(
                !socket.parent().unwrap().exists(),
                "private directory leaked"
            );
        }
    }
}

fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn job(name: &str, auth: &str, command: &str) -> String {
    format!(
        "[[jobs]]\nname = '{name}'\nphase = 'core'\nauth = '{auth}'\noptional = false\ncommand = {command}\n"
    )
}

struct PtyRun {
    child: Child,
    master: Option<File>,
    observer: Option<File>,
    original: TerminalSettings,
    output: Vec<u8>,
    root: PathBuf,
}

impl PtyRun {
    fn spawn(command: &mut Command) -> Self {
        let root = PathBuf::from(
            command
                .get_envs()
                .find(|(key, _)| *key == "FIXTURE_ROOT")
                .unwrap()
                .1
                .unwrap(),
        );
        // The shell keeps the controlling terminal alive while recording restoration.
        let mut owner = Command::new("/bin/sh");
        for marker in ["terminal-ready", "terminal-release"] {
            let path = root.join(marker);
            if path.exists() {
                fs::remove_file(path).expect("remove stale terminal marker");
            }
        }

        owner.args(["-c", "trap '' INT HUP QUIT; \"$@\" < /dev/tty & pid=$!; echo $pid > \"$FIXTURE_ROOT/sup-pid\"; wait $pid; status=$?; : > \"$FIXTURE_ROOT/terminal-ready\"; while [ ! -f \"$FIXTURE_ROOT/terminal-release\" ]; do /bin/sleep 0.01; done; exit $status", "pty-owner"])
            .arg(command.get_program()).args(command.get_args()).env_clear()
            .envs(command.get_envs().filter_map(|(key, value)| value.map(|value| (key, value))))
            .current_dir(command.get_current_dir().unwrap());
        let mut command = owner;
        let mut master = -1;
        let mut slave = -1;
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            // SAFETY: `openpty` initializes both descriptors and receives a valid winsize pointer.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: `openpty` returned each owned descriptor exactly once.
        let master = unsafe { File::from_raw_fd(master) };
        // SAFETY: `openpty` returned each owned descriptor exactly once.
        let observer = unsafe { File::from_raw_fd(slave) };
        for descriptor in [master.as_raw_fd(), observer.as_raw_fd()] {
            assert_ne!(
                // SAFETY: `descriptor` is an open descriptor owned by one of these Files.
                unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) },
                -1
            );
        }

        assert_ne!(
            // SAFETY: The master descriptor is open and owned by `master`.
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            -1
        );
        command
            .stdin(Stdio::from(observer.try_clone().unwrap()))
            .stdout(Stdio::from(observer.try_clone().unwrap()))
            .stderr(Stdio::from(observer.try_clone().unwrap()));
        // SAFETY: `pre_exec` performs only async-signal-safe libc calls before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) == -1
                    || libc::tcsetpgrp(0, libc::getpgrp()) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }

                libc::signal(libc::SIGTTIN, libc::SIG_DFL);
                libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                Ok(())
            });
        }

        let original = TerminalSettings::read(&observer);
        Self {
            child: command.spawn().unwrap(),
            original,
            master: Some(master),
            observer: Some(observer),
            output: Vec::new(),
            root,
        }
    }

    fn read(&mut self) {
        let mut chunk = [0; 4096];
        loop {
            match self.master.as_mut().unwrap().read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(count) => self.output.extend_from_slice(&chunk[..count]),
            }
        }
    }

    fn input(&mut self, mut bytes: &[u8], deadline: Instant) {
        while !bytes.is_empty() {
            // Darwin PTYs can accept far less than a password-sized write.
            // Drain output and retry partial/nonblocking writes under the test deadline.
            self.read();
            assert!(Instant::now() < deadline, "PTY input stalled");
            match self
                .master
                .as_mut()
                .unwrap()
                .write(&bytes[..bytes.len().min(64)])
            {
                Ok(0) => panic!("PTY input closed"),
                Ok(count) => bytes = &bytes[count..],
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("PTY input failed: {error}"),
            }
        }
    }

    fn until_prompt(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.read();
            if String::from_utf8_lossy(&self.output).contains("(Escape cancels):") {
                let mode = nix::sys::termios::tcgetattr(self.observer.as_ref().unwrap()).unwrap();
                assert!(
                    !mode
                        .local_flags
                        .contains(nix::sys::termios::LocalFlags::ECHO)
                );
                return;
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "exited before prompt: {}",
                String::from_utf8_lossy(&self.output)
            );
            assert!(
                Instant::now() < deadline,
                "no prompt: {}",
                String::from_utf8_lossy(&self.output)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn until_tui_prompt(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.read();
            if String::from_utf8_lossy(&self.output).contains("Password:") {
                let mode = nix::sys::termios::tcgetattr(self.observer.as_ref().unwrap()).unwrap();
                assert!(
                    !mode
                        .local_flags
                        .contains(nix::sys::termios::LocalFlags::ECHO)
                );
                return;
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "exited before TUI modal: {}",
                String::from_utf8_lossy(&self.output)
            );
            assert!(
                Instant::now() < deadline,
                "no TUI modal: {}",
                String::from_utf8_lossy(&self.output)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish_tui_prompt(&mut self, secret: &[u8], timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        let mut submitted = false;
        let mut restored = false;
        let mut resized = false;
        loop {
            self.read();
            let output = String::from_utf8_lossy(&self.output);
            if !submitted && output.contains("Password:") {
                let mode = nix::sys::termios::tcgetattr(self.observer.as_ref().unwrap()).unwrap();
                assert!(
                    !mode
                        .local_flags
                        .contains(nix::sys::termios::LocalFlags::ECHO)
                );
                if !resized {
                    let size = libc::winsize {
                        ws_row: 30,
                        ws_col: 100,
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    assert_eq!(
                        // SAFETY: The master PTY descriptor is open and `size` is initialized.
                        unsafe {
                            libc::ioctl(
                                self.master.as_ref().unwrap().as_raw_fd(),
                                libc::TIOCSWINSZ,
                                &size,
                            )
                        },
                        0
                    );
                    resized = true;
                }
                self.input(b"\x1b[A\t\x1b[Z\x1b[5~\x1b[6~\x1b[F", deadline);
                self.input(b"\x1b[<64;2;2M\x1b[<65;2;2M", deadline);
                self.input(&secret[..secret.len().saturating_sub(1)], deadline);
                self.input(b"\r", deadline);
                submitted = true;
            }
            if !restored && self.root.join("terminal-ready").exists() {
                assert_eq!(
                    self.original,
                    TerminalSettings::read(self.observer.as_ref().unwrap()),
                    "terminal flags leaked"
                );
                fs::write(self.root.join("terminal-release"), "").unwrap();
                restored = true;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                self.read();
                assert!(
                    submitted,
                    "password modal never appeared: {}",
                    String::from_utf8_lossy(&self.output)
                );
                assert!(restored, "terminal owner exited before inspection");
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "TUI auth timed out: {}",
                String::from_utf8_lossy(&self.output)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(&mut self, replies: &[&[u8]], timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        let mut replied = 0;
        let mut restored = false;
        loop {
            self.read();
            let prompts = String::from_utf8_lossy(&self.output)
                .matches("(Escape cancels):")
                .count();
            if prompts > replied && replied < replies.len() {
                self.input(replies[replied], deadline);
                replied += 1;
            }

            if !restored && self.root.join("terminal-ready").exists() {
                assert_eq!(
                    self.original,
                    TerminalSettings::read(self.observer.as_ref().unwrap()),
                    "terminal flags leaked"
                );
                fs::write(self.root.join("terminal-release"), "").unwrap();
                restored = true;
            }

            if let Some(status) = self.child.try_wait().unwrap() {
                self.read();
                assert!(restored, "terminal owner exited before inspection");
                return status;
            }

            assert!(
                Instant::now() < deadline,
                "CLI hung: {}",
                String::from_utf8_lossy(&self.output)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for PtyRun {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }

        let pid = fs::read_to_string(self.root.join("sup-pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
            .unwrap_or(self.child.id() as i32);
        // SAFETY: `pid` is the process ID read from this fixture's child marker.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }

        fs::write(self.root.join("terminal-release"), "").expect("release fixture terminal owner");
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            self.read();
            thread::sleep(Duration::from_millis(10));
        }

        if self.child.try_wait().ok().flatten().is_none() {
            // Exact fixture-owned groups cover descendants after their parent exits.
            let groups = fs::read_to_string(self.root.join("job-groups")).unwrap_or_default();
            for group in groups
                .lines()
                .filter_map(|line| line.trim().parse::<i32>().ok())
            {
                if group > 0 {
                    // SAFETY: Each group ID came from this fixture's synthetic job record.
                    unsafe {
                        libc::kill(-group, libc::SIGCONT);
                        libc::kill(-group, libc::SIGKILL);
                    }
                }
            }

            let deadline = Instant::now() + Duration::from_secs(1);
            while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                self.read();
                thread::sleep(Duration::from_millis(10));
            }
        }

        // Closing both parent descriptors releases Darwin's PTY close/drain wait.
        // Reap only after releasing these resources, including during panic cleanup.
        self.master.take();
        self.observer.take();
        if let Err(error) = self.child.kill() {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidInput,
                "cannot terminate fixture owner"
            );
        }
        self.child.wait().expect("reap fixture terminal owner");
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TerminalSettings {
    input: libc::tcflag_t,
    output: libc::tcflag_t,
    control: libc::tcflag_t,
    local: libc::tcflag_t,
    characters: [libc::cc_t; libc::NCCS],
    input_speed: libc::speed_t,
    output_speed: libc::speed_t,
    #[cfg(target_os = "linux")]
    line: libc::cc_t,
}

impl TerminalSettings {
    fn read(terminal: &File) -> Self {
        let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            // SAFETY: `terminal` is open and `mode` points to writable termios storage.
            unsafe { libc::tcgetattr(terminal.as_raw_fd(), mode.as_mut_ptr()) },
            0
        );
        // SAFETY: `tcgetattr` succeeded and initialized `mode`.
        let mode = unsafe { mode.assume_init() };
        Self {
            input: mode.c_iflag,
            output: mode.c_oflag,
            control: mode.c_cflag,
            // PENDIN is transient kernel input-reprocessing state, not a user setting.
            // All echo/canonical/signal flags and every control character remain checked.
            local: mode.c_lflag & !libc::PENDIN,
            characters: mode.c_cc,
            // SAFETY: `mode` is initialized by the successful `tcgetattr` call above.
            input_speed: unsafe { libc::cfgetispeed(&mode) },
            // SAFETY: `mode` is initialized by the successful `tcgetattr` call above.
            output_speed: unsafe { libc::cfgetospeed(&mode) },
            #[cfg(target_os = "linux")]
            line: mode.c_line,
        }
    }
}

fn bounded_output(mut command: Command) -> Output {
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            // SAFETY: The process group was assigned from this owned child PID.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGCONT);
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }

            child.wait().expect("reap timed out fixture child");
            panic!("noninteractive CLI hung");
        }
        thread::sleep(Duration::from_millis(10));
    }

    child.wait_with_output().unwrap()
}

#[test]
#[should_panic(expected = "terminal flags leaked")]
fn terminal_restoration_detects_changed_echo() {
    let fixture = Fixture::new();
    fixture.jobs(&job(
        "change-terminal",
        "none",
        "['/bin/sh', '-c', 'trap \"\" TTOU; /bin/stty -echo < /dev/tty']",
    ));
    let mut run = PtyRun::spawn(&mut fixture.command());
    run.finish(&[], Duration::from_secs(5));
}

#[test]
fn prompt_timeout_panic_cleans_and_reaps_owned_processes() {
    let fixture = Fixture::new();
    fixture.jobs(&job("sudo", "on-demand", "['sudo', '-A', '-v']"));
    let mut run = PtyRun::spawn(&mut fixture.command());
    run.until_prompt();
    let owner = run.child.id() as i32;
    let sup: i32 = fs::read_to_string(fixture.root().join("sup-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        run.finish(&[], Duration::from_millis(30));
    }));
    assert!(failure.is_err(), "missing test timeout");
    for pid in [owner, sup] {
        assert_eq!(
            // SAFETY: `pid` is the fixture-owned process identifier from its marker file.
            unsafe { libc::kill(pid, 0) },
            -1,
            "fixture process {pid} survived cleanup"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    fixture.assert_socket_removed();
}

#[test]
fn cli_homebrew_reset_prompts_on_demand_without_preflight_or_secret_echo() {
    let fixture = Fixture::new();
    fixture.jobs(&job("brew", "on-demand", "['brew']"));
    // Fake Homebrew invalidates this prior authorization before its first sudo.
    fs::write(fixture.root().join("ticket-stale"), "").unwrap();
    let mut run = PtyRun::spawn(&mut fixture.command());
    let status = run.finish(&[SECRET], Duration::from_secs(5));
    assert!(status.success(), "{}", String::from_utf8_lossy(&run.output));
    let trace = fixture.trace();
    assert!(
        trace.starts_with("brew-start\nreset\nsudo -A -v"),
        "{trace}"
    );
    assert_eq!(trace.matches("askpass\n").count(), 1, "{trace}");
    assert_eq!(trace.matches("sudo -n -v").count(), 1, "{trace}");
    assert!(
        trace
            .lines()
            .filter(|line| line.starts_with("sudo -n"))
            .all(|line| line.ends_with("coords=0")),
        "{trace}"
    );
    assert!(!String::from_utf8_lossy(&run.output).contains("untrusted"));
    assert!(!String::from_utf8_lossy(&run.output).contains("\x1b[31m"));
    fixture.assert_no_secret(&run.output);
    fixture.assert_socket_removed();
}

#[test]
fn dashboard_password_modal_masks_input_resizes_and_restores_terminal() {
    let fixture = Fixture::new();
    fixture.jobs(&job("brew", "on-demand", "['brew']"));
    let mut run = PtyRun::spawn(&mut fixture.ui_command());
    assert!(
        run.finish_tui_prompt(SECRET, Duration::from_secs(5))
            .success()
    );
    assert!(String::from_utf8_lossy(&run.output).contains("✓\x1b[0m brew"));
    let run_directory = fs::read_dir(fixture.home.join(".cache/sup/runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(
        fs::read_to_string(run_directory.join("brew.log"))
            .unwrap()
            .contains("fixture-brew-complete")
    );
    fixture.assert_no_secret(&run.output);
    fixture.assert_socket_removed();
}
