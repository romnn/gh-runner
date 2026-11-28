//! `gh-runner ps`, which prints the status of this user's running `gh-runner up` once, and
//! `gh-runner ps --watch`, which shows it in a dashboard until quit.
//!
//! The viewer asks `up` for a snapshot once a second over the socket, as `gh-runner ps` does,
//! so it holds nothing `up` waits for, and any number of viewers can run.
//! It owns the terminal alone: it takes it in raw mode on the alternate screen, where Ctrl-C,
//! Ctrl-Z and Ctrl-S arrive as keys, and restores it before it leaves.

use crate::dashboard;
use color_eyre::eyre::{self, WrapErr as _};
use gh_runner_core::ps::{self, PsError};
use gh_runner_core::status::{QueueSnapshot, Snapshot, VM_COLUMNS, VmSnapshot, age, table};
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

/// How many of the latest messages `gh-runner ps` prints.
const MESSAGES_SHOWN: usize = 20;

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

/// Renders `snapshot` as `gh-runner ps` prints it.
pub(crate) fn render(snapshot: &Snapshot) -> String {
    let queue = if snapshot.queue.is_empty() {
        "not read yet".to_owned()
    } else {
        let labels: Vec<String> = snapshot.queue.iter().map(QueueSnapshot::text).collect();
        labels.join(", ")
    };
    let mut text = format!(
        "gh-runner up: {}\nreserved: {}\nqueued: {queue}\nGitHub: {}\n\n",
        snapshot.stage,
        snapshot.reserved_text(),
        snapshot.rate_limit_text()
    );
    if snapshot.vms.is_empty() {
        text.push_str("no VMs\n");
    } else {
        let rows: Vec<[String; 5]> = snapshot.vms.iter().map(VmSnapshot::cells).collect();
        text.push_str(&table(VM_COLUMNS, &rows));
    }
    let messages = &snapshot.messages;
    if !messages.is_empty() {
        text.push_str("\nlatest messages:\n");
    }
    for message in messages
        .iter()
        .skip(messages.len().saturating_sub(MESSAGES_SHOWN))
    {
        text.push_str(&message.text);
        text.push('\n');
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

/// What the viewer knows of `up`.
#[derive(Default)]
struct View {
    /// The latest answer and when it came.
    latest: Option<(Snapshot, Instant)>,
    /// Why the latest read got no answer, if it did not.
    failure: Option<&'static str>,
}

impl View {
    fn update(&mut self, read: Result<Snapshot, PsError>) {
        match read {
            Ok(snapshot) => {
                self.latest = Some((snapshot, Instant::now()));
                self.failure = None;
            }
            Err(err) => self.failure = Some(err.reason()),
        }
    }

    /// Describes the failure of the latest read and the age of the latest answer, short enough
    /// for the title of an 80-column screen.
    fn notice(&self) -> Option<String> {
        let failure = self.failure?;
        Some(match &self.latest {
            Some((_, at)) => format!("{failure}, last status {} ago", age(at.elapsed().as_secs())),
            None => failure.to_owned(),
        })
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
        let notice = view.notice();
        screen.terminal.draw(|frame| {
            let snapshot = view.latest.as_ref().map(|(snapshot, _)| snapshot);
            dashboard::draw(frame, snapshot, notice.as_deref());
        })?;
        let wait = next_read
            .saturating_duration_since(Instant::now())
            .min(INPUT_WAIT);
        if quit_key(wait)? {
            return Ok(Leave::Quit);
        }
    }
}

/// Waits up to `timeout` for keys on standard input and returns whether they quit the viewer,
/// as `q` and Ctrl-C do, or the terminal hung up.
///
/// Both keys are single bytes, so no read can split them; Esc is no quit key, as it starts the
/// sequences of other keys, which can arrive split across reads.
///
/// It waits on the terminal itself, which reports a hangup, where a read loop that takes an
/// empty read for no input would spin.
fn quit_key(timeout: Duration) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;

    const CTRL_C: u8 = 0x03;

    let input = io::stdin();
    let mut ready = [PollFd::new(&input, PollFlags::IN)];
    let timeout = Timespec::try_from(timeout).map_err(io::Error::other)?;
    match poll(&mut ready, Some(&timeout)) {
        Ok(0) | Err(Errno::INTR) => return Ok(false),
        Ok(_) => {}
        Err(err) => return Err(err.into()),
    }
    let hangup = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
    if ready.iter().any(|fd| fd.revents().intersects(hangup)) {
        return Ok(true);
    }
    let mut keys = [0; 64];
    match rustix::io::read(&input, &mut keys) {
        // An empty read is the end of the input.
        Ok(0) => Ok(true),
        Ok(count) => {
            let keys = keys.get(..count).unwrap_or_default();
            Ok(keys.contains(&b'q') || keys.contains(&CTRL_C))
        }
        Err(Errno::INTR | Errno::AGAIN) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn runtime() -> eyre::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")
}

#[cfg(test)]
mod tests {
    use super::View;
    use gh_runner_core::ps::PsError;
    use gh_runner_core::status::{Snapshot, Stage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    /// The notice of an `up` that stopped answering fits an 80-column title with its age,
    /// however long the socket's path.
    #[test]
    fn a_notice_fits_an_80_column_title() {
        let mut view = View::default();
        let snapshot = Snapshot {
            stage: Stage::Serving,
            ..Snapshot::default()
        };
        view.update(Ok(snapshot));
        if let Some((_, at)) = &mut view.latest {
            *at -= Duration::from_secs(12);
        }
        let path = "/private/var/folders/x8/a-long-temporary-directory/T/gh-runner-501/ps.sock";
        view.update(Err(PsError::TimedOut { path: path.into() }));

        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        let notice = view.notice();
        terminal
            .draw(|frame| {
                let snapshot = view.latest.as_ref().map(|(snapshot, _)| snapshot);
                crate::dashboard::draw(frame, snapshot, notice.as_deref());
            })
            .unwrap();

        let title: String = terminal.backend().buffer().content()[..80]
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert_eq!(
            title.trim_end(),
            "gh-runner up  no answer in time, last status 12s ago  q quits"
        );
    }
}
