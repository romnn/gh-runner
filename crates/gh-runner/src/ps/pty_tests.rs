//! The viewer on a pseudo-terminal, as a shell runs it.
//!
//! Each test runs [`viewer_child`] of this test binary again as a child process, which makes
//! the pseudo-terminal its controlling terminal and runs one scenario in its foreground, while
//! the test types into the terminal, signals the child and reads what it draws.
//! The child reads snapshots from a socket the test serves in a directory of its own.

use super::{Screen, TICK, watch_with};
use gh_runner_core::Message;
use gh_runner_core::status::{Snapshot, Stage};
use rustix::fd::OwnedFd;
use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};
use rustix::termios::{Termios, tcgetattr};
use std::io::{self, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The environment variables that tell the child what to run.
const SCENARIO: &str = "GH_RUNNER_PTY_SCENARIO";
const TERMINAL: &str = "GH_RUNNER_PTY_TERMINAL";
const DIRECTORY: &str = "GH_RUNNER_PTY_DIRECTORY";

/// The escape sequences that enter and leave the alternate screen.
const ENTER: &str = "\x1b[?1049h";
const LEAVE: &str = "\x1b[?1049l";

/// Runs the scenario a PTY test names in `GH_RUNNER_PTY_SCENARIO`, then exits.
#[test]
#[ignore = "the PTY tests run it in a child process"]
fn viewer_child() {
    let Ok(scenario) = std::env::var(SCENARIO) else {
        return;
    };
    let directory = PathBuf::from(std::env::var(DIRECTORY).unwrap());
    // A background viewer shares the terminal of the child that started it.
    if scenario != "background viewer" {
        rustix::process::setsid().unwrap();
        let terminal = rustix::fs::open(
            std::env::var(TERMINAL).unwrap().as_str(),
            rustix::fs::OFlags::RDWR,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        rustix::process::ioctl_tiocsctty(&terminal).unwrap();
        rustix::stdio::dup2_stdin(&terminal).unwrap();
        rustix::stdio::dup2_stdout(&terminal).unwrap();
        rustix::stdio::dup2_stderr(&terminal).unwrap();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let watch = || {
        let result =
            watch_with(|| runtime.block_on(gh_runner_core::ps::read_from(&directory, TICK)));
        match result {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("error: {err:#}");
                1
            }
        }
    };
    let code = match scenario.as_str() {
        "watch" | "background viewer" => watch(),
        "redirected" => {
            let log = std::fs::File::create(directory.join("log")).unwrap();
            rustix::stdio::dup2_stdout(&log).unwrap();
            watch()
        }
        "background" => {
            use std::os::unix::process::CommandExt as _;
            let status = Command::new(std::env::current_exe().unwrap())
                .args(child_arguments())
                .env(SCENARIO, "background viewer")
                .process_group(0)
                .status()
                .unwrap();
            status.code().unwrap()
        }
        "setup fails" => {
            let screen = Screen::enter(|| {
                ratatui::crossterm::terminal::enable_raw_mode()?;
                Err(io::Error::other("fails after raw mode"))
            });
            assert!(screen.is_err());
            0
        }
        "draw fails" => {
            let mut screen = Screen::enter(ratatui::try_init).unwrap();
            let drawn = screen
                .terminal
                .try_draw(|_| Err(io::Error::other("the draw fails")));
            assert!(drawn.is_err());
            0
        }
        "panic" => {
            let _screen = Screen::enter(ratatui::try_init).unwrap();
            panic!("the viewer panics");
        }
        other => panic!("unknown scenario {other}"),
    };
    std::process::exit(code);
}

/// The arguments that run [`viewer_child`] alone, with its output.
fn child_arguments() -> [&'static str; 4] {
    [
        "ps::pty_tests::viewer_child",
        "--exact",
        "--ignored",
        "--nocapture",
    ]
}

/// A pseudo-terminal of 100 columns and 30 rows, and what the child wrote to it.
struct Pty {
    master: OwnedFd,
    /// The terminal side, held open so its settings can be read once the child is gone.
    terminal: OwnedFd,
    path: String,
    output: Vec<u8>,
    directory: tempfile::TempDir,
}

impl Pty {
    fn open() -> Self {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        // The child must not inherit the test's ends, which keep the terminal from hanging up.
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let path = ptsname(&master, Vec::new()).unwrap().into_string().unwrap();
        let terminal = rustix::fs::open(
            path.as_str(),
            rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let size = rustix::termios::Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&terminal, size).unwrap();
        Self {
            master,
            terminal,
            path,
            output: Vec::new(),
            directory: tempfile::tempdir().unwrap(),
        }
    }

    fn socket(&self) -> PathBuf {
        gh_runner_core::ps::socket(self.directory.path())
    }

    fn settings(&self) -> Termios {
        tcgetattr(&self.terminal).unwrap()
    }

    /// Starts `scenario` in a child whose controlling terminal this is.
    fn spawn(&self, scenario: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(child_arguments())
            .env(SCENARIO, scenario)
            .env(TERMINAL, &self.path)
            .env(DIRECTORY, self.directory.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn send(&self, keys: &[u8]) {
        rustix::io::write(&self.master, keys).unwrap();
    }

    /// Reads what the child wrote within `timeout`.
    fn read(&mut self, timeout: Duration) {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let mut ready = [PollFd::new(&self.master, PollFlags::IN)];
        let timeout = Timespec::try_from(timeout).unwrap();
        if poll(&mut ready, Some(&timeout)).unwrap_or(0) == 0 {
            return;
        }
        let mut buffer = [0; 4096];
        if let Ok(count) = rustix::io::read(&self.master, &mut buffer) {
            self.output.extend_from_slice(&buffer[..count]);
        }
    }

    /// Returns whether the output from byte `since` on contains `text` within `timeout`.
    fn shows(&mut self, text: &str, since: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let tail = self.output.get(since..).unwrap_or_default();
            if tail
                .windows(text.len())
                .any(|window| window == text.as_bytes())
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            self.read(Duration::from_millis(50));
        }
    }

    /// Returns whether more output comes within `timeout`, after what was on its way.
    fn keeps_drawing(&mut self, timeout: Duration) -> bool {
        let settled = Instant::now() + Duration::from_millis(300);
        while Instant::now() < settled {
            self.read(Duration::from_millis(50));
        }
        let since = self.output.len();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            self.read(Duration::from_millis(50));
            if self.output.len() > since {
                return true;
            }
        }
        false
    }

    /// Waits up to `timeout` for `child` to exit, reading its output meanwhile; kills it when
    /// it does not.
    fn exit_status(&mut self, child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                self.read(Duration::from_millis(50));
                return Some(status);
            }
            self.read(Duration::from_millis(20));
        }
        child.kill().ok();
        child.wait().ok();
        None
    }

    /// Returns whether the output enters the alternate screen and leaves it again at the end.
    fn left_the_alternate_screen(&self) -> bool {
        let output = String::from_utf8_lossy(&self.output);
        match (output.rfind(ENTER), output.rfind(LEAVE)) {
            (Some(entered), Some(left)) => entered < left,
            _ => false,
        }
    }

    fn entered_the_alternate_screen(&self) -> bool {
        String::from_utf8_lossy(&self.output).contains(ENTER)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }
}

/// Returns whether `after` has the line settings of `before`.
fn same_settings(before: &Termios, after: &Termios) -> bool {
    before.input_modes == after.input_modes
        && before.output_modes == after.output_modes
        && before.control_modes == after.control_modes
        && before.local_modes == after.local_modes
}

/// Answers every connection on `socket` with a serving snapshot whose message counts the
/// answers, until the test process ends.
fn serve(socket: &Path) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for (answer, stream) in listener.incoming().enumerate() {
            let snapshot = Snapshot {
                stage: Stage::Serving,
                messages: vec![Message {
                    text: format!("answer {answer}"),
                    error: false,
                }],
                ..Snapshot::default()
            };
            if let Ok(mut stream) = stream {
                stream
                    .write_all(&serde_json::to_vec(&snapshot).unwrap())
                    .ok();
            }
        }
    });
}

/// Starts the viewer and waits until it shows the snapshot of [`serve`].
fn serving_viewer(pty: &mut Pty) -> Child {
    serve(&pty.socket());
    let child = pty.spawn("watch");
    assert!(
        pty.shows("serving", 0, Duration::from_secs(5)),
        "{}",
        pty.text()
    );
    child
}

fn pid(child: &Child) -> Pid {
    Pid::from_child(child)
}

/// `q`, Esc, Ctrl-C and SIGTERM end the viewer, which restores the terminal's settings and
/// leaves the alternate screen.
#[test]
fn keys_and_sigterm_leave_the_terminal_as_it_was() {
    // The keys to type, none for SIGTERM
    let quits: [(&str, Option<&[u8]>); 4] = [
        ("q", Some(b"q")),
        ("Esc", Some(b"\x1b")),
        ("Ctrl-C", Some(b"\x03")),
        ("SIGTERM", None),
    ];
    for (name, keys) in quits {
        let mut pty = Pty::open();
        let before = pty.settings();
        let mut child = serving_viewer(&mut pty);
        assert!(!same_settings(&before, &pty.settings()), "{name}: not raw");

        match keys {
            Some(keys) => pty.send(keys),
            None => kill_process(pid(&child), Signal::TERM).unwrap(),
        }
        let status = pty.exit_status(&mut child, Duration::from_secs(2));

        assert!(
            status.is_some_and(|status| status.success()),
            "{name}: {status:?}"
        );
        assert!(same_settings(&before, &pty.settings()), "{name}");
        assert!(pty.left_the_alternate_screen(), "{name}: {}", pty.text());
    }
}

/// A setup that fails after it took raw mode, a draw that fails and a panic each restore
/// the terminal's settings, and leave the alternate screen when they entered it.
#[test]
fn a_failure_or_a_panic_restores_the_terminal() {
    for (scenario, code, entered) in [
        ("setup fails", 0, false),
        ("draw fails", 0, true),
        ("panic", 101, true),
    ] {
        let mut pty = Pty::open();
        let before = pty.settings();
        let mut child = pty.spawn(scenario);
        let status = pty.exit_status(&mut child, Duration::from_secs(5));

        assert_eq!(
            status.and_then(|status| status.code()),
            Some(code),
            "{scenario}"
        );
        assert!(same_settings(&before, &pty.settings()), "{scenario}");
        assert_eq!(
            pty.left_the_alternate_screen(),
            entered,
            "{scenario}: {}",
            pty.text()
        );
        if scenario == "panic" {
            // The hook restores the terminal before it reports the panic.
            let text = pty.text();
            assert!(text.find(LEAVE) < text.find("the viewer panics"), "{text}");
        }
    }
}

/// While `up` answers nothing, whether it accepted the connection or its socket's backlog is
/// full, the viewer says so over several ticks and still quits within about a second of `q`.
#[test]
fn quits_within_about_a_second_while_up_does_not_answer() {
    // Accepted connections that get no answer
    let mut silent = Pty::open();
    let listener = UnixListener::bind(silent.socket()).unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    // A backlog that takes no more connections
    let mut full = Pty::open();
    let backlog = UnixListener::bind(full.socket()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut queued = Vec::new();
    while let Ok(stream) = runtime.block_on(tokio::net::UnixStream::connect(full.socket())) {
        queued.push(stream.into_std().unwrap());
    }

    for (pty, notice) in [
        (&mut silent, "did not answer in time"),
        (&mut full, "no `gh-runner up` answers"),
    ] {
        let mut child = pty.spawn("watch");
        assert!(
            pty.shows(notice, 0, Duration::from_secs(5)),
            "{}",
            pty.text()
        );
        // Several ticks of reads that fail
        let deadline = Instant::now() + 3 * TICK;
        while Instant::now() < deadline {
            pty.read(Duration::from_millis(50));
        }

        let asked = Instant::now();
        pty.send(b"q");
        let status = pty.exit_status(&mut child, Duration::from_secs(3));

        assert!(status.is_some_and(|status| status.success()), "{notice}");
        assert!(
            asked.elapsed() < TICK + Duration::from_millis(500),
            "{notice}: {:?}",
            asked.elapsed()
        );
    }
    drop((backlog, queued));
}

/// Started before `up`, the viewer says that nothing answers, without the age of an answer it
/// never had; it shows `up` once it answers, and the age of that answer once it is gone.
#[test]
fn shows_no_answer_then_recovers() {
    let mut pty = Pty::open();
    let mut child = pty.spawn("watch");
    assert!(pty.shows("no `gh-runner up` answers", 0, Duration::from_secs(5)));
    let deadline = Instant::now() + 2 * TICK;
    while Instant::now() < deadline {
        pty.read(Duration::from_millis(50));
    }
    assert!(!pty.text().contains("last status"), "{}", pty.text());

    serve(&pty.socket());
    assert!(
        pty.shows("serving", 0, Duration::from_secs(3)),
        "{}",
        pty.text()
    );
    let since = pty.output.len();
    std::fs::remove_file(pty.socket()).unwrap();
    assert!(
        pty.shows("last status", since, Duration::from_secs(3)),
        "{}",
        pty.text()
    );

    pty.send(b"q");
    let status = pty.exit_status(&mut child, Duration::from_secs(2));
    assert!(status.is_some_and(|status| status.success()));
}

/// Ctrl-Z and Ctrl-S arrive as keys: the viewer neither stops nor pauses, keeps drawing and
/// still quits on `q`.
#[test]
fn ctrl_z_and_ctrl_s_neither_stop_nor_pause_it() {
    let mut pty = Pty::open();
    let mut child = serving_viewer(&mut pty);

    pty.send(b"\x1a");
    assert!(pty.keeps_drawing(3 * TICK), "after Ctrl-Z");
    pty.send(b"\x13");
    assert!(pty.keeps_drawing(3 * TICK), "after Ctrl-S");
    assert!(!pty.text().contains(LEAVE), "{}", pty.text());

    pty.send(b"q");
    let status = pty.exit_status(&mut child, Duration::from_secs(2));
    assert!(status.is_some_and(|status| status.success()));
}

/// A SIGTSTP from outside restores the terminal, then stops the viewer, which ends once
/// continued.
#[test]
fn an_external_sigtstp_restores_the_terminal_then_stops() {
    let mut pty = Pty::open();
    let before = pty.settings();
    let mut child = serving_viewer(&mut pty);

    kill_process(pid(&child), Signal::TSTP).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let stopped = loop {
        let state = waitpid(
            Some(pid(&child)),
            WaitOptions::UNTRACED | WaitOptions::NOHANG,
        )
        .unwrap();
        if let Some((_, status)) = state {
            break status.stopped();
        }
        assert!(Instant::now() < deadline, "not stopped");
        pty.read(Duration::from_millis(20));
    };
    assert!(stopped);
    pty.read(Duration::from_millis(100));
    assert!(same_settings(&before, &pty.settings()));
    assert!(pty.left_the_alternate_screen(), "{}", pty.text());

    kill_process(pid(&child), Signal::CONT).unwrap();
    let status = pty.exit_status(&mut child, Duration::from_secs(2));
    assert!(status.is_some_and(|status| status.success()));
}

/// With its output redirected, or started in the background of its terminal, the viewer
/// refuses to start and leaves the terminal alone.
#[test]
fn refuses_redirected_output_and_the_background() {
    for (scenario, refusal) in [
        ("redirected", "needs a terminal for its input and output"),
        ("background", "runs only in the foreground of its terminal"),
    ] {
        let mut pty = Pty::open();
        serve(&pty.socket());
        let before = pty.settings();
        let mut child = pty.spawn(scenario);
        let status = pty.exit_status(&mut child, Duration::from_secs(5));

        assert_eq!(
            status.and_then(|status| status.code()),
            Some(1),
            "{scenario}"
        );
        assert!(
            pty.shows(refusal, 0, Duration::ZERO),
            "{scenario}: {}",
            pty.text()
        );
        assert!(!pty.entered_the_alternate_screen(), "{scenario}");
        assert!(same_settings(&before, &pty.settings()), "{scenario}");
    }
}

/// When its terminal hangs up while it waits for a key, the viewer exits.
#[test]
fn exits_when_its_terminal_hangs_up() {
    let mut pty = Pty::open();
    let mut child = serving_viewer(&mut pty);

    drop(pty);
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.is_some(), "still running after the hangup");
}
