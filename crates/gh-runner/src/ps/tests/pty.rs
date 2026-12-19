//! The viewer on a pseudo-terminal, as a shell runs it.
//!
//! Each test starts [`viewer_child`] of this test binary again as a session leader, as a shell
//! is: it makes the pseudo-terminal its controlling terminal, runs the viewer as its child, in
//! its own foreground process group unless the scenario says otherwise, and stays alive until
//! the viewer ends.
//! Leader and viewer write what the test checks into a directory of the test's: the viewer's
//! process id, and the terminal's settings as the leader acquired it, as the viewer found it
//! before it took it, while the viewer was stopped and once the viewer ended.
//! The test types into the terminal, signals the viewer and reads what it draws.
//! The viewer reads its snapshots through [`scripted_read`], which answers as the file `up` in
//! the same directory says, so the test can make `up` answer, fall silent or go away; the
//! socket and its deadline are core's, and its tests cover them.

use crate::ps::{Screen, TICK, watch_with};
use gh_runner_core::ps::PsError;
use gh_runner_core::status::{Phase, PhaseChangeSnapshot, Snapshot, Stage, VmSnapshot};
use gh_runner_core::{Level, Message};
use indoc::formatdoc;
use rustix::fd::OwnedFd;
use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};
use std::io::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The environment variables that tell the child what to run.
const ROLE: &str = "GH_RUNNER_PTY_ROLE";
const SCENARIO: &str = "GH_RUNNER_PTY_SCENARIO";
const TERMINAL: &str = "GH_RUNNER_PTY_TERMINAL";
const DIRECTORY: &str = "GH_RUNNER_PTY_DIRECTORY";

/// The ids of the VMs `up` answers with, as the dashboard shows them.
const FIRST_VM: &str = "k2m9x0aa";
const SECOND_VM: &str = "p7c3e1bb";

/// The escape sequences that enter and leave the alternate screen.
const ENTER: &str = "\x1b[?1049h";
const LEAVE: &str = "\x1b[?1049l";

/// Runs the leader or the viewer of a PTY test, as `GH_RUNNER_PTY_ROLE` says, then exits.
#[test]
#[ignore = "the PTY tests run it in a child process"]
fn viewer_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let scenario = std::env::var(SCENARIO).unwrap();
    let directory = PathBuf::from(std::env::var(DIRECTORY).unwrap());
    let code = if role == "leader" {
        lead(&scenario, &directory)
    } else {
        view(&scenario, &directory)
    };
    std::process::exit(code);
}

/// Takes the terminal as a shell does, runs the viewer and returns its exit code.
fn lead(scenario: &str, directory: &Path) -> i32 {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    rustix::process::setsid().unwrap();
    {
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
    let size = rustix::termios::Winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    rustix::termios::tcsetwinsize(io::stdin(), size).unwrap();
    write_settings(directory, "acquired");
    // A hangup must not end the leader before it reports how the viewer ended.
    signal_hook::flag::register(
        signal_hook::consts::SIGHUP,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();

    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(child_arguments()).env(ROLE, "viewer");
    if scenario == "background" {
        command.process_group(0);
    }
    let viewer = Pid::from_child(&command.spawn().unwrap());
    let mut foreground = None;
    let code = loop {
        let status = match waitpid(Some(viewer), WaitOptions::UNTRACED) {
            Ok(Some((_, status))) => status,
            Err(rustix::io::Errno::INTR) => continue,
            other => panic!("waiting for the viewer: {other:?}"),
        };
        if !status.stopped() {
            break status
                .exit_status()
                .or_else(|| status.terminating_signal().map(|signal| 128 + signal))
                .unwrap();
        }
        write_settings(directory, "while stopped");
        if scenario == "stop and bg" {
            // As `bg` leaves it: another process group has the foreground when it continues.
            let other = Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap();
            rustix::termios::tcsetpgrp(io::stdin(), Pid::from_child(&other)).unwrap();
            foreground = Some(other);
        }
        std::fs::write(directory.join("stopped"), "").unwrap();
    };
    write_settings(directory, "ended");
    if let Some(mut other) = foreground {
        other.kill().ok();
        other.wait().ok();
    }
    code
}

/// Runs the viewer's part of `scenario` and returns its exit code.
fn view(scenario: &str, directory: &Path) -> i32 {
    std::fs::write(
        directory.join("pid"),
        rustix::process::getpid().as_raw_nonzero().to_string(),
    )
    .unwrap();
    write_settings(directory, "entry");
    let watch = || match watch_with(scripted_read(directory)) {
        Ok(()) => 0,
        Err(err) => {
            writeln!(io::stderr(), "error: {err:#}").ok();
            1
        }
    };
    match scenario {
        "watch" | "stop and bg" | "background" => watch(),
        "alias" => {
            let alias = std::fs::File::open("/dev/tty").unwrap();
            rustix::stdio::dup2_stdin(&alias).unwrap();
            watch()
        }
        "other terminal" => {
            let (_master, other) = open_pty();
            let other = rustix::fs::open(
                other.as_str(),
                rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            rustix::stdio::dup2_stdout(&other).unwrap();
            watch()
        }
        "redirected" => {
            let log = std::fs::File::create(directory.join("log")).unwrap();
            rustix::stdio::dup2_stdout(&log).unwrap();
            watch()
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
    }
}

/// Returns the viewer's read, which answers as the file `up` in `directory` says: `serving`
/// with a serving snapshot of the running VMs [`FIRST_VM`] and [`SECOND_VM`] and an event
/// that counts the answers, `steady` with one that never changes, and `silent` with no answer within the tick, as an `up` that
/// accepted the connection but does not write; without the file, nothing answers.
fn scripted_read(directory: &Path) -> impl FnMut() -> Result<Snapshot, PsError> {
    let path = directory.join("up");
    let mut answers = 0;
    move || {
        let text = match std::fs::read_to_string(&path) {
            Ok(script) if script == "silent" => {
                std::thread::sleep(TICK);
                return Err(PsError::TimedOut { path: path.clone() });
            }
            Ok(script) if script == "steady" => "answer".to_owned(),
            Ok(_) => {
                answers += 1;
                format!("answer {answers}")
            }
            Err(source) => {
                return Err(PsError::Connect {
                    path: path.clone(),
                    source,
                });
            }
        };
        let vm = |name: &str| VmSnapshot {
            name: format!("gh-runner-host-ubuntu22-4c-8g-{name}"),
            repository: Some("o/r".to_owned()),
            label: Some("ubuntu22-4c-8g".to_owned()),
            phase: Phase::Running,
            phases: vec![PhaseChangeSnapshot {
                phase: Phase::Running,
                age_secs: 5,
            }],
            job: Some("build".to_owned()),
            job_end: None,
        };
        Ok(Snapshot {
            stage: Stage::Serving,
            vms: vec![vm(FIRST_VM), vm(SECOND_VM)],
            messages: vec![Message {
                text,
                level: Level::Info,
                vm: None,
                age_secs: 0,
            }],
            ..Snapshot::default()
        })
    }
}

/// Writes the settings of the terminal on standard input to the file `name`, unless the
/// terminal is gone.
fn write_settings(directory: &Path, name: &str) {
    if let Ok(settings) = rustix::termios::tcgetattr(io::stdin()) {
        // Darwin sets `PENDIN` itself when canonical mode comes back on with input pending, so
        // it says nothing about what the viewer restored.
        let local_modes = settings.local_modes - rustix::termios::LocalModes::PENDIN;
        let text = formatdoc! {"
            input modes {:?}
            output modes {:?}
            control modes {:?}
            local modes {:?}
            ",
            settings.input_modes, settings.output_modes, settings.control_modes, local_modes
        };
        std::fs::write(directory.join(name), text).unwrap();
    }
}

/// The arguments that run [`viewer_child`] alone, with its output.
fn child_arguments() -> [String; 4] {
    // A test's name is its module path without the crate's name.
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_crate, module)| module);
    [
        format!("{module}::viewer_child"),
        "--exact".to_owned(),
        "--ignored".to_owned(),
        "--nocapture".to_owned(),
    ]
}

/// Opens a pseudo-terminal and returns its master and the path of its terminal side.
fn open_pty() -> (OwnedFd, String) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    // A child must not inherit the master, which keeps the terminal from hanging up.
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let path = ptsname(&master, Vec::new()).unwrap().into_string().unwrap();
    (master, path)
}

/// A pseudo-terminal, what the viewer wrote to it, and the directory leader and viewer share
/// with the test.
struct Pty {
    master: OwnedFd,
    path: String,
    output: Vec<u8>,
    directory: tempfile::TempDir,
}

impl Pty {
    fn open() -> Self {
        let (master, path) = open_pty();
        Self {
            master,
            path,
            output: Vec::new(),
            directory: tempfile::tempdir().unwrap(),
        }
    }

    /// Makes the viewer's `up` answer as `script` says, or go away when it is `None`.
    fn answer(&self, script: Option<&str>) {
        let path = self.directory.path().join("up");
        match script {
            Some(script) => std::fs::write(path, script).unwrap(),
            None => std::fs::remove_file(path).unwrap(),
        }
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.directory.path().join(name)).ok()
    }

    /// Waits up to `timeout` for the file `name`, reading the output meanwhile.
    fn wait_for(&mut self, name: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(content) = self.file(name) {
                return content;
            }
            assert!(Instant::now() < deadline, "no {name}: {}", self.text());
            self.read(Duration::from_millis(20));
        }
    }

    fn viewer(&mut self) -> Pid {
        let pid = self.wait_for("pid", Duration::from_secs(5));
        Pid::from_raw(pid.parse().unwrap()).unwrap()
    }

    /// Starts the leader of `scenario`, whose controlling terminal this is.
    fn spawn(&self, scenario: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(child_arguments())
            .env(ROLE, "leader")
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

    /// Reads what the viewer wrote within `timeout`.
    fn read(&mut self, timeout: Duration) {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let mut ready = [PollFd::new(&self.master, PollFlags::IN)];
        let timeout = Timespec::try_from(timeout).unwrap();
        if poll(&mut ready, Some(&timeout)).unwrap_or(0) == 0 {
            return;
        }
        let mut buffer = [0; 4096];
        match rustix::io::read(&self.master, &mut buffer) {
            Ok(count) => self.output.extend_from_slice(&buffer[..count]),
            // No process has the terminal open, before the leader opens it or after it ended.
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }

    /// Reads for `duration`.
    fn read_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.read(Duration::from_millis(50));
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
        self.read_for(Duration::from_millis(300));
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

    /// Waits up to `timeout` for `leader` to exit, reading the output meanwhile; kills it when
    /// it does not.
    fn exit_status(&mut self, leader: &mut Child, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = leader.try_wait().unwrap() {
                self.read(Duration::from_millis(50));
                return Some(status);
            }
            self.read(Duration::from_millis(20));
        }
        leader.kill().ok();
        leader.wait().ok();
        None
    }

    /// Asserts that the settings in the file `later` are those the viewer found, and names the
    /// settings that differ when they are not.
    fn assert_settings_kept(&self, later: &str, context: &str) {
        let entry = self.file("entry").unwrap_or_default();
        let later_settings = self.file(later).unwrap_or_default();
        let differing: Vec<String> = entry
            .lines()
            .zip(later_settings.lines())
            .filter(|(before, after)| before != after)
            .map(|(before, after)| {
                formatdoc! {"
                    {before}
                      became {after}"}
            })
            .collect();
        assert!(
            !entry.is_empty() && !later_settings.is_empty() && differing.is_empty(),
            "{}",
            formatdoc! {"
                {context}: the settings {later} differ from those on entry:
                {}
                as acquired:
                {}",
                differing.join("\n"),
                self.file("acquired").unwrap_or_default()
            }
        );
    }

    /// Returns whether the output enters the alternate screen and leaves it again at the end.
    fn left_the_alternate_screen(&self) -> bool {
        let output = self.text();
        match (output.rfind(ENTER), output.rfind(LEAVE)) {
            (Some(entered), Some(left)) => entered < left,
            _ => false,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }
}

/// Starts `scenario` with `up` answering, a new message each time when `counting`, and waits
/// until the viewer shows the snapshot.
fn serving(pty: &mut Pty, scenario: &str, counting: bool) -> Child {
    pty.answer(Some(if counting { "serving" } else { "steady" }));
    let leader = pty.spawn(scenario);
    assert!(
        pty.shows("serving", 0, Duration::from_secs(5)),
        "{}",
        pty.text()
    );
    leader
}

/// `q`, Ctrl-C and SIGTERM end the viewer, which restores the terminal's settings and leaves
/// the alternate screen.
#[test]
fn keys_and_sigterm_leave_the_terminal_as_it_was() {
    // The keys to type, none for SIGTERM
    let quits: [(&str, Option<&[u8]>); 3] = [
        ("q", Some(b"q")),
        ("Ctrl-C", Some(b"\x03")),
        ("SIGTERM", None),
    ];
    for (name, keys) in quits {
        let mut pty = Pty::open();
        let mut leader = serving(&mut pty, "watch", true);

        match keys {
            Some(keys) => pty.send(keys),
            None => kill_process(pty.viewer(), Signal::TERM).unwrap(),
        }
        let status = pty.exit_status(&mut leader, Duration::from_secs(2));

        assert_eq!(status.and_then(|status| status.code()), Some(0), "{name}");
        pty.assert_settings_kept("ended", name);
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
        let mut leader = pty.spawn(scenario);
        let status = pty.exit_status(&mut leader, Duration::from_secs(5));

        assert_eq!(
            status.and_then(|status| status.code()),
            Some(code),
            "{scenario}"
        );
        pty.assert_settings_kept("ended", scenario);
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

/// While `up` does not answer, each read taking its whole tick, the viewer says so over
/// several ticks and still quits within about a second of `q`.
#[test]
fn quits_within_about_a_second_while_up_does_not_answer() {
    let mut pty = Pty::open();
    pty.answer(Some("silent"));
    let mut leader = pty.spawn("watch");
    assert!(
        pty.shows("no answer in time", 0, Duration::from_secs(5)),
        "{}",
        pty.text()
    );
    // Several ticks of reads that fail
    pty.read_for(3 * TICK);

    let asked = Instant::now();
    pty.send(b"q");
    let status = pty.exit_status(&mut leader, Duration::from_secs(3));

    assert_eq!(status.and_then(|status| status.code()), Some(0));
    assert!(
        asked.elapsed() < TICK + Duration::from_millis(500),
        "{:?}",
        asked.elapsed()
    );
}

/// Started before `up`, the viewer says that `up` does not run, without the age of an answer
/// it never had; it shows `up` once it answers, and the age of that answer once it is gone.
#[test]
fn shows_no_answer_then_recovers() {
    let mut pty = Pty::open();
    let mut leader = pty.spawn("watch");
    assert!(pty.shows("not running", 0, Duration::from_secs(5)));
    pty.read_for(2 * TICK);
    assert!(!pty.text().contains("last status"), "{}", pty.text());

    pty.answer(Some("serving"));
    assert!(
        pty.shows("serving", 0, Duration::from_secs(3)),
        "{}",
        pty.text()
    );
    let since = pty.output.len();
    pty.answer(None);
    assert!(
        pty.shows("last status", since, Duration::from_secs(3)),
        "{}",
        pty.text()
    );

    pty.send(b"q");
    let status = pty.exit_status(&mut leader, Duration::from_secs(2));
    assert_eq!(status.and_then(|status| status.code()), Some(0));
}

/// Ctrl-Z, Ctrl-S and an Up arrow split after its escape arrive as keys: the viewer neither
/// stops, pauses nor quits, keeps drawing and still quits on `q`.
#[test]
fn ctrl_z_ctrl_s_and_a_split_escape_sequence_go_unnoticed() {
    let mut pty = Pty::open();
    let mut leader = serving(&mut pty, "watch", true);

    pty.send(b"\x1a");
    assert!(pty.keeps_drawing(3 * TICK), "after Ctrl-Z");
    pty.send(b"\x13");
    assert!(pty.keeps_drawing(3 * TICK), "after Ctrl-S");
    pty.send(b"\x1b");
    pty.read_for(Duration::from_millis(100));
    pty.send(b"[A");
    assert!(pty.keeps_drawing(3 * TICK), "after the Up arrow");
    assert!(!pty.text().contains(LEAVE), "{}", pty.text());

    pty.send(b"q");
    let status = pty.exit_status(&mut leader, Duration::from_secs(2));
    assert_eq!(status.and_then(|status| status.code()), Some(0));
}

/// `j` and the Down arrow select a VM, whose timeline replaces the events, also when the
/// arrow's escape sequence comes in two parts, and Esc goes back to the events.
#[test]
fn selects_a_vm_and_goes_back_with_esc() {
    let mut pty = Pty::open();
    let mut leader = serving(&mut pty, "watch", false);
    assert!(
        pty.shows("Events", 0, Duration::from_secs(3)),
        "{}",
        pty.text()
    );

    let since = pty.output.len();
    pty.send(b"j");
    assert!(
        pty.shows(&format!("VM {FIRST_VM}"), since, Duration::from_secs(3)),
        "j: {}",
        pty.text()
    );

    // The Down arrow split after its Esc moves on to the next VM rather than going back; the
    // screen redraws only what changes, its id in the panel's title.
    let since = pty.output.len();
    pty.send(b"\x1b");
    pty.read_for(Duration::from_millis(20));
    pty.send(b"[B");
    assert!(
        pty.shows(SECOND_VM, since, Duration::from_secs(3)),
        "split Down: {}",
        pty.text()
    );
    pty.read_for(Duration::from_millis(500));
    let tail = String::from_utf8_lossy(&pty.output[since..]).into_owned();
    assert!(!tail.contains("Events"), "split Down: {tail}");

    let since = pty.output.len();
    pty.send(b"\x1b");
    assert!(
        pty.shows("Events", since, Duration::from_secs(3)),
        "Esc: {}",
        pty.text()
    );

    pty.send(b"q");
    let status = pty.exit_status(&mut leader, Duration::from_secs(2));
    assert_eq!(status.and_then(|status| status.code()), Some(0));
}

/// A SIGTSTP from outside restores the terminal, then stops the viewer, which ends once
/// continued.
#[test]
fn an_external_sigtstp_restores_the_terminal_then_stops() {
    let mut pty = Pty::open();
    let mut leader = serving(&mut pty, "watch", true);

    let viewer = pty.viewer();
    kill_process(viewer, Signal::TSTP).unwrap();
    pty.wait_for("stopped", Duration::from_secs(3));
    pty.assert_settings_kept("while stopped", "stopped");
    assert!(pty.left_the_alternate_screen(), "{}", pty.text());

    kill_process(viewer, Signal::CONT).unwrap();
    let status = pty.exit_status(&mut leader, Duration::from_secs(2));
    assert_eq!(status.and_then(|status| status.code()), Some(0));
    pty.assert_settings_kept("ended", "ended");
}

/// With its output redirected or on another terminal, or started in the background of its
/// terminal, the viewer refuses to start and leaves the terminal alone.
#[test]
fn refuses_other_output_and_the_background() {
    for (scenario, refusal) in [
        ("redirected", "needs its terminal for its input and output"),
        (
            "other terminal",
            "needs its terminal for its input and output",
        ),
        ("background", "runs only in the foreground of its terminal"),
    ] {
        let mut pty = Pty::open();
        pty.answer(Some("serving"));
        let mut leader = pty.spawn(scenario);
        let status = pty.exit_status(&mut leader, Duration::from_secs(5));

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
        assert!(!pty.text().contains(ENTER), "{scenario}");
        pty.assert_settings_kept("ended", scenario);
    }
}

/// The controlling terminal as `/dev/tty` on standard input is the viewer's terminal.
#[test]
fn takes_the_terminal_under_dev_tty() {
    let mut pty = Pty::open();
    let mut leader = serving(&mut pty, "alias", true);

    pty.send(b"q");
    let status = pty.exit_status(&mut leader, Duration::from_secs(2));
    assert_eq!(status.and_then(|status| status.code()), Some(0));
    pty.assert_settings_kept("ended", "alias");
}

/// A viewer stopped during its first read, which `up` does not answer, and continued in the
/// background refuses to take the terminal.
///
/// It is stopped with SIGSTOP, as its process group has no parent in the session that would
/// let a SIGTSTP stop it.
#[test]
fn a_viewer_continued_in_the_background_during_its_first_read_refuses() {
    let mut pty = Pty::open();
    pty.answer(Some("silent"));
    let mut leader = pty.spawn("stop and bg");

    let viewer = pty.viewer();
    pty.read_for(Duration::from_millis(300));
    kill_process(viewer, Signal::STOP).unwrap();
    pty.wait_for("stopped", Duration::from_secs(3));
    kill_process(viewer, Signal::CONT).unwrap();
    let status = pty.exit_status(&mut leader, Duration::from_secs(3));

    assert_eq!(status.and_then(|status| status.code()), Some(1));
    assert!(
        pty.shows(
            "runs only in the foreground of its terminal",
            0,
            Duration::ZERO
        ),
        "{}",
        pty.text()
    );
    assert!(!pty.text().contains(ENTER), "{}", pty.text());
    pty.assert_settings_kept("ended", "continued in the background");
}

/// When its terminal hangs up while it waits for a key, the viewer exits cleanly.
#[test]
fn exits_when_its_terminal_hangs_up() {
    let mut pty = Pty::open();
    // An answer that never changes, so the viewer has nothing to draw when the terminal goes
    let mut leader = serving(&mut pty, "watch", false);
    pty.read_for(Duration::from_millis(300));

    // The leader still writes into the directory.
    let Pty {
        master,
        directory: _directory,
        ..
    } = pty;
    // Closing the master side hangs up the terminal.
    // ast-grep-ignore: no-explicit-drop
    drop(master);
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = leader.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            leader.kill().ok();
            leader.wait().ok();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.and_then(|status| status.code()), Some(0));
}
