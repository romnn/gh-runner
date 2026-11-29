//! `gh-runner ps`, which prints the status of this user's running `gh-runner up` once, and
//! `gh-runner ps --watch`, which shows it in a dashboard until quit.
//!
//! The viewer asks `up` for a snapshot once a second over the socket, as `gh-runner ps` does,
//! so it holds nothing `up` waits for, and any number of viewers can run.
//! It owns the terminal alone: it takes it in raw mode on the alternate screen, where Ctrl-C,
//! Ctrl-Z and Ctrl-S arrive as keys, and restores it before it leaves.
//! The arrow keys, or `j` and `k`, select a VM, whose messages then replace the session's
//! events, and Esc goes back to the events.

use crate::dashboard;
use color_eyre::eyre::{self, WrapErr as _};
use gh_runner_core::ps::{self, PsError};
use gh_runner_core::status::{QueueSnapshot, Snapshot, VM_COLUMNS, VmSnapshot, age, table};
use gh_runner_core::{Level, Message};
use ratatui::DefaultTerminal;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{LeaveAlternateScreen, disable_raw_mode};
use std::io;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(test)]
mod pty_tests;

/// How long `gh-runner ps` waits for an answer.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How many of the latest events `gh-runner ps` prints.
const EVENTS_SHOWN: usize = 20;

/// How often the viewer asks for a snapshot, which is also how long it waits for one.
const TICK: Duration = Duration::from_secs(1);

/// The longest the viewer waits for a key before it draws again, for the age of the latest
/// answer.
const INPUT_WAIT: Duration = Duration::from_millis(200);

/// Prints the status of this user's running `gh-runner up`.
pub(crate) fn print() -> eyre::Result<()> {
    let snapshot = runtime()?.block_on(ps::read(READ_TIMEOUT))?;
    print!("{}", render(&snapshot));
    Ok(())
}

/// Renders `snapshot` as `gh-runner ps` prints it, with the latest events of the session.
pub(crate) fn render(snapshot: &Snapshot) -> String {
    let queue = if snapshot.queue.is_empty() {
        "not read yet".to_owned()
    } else {
        let labels: Vec<String> = snapshot.queue.iter().map(QueueSnapshot::text).collect();
        labels.join(", ")
    };
    let mut lines = vec![format!(
        "gh-runner up on {}: {}, up {}",
        snapshot.host,
        snapshot.stage,
        age(snapshot.uptime_secs)
    )];
    if !snapshot.failing.is_empty() {
        lines.push(format!("cannot read: {}", snapshot.failing.join(", ")));
    }
    lines.extend([
        format!("reserved: {}", snapshot.reserved_text()),
        format!("queued: {queue}"),
        format!("GitHub: {}", snapshot.rate_limit_text()),
        String::new(),
    ]);
    let mut text = lines.join("\n");
    text.push('\n');
    if snapshot.vms.is_empty() {
        text.push_str("no VMs\n");
    } else {
        let rows: Vec<_> = snapshot.vms.iter().map(VmSnapshot::cells).collect();
        text.push_str(&table(VM_COLUMNS, &rows));
    }
    let events: Vec<&Message> = snapshot
        .messages
        .iter()
        .filter(|message| message.is_event())
        .collect();
    if !events.is_empty() {
        text.push_str("\nlatest events:\n");
    }
    for message in events
        .iter()
        .skip(events.len().saturating_sub(EVENTS_SHOWN))
    {
        let subject = message
            .vm
            .as_ref()
            .or(message.repository.as_ref())
            .map(|subject| format!("{subject}: "))
            .unwrap_or_default();
        let marker = match message.level {
            Level::Error => "error: ",
            Level::Warning => "warning: ",
            Level::Detail | Level::Info => "",
        };
        let line = format!(
            "{:>5} ago  {marker}{subject}{}\n",
            age(message.age_secs),
            message.text
        );
        text.push_str(&line);
    }
    text
}

/// Shows the status of this user's running `gh-runner up` in a dashboard until `q` or
/// Ctrl-C, a SIGINT, SIGTERM or SIGHUP, or a hangup of the terminal.
///
/// A SIGTSTP from outside restores the terminal and stops the process, which ends once
/// continued.
pub(crate) fn watch() -> eyre::Result<()> {
    let runtime = runtime()?;
    watch_with(|| runtime.block_on(ps::read(TICK)))
}

/// Runs [`watch`] with `read` to ask for a snapshot.
fn watch_with(mut read: impl FnMut() -> Result<Snapshot, PsError>) -> eyre::Result<()> {
    check_terminal()?;
    // A runtime directory that is not safe fails before the terminal changes; later reads
    // show it as they show every failure.
    let first = match read() {
        Err(PsError::RuntimeDirectory(err)) => return Err(err.into()),
        first => first,
    };
    let signals = Signals::register().wrap_err("failed to listen for signals")?;
    // The read may have taken a second, in which the viewer can have been stopped and continued
    // in the background; from here on, a stop is a signal it handles.
    check_terminal()?;
    let screen = Screen::enter(ratatui::try_init).wrap_err("failed to set up the terminal")?;
    if show(screen, &signals, first, read)? == Leave::Stop {
        signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGTSTP)
            .wrap_err("failed to stop")?;
    }
    Ok(())
}

/// Fails unless standard input and output are this process's controlling terminal, under any
/// of its names such as `/dev/tty`, and this process is in its foreground, so the viewer
/// changes no terminal it does not own.
fn check_terminal() -> eyre::Result<()> {
    use rustix::termios::tcgetpgrp;

    // Only the controlling terminal has a foreground process group to report.
    let (input, output) = (tcgetpgrp(io::stdin()), tcgetpgrp(io::stdout()));
    let (Ok(input), Ok(output)) = (input, output) else {
        eyre::bail!(
            "`gh-runner ps --watch` needs its terminal for its input and output; `gh-runner ps` prints the status once"
        );
    };
    let group = rustix::process::getpgrp();
    eyre::ensure!(
        input == group && output == group,
        "`gh-runner ps --watch` runs only in the foreground of its terminal"
    );
    Ok(())
}

/// Why the viewer leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leave {
    /// A key, SIGINT, SIGTERM, SIGHUP or a hangup of the terminal ends it.
    Quit,
    /// A SIGTSTP stops it.
    Stop,
}

/// The signals that end the viewer, which a handler records for its loop.
struct Signals {
    quit: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Signals {
    fn register() -> io::Result<Self> {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGTSTP};

        let signals = Self {
            quit: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
        };
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            signal_hook::flag::register(signal, Arc::clone(&signals.quit))?;
        }
        signal_hook::flag::register(SIGTSTP, Arc::clone(&signals.stop))?;
        Ok(signals)
    }

    /// Returns why the viewer leaves, if a signal came.
    fn leave(&self) -> Option<Leave> {
        if self.quit.load(Ordering::SeqCst) {
            Some(Leave::Quit)
        } else if self.stop.load(Ordering::SeqCst) {
            Some(Leave::Stop)
        } else {
            None
        }
    }
}

/// The terminal while the viewer owns it, in raw mode on the alternate screen; dropping it
/// restores the terminal.
struct Screen {
    /// The terminal's own drop reports a failure to show the cursor on standard error, which
    /// panics once the terminal is gone, so the screen shows the cursor itself and never
    /// drops it.
    terminal: ManuallyDrop<DefaultTerminal>,
}

impl Screen {
    /// Takes the terminal with `init`, which is [`ratatui::try_init`] outside tests, and
    /// restores it when `init` fails after it changed the terminal.
    ///
    /// The panic hook that `ratatui::try_init` installs restores the terminal on a panic.
    fn enter(init: impl FnOnce() -> io::Result<DefaultTerminal>) -> io::Result<Self> {
        match init() {
            Ok(terminal) => Ok(Self {
                terminal: ManuallyDrop::new(terminal),
            }),
            Err(err) => {
                restore();
                Err(err)
            }
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.terminal.show_cursor().ok();
        restore();
    }
}

/// Leaves raw mode and the alternate screen as far as the terminal still lets it.
fn restore() {
    disable_raw_mode().ok();
    execute!(io::stdout(), LeaveAlternateScreen).ok();
}

/// What the viewer knows of `up`, and which VM the user selected.
#[derive(Default)]
struct View {
    /// The latest answer and when it came.
    latest: Option<Latest>,
    /// Why the latest read got no answer, if it did not and something is wrong: before any
    /// answer, nothing listening only means that no `up` runs yet.
    failure: Option<&'static str>,
    /// The name of the selected VM, which is in the latest answer.
    selected: Option<String>,
}

/// The latest answer of `up` and when it came.
struct Latest {
    snapshot: Snapshot,
    at: Instant,
}

impl View {
    fn update(&mut self, read: Result<Snapshot, PsError>) {
        match read {
            Ok(snapshot) => {
                // A VM that is gone takes its selection along.
                if let Some(selected) = &self.selected
                    && !snapshot.vms.iter().any(|vm| &vm.name == selected)
                {
                    self.selected = None;
                }
                self.latest = Some(Latest {
                    snapshot,
                    at: Instant::now(),
                });
                self.failure = None;
            }
            Err(PsError::Connect { .. }) if self.latest.is_none() => self.failure = None,
            Err(err) => self.failure = Some(err.reason()),
        }
    }

    /// Moves the selection by `key`: down or up the VMs as the dashboard orders them, from
    /// the first or the last when none is selected, or back to none.
    fn select(&mut self, key: Key) {
        let Some(latest) = &self.latest else {
            return;
        };
        let names: Vec<&str> = dashboard::vm_order(&latest.snapshot.vms)
            .into_iter()
            .map(|vm| vm.name.as_str())
            .collect();
        let position = self
            .selected
            .as_deref()
            .and_then(|selected| names.iter().position(|name| *name == selected));
        let next = match (key, position) {
            (Key::Back | Key::Quit, _) => None,
            (Key::Down, None) => names.first(),
            (Key::Up, None) => names.last(),
            (Key::Down, Some(position)) => names.get(position + 1).or(names.last()),
            (Key::Up, Some(position)) => names.get(position.saturating_sub(1)),
        };
        self.selected = next.map(|name| (*name).to_owned());
    }

    /// Returns what the dashboard draws.
    fn shown(&self) -> dashboard::Shown<'_> {
        dashboard::Shown {
            snapshot: self.latest.as_ref().map(|latest| &latest.snapshot),
            failure: self.failure,
            since_answer: self
                .latest
                .as_ref()
                .map_or(0, |latest| latest.at.elapsed().as_secs()),
            selected: self.selected.as_deref(),
        }
    }
}

/// Shows the dashboard on `screen`, starting with `first`, and asks for a snapshot with `read`
/// every tick until a key or a signal ends it.
///
/// Every turn checks the signals before it reads and before it draws, and waits for a key at
/// least once between two reads, so a read that takes its whole tick delays quitting by at
/// most that read.
/// Ticks a read overran are skipped.
fn show(
    mut screen: Screen,
    signals: &Signals,
    first: Result<Snapshot, PsError>,
    mut read: impl FnMut() -> Result<Snapshot, PsError>,
) -> io::Result<Leave> {
    let mut view = View::default();
    view.update(first);
    let mut next_read = Instant::now() + TICK;
    loop {
        if let Some(leave) = signals.leave() {
            return Ok(leave);
        }
        if Instant::now() >= next_read {
            next_read = Instant::now() + TICK;
            view.update(read());
            if let Some(leave) = signals.leave() {
                return Ok(leave);
            }
        }
        screen
            .terminal
            .draw(|frame| dashboard::draw(frame, &view.shown()))?;
        let wait = next_read
            .saturating_duration_since(Instant::now())
            .min(INPUT_WAIT);
        for key in keys(wait)? {
            match key {
                Key::Quit => return Ok(Leave::Quit),
                key => view.select(key),
            }
        }
    }
}

/// A key the viewer acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    /// `q` or Ctrl-C, or a hangup of the terminal.
    Quit,
    /// The Up arrow or `k`.
    Up,
    /// The Down arrow or `j`.
    Down,
    /// Esc.
    Back,
}

/// Waits up to `timeout` for keys on standard input and returns those the viewer acts on, or
/// [`Key::Quit`] when the terminal hung up.
///
/// It waits on the terminal itself, which reports a hangup, where a read loop that takes an
/// empty read for no input would spin.
fn keys(timeout: Duration) -> io::Result<Vec<Key>> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;

    let input = io::stdin();
    let mut ready = [PollFd::new(&input, PollFlags::IN)];
    let timeout = Timespec::try_from(timeout).map_err(io::Error::other)?;
    match poll(&mut ready, Some(&timeout)) {
        Ok(0) | Err(Errno::INTR) => return Ok(Vec::new()),
        Ok(_) => {}
        Err(err) => return Err(err.into()),
    }
    let hangup = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
    if ready.iter().any(|fd| fd.revents().intersects(hangup)) {
        return Ok(vec![Key::Quit]);
    }
    let mut bytes = [0; 64];
    match rustix::io::read(&input, &mut bytes) {
        // An empty read is the end of the input.
        Ok(0) => Ok(vec![Key::Quit]),
        Ok(count) => Ok(parse_keys(bytes.get(..count).unwrap_or_default())),
        Err(Errno::INTR | Errno::AGAIN) => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

/// Returns the keys in `bytes`, one read of the terminal, and skips every other key.
///
/// A terminal writes the escape sequence of a key at once, so a read holds all of it, and an
/// Esc at the end of a read is the Esc key.
/// A sequence split across reads all the same, as over a slow connection, reads as Esc and
/// then plain characters, which only take the selection back.
fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    const CTRL_C: u8 = 0x03;
    const ESC: u8 = 0x1b;

    let mut keys = Vec::new();
    let mut rest = bytes;
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        let key = match byte {
            b'q' | CTRL_C => Some(Key::Quit),
            b'k' => Some(Key::Up),
            b'j' => Some(Key::Down),
            ESC => match rest {
                // A control sequence, `ESC [`, ends in a byte from `@` to `~`, and an SS3 one,
                // `ESC O`, after one byte; the arrows are `A` and `B` in either.
                [b'[' | b'O', ..] => {
                    let introducer = rest.first() == Some(&b'[');
                    let end = if introducer {
                        rest.iter()
                            .skip(1)
                            .position(|byte| (0x40..=0x7e).contains(byte))
                            .map_or(rest.len(), |position| position + 2)
                    } else {
                        2.min(rest.len())
                    };
                    let sequence = rest.get(..end).unwrap_or_default();
                    rest = rest.get(end..).unwrap_or_default();
                    match sequence {
                        [_, b'A'] => Some(Key::Up),
                        [_, b'B'] => Some(Key::Down),
                        _ => None,
                    }
                }
                _ => Some(Key::Back),
            },
            _ => None,
        };
        keys.extend(key);
    }
    keys
}

fn runtime() -> eyre::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")
}

#[cfg(test)]
mod tests {
    use super::{Key, View, parse_keys};
    use gh_runner_core::ps::PsError;
    use gh_runner_core::status::{
        Budget, Phase, QueueSnapshot, RateLimitSnapshot, Snapshot, Stage, VmSnapshot,
    };
    use gh_runner_core::{Level, Message};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    /// A VM named `name` in `phase`.
    fn vm(name: &str, phase: Phase) -> VmSnapshot {
        VmSnapshot {
            name: name.to_owned(),
            repository: Some("o/r".to_owned()),
            label: Some("ubuntu22-4c-8g".to_owned()),
            phase,
            phase_secs: 5,
            job: None,
        }
    }

    /// `gh-runner ps` prints the status in plain text, with the full VM names and the latest
    /// events only: no details and no progress of a VM, but its problems.
    #[test]
    fn ps_prints_the_status_and_the_events() {
        let message = |level, vm: Option<&str>, text: &str| Message {
            text: text.to_owned(),
            level,
            vm: vm.map(str::to_owned),
            repository: None,
            age_secs: 40,
        };
        let name = "gh-runner-host-ubuntu22-4c-8g-o19lm1qvtiqp";
        let snapshot = Snapshot {
            stage: Stage::Serving,
            host: "builder".to_owned(),
            uptime_secs: 6720,
            vms: vec![VmSnapshot {
                job: Some("build".to_owned()),
                ..vm(name, Phase::Running)
            }],
            reserved_cpus: 4,
            cpu_budget: 8,
            reserved_memory_bytes: 8 << 30,
            memory_budget_bytes: 12 << 30,
            queue: vec![QueueSnapshot {
                label: "ubuntu22-4c-8g".to_owned(),
                queued: 3,
                partial: false,
                read_age_secs: Some(21),
                waiting: 2,
                oldest_wait_secs: Some(250),
                no_room: vec![Budget::Cpus],
            }],
            rate_limit: Some(RateLimitSnapshot {
                limit: 5000,
                remaining: 4998,
                resets_in_secs: 3360,
                paused: false,
            }),
            failing: vec!["o/website".to_owned()],
            messages: vec![
                message(
                    Level::Detail,
                    None,
                    "waiting for queued jobs; press Ctrl-C to stop",
                ),
                Message {
                    repository: Some("o/r".to_owned()),
                    ..message(Level::Info, None, "serving, runs-on: ubuntu22-4c-8g")
                },
                message(Level::Info, Some(name), "job build started"),
                message(
                    Level::Error,
                    Some(name),
                    "failed to check for a started job",
                ),
            ],
        };
        assert_eq!(
            super::render(&snapshot),
            "gh-runner up on builder: serving, up 1h52m\n\
             cannot read: o/website\n\
             reserved: 4 of 8 CPUs, 8GiB of 12GiB memory\n\
             queued: ubuntu22-4c-8g 3, 2 waiting 4m for CPUs (read 21s ago)\n\
             GitHub: 4998 of 5000 requests left, resets in 56m\n\
             \n\
             NAME                                        REPOSITORY  LABEL           PHASE    TIME  JOB\n\
             gh-runner-host-ubuntu22-4c-8g-o19lm1qvtiqp  o/r         ubuntu22-4c-8g  running  5s    build\n\
             \n\
             latest events:\n\
             \x20 40s ago  o/r: serving, runs-on: ubuntu22-4c-8g\n\
             \x20 40s ago  error: gh-runner-host-ubuntu22-4c-8g-o19lm1qvtiqp: failed to check for a started job\n"
        );
    }

    /// Single keys, arrows in both encodings and every other sequence read as the keys the
    /// viewer acts on; an Esc at the end of a read is the Esc key.
    #[test]
    fn keys_read_from_one_read_of_the_terminal() {
        assert_eq!(
            parse_keys(b"jk\x1b[A\x1bOB\x1b"),
            [Key::Down, Key::Up, Key::Up, Key::Down, Key::Back]
        );
        assert_eq!(parse_keys(b"q"), [Key::Quit]);
        assert_eq!(parse_keys(b"\x03"), [Key::Quit]);
        // Other keys, such as Right, F5 and Shift-Up, which ends in `A` after parameters, and
        // a `q` inside no sequence
        assert_eq!(parse_keys(b"\x1b[C\x1b[15~\x1b[1;2Ax"), []);
        // Esc then a character, as Alt sends, is Esc and that character.
        assert_eq!(parse_keys(b"\x1bq"), [Key::Back, Key::Quit]);
        // A sequence split after its Esc is Esc, then characters that do nothing.
        assert_eq!(parse_keys(b"\x1b"), [Key::Back]);
        assert_eq!(parse_keys(b"[A"), []);
    }

    /// The selection walks the VMs in the dashboard's order, stops at either end, goes back
    /// to none on Esc, and leaves with its VM.
    #[test]
    fn the_selection_follows_the_vms() {
        let mut view = View::default();
        let snapshot = Snapshot {
            stage: Stage::Serving,
            vms: vec![vm("a", Phase::Running), vm("b", Phase::Launching)],
            ..Snapshot::default()
        };
        view.update(Ok(snapshot.clone()));

        // The launching VM comes first.
        view.select(Key::Down);
        assert_eq!(view.selected.as_deref(), Some("b"));
        view.select(Key::Down);
        view.select(Key::Down);
        assert_eq!(view.selected.as_deref(), Some("a"));
        view.select(Key::Up);
        view.select(Key::Up);
        assert_eq!(view.selected.as_deref(), Some("b"));
        view.select(Key::Back);
        assert_eq!(view.selected, None);
        view.select(Key::Up);
        assert_eq!(view.selected.as_deref(), Some("a"));

        // A failed read keeps the selection; an answer without the VM drops it.
        view.update(Err(PsError::TimedOut {
            path: "ps.sock".into(),
        }));
        assert_eq!(view.selected.as_deref(), Some("a"));
        let mut gone = snapshot;
        gone.vms.retain(|vm| vm.name != "a");
        view.update(Ok(gone));
        assert_eq!(view.selected, None);
    }

    /// Before any answer, nothing listening means that no `up` runs, while later it is a
    /// missing answer.
    #[test]
    fn nothing_listening_is_a_failure_only_after_an_answer() {
        let refused = || PsError::Connect {
            path: "ps.sock".into(),
            source: std::io::ErrorKind::ConnectionRefused.into(),
        };
        let mut view = View::default();
        view.update(Err(refused()));
        assert_eq!(view.failure, None);
        view.update(Ok(Snapshot::default()));
        view.update(Err(refused()));
        assert_eq!(view.failure, Some("no answer"));
    }

    /// The header of an `up` that stopped answering fits an 80-column screen with the age of
    /// the latest answer.
    #[test]
    fn a_missing_answer_fits_an_80_column_header() {
        let mut view = View::default();
        let snapshot = Snapshot {
            stage: Stage::Serving,
            host: "a-machine-with-a-long-host-name.example.com".to_owned(),
            ..Snapshot::default()
        };
        view.update(Ok(snapshot));
        if let Some(latest) = &mut view.latest {
            latest.at -= Duration::from_secs(12);
        }
        view.update(Err(PsError::TimedOut {
            path: "ps.sock".into(),
        }));

        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal
            .draw(|frame| crate::dashboard::draw(frame, &view.shown()))
            .unwrap();

        let header: String = terminal.backend().buffer().content()[..80]
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert_eq!(
            header.trim_end(),
            " gh-runner   no answer in time   last status 12s ago                     q quit"
        );
    }
}
