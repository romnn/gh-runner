//! The dashboard of `gh-runner ps --watch`: a header with the stage and the current fault, the
//! budgets and the queue, the VMs, and the events of the session or the messages of the
//! selected VM, fitted to the screen.
//!
//! Color carries meaning only, from the terminal's own palette, so it reads in light and dark
//! themes: green works, cyan starts, magenta winds down, yellow is a constraint, red a failure,
//! and dim is secondary.
//! A glyph backs up each phase's color.

use gh_runner_core::status::{
    Budget, Phase, QueueSnapshot, Snapshot, Stage, VmSnapshot, age, duration,
};
use gh_runner_core::{Level, Message};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Padding, Paragraph, Row, Table};

/// The rows every part keeps, which fit a screen of 13 rows: the header, the budgets and two
/// labels, a VM under its column names, and one message, each panel within its border.
const KEPT_ROWS: u16 = 1 + (2 + 3) + (2 + 1 + 1) + (2 + 1);

/// The VM rows and message lines shown before other parts get spare rows, so the layout does
/// not jump when the first VMs appear.
const VMS_FIRST: u16 = 3;
const MESSAGES_FIRST: u16 = 6;

/// The widths of the VM table's fixed columns: an 8-character id, a time such as `12m04s`, and
/// at least `◐ registering` for the phase.
const ID_WIDTH: u16 = 8;
const TIME_WIDTH: u16 = 6;
const PHASE_WIDTH: u16 = 13;

/// The widths of the queue's number columns.
const QUEUE_NUMBERS: [u16; 3] = [3, 5, 4];

/// The width of a message's age, such as `1h52m`, and of its time since the first message
/// of its VM, such as `+12m04s`.
const AGE_WIDTH: usize = 5;
const OFFSET_WIDTH: usize = 7;

/// The space between two table columns.
const COLUMN_SPACING: u16 = 2;

/// The narrowest and the widest budgets panel, whose gauges say no more when longer.
const MIN_BUDGETS_WIDTH: u16 = 24;
const MAX_BUDGETS_WIDTH: u16 = 40;

/// How long a VM may launch, register or be removed before its time turns yellow.
const SLOW_SECS: u64 = 5 * 60;

/// What the viewer knows of `gh-runner up`, as the dashboard draws it.
pub(crate) struct Shown<'a> {
    /// The latest answer, `None` before the first.
    pub(crate) snapshot: Option<&'a Snapshot>,
    /// Why the latest read got no answer, if it did not and something is wrong; `None` with
    /// no answer yet means that no `up` runs.
    pub(crate) failure: Option<&'static str>,
    /// The seconds since the latest answer, which every age adds, so ages keep counting while
    /// `up` does not answer.
    pub(crate) since_answer: u64,
    /// The name of the selected VM, whose messages replace the events.
    pub(crate) selected: Option<&'a str>,
}

/// Returns the VMs in the order the dashboard shows them: by phase, problems and changes
/// first, so none hides behind the overflow note, and in admission order within a phase.
pub(crate) fn vm_order(vms: &[VmSnapshot]) -> Vec<&VmSnapshot> {
    let mut ordered: Vec<&VmSnapshot> = vms.iter().collect();
    ordered.sort_by_key(|vm| match vm.phase {
        Phase::NotDeleted => 0,
        Phase::Launching => 1,
        Phase::Confirming | Phase::Registering => 2,
        Phase::Waiting => 3,
        Phase::Removing => 4,
        Phase::Running => 5,
    });
    ordered
}

/// Returns the last 8 characters of a VM's name, which keep VMs apart as the name ends in a
/// random suffix.
pub(crate) fn short_id(name: &str) -> &str {
    name.char_indices()
        .rev()
        .nth(usize::from(ID_WIDTH) - 1)
        .and_then(|(start, _)| name.get(start..))
        .unwrap_or(name)
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// Yellow is always bold, as some light themes have a pale yellow.
fn warning() -> Style {
    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
}

/// How many rows of the screen each part gets.
struct Rows {
    /// The labels shown.
    labels: u16,
    /// The VMs shown.
    vms: u16,
}

impl Rows {
    /// Shares a screen of `height` rows out: every part keeps its rows, and those to spare go
    /// to the first VMs and messages, then to more labels, then to more VMs; the messages take
    /// the rest.
    fn share(height: u16, vms: usize, labels: usize) -> Self {
        let count = |items: usize| u16::try_from(items).unwrap_or(u16::MAX);
        let mut spare = height.saturating_sub(KEPT_ROWS);
        let mut take = |wanted: u16| {
            let rows = wanted.min(spare);
            spare -= rows;
            rows
        };
        let first_vms = 1 + take(VMS_FIRST - 1);
        take(MESSAGES_FIRST - 1);
        let labels = 2 + take(count(labels).saturating_sub(2));
        let vms = first_vms + take(count(vms).saturating_sub(first_vms));
        Self { labels, vms }
    }
}

/// Draws what the viewer knows.
pub(crate) fn draw(frame: &mut Frame, shown: &Shown) {
    let area = frame.area();
    let [header, body] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    draw_header(frame, shown, header);

    let Some(snapshot) = shown.snapshot else {
        if shown.failure.is_none() {
            draw_not_running(frame, body);
        }
        return;
    };
    let rows = Rows::share(area.height, snapshot.vms.len(), snapshot.queue.len());
    let [top, vms, messages] = Layout::vertical([
        // The table header or the gauges, then the labels, within the border
        Constraint::Length(2 + 1 + rows.labels),
        Constraint::Length(2 + 1 + rows.vms),
        Constraint::Fill(1),
    ])
    .areas(body);
    let [budgets, queue] = Layout::horizontal([
        Constraint::Length(budgets_width(area.width)),
        Constraint::Fill(1),
    ])
    .areas(top);
    let since = shown.since_answer;
    draw_budgets(frame, snapshot, budgets);
    draw_queue(frame, snapshot, since, queue);
    let selected = shown
        .selected
        .and_then(|name| snapshot.vms.iter().find(|vm| vm.name == name));
    draw_vms(frame, snapshot, selected, since, vms);
    match selected {
        Some(vm) => draw_vm_messages(frame, snapshot, vm, since, messages),
        None => draw_events(frame, snapshot, since, messages),
    }

    // A stale answer turns gray, so no color suggests a live state.
    if shown.failure.is_some() {
        frame.buffer_mut().set_style(
            body,
            Style::new()
                .fg(Color::Reset)
                .remove_modifier(Modifier::BOLD)
                .add_modifier(Modifier::DIM),
        );
    }
}

/// Draws the header: the name, the stage or why the latest read failed, the current fault,
/// and on the right the host, the uptime and the key that quits.
fn draw_header(frame: &mut Frame, shown: &Shown, area: Rect) {
    let mut left = vec![Span::styled(" gh-runner", bold()), Span::raw("  ")];
    match (shown.snapshot, shown.failure) {
        (_, Some(reason)) => {
            left.push(Span::styled(
                format!(" {reason} "),
                bold().fg(Color::Red).add_modifier(Modifier::REVERSED),
            ));
            if shown.snapshot.is_some() {
                left.push(Span::styled(
                    format!("  last status {} ago", age(shown.since_answer)),
                    dim(),
                ));
            }
        }
        (None, None) => left.push(Span::styled(
            "○ not running",
            bold().add_modifier(Modifier::DIM),
        )),
        (Some(snapshot), None) => {
            left.extend(stage_spans(snapshot.stage));
            match snapshot.failing.as_slice() {
                [] => {}
                [repository] => left.push(Span::styled(
                    format!("  cannot read {repository}"),
                    Style::new().fg(Color::Red),
                )),
                many => left.push(Span::styled(
                    format!("  cannot read {} repositories", many.len()),
                    Style::new().fg(Color::Red),
                )),
            }
        }
    }
    let left = Line::from(left);

    // The right side drops the uptime first, then the host, when the screen is too narrow.
    let keys = [
        Span::raw("   "),
        Span::styled("q", bold()),
        Span::styled(" quit ", dim()),
    ];
    let mut candidates = Vec::new();
    if let Some(snapshot) = shown.snapshot {
        if shown.failure.is_none() {
            candidates.push(format!(
                "on {} · up {}",
                snapshot.host,
                age(snapshot.uptime_secs + shown.since_answer)
            ));
        }
        candidates.push(format!("on {}", snapshot.host));
    }
    candidates.push(String::new());
    let right = candidates
        .into_iter()
        .map(|place| {
            let mut spans = vec![Span::styled(place, dim())];
            spans.extend(keys.clone());
            Line::from(spans)
        })
        .find(|right| left.width() + right.width() + 3 <= usize::from(area.width))
        .unwrap_or_else(|| Line::from(keys.to_vec()));
    let right_width = u16::try_from(right.width()).unwrap_or(area.width);
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(right_width)]).areas(area);
    frame.render_widget(left, left_area);
    frame.render_widget(right, right_area);
}

/// Returns the colored word of `stage` and what it works on.
fn stage_spans(stage: Stage) -> Vec<Span<'static>> {
    let starting = bold().fg(Color::Cyan);
    let stopping = bold().fg(Color::Magenta);
    match stage {
        Stage::Starting => vec![Span::styled("◐ starting", starting)],
        Stage::CleaningUpLeftovers => vec![
            Span::styled("◐ cleaning up", starting),
            Span::styled("  removing what an earlier run left", dim()),
        ],
        Stage::Serving => vec![Span::styled("● serving", bold().fg(Color::Green))],
        Stage::Stopping => vec![Span::styled("◌ stopping", stopping)],
        Stage::CleaningUpRegistrations { left } => vec![
            Span::styled("◌ stopping", stopping),
            Span::styled(format!("  {left} runner registrations left"), dim()),
        ],
    }
}

/// Draws the screen of a viewer that no `up` has answered.
fn draw_not_running(frame: &mut Frame, area: Rect) {
    let [_, middle, _] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(2),
        Constraint::Fill(1),
    ])
    .areas(area);
    let text = vec![
        Line::from(vec![
            Span::styled("waiting for ", dim()),
            Span::styled("gh-runner up", bold()),
            Span::styled(" to start", dim()),
        ]),
        Line::styled("start it in another terminal as this user", dim()),
    ];
    frame.render_widget(Paragraph::new(text).centered(), middle);
}

/// Returns a bordered panel titled `title`.
fn panel(title: &str) -> Block<'static> {
    border().title(Span::styled(format!(" {title} "), bold()))
}

/// Returns the border of a panel.
fn border() -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .padding(Padding::horizontal(1))
}

/// Returns `note` as a dim title for the right end of a border.
fn note(note: &str) -> Line<'static> {
    Line::styled(format!(" {note} "), dim()).right_aligned()
}

/// Returns the width of the budgets panel on a screen `width` columns wide, which leaves the
/// queue its columns at 80 and keeps the gauges from stretching on wide screens.
fn budgets_width(width: u16) -> u16 {
    (width * 3 / 8).clamp(MIN_BUDGETS_WIDTH, MAX_BUDGETS_WIDTH)
}

/// Returns the width of the queue's label column: its widest label.
fn label_width(snapshot: &Snapshot) -> u16 {
    let widest = snapshot
        .queue
        .iter()
        .map(|queue| queue.label.chars().count())
        .max()
        .unwrap_or(0)
        .max("LABEL".len());
    u16::try_from(widest).unwrap_or(u16::MAX)
}

/// Draws the CPU, memory and rate-limit gauges.
///
/// A gauge's length shows how close its budget is to the limit; it turns yellow when the
/// budget keeps a waiting label from starting, and for the rate limit, above 80 % used, and red
/// while demand reads pause.
fn draw_budgets(frame: &mut Frame, snapshot: &Snapshot, area: Rect) {
    let no_room = |budget| {
        snapshot
            .queue
            .iter()
            .any(|queue| queue.no_room.contains(&budget))
    };
    let fill = |full: bool| if full { warning() } else { Style::new() };
    let mut gauges = vec![
        Gauge {
            name: "cpu",
            used: snapshot.reserved_cpus,
            budget: snapshot.cpu_budget,
            value: format!("{}/{}", snapshot.reserved_cpus, snapshot.cpu_budget),
            style: fill(no_room(Budget::Cpus)),
        },
        Gauge {
            name: "mem",
            used: snapshot.reserved_memory_bytes,
            budget: snapshot.memory_budget_bytes,
            value: format!(
                "{}/{} GiB",
                gib(snapshot.reserved_memory_bytes),
                gib(snapshot.memory_budget_bytes)
            ),
            style: fill(no_room(Budget::Memory)),
        },
    ];
    let mut block = panel("Budgets");
    match snapshot.rate_limit {
        Some(rate_limit) => {
            let used = rate_limit.limit.saturating_sub(rate_limit.remaining);
            let (value, style) = if rate_limit.paused {
                ("paused".to_owned(), bold().fg(Color::Red))
            } else {
                (
                    format!("{used}/{}", rate_limit.limit),
                    fill(used * 5 > rate_limit.limit * 4),
                )
            };
            block = block.title_bottom(note(&format!(
                "api resets in {}",
                age(rate_limit.resets_in_secs)
            )));
            gauges.push(Gauge {
                name: "api",
                used,
                budget: rate_limit.limit,
                value,
                style,
            });
        }
        None => gauges.push(Gauge {
            name: "api",
            used: 0,
            budget: 0,
            value: "unknown".to_owned(),
            style: dim(),
        }),
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let value_width = gauges
        .iter()
        .map(|gauge| gauge.value.chars().count())
        .max()
        .unwrap_or(0);
    let lines: Vec<Line> = gauges
        .iter()
        .map(|gauge| gauge.line(usize::from(inner.width), value_width))
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// One gauge of the budgets panel.
struct Gauge {
    name: &'static str,
    used: u64,
    budget: u64,
    /// The text after the bar, such as `8/16`.
    value: String,
    /// The style of the filled part and of the value.
    style: Style,
}

impl Gauge {
    /// Returns the gauge as a line `width` columns wide, its value right-aligned in
    /// `value_width` columns.
    fn line(&self, width: usize, value_width: usize) -> Line<'static> {
        let bar = width.saturating_sub(self.name.len() + 2 + value_width);
        let filled = if self.budget == 0 {
            0
        } else {
            let filled =
                u128::from(self.used.min(self.budget)) * bar as u128 / u128::from(self.budget);
            usize::try_from(filled).unwrap_or(bar)
        };
        Line::from(vec![
            Span::styled(format!("{} ", self.name), dim()),
            Span::styled("━".repeat(filled), self.style),
            Span::styled("─".repeat(bar - filled), dim()),
            Span::raw(" "),
            Span::styled(format!("{:>value_width$}", self.value), self.style),
        ])
    }
}

/// Formats `bytes` in GiB, with a decimal unless whole.
fn gib(bytes: u64) -> String {
    let tenths = bytes * 10 / (1 << 30);
    if tenths.is_multiple_of(10) {
        (tenths / 10).to_string()
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

/// Draws the queue: per label the running and starting VMs, the jobs that wait and, for the
/// oldest of them, how long and which budget has no room.
fn draw_queue(frame: &mut Frame, snapshot: &Snapshot, since: u64, area: Rect) {
    let mut block = panel("Queue");
    if snapshot.queue.is_empty() {
        let text = Paragraph::new(Span::styled("not read yet", dim())).block(block);
        frame.render_widget(text, area);
        return;
    }
    let shown = usize::from(area.height.saturating_sub(3));
    let hidden = snapshot.queue.len().saturating_sub(shown);
    let read = snapshot
        .queue
        .iter()
        .filter_map(|queue| queue.read_age_secs)
        .max()
        .map(|seconds| format!("read {} ago", age(seconds + since)));
    if let Some(read) = read {
        block = block.title(note(&read));
    }
    if hidden > 0 {
        block = block.title_bottom(note(&format!("+{hidden} more labels")));
    }

    let label_width = label_width(snapshot);
    let rows = snapshot
        .queue
        .iter()
        .take(shown)
        .map(|queue| queue_row(snapshot, queue, since));
    let numbers = QUEUE_NUMBERS.map(Constraint::Length);
    let header = Row::new([
        Cell::from("LABEL"),
        right("RUN"),
        right("START"),
        right("WAIT"),
        Cell::from("OLDEST"),
    ])
    .style(dim());
    let [run, start, wait] = numbers;
    let table = Table::new(
        rows,
        [
            Constraint::Length(label_width),
            run,
            start,
            wait,
            Constraint::Fill(1),
        ],
    )
    .header(header)
    .column_spacing(COLUMN_SPACING)
    .block(block);
    frame.render_widget(table, area);
}

/// Returns `text` as a right-aligned cell.
fn right<'a>(text: impl Into<Span<'a>>) -> Cell<'a> {
    Cell::from(Line::from(text.into()).alignment(Alignment::Right))
}

/// Returns the queue's row for `queue`, dim while the label has no job and no VM.
fn queue_row<'a>(snapshot: &Snapshot, queue: &'a QueueSnapshot, since: u64) -> Row<'a> {
    let of_label = |phase_matches: fn(Phase) -> bool| {
        snapshot
            .vms
            .iter()
            .filter(|vm| vm.label.as_deref() == Some(&queue.label) && phase_matches(vm.phase))
            .count()
    };
    let running = of_label(|phase| phase == Phase::Running);
    let starting = of_label(|phase| {
        matches!(
            phase,
            Phase::Launching | Phase::Confirming | Phase::Registering | Phase::Waiting
        )
    });
    let count = |count: usize, style: Style| {
        let style = if count == 0 { dim() } else { style };
        right(Span::styled(count.to_string(), style))
    };
    let mut reason = Vec::new();
    if queue.waiting > 0 {
        if let Some(seconds) = queue.oldest_wait_secs {
            reason.push(age(seconds + since));
        }
        let budgets: Vec<String> = queue.no_room.iter().map(ToString::to_string).collect();
        if !budgets.is_empty() {
            reason.push(format!("no {}", budgets.join("+")));
        }
    }
    let row = Row::new([
        Cell::from(truncate(&queue.label, usize::from(label_width(snapshot)))),
        count(running, Style::new().fg(Color::Green)),
        count(starting, Style::new().fg(Color::Cyan)),
        count(queue.waiting, warning()),
        Cell::from(Span::styled(reason.join(", "), warning())),
    ]);
    if running == 0 && starting == 0 && queue.queued == 0 {
        row.style(dim())
    } else {
        row
    }
}

/// Draws the VMs, `selected` highlighted, each with its repository, label, id, the time in its
/// phase, and its phase or, while it runs, its job.
fn draw_vms(
    frame: &mut Frame,
    snapshot: &Snapshot,
    selected: Option<&VmSnapshot>,
    since: u64,
    area: Rect,
) {
    let mut block = panel("VMs");
    if snapshot.vms.is_empty() {
        let text = Paragraph::new(Span::styled("no VMs", dim())).block(block);
        frame.render_widget(text, area);
        return;
    }

    // The window of rows keeps the selected VM in view.
    let ordered = vm_order(&snapshot.vms);
    let shown = usize::from(area.height.saturating_sub(3));
    let position = selected
        .and_then(|vm| {
            ordered
                .iter()
                .position(|candidate| candidate.name == vm.name)
        })
        .unwrap_or(0);
    let offset = (position + 1).saturating_sub(shown);
    let visible = ordered.iter().skip(offset).take(shown);
    let hidden: Vec<&&VmSnapshot> = ordered
        .iter()
        .take(offset)
        .chain(ordered.iter().skip(offset + shown))
        .collect();
    if let Some(first) = hidden.first() {
        let phase = if hidden.iter().all(|vm| vm.phase == first.phase) {
            format!(" {}", first.phase)
        } else {
            String::new()
        };
        block = block.title_bottom(note(&format!("+{} more{phase} · ↑↓", hidden.len())));
    }

    let inner = block.inner(area);
    let [repository_width, label_width] = shared_widths(snapshot, inner.width);
    let phase_width = inner.width.saturating_sub(
        repository_width + label_width + ID_WIDTH + TIME_WIDTH + 4 * COLUMN_SPACING,
    );

    let rows = visible.map(|vm| {
        // A VM whose latest message is a problem shows it after its phase.
        let problem = snapshot
            .messages
            .iter()
            .rev()
            .find(|message| message.vm.as_deref() == Some(vm.name.as_str()))
            .filter(|message| message.level == Level::Error)
            .map(|message| message.text.as_str());
        let row = vm_row(
            vm,
            [repository_width, label_width, phase_width],
            since,
            problem,
        );
        if vm.phase == Phase::Removing {
            row.style(dim())
        } else {
            row
        }
    });
    let header = Row::new([
        Cell::from("REPOSITORY"),
        Cell::from("LABEL"),
        Cell::from("VM"),
        right("TIME"),
        Cell::from("PHASE"),
    ])
    .style(dim());
    let table = Table::new(
        rows,
        [
            Constraint::Length(repository_width),
            Constraint::Length(label_width),
            Constraint::Length(ID_WIDTH),
            Constraint::Length(TIME_WIDTH),
            Constraint::Fill(1),
        ],
    )
    .header(header)
    .column_spacing(COLUMN_SPACING)
    .block(block.title(note("↑↓ select")));
    frame.render_widget(table, area);

    // The selected row is one reversed bar, which no color inside breaks up.
    if selected.is_some() {
        let y = inner.y + 1 + u16::try_from(position - offset).unwrap_or(0);
        let row = Rect {
            y,
            height: 1,
            ..inner
        };
        frame.buffer_mut().set_style(
            row,
            Style::new()
                .fg(Color::Reset)
                .remove_modifier(Modifier::DIM)
                .add_modifier(Modifier::REVERSED),
        );
    }
}

/// Returns the widths of the VM table's repository and label columns in `width` columns:
/// they share what the fixed columns leave, each up to its widest cell.
fn shared_widths(snapshot: &Snapshot, width: u16) -> [u16; 2] {
    let widest = |cells: &mut dyn Iterator<Item = usize>, header: &str| {
        let widest = cells.max().unwrap_or(0).max(header.len());
        u16::try_from(widest).unwrap_or(u16::MAX)
    };
    let repository = widest(
        &mut snapshot.vms.iter().map(|vm| {
            vm.repository
                .as_deref()
                .unwrap_or(EARLIER_RUN)
                .chars()
                .count()
        }),
        "REPOSITORY",
    );
    let label = widest(
        &mut snapshot
            .vms
            .iter()
            .map(|vm| vm.label.as_deref().unwrap_or_default().chars().count()),
        "LABEL",
    );
    let fixed = ID_WIDTH + TIME_WIDTH + PHASE_WIDTH + 4 * COLUMN_SPACING;
    let shared = Rect::new(0, 0, width.saturating_sub(fixed), 1);
    let [repository, label] =
        Layout::horizontal([Constraint::Max(repository), Constraint::Max(label)])
            .spacing(COLUMN_SPACING)
            .areas(shared);
    [repository.width, label.width]
}

/// The repository cell of a VM an earlier run left behind.
const EARLIER_RUN: &str = "(earlier run)";

/// Returns the row of `vm`, its repository, label and phase cut to their `widths`, and after
/// its phase in red its latest message when that is a `problem`.
fn vm_row<'a>(vm: &'a VmSnapshot, widths: [u16; 3], since: u64, problem: Option<&str>) -> Row<'a> {
    let [repository_width, label_width, phase_width] = widths;
    let (repository, label) = match (&vm.repository, &vm.label) {
        (Some(repository), Some(label)) => (
            Span::raw(truncate(repository, usize::from(repository_width))),
            Span::raw(truncate(label, usize::from(label_width))),
        ),
        _ => (Span::styled(EARLIER_RUN, dim()), Span::styled("—", dim())),
    };
    let seconds = vm.phase_secs + since;
    let slow = seconds > SLOW_SECS
        && matches!(
            vm.phase,
            Phase::Launching | Phase::Confirming | Phase::Registering | Phase::Removing
        );
    let time_style = if slow { warning() } else { Style::new() };
    let mut phase = phase_spans(vm);
    // The problem's summary, up to its first colon, follows the phase where it fits whole.
    if let Some(problem) = problem {
        let summary = problem.split(": ").next().unwrap_or(problem);
        let used: usize = phase.iter().map(Span::width).sum();
        let room = usize::from(phase_width).saturating_sub(used + 4);
        let text = if summary.chars().count() <= room {
            format!(" {summary}")
        } else {
            String::new()
        };
        phase.push(Span::styled(
            format!("  ✕{text}"),
            Style::new().fg(Color::Red),
        ));
    }
    Row::new([
        Cell::from(repository),
        Cell::from(label),
        Cell::from(Span::styled(short_id(&vm.name), dim())),
        right(Span::styled(duration(seconds), time_style)),
        Cell::from(Line::from(phase)),
    ])
}

/// Returns the glyph and color of `phase`.
fn phase_glyph(phase: Phase) -> Span<'static> {
    match phase {
        Phase::Launching | Phase::Confirming | Phase::Registering => {
            Span::styled("◐", Style::new().fg(Color::Cyan))
        }
        Phase::Waiting => Span::styled("○", Style::new().fg(Color::Cyan)),
        Phase::Running => Span::styled("●", Style::new().fg(Color::Green)),
        Phase::Removing => Span::raw("◌"),
        Phase::NotDeleted => Span::styled("✕", Style::new().fg(Color::Red)),
    }
}

/// Returns the phase cell of `vm`: its glyph, then its phase or, while it runs, its job.
fn phase_spans(vm: &VmSnapshot) -> Vec<Span<'_>> {
    let glyph = phase_glyph(vm.phase);
    let text = match (vm.phase, &vm.job) {
        (Phase::Running, Some(job)) => Span::raw(job.as_str()),
        (Phase::Running | Phase::Removing, _) => Span::raw(vm.phase.to_string()),
        (phase, _) => Span::styled(phase.to_string(), glyph.style),
    };
    vec![glyph, Span::raw(" "), text]
}

/// Draws the session's events, the newest that fit, oldest first: the messages about no VM
/// except details, and every problem.
///
/// Repeats of one text in a row show once, with their count.
fn draw_events(frame: &mut Frame, snapshot: &Snapshot, since: u64, area: Rect) {
    // Newest first, repeats merged
    let mut events: Vec<Repeated> = Vec::new();
    for message in snapshot
        .messages
        .iter()
        .rev()
        .filter(|message| message.is_event())
    {
        match events.last_mut() {
            Some(last)
                if last.message.text == message.text && last.message.level == message.level =>
            {
                last.count += 1;
                // Repeats about several subjects name none.
                if subject(last.message) != subject(message) {
                    last.several = true;
                }
            }
            _ => events.push(Repeated {
                message,
                count: 1,
                several: false,
            }),
        }
    }
    let mut block = panel("Events");
    let inner = block.inner(area);
    if events.is_empty() {
        frame.render_widget(block, area);
        let text = format!(
            "no events since gh-runner up started {} ago",
            age(snapshot.uptime_secs + since)
        );
        frame.render_widget(Line::styled(text, dim()), inner);
        return;
    }

    // On a wide panel the subjects share one column, as wide as the widest, up to a fifth of
    // the panel; on a narrow one each starts its text.
    let subject_width = if inner.width >= WIDE_EVENTS {
        events
            .iter()
            .map(|event| subject(event.message).chars().count())
            .max()
            .unwrap_or(0)
            .min(usize::from(inner.width / 5))
    } else {
        0
    };
    let mut shown: Vec<Vec<Line>> = Vec::new();
    let mut rows = 0;
    for event in &events {
        let Repeated {
            message,
            count,
            several,
        } = event;
        let mut subject = if *several { "" } else { subject(message) }.to_owned();
        if *count > 1 {
            subject = format!("{subject} ×{count}").trim_start().to_owned();
        }
        // A problem or constraint that lasts wraps, onto the rows left for the oldest shown;
        // any other event keeps to one line.
        let left = usize::from(inner.height) - rows;
        if left == 0 {
            break;
        }
        let past = is_past(snapshot, message);
        let lasts = matches!(message.level, Level::Warning | Level::Error) && !past;
        let lines = message_lines(
            &MessageLine {
                time: age(message.age_secs + since),
                time_width: AGE_WIDTH,
                subject: (!subject.is_empty() || subject_width > 0)
                    .then_some((subject, subject_width)),
                past,
                most: if lasts { left } else { 1 },
            },
            message,
            inner.width,
        );
        rows += lines.len();
        shown.push(lines);
    }
    let older = events.len() - shown.len();
    if older > 0 {
        block = block.title(note(&format!("+{older} older in gh-runner ps")));
    }
    frame.render_widget(block, area);
    let lines: Vec<Line> = shown.into_iter().rev().flatten().collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Returns whether `message` reports a problem or constraint that is over: about a VM that is
/// gone, a failed read of a repository that reads again, or the session's one constraint, a
/// pause for the rate limit, once reads go on.
fn is_past(snapshot: &Snapshot, message: &Message) -> bool {
    match (&message.vm, &message.repository, message.level) {
        (Some(name), _, _) => !snapshot.vms.iter().any(|vm| &vm.name == name),
        (None, Some(repository), Level::Error) => !snapshot.failing.contains(repository),
        (None, None, Level::Warning) => !snapshot
            .rate_limit
            .is_some_and(|rate_limit| rate_limit.paused),
        _ => false,
    }
}

/// Returns what an event is about: the id of its VM, its repository, or nothing.
fn subject(message: &Message) -> &str {
    match (&message.vm, &message.repository) {
        (Some(vm), _) => short_id(vm),
        (None, Some(repository)) => repository,
        (None, None) => "",
    }
}

/// An event and how often it came in a row.
struct Repeated<'a> {
    /// The newest of the repeats.
    message: &'a Message,
    count: usize,
    /// Whether the repeats are about more than one subject.
    several: bool,
}

/// The narrowest events panel whose subjects get a column of their own.
const WIDE_EVENTS: u16 = 100;

/// Draws the messages of the selected VM `vm`, the newest that fit, oldest first, each at its
/// time since the first, and after them the phase it is in now.
fn draw_vm_messages(
    frame: &mut Frame,
    snapshot: &Snapshot,
    vm: &VmSnapshot,
    since: u64,
    area: Rect,
) {
    let place = vm.repository.as_deref().unwrap_or(EARLIER_RUN);
    let title = Line::from(vec![
        Span::styled(format!(" VM {} ", short_id(&vm.name)), bold()),
        Span::styled(format!("· {place} "), dim()),
    ]);
    let block = border().title(title).title(note("esc events"));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let messages: Vec<&Message> = snapshot
        .messages
        .iter()
        .filter(|message| message.vm.as_deref() == Some(vm.name.as_str()))
        .collect();
    let first_age = messages.first().map_or(0, |first| first.age_secs);
    let mut lines: Vec<Line> = messages
        .iter()
        .flat_map(|message| {
            let offset = first_age.saturating_sub(message.age_secs);
            let line = MessageLine {
                time: format!("+{}", duration(offset)),
                time_width: OFFSET_WIDTH,
                subject: None,
                past: false,
                most: MESSAGE_LINES,
            };
            message_lines(&line, message, inner.width)
        })
        .collect();
    // Now, at its time since the first message, and the phase with its time in it
    let mut now = vec![
        Span::styled(
            format!(
                "{:>OFFSET_WIDTH$}    ",
                format!("+{}", duration(first_age + since))
            ),
            dim(),
        ),
        Span::styled("now ", bold()),
    ];
    now.extend(phase_spans(vm));
    now.push(Span::styled(
        format!(" for {}", duration(vm.phase_secs + since)),
        dim(),
    ));
    lines.push(Line::from(now));
    let skip = lines.len().saturating_sub(usize::from(inner.height));
    frame.render_widget(Paragraph::new(lines.split_off(skip)), inner);
}

/// The most lines a message wraps onto.
const MESSAGE_LINES: usize = 3;

/// What a message line shows around its text.
struct MessageLine {
    /// The message's time, such as its age.
    time: String,
    /// The columns the time is right-aligned in.
    time_width: usize,
    /// What it is about, in a column of the given width, or starting the text when that is 0.
    subject: Option<(String, usize)>,
    /// Whether the problem or constraint it reports is over, which shows it dim.
    past: bool,
    /// The most lines the text wraps onto, up to [`MESSAGE_LINES`].
    most: usize,
}

/// Returns the lines of `message` in `width` columns: its time, a red `✕` before a problem
/// or a yellow `!` before a constraint, its subject, and the text.
///
/// The text wraps under itself onto up to [`MESSAGE_LINES`] lines, the last ending in `…`
/// when cut.
/// A problem's or constraint's text is colored up to its first colon, its summary, and plain
/// after it, its cause; once over, it is dim.
fn message_lines(line: &MessageLine, message: &Message, width: u16) -> Vec<Line<'static>> {
    let MessageLine {
        time,
        time_width,
        subject,
        past,
        most,
    } = line;
    // A problem is red and a constraint yellow, up to the first colon, while they last.
    let (marker, summary) = match message.level {
        Level::Error => ("✕ ", Style::new().fg(Color::Red)),
        Level::Warning => ("! ", warning()),
        Level::Detail | Level::Info => ("  ", Style::new()),
    };
    let summary = if *past { dim() } else { summary };
    let flagged = summary != Style::new();
    let marker = Span::styled(marker, summary);
    let mut first = vec![
        Span::styled(format!("{time:>time_width$}  "), dim()),
        marker,
    ];
    let mut indent = time_width + 4;
    // A subject without a column of its own starts the text and wraps with it.
    let mut inline = String::new();
    match subject {
        Some((subject, 0)) => inline = format!("{subject} "),
        Some((subject, subject_width)) => {
            first.push(Span::styled(
                format!("{:subject_width$}  ", truncate(subject, *subject_width)),
                dim(),
            ));
            indent += subject_width + 2;
        }
        None => {}
    }
    let text = format!("{inline}{}", message.text);
    // The byte ranges of the text's parts: the subject, then the summary
    let summary_end = inline.len() + message.text.find(": ").unwrap_or(message.text.len());
    let style_at = |byte: usize| {
        if byte < inline.len() {
            dim()
        } else if byte < summary_end && flagged {
            summary
        } else if *past {
            dim()
        } else {
            Style::new()
        }
    };

    let text_width = usize::from(width).saturating_sub(indent);
    let mut lines = vec![first];
    let mut offset = 0;
    for (index, part) in wrap(&text, text_width, MESSAGE_LINES.min(*most))
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            lines.push(vec![Span::raw(" ".repeat(indent))]);
        }
        let Some(line) = lines.last_mut() else {
            continue;
        };
        // The part starts after the spaces the wrap dropped.
        let rest = text.get(offset..).unwrap_or_default();
        offset += rest.len() - rest.trim_start().len();
        let mut spans: Vec<Span> = Vec::new();
        for (byte, character) in part.char_indices() {
            let style = style_at(offset + byte);
            match spans.last_mut() {
                Some(span) if span.style == style => span.content.to_mut().push(character),
                _ => spans.push(Span::styled(character.to_string(), style)),
            }
        }
        offset += part.len();
        line.extend(spans);
    }
    lines.into_iter().map(Line::from).collect()
}

/// Returns `text` in lines of at most `width` characters, broken between words where it can,
/// and at most `most` of them, the last ending in `…` when the text goes on.
fn wrap(text: &str, width: usize, most: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() && lines.len() < most {
        if lines.len() + 1 == most || rest.chars().count() <= width {
            lines.push(truncate(rest, width));
            break;
        }
        // Break at the last space that fits, or within the word when none does.
        let fitting: String = rest.chars().take(width + 1).collect();
        let end = fitting
            .rfind(' ')
            .filter(|end| *end > 0)
            .unwrap_or_else(|| {
                fitting
                    .char_indices()
                    .nth(width)
                    .map_or(fitting.len(), |(end, _)| end)
            });
        lines.push(rest.get(..end).unwrap_or(rest).trim_end().to_owned());
        rest = rest.get(end..).unwrap_or_default().trim_start();
    }
    lines
}

/// Returns `text` cut to `width` characters, ending in `…` when cut.
fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::{Shown, draw, vm_order};
    use gh_runner_core::status::{
        Budget, Phase, QueueSnapshot, RateLimitSnapshot, Snapshot, Stage, VmSnapshot,
    };
    use gh_runner_core::{Level, Message};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::{Color, Modifier};

    /// The VM name the fixtures select.
    const RUNNING: &str = "gh-runner-host-ubuntu22-4c-8g-abo19lm1qv";

    /// Returns a VM of `o/r` named `name` in `phase`.
    fn vm(name: &str, phase: Phase) -> VmSnapshot {
        VmSnapshot {
            name: name.to_owned(),
            repository: Some("o/r".to_owned()),
            label: Some("ubuntu22-4c-8g".to_owned()),
            phase,
            phase_secs: 65,
            job: (phase == Phase::Running).then(|| "build".to_owned()),
        }
    }

    fn message(level: Level, vm: Option<&str>, text: &str) -> Message {
        Message {
            text: text.to_owned(),
            level,
            vm: vm.map(str::to_owned),
            repository: None,
            age_secs: 30,
        }
    }

    /// A serving `up` whose memory keeps a job waiting, with a running and a launching VM, an
    /// event, a VM's problem, and messages the events leave out.
    fn serving() -> Snapshot {
        Snapshot {
            stage: Stage::Serving,
            host: "builder".to_owned(),
            uptime_secs: 3600,
            vms: vec![
                vm(RUNNING, Phase::Running),
                vm("gh-runner-host-ubuntu22-4c-8g-abk2m9x0aa", Phase::Launching),
            ],
            reserved_cpus: 8,
            cpu_budget: 16,
            reserved_memory_bytes: 16 << 30,
            memory_budget_bytes: 20 << 30,
            queue: vec![QueueSnapshot {
                label: "ubuntu22-4c-8g".to_owned(),
                queued: 3,
                partial: false,
                read_age_secs: Some(4),
                waiting: 1,
                oldest_wait_secs: Some(250),
                no_room: vec![Budget::Memory],
            }],
            rate_limit: Some(RateLimitSnapshot {
                limit: 5000,
                remaining: 4812,
                resets_in_secs: 2460,
                paused: false,
            }),
            failing: Vec::new(),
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
                message(Level::Info, Some(RUNNING), "job build started"),
                message(
                    Level::Error,
                    Some("gh-runner-host-ubuntu22-4c-8g-abg7h8i9j0"),
                    "launch failed: incus: Failed creating instance: not enough disk space in pool \"default\"",
                ),
            ],
        }
    }

    /// Returns the screen of `width` by `height` that shows `shown`.
    fn drawn(shown: &Shown, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, shown)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// Returns each row of `buffer` without trailing spaces.
    fn rows(buffer: &Buffer) -> Vec<String> {
        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| {
                let line: String = row.iter().map(ratatui::buffer::Cell::symbol).collect();
                line.trim_end().to_owned()
            })
            .collect()
    }

    /// Returns the row and column of the first cell where `text` starts.
    fn find(buffer: &Buffer, text: &str) -> (u16, u16) {
        let rows = rows(buffer);
        rows.iter()
            .enumerate()
            .find_map(|(row, line)| {
                let byte = line.find(text)?;
                let column = line[..byte].chars().count();
                Some((u16::try_from(row).unwrap(), u16::try_from(column).unwrap()))
            })
            .unwrap_or_else(|| panic!("{text:?} not on the screen:\n{}", rows.join("\n")))
    }

    /// Returns the foreground color of the cell where `text` starts.
    fn color(buffer: &Buffer, text: &str) -> Color {
        let (row, column) = find(buffer, text);
        buffer[(column, row)].fg
    }

    fn shown(snapshot: &Snapshot) -> Shown<'_> {
        Shown {
            snapshot: Some(snapshot),
            failure: None,
            since_answer: 0,
            selected: None,
        }
    }

    /// The VMs show problems and changes first, and keep admission order within a phase.
    #[test]
    fn vms_show_starting_and_stopping_first() {
        let vms = [
            vm("running-1", Phase::Running),
            vm("removing", Phase::Removing),
            vm("waiting", Phase::Waiting),
            vm("running-2", Phase::Running),
            vm("registering", Phase::Registering),
            vm("launching", Phase::Launching),
            vm("confirming", Phase::Confirming),
            vm("not-deleted", Phase::NotDeleted),
        ];
        let names: Vec<&str> = vm_order(&vms).iter().map(|vm| vm.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "not-deleted",
                "launching",
                "registering",
                "confirming",
                "waiting",
                "removing",
                "running-1",
                "running-2"
            ]
        );
    }

    /// Color follows meaning: a running VM is green, a launching one cyan, a waiting job, the
    /// budget that keeps it waiting and a constraint yellow, and a problem that is over dim;
    /// the events leave out details and the progress of VMs, and the header names host and
    /// uptime.
    #[test]
    fn colors_carry_meaning() {
        let mut snapshot = serving();
        // Demand reads pause, so the constraint lasts.
        if let Some(rate_limit) = &mut snapshot.rate_limit {
            rate_limit.paused = true;
        }
        snapshot.messages.push(message(
            Level::Warning,
            None,
            "the GitHub rate limit is down to its reserve: reading no jobs until it resets",
        ));
        let screen = drawn(&shown(&snapshot), 80, 24);

        assert_eq!(
            rows(&screen)[0],
            " gh-runner  ● serving                             on builder · up 1h0m   q quit"
        );
        assert_eq!(color(&screen, "● build"), Color::Green);
        assert_eq!(color(&screen, "◐ launching"), Color::Cyan);
        assert_eq!(color(&screen, "4m, no mem"), Color::Yellow);
        assert_eq!(color(&screen, "16/20 GiB"), Color::Yellow);
        assert_eq!(color(&screen, "8/16"), Color::Reset);
        assert_eq!(color(&screen, "! the GitHub rate limit"), Color::Yellow);
        assert_eq!(color(&screen, "paused"), Color::Red);
        assert_eq!(color(&screen, ": reading no jobs"), Color::Reset);
        // The launch failed for a VM that is gone, so that problem is over.
        let (row, column) = find(&screen, "✕ g7h8i9j0 launch failed");
        assert_eq!(screen[(column, row)].fg, Color::Reset);
        assert!(screen[(column, row)].modifier.contains(Modifier::DIM));
        // The launching VM comes before the running one.
        assert!(find(&screen, "◐ launching").0 < find(&screen, "● build").0);
        let text = rows(&screen).join("\n");
        assert!(text.contains("o/r serving, runs-on"), "{text}");
        assert!(!text.contains("waiting for queued jobs"), "{text}");
        assert!(!text.contains("job build started"), "{text}");
    }

    /// The selected VM's row is reversed, a VM whose latest message is a problem says so after
    /// its phase, and the selected VM's messages replace the events, each at its time since
    /// the first, and end in the phase it is in now.
    #[test]
    fn a_selected_vm_shows_its_messages() {
        let mut snapshot = serving();
        snapshot.messages.push(Message {
            age_secs: 5,
            ..message(
                Level::Error,
                Some(RUNNING),
                "failed to check for a started job",
            )
        });
        let selected = Shown {
            selected: Some(RUNNING),
            ..shown(&snapshot)
        };
        let screen = drawn(&selected, 80, 24);
        let text = rows(&screen).join("\n");

        // The row is one reversed bar, which no color breaks up.
        let (row, column) = find(&screen, "● build  ✕");
        assert!(screen[(column, row)].modifier.contains(Modifier::REVERSED));
        assert_eq!(screen[(column + 9, row)].fg, Color::Reset);
        assert!(text.contains("VM o19lm1qv · o/r"), "{text}");
        assert!(text.contains("esc events"), "{text}");
        assert!(!text.contains("serving, runs-on"), "{text}");
        assert!(text.contains("│     +0s    job build started"), "{text}");
        assert!(
            text.contains("│    +25s  ✕ failed to check for a started job"),
            "{text}"
        );
        assert!(
            text.contains("│    +30s    now ● build for 1m05s"),
            "{text}"
        );
    }

    /// Events run oldest to newest; on a narrow panel the subject starts the text, which wraps
    /// under itself onto up to three lines and ends in an ellipsis when cut; a problem that
    /// lasts is red up to its first colon.
    #[test]
    fn events_wrap_under_their_text() {
        let mut snapshot = serving();
        snapshot.failing = vec!["o/website".to_owned()];
        let long = "word ".repeat(60);
        snapshot.messages.push(Message {
            age_secs: 2,
            repository: Some("o/website".to_owned()),
            ..message(
                Level::Error,
                None,
                &format!("reading its jobs failed: {long}"),
            )
        });
        let screen = drawn(&shown(&snapshot), 80, 24);
        let rows = rows(&screen);

        let (first, _) = find(&screen, "o/website reading its jobs failed");
        let first = usize::from(first);
        assert!(rows[first].starts_with("│    2s  ✕ o/website reading its jobs failed: word"));
        assert!(
            rows[first + 1].starts_with("│          word word"),
            "{rows:#?}"
        );
        assert!(rows[first + 2].ends_with("w… │"), "{rows:#?}");
        // The launch failure before it is over, so it keeps to one line.
        assert!(rows[first - 1].contains("launch failed"), "{rows:#?}");
        assert!(rows[first - 1].ends_with("… │"), "{rows:#?}");
        assert_eq!(color(&screen, "reading its jobs"), Color::Red);
        assert_eq!(color(&screen, ": word"), Color::Reset);
        assert_eq!(color(&screen, "o/website reading"), Color::Reset);
        assert_eq!(color(&screen, "serving, runs-on"), Color::Reset);
    }

    /// Text wraps between words, within a word longer than a line, and stops at the most
    /// lines with an ellipsis.
    #[test]
    fn text_wraps_between_words() {
        assert_eq!(super::wrap("one two three", 7, 3), ["one two", "three"]);
        assert_eq!(super::wrap("abcdefghij", 4, 3), ["abcd", "efgh", "ij"]);
        assert_eq!(
            super::wrap("one two three four", 7, 2),
            ["one two", "three …"]
        );
        assert_eq!(super::wrap("short", 7, 1), ["short"]);
    }

    /// On an 80x14 screen with more VMs and labels than fit, the VMs and the newest event
    /// stay visible, and the borders count what is left out.
    #[test]
    fn keeps_a_vm_and_an_event_on_an_80x14_screen() {
        let mut snapshot = serving();
        snapshot.vms = (0..8)
            .map(|number| vm(&format!("gh-runner-vm-{number}"), Phase::Running))
            .collect();
        snapshot.queue = (0..6)
            .map(|number| QueueSnapshot {
                label: format!("label-{number}"),
                ..snapshot.queue[0].clone()
            })
            .collect();

        let screen = drawn(&shown(&snapshot), 80, 14);
        let text = rows(&screen).join("\n");

        assert_eq!(text.matches("● build").count(), 2, "{text}");
        assert!(text.contains("+6 more running"), "{text}");
        assert!(text.contains("+4 more labels"), "{text}");
        assert!(text.contains("+1 older"), "{text}");
        assert!(text.contains("launch failed"), "{text}");
    }

    /// Without an answer, the latest status turns gray under a red badge, with every age
    /// counted on from the latest answer; before any answer, the screen waits for `up`.
    #[test]
    fn a_missing_answer_grays_the_status() {
        let snapshot = serving();
        let stale = Shown {
            failure: Some("no answer"),
            since_answer: 12,
            ..shown(&snapshot)
        };
        let screen = drawn(&stale, 80, 24);
        let header = &rows(&screen)[0];
        assert!(
            header.starts_with(" gh-runner   no answer   last status 12s ago"),
            "{header}"
        );
        assert!(header.ends_with("builder   q quit"), "{header}");
        assert_eq!(color(&screen, "no answer"), Color::Red);
        assert_eq!(color(&screen, "● build"), Color::Reset);
        assert_eq!(color(&screen, "launch failed"), Color::Reset);
        assert!(rows(&screen).join("\n").contains("read 16s ago"));

        let waiting = Shown {
            snapshot: None,
            failure: None,
            since_answer: 0,
            selected: None,
        };
        let screen = drawn(&waiting, 80, 24);
        assert_eq!(
            rows(&screen)[0],
            " gh-runner  ○ not running                                                q quit"
        );
        assert_eq!(
            rows(&screen)[12].trim(),
            "waiting for gh-runner up to start"
        );
    }
}
