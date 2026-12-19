//! The dashboard of `gh-runner ps --watch`: a header with the stage, the budgets and the
//! queue, the VMs, the events of the session or the timeline of the selected VM, and a footer
//! with the keys, fitted to the screen.
//!
//! Color carries meaning only, from the terminal's own palette, so it reads in light and dark
//! themes: green works, cyan starts, magenta winds down, red is a failure, and dim is
//! secondary.
//! A glyph backs up each color, from the few that every common monospace font has, so that
//! none comes from a fallback font with other metrics: `›` starts, `•` works, `·` winds down
//! and `×` failed.
//! The accent, which no phase uses, fills the gauges and names the selected VM, and a gauge
//! turns yellow and then red as its budget runs low.
//! The selected VM's row reverses the terminal's own text and background colors, which every
//! theme keeps readable.

use gh_runner_core::status::{Phase, QueueSnapshot, Snapshot, Stage, VmSnapshot, age};
use gh_runner_core::{Level, Message};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Padding, Paragraph, Row, Table};

/// The rows every part keeps, which fit a screen of 14 rows: the header, the budgets and two
/// labels, a VM under its column names, one message, each panel within its border, and the
/// footer.
const KEPT_ROWS: u16 = 1 + (2 + 3) + (2 + 1 + 1) + (2 + 1) + 1;

/// The VM rows and message rows shown before other parts get spare rows, so the layout does
/// not jump when the first VMs appear.
const VMS_FIRST: u16 = 3;
const MESSAGES_FIRST: u16 = 6;

/// The widths of the VM table's fixed columns: an 8-character id, an age such as `23h59m`,
/// and at least `› registering` for the phase.
const ID_WIDTH: u16 = 8;
const TIME_WIDTH: u16 = 6;
const PHASE_WIDTH: u16 = 13;

/// The width of a message's age, such as `1h52m`.
const AGE_WIDTH: usize = 5;

/// The color of the gauges and the selected VM's name: bright blue, which stands out against
/// the background in common light and dark palettes, where plain blue is too dark on a black
/// background.
const ACCENT: Color = Color::LightBlue;

/// The percentages used at which a gauge turns yellow and red.
const WARN_PERCENT: u128 = 75;
const CRITICAL_PERCENT: u128 = 90;

/// The space between two table columns.
const COLUMN_SPACING: u16 = 2;

/// The narrowest and the widest budgets panel, whose gauges say no more when longer.
const MIN_BUDGETS_WIDTH: u16 = 24;
const MAX_BUDGETS_WIDTH: u16 = 40;

/// The repository cell of a VM an earlier run left behind.
const EARLIER_RUN: &str = "(earlier run)";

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
    /// The name of the selected VM, whose timeline replaces the events.
    pub(crate) selected: Option<&'a str>,
}

/// Returns the last 8 characters of a VM's name, which keep VMs apart as the name ends in a
/// random suffix.
fn short_id(name: &str) -> &str {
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
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    draw_header(frame, shown, header);
    let selected = shown.snapshot.and_then(|snapshot| {
        let name = shown.selected?;
        snapshot.vms.iter().find(|vm| vm.name == name)
    });
    draw_footer(frame, shown.snapshot, selected.is_some(), footer);

    let Some(snapshot) = shown.snapshot else {
        if shown.failure.is_none() {
            draw_not_running(frame, body);
        }
        return;
    };
    let rows = Rows::share(area.height, snapshot.vms.len(), snapshot.queue.len());
    let [top, vms, messages] = Layout::vertical([
        // The gauges, or the table header and the labels, within the border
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
    draw_vms(frame, snapshot, selected, since, vms);
    match selected {
        Some(vm) => draw_timeline(frame, snapshot, vm, since, messages),
        None => draw_events(frame, snapshot, since, messages),
    }

    // A stale answer turns gray, so no color suggests a live state; the selection loses its
    // bar too, as dimmed text on it would be hard to read.
    if shown.failure.is_some() {
        frame.buffer_mut().set_style(
            body,
            Style::new()
                .fg(Color::Reset)
                .bg(Color::Reset)
                .remove_modifier(Modifier::BOLD | Modifier::REVERSED)
                .add_modifier(Modifier::DIM),
        );
    }
}

/// Draws the header: the name, the stage or why the latest read failed, and on the right the
/// host and the uptime, where they fit.
fn draw_header(frame: &mut Frame, shown: &Shown, area: Rect) {
    let mut left = vec![Span::styled(" gh-runner", bold()), Span::raw("  ")];
    let mut right = String::new();
    match (shown.snapshot, shown.failure) {
        (snapshot, Some(reason)) => {
            left.push(Span::styled(
                format!(" {reason} "),
                bold().fg(Color::Red).add_modifier(Modifier::REVERSED),
            ));
            if let Some(snapshot) = snapshot {
                left.push(Span::styled(
                    format!("  last status {} ago", age(shown.since_answer)),
                    dim(),
                ));
                right = format!("on {} ", snapshot.host);
            }
        }
        (None, None) => left.push(Span::styled(
            "· not running",
            bold().add_modifier(Modifier::DIM),
        )),
        (Some(snapshot), None) => {
            left.extend(stage_spans(snapshot.stage));
            right = format!(
                "on {} · up {} ",
                snapshot.host,
                age(snapshot.uptime_secs + shown.since_answer)
            );
        }
    }
    let left = Line::from(left);
    let right = Line::styled(right, dim());
    let right_width = if left.width() + right.width() + 3 <= usize::from(area.width) {
        u16::try_from(right.width()).unwrap_or(0)
    } else {
        0
    };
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
        Stage::Starting => vec![Span::styled("› starting", starting)],
        Stage::CleaningUpLeftovers => vec![
            Span::styled("› cleaning up", starting),
            Span::styled("  removing what an earlier run left", dim()),
        ],
        Stage::Serving => vec![Span::styled("• serving", bold().fg(Color::Green))],
        Stage::Stopping => vec![Span::styled("· stopping", stopping)],
        Stage::CleaningUpRegistrations { left } => vec![
            Span::styled("· stopping", stopping),
            Span::styled(format!("  {left} runner registrations left"), dim()),
        ],
    }
}

/// Draws the footer: the keys that work now.
fn draw_footer(frame: &mut Frame, snapshot: Option<&Snapshot>, selected: bool, area: Rect) {
    let mut keys = Vec::new();
    if snapshot.is_some_and(|snapshot| !snapshot.vms.is_empty()) {
        keys.push(("↑↓", "select a VM"));
    }
    if selected {
        keys.push(("esc", "events"));
    }
    keys.push(("q", "quit"));
    let mut spans = vec![Span::raw(" ")];
    for (key, action) in keys {
        spans.push(Span::styled(key, bold()));
        spans.push(Span::styled(format!(" {action}   "), dim()));
    }
    frame.render_widget(Line::from(spans), area);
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
fn panel(title: impl Into<Line<'static>>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .padding(Padding::horizontal(1))
        .title(title)
}

/// Returns `title` as the bold title of a panel.
fn title(title: &str) -> Line<'static> {
    Line::styled(format!(" {title} "), bold())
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

/// Draws the CPU and memory gauges, filled as far as the reservations hold the budgets, and
/// the rate-limit gauge, filled as far as requests are used and showing those left, all red
/// while demand reads pause, which the border then says until the reset.
fn draw_budgets(frame: &mut Frame, snapshot: &Snapshot, area: Rect) {
    let mut gauges = vec![
        Gauge {
            name: "cpu",
            filled: snapshot.reserved_cpus,
            full: snapshot.cpu_budget,
            value: format!("{}/{}", snapshot.reserved_cpus, snapshot.cpu_budget),
            style: Style::new(),
        },
        Gauge {
            name: "mem",
            filled: snapshot.reserved_memory_bytes,
            full: snapshot.memory_budget_bytes,
            value: format!(
                "{}/{} GiB",
                gib(snapshot.reserved_memory_bytes),
                gib(snapshot.memory_budget_bytes)
            ),
            style: Style::new(),
        },
    ];
    let mut block = panel(title("Budgets"));
    match snapshot.rate_limit {
        Some(rate_limit) => {
            let resets = age(rate_limit.resets_in_secs);
            block = block.title_bottom(if rate_limit.paused {
                // The pause drops the dim of the border under it, as it is a problem.
                let problem = bold().fg(Color::Red).remove_modifier(Modifier::DIM);
                Line::styled(format!(" api paused for {resets} "), problem).right_aligned()
            } else {
                note(&format!("api resets in {resets}"))
            });
            gauges.push(Gauge {
                name: "api",
                filled: rate_limit
                    .limit
                    .map_or(0, |limit| limit.saturating_sub(rate_limit.remaining)),
                full: rate_limit.limit.unwrap_or(0),
                value: format!("{} left", rate_limit.remaining),
                style: if rate_limit.paused {
                    bold().fg(Color::Red)
                } else {
                    Style::new()
                },
            });
        }
        None => gauges.push(Gauge {
            name: "api",
            filled: 0,
            full: 0,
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
    /// How much of `full` the bar fills; nothing when `full` is 0, as when unknown.
    filled: u64,
    full: u64,
    /// The text after the bar, such as `8/16`.
    value: String,
    /// The style of the value and the filled part, over the colors of a budget running low.
    style: Style,
}

impl Gauge {
    /// Returns the gauge as a line `width` columns wide, its value right-aligned in
    /// `value_width` columns.
    fn line(&self, width: usize, value_width: usize) -> Line<'static> {
        let bar = width.saturating_sub(self.name.len() + 2 + value_width);
        let filled = if self.full == 0 {
            0
        } else {
            let filled =
                u128::from(self.filled.min(self.full)) * bar as u128 / u128::from(self.full);
            usize::try_from(filled).unwrap_or(bar)
        };
        let color = fill_color(self.filled, self.full);
        let fill = Style::new().fg(color).patch(self.style);
        // The value of a budget running low takes its color in bold, which stands out even
        // where a light theme's yellow is dark.
        let value = if color == ACCENT {
            self.style
        } else {
            bold().fg(color).patch(self.style)
        };
        Line::from(vec![
            Span::styled(format!("{} ", self.name), dim()),
            Span::styled("━".repeat(filled), fill),
            Span::styled("─".repeat(bar - filled), dim()),
            Span::raw(" "),
            Span::styled(format!("{:>value_width$}", self.value), value),
        ])
    }
}

/// Returns the color of a gauge filled `filled` of `full`: yellow from [`WARN_PERCENT`] used,
/// red from [`CRITICAL_PERCENT`], and the accent below them or when `full` is 0.
fn fill_color(filled: u64, full: u64) -> Color {
    let used = u128::from(filled) * 100;
    let full = u128::from(full);
    if full == 0 || used < WARN_PERCENT * full {
        ACCENT
    } else if used < CRITICAL_PERCENT * full {
        Color::Yellow
    } else {
        Color::Red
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

/// Draws the queue: per label the queued jobs, the running VMs, and how old the count is.
fn draw_queue(frame: &mut Frame, snapshot: &Snapshot, since: u64, area: Rect) {
    let mut block = panel(title("Queue"));
    // The skipped runners take the top border right of the title, less its two corners, the
    // note's padding and a space.
    let room = usize::from(area.width).saturating_sub(" Queue ".len() + 5);
    if let Some(text) = skipped_note(snapshot, room) {
        block = block.title(note(&text));
    }
    if snapshot.queue.is_empty() {
        let text = Paragraph::new(Span::styled("not read yet", dim())).block(block);
        frame.render_widget(text, area);
        return;
    }
    let shown = usize::from(area.height.saturating_sub(3));
    let hidden = snapshot.queue.len().saturating_sub(shown);
    if hidden > 0 {
        block = block.title_bottom(note(&format!("+{hidden} more labels")));
    }

    // The numbers come first; the label takes what they leave.
    let header = ["LABEL", "QUEUED", "RUNNING", "READ"];
    let read_width = snapshot
        .queue
        .iter()
        .take(shown)
        .map(|queue| read_text(queue, since).chars().count())
        .chain([header[3].len()])
        .max()
        .map_or(0, |width| u16::try_from(width).unwrap_or(u16::MAX));
    let numbers = [6, 7, read_width];
    let widest_label = snapshot
        .queue
        .iter()
        .map(|queue| queue.label.chars().count())
        .chain([header[0].len()])
        .max()
        .map_or(0, |width| u16::try_from(width).unwrap_or(u16::MAX));
    let label_width = block
        .inner(area)
        .width
        .saturating_sub(numbers.iter().sum::<u16>() + 3 * COLUMN_SPACING)
        .min(widest_label);
    let rows: Vec<[Cell; 4]> = snapshot
        .queue
        .iter()
        .take(shown)
        .map(|queue| queue_row(snapshot, queue, usize::from(label_width), since))
        .collect();
    let [queued, running, read] = numbers.map(Constraint::Length);
    let widths = [Constraint::Length(label_width), queued, running, read];
    let header = Row::new([
        Cell::from(header[0]),
        right(header[1]),
        right(header[2]),
        Cell::from(header[3]),
    ])
    .style(dim());
    let table = Table::new(rows.into_iter().map(Row::new), widths)
        .header(header)
        .column_spacing(COLUMN_SPACING)
        .block(block);
    frame.render_widget(table, area);
}

/// Returns `skipped:` with as many labels of the runners `up` skipped as fit in `room` columns,
/// and how many more there are, which `gh-runner ps` lists, or `None` when none was skipped.
fn skipped_note(snapshot: &Snapshot, room: usize) -> Option<String> {
    let total = snapshot.skipped.len();
    if total == 0 {
        return None;
    }
    let mut text = "skipped:".to_owned();
    for (shown, skipped) in snapshot.skipped.iter().enumerate() {
        let more = total - shown - 1;
        let tail = if more == 0 {
            0
        } else {
            format!(" +{more} more").len()
        };
        let separator = if shown == 0 { " " } else { ", " };
        if text.len() + separator.len() + skipped.label.len() + tail > room {
            return Some(format!("{text} +{} more", total - shown));
        }
        text.push_str(separator);
        text.push_str(&skipped.label);
    }
    Some(text)
}

/// Returns how old the count of `queue` is, such as `4s`, and whether a repository is missing
/// from it.
fn read_text(queue: &QueueSnapshot, since: u64) -> String {
    let partial = if queue.partial { " partial" } else { "" };
    match queue.read_age_secs {
        Some(seconds) => format!("{}{partial}", age(seconds + since)),
        None if queue.partial => "not yet".to_owned(),
        None => "nothing to read".to_owned(),
    }
}

/// Returns `text` as a right-aligned cell.
fn right<'a>(text: impl Into<Span<'a>>) -> Cell<'a> {
    Cell::from(Line::from(text.into()).alignment(Alignment::Right))
}

/// Returns the cells of the queue's row for `queue`, its label cut to `label_width`, dim while
/// the label has no job and no running VM.
fn queue_row<'a>(
    snapshot: &Snapshot,
    queue: &'a QueueSnapshot,
    label_width: usize,
    since: u64,
) -> [Cell<'a>; 4] {
    let running = snapshot
        .vms
        .iter()
        .filter(|vm| vm.label.as_deref() == Some(&queue.label) && vm.phase == Phase::Running)
        .count();
    let idle = queue.queued == 0 && running == 0;
    let style = |style: Style| if idle { dim() } else { style };
    [
        Cell::from(Span::styled(
            truncate(&queue.label, label_width),
            style(Style::new()),
        )),
        right(Span::styled(queue.queued.to_string(), style(bold()))),
        // Green says that VMs work, which none does at 0.
        right(Span::styled(
            running.to_string(),
            if running == 0 {
                dim()
            } else {
                Style::new().fg(Color::Green)
            },
        )),
        Cell::from(Span::styled(read_text(queue, since), dim())),
    ]
}

/// Draws the VMs in admission order, `selected` highlighted, each with its repository,
/// label, id, the time in its phase, and its phase or, while it runs, its job.
fn draw_vms(
    frame: &mut Frame,
    snapshot: &Snapshot,
    selected: Option<&VmSnapshot>,
    since: u64,
    area: Rect,
) {
    let mut block = panel(title("VMs"));
    if snapshot.vms.is_empty() {
        let text = Paragraph::new(Span::styled("no VMs", dim())).block(block);
        frame.render_widget(text, area);
        return;
    }

    // The window of rows keeps the selected VM in view.
    let shown = usize::from(area.height.saturating_sub(3));
    let position = selected
        .and_then(|vm| {
            snapshot
                .vms
                .iter()
                .position(|candidate| candidate.name == vm.name)
        })
        .unwrap_or(0);
    let offset = (position + 1).saturating_sub(shown);
    let below = snapshot.vms.len().saturating_sub(offset + shown);
    if offset > 0 {
        block = block.title(note(&format!("↑ {offset} more")));
    }
    if below > 0 {
        block = block.title_bottom(note(&format!("↓ {below} more")));
    }

    let inner = block.inner(area);
    let [repository_width, label_width] = shared_widths(snapshot, inner.width);
    let rows = snapshot.vms.iter().skip(offset).take(shown).map(|vm| {
        let row = vm_row(vm, [repository_width, label_width], since);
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
    .block(block);
    frame.render_widget(table, area);

    // The selected row is one bar of the terminal's own colors reversed, which no color inside
    // breaks up; a fixed text color on a palette color is unreadable in some themes.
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
                .bg(Color::Reset)
                .add_modifier(Modifier::REVERSED)
                .remove_modifier(Modifier::BOLD | Modifier::DIM),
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

/// Returns the row of `vm`, its repository and label cut to their `widths`.
fn vm_row(vm: &VmSnapshot, widths: [u16; 2], since: u64) -> Row<'_> {
    let [repository_width, label_width] = widths;
    let (repository, label) = match (&vm.repository, &vm.label) {
        (Some(repository), Some(label)) => (
            Span::raw(truncate(repository, usize::from(repository_width))),
            Span::raw(truncate(label, usize::from(label_width))),
        ),
        _ => (Span::styled(EARLIER_RUN, dim()), Span::styled("—", dim())),
    };
    let glyph = phase_glyph(vm.phase);
    let phase = match (vm.phase, &vm.job) {
        (Phase::Running, Some(job)) => Span::styled(job.as_str(), bold()),
        (Phase::Running | Phase::Removing, _) => Span::raw(vm.phase.to_string()),
        (phase, _) => Span::styled(phase.to_string(), glyph.style),
    };
    Row::new([
        Cell::from(repository),
        Cell::from(label),
        Cell::from(Span::styled(short_id(&vm.name), dim())),
        right(age(vm.phase_secs() + since)),
        Cell::from(Line::from(vec![glyph, Span::raw(" "), phase])),
    ])
}

/// Returns the glyph and color of `phase`.
fn phase_glyph(phase: Phase) -> Span<'static> {
    match phase {
        Phase::Launching | Phase::Confirming | Phase::Registering | Phase::Waiting => {
            Span::styled("›", Style::new().fg(Color::Cyan))
        }
        Phase::Running => Span::styled("•", Style::new().fg(Color::Green)),
        Phase::Removing => Span::raw("·"),
        Phase::NotDeleted => Span::styled("×", Style::new().fg(Color::Red)),
    }
}

/// Draws the session's events, the newest that fit, oldest first: every message but details
/// and the progress of VMs, which the VM table shows.
fn draw_events(frame: &mut Frame, snapshot: &Snapshot, since: u64, area: Rect) {
    let block = panel(title("Events"));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width);
    let mut lines: Vec<Line> = snapshot
        .messages
        .iter()
        .rev()
        .filter(|message| match message.level {
            Level::Detail => false,
            Level::Info => message.vm.is_none(),
            Level::Error => true,
        })
        .take(usize::from(inner.height))
        .map(|message| {
            let subject = message.vm.as_deref().map(short_id).unwrap_or_default();
            message_line(message.age_secs + since, message, subject, width)
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::styled("no events yet", dim()));
    }
    lines.reverse();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Returns the row of `message`, `seconds` old: its age, its `subject` when not empty, and
/// its text, cut to `width` columns, a problem in red after a red `×`.
fn message_line(seconds: u64, message: &Message, subject: &str, width: usize) -> Line<'static> {
    let (marker, style) = match message.level {
        Level::Error => ("× ", Style::new().fg(Color::Red)),
        Level::Detail => ("  ", dim()),
        Level::Info => ("  ", Style::new()),
    };
    let subject = if subject.is_empty() {
        String::new()
    } else {
        format!("{subject} ")
    };
    let room = width.saturating_sub(AGE_WIDTH + 4 + subject.chars().count());
    Line::from(vec![
        Span::styled(format!("{:>AGE_WIDTH$}  ", age(seconds)), dim()),
        Span::styled(marker, style),
        Span::styled(subject, dim()),
        Span::styled(truncate(&message.text, room), style),
    ])
}

/// A row of a VM's timeline, `seconds` old.
struct Entry {
    seconds: u64,
    line: Line<'static>,
}

/// Draws the timeline of the selected VM `vm`, the newest rows that fit, oldest first: when
/// it entered each phase, how its job ended, and its problems among the latest messages.
fn draw_timeline(frame: &mut Frame, snapshot: &Snapshot, vm: &VmSnapshot, since: u64, area: Rect) {
    let place = vm.repository.as_deref().unwrap_or(EARLIER_RUN);
    // The VM's name drops the dim of the border under it, so its accent matches the selection.
    let name = bold().fg(ACCENT).remove_modifier(Modifier::DIM);
    let block = panel(Line::from(vec![
        Span::styled(format!(" VM {} ", short_id(&vm.name)), name),
        Span::styled(format!("· {place} "), dim()),
    ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width);

    // The phases, with the job's end before the deletion that follows it, then the problems,
    // so a problem in the same second follows the phase it happened in
    let mut entries = Vec::new();
    let mut job_end = vm.job_end.as_ref().map(|end| {
        let seconds = end.age_secs + since;
        let line = message_line(seconds, end, "", width);
        Entry { seconds, line }
    });
    for change in &vm.phases {
        if matches!(change.phase, Phase::Removing | Phase::NotDeleted) {
            entries.extend(job_end.take());
        }
        let seconds = change.age_secs + since;
        let line = Line::from(vec![
            Span::styled(format!("{:>AGE_WIDTH$}  ", age(seconds)), dim()),
            phase_glyph(change.phase),
            Span::raw(" "),
            Span::raw(phase_entered(change.phase, vm.job.as_deref())),
        ]);
        entries.push(Entry { seconds, line });
    }
    entries.extend(job_end);
    let problems = snapshot
        .messages
        .iter()
        .filter(|message| {
            message.level == Level::Error && message.vm.as_deref() == Some(vm.name.as_str())
        })
        .map(|message| {
            let seconds = message.age_secs + since;
            let line = message_line(seconds, message, "", width);
            Entry { seconds, line }
        });
    entries.extend(problems);
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.seconds));
    let skip = entries.len().saturating_sub(usize::from(inner.height));
    let lines: Vec<Line> = entries
        .into_iter()
        .skip(skip)
        .map(|entry| entry.line)
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Describes a VM's entering `phase`, while it runs `job`, if known.
fn phase_entered(phase: Phase, job: Option<&str>) -> String {
    match phase {
        Phase::Launching => "admitted, launching".to_owned(),
        Phase::Confirming => "launched, confirming its job is still queued".to_owned(),
        Phase::Registering => "registering its runner".to_owned(),
        Phase::Waiting => "registered, waiting for its job".to_owned(),
        Phase::Running => match job {
            Some(job) => format!("job {job} started"),
            None => "job started".to_owned(),
        },
        Phase::Removing => "being removed".to_owned(),
        Phase::NotDeleted => "not deleted, left to the cleanup when up stops".to_owned(),
    }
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
    use super::{ACCENT, Shown, draw, fill_color};
    use gh_runner_core::config::ProviderKind;
    use gh_runner_core::selection::Skipped;
    use gh_runner_core::status::{
        Phase, PhaseChangeSnapshot, QueueSnapshot, RateLimitSnapshot, Snapshot, Stage, VmSnapshot,
    };
    use gh_runner_core::{Level, Message};
    use indoc::formatdoc;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::{Color, Modifier};

    /// The VM the fixtures select, which runs `build`.
    const RUNNING: &str = "gh-runner-host-ubuntu22-4c-8g-abo19lm1qv";

    /// Returns a VM of `o/app` named `name` that went through `phases`, each a minute after
    /// the one before, and is in the last of them now, 65 seconds in.
    fn vm(name: &str, phases: &[Phase]) -> VmSnapshot {
        let phase = *phases.last().unwrap();
        VmSnapshot {
            name: name.to_owned(),
            repository: Some("o/app".to_owned()),
            label: Some("ubuntu22-4c-8g".to_owned()),
            phase,
            phases: phases
                .iter()
                .zip((0..u64::try_from(phases.len()).unwrap()).rev())
                .map(|(&phase, minutes)| PhaseChangeSnapshot {
                    phase,
                    age_secs: 65 + minutes * 60,
                })
                .collect(),
            job: (phase == Phase::Running).then(|| "build".to_owned()),
            job_end: None,
        }
    }

    fn message(level: Level, vm: Option<&str>, age_secs: u64, text: &str) -> Message {
        Message {
            text: text.to_owned(),
            level,
            vm: vm.map(str::to_owned),
            age_secs,
        }
    }

    /// A serving `up` with two labels, a running, a launching and a waiting VM, and messages:
    /// a detail, an event, the progress of a VM and the problem of another.
    fn serving() -> Snapshot {
        Snapshot {
            stage: Stage::Serving,
            host: "builder".to_owned(),
            uptime_secs: 3600,
            vms: vec![
                vm(RUNNING, &[Phase::Launching, Phase::Waiting, Phase::Running]),
                vm(
                    "gh-runner-host-ubuntu22-4c-8g-abk2m9x0aa",
                    &[Phase::Launching],
                ),
                vm(
                    "gh-runner-host-ubuntu22-4c-8g-abp7c3e1bb",
                    &[Phase::Launching, Phase::Waiting],
                ),
            ],
            reserved_cpus: 12,
            cpu_budget: 16,
            reserved_memory_bytes: 24 << 30,
            memory_budget_bytes: 32 << 30,
            queue: vec![
                QueueSnapshot {
                    label: "ubuntu22-4c-8g".to_owned(),
                    queued: 3,
                    partial: false,
                    read_age_secs: Some(4),
                },
                QueueSnapshot {
                    label: "windows-8c-16g".to_owned(),
                    queued: 0,
                    partial: true,
                    read_age_secs: None,
                },
            ],
            rate_limit: Some(RateLimitSnapshot {
                limit: Some(5000),
                remaining: 4812,
                resets_in_secs: 2460,
                paused: false,
            }),
            skipped: Vec::new(),
            messages: vec![
                message(
                    Level::Detail,
                    None,
                    600,
                    "waiting for queued jobs; press Ctrl-C to stop",
                ),
                message(
                    Level::Info,
                    None,
                    590,
                    "serving o/app, runs-on: ubuntu22-4c-8g",
                ),
                message(Level::Info, Some(RUNNING), 185, "job build started"),
                message(
                    Level::Error,
                    Some(RUNNING),
                    120,
                    "failed to check for a started job: ssh did not finish within 30 seconds",
                ),
            ],
        }
    }

    fn shown(snapshot: &Snapshot) -> Shown<'_> {
        Shown {
            snapshot: Some(snapshot),
            failure: None,
            since_answer: 0,
            selected: None,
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
            .unwrap_or_else(|| panic!("{text:?} not on the screen: {rows:#?}"))
    }

    /// Returns the foreground color of the cell where `text` starts.
    fn color(buffer: &Buffer, text: &str) -> Color {
        let (row, column) = find(buffer, text);
        buffer[(column, row)].fg
    }

    /// A label's running count is green while VMs of it work and dim while none does.
    #[test]
    fn only_running_vms_are_green() {
        let mut snapshot = serving();
        snapshot.queue[1].queued = 2;
        let screen = drawn(&shown(&snapshot), 80, 24);

        // The count is right-aligned under the 7-column header.
        let (_, column) = find(&screen, "RUNNING");
        let count = |label: &str| {
            let (row, _) = find(&screen, label);
            let cell = &screen[(column + 6, row)];
            (cell.symbol().to_owned(), cell.fg, cell.modifier)
        };
        let (symbol, fg, _) = count("ubuntu22-4c-8g");
        assert_eq!((symbol.as_str(), fg), ("1", Color::Green));
        let (symbol, fg, modifier) = count("windows-8c-16g");
        assert_eq!((symbol.as_str(), fg), ("0", Color::Reset));
        assert!(modifier.contains(Modifier::DIM));
    }

    /// The header names the stage, host and uptime and the footer the keys; color follows
    /// meaning; the VMs keep their order; and the events leave out details and the progress
    /// of VMs, but not their problems.
    #[test]
    fn shows_the_status_at_80_columns() {
        let snapshot = serving();
        let screen = drawn(&shown(&snapshot), 80, 24);
        let rows = rows(&screen);
        let text = rows.join("\n");

        assert_eq!(
            rows[0],
            " gh-runner  • serving                                      on builder · up 1h0m"
        );
        assert_eq!(rows[23], " ↑↓ select a VM   q quit");
        assert_eq!(color(&screen, "• build"), Color::Green);
        assert_eq!(color(&screen, "› launching"), Color::Cyan);
        assert_eq!(color(&screen, "failed to check"), Color::Red);
        assert!(find(&screen, "• build").0 < find(&screen, "› launching").0);
        assert!(find(&screen, "› launching").0 < find(&screen, "› waiting").0);
        assert!(text.contains("4812 left"), "{text}");
        assert!(text.contains("serving o/app, runs-on"), "{text}");
        assert!(!text.contains("waiting for queued jobs"), "{text}");
        assert!(!text.contains("job build started"), "{text}");
    }

    /// The selected VM's row is one bar of the terminal's colors reversed, not bold, and its
    /// timeline, titled in the accent, replaces the events: when it entered each phase, and its
    /// problem.
    #[test]
    fn a_selected_vm_shows_its_timeline() {
        let snapshot = serving();
        let selected = Shown {
            selected: Some(RUNNING),
            ..shown(&snapshot)
        };
        let screen = drawn(&selected, 80, 24);
        let text = rows(&screen).join("\n");

        let (row, column) = find(&screen, "• build");
        let cell = &screen[(column, row)];
        assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        assert!(cell.modifier.contains(Modifier::REVERSED));
        assert!(!cell.modifier.intersects(Modifier::BOLD | Modifier::DIM));
        assert!(text.contains("VM o19lm1qv · o/app"), "{text}");
        let (row, column) = find(&screen, "VM o19lm1qv");
        let title = &screen[(column, row)];
        assert_eq!(title.fg, Color::LightBlue);
        assert!(!title.modifier.contains(Modifier::DIM));
        assert!(!text.contains("serving o/app"), "{text}");
        for line in [
            "│    3m  › admitted, launching",
            "│    2m  › registered, waiting for its job",
            "│    2m  × failed to check for a started job",
            "│    1m  • job build started",
        ] {
            assert!(
                text.contains(line),
                "{}",
                formatdoc! {"
                    {line:?} in
                    {text}"}
            );
        }
        assert!(text.contains("esc events"), "{text}");
    }

    /// A gauge fills in the accent, turns yellow at 75% used and red at 90%, its value in
    /// bold with it, and turns red while demand reads pause, even with an unknown limit.
    #[test]
    fn a_gauge_turns_yellow_then_red_as_its_budget_runs_low() {
        // The thresholds, and an unknown limit
        assert_eq!(fill_color(74, 100), ACCENT);
        assert_eq!(fill_color(75, 100), Color::Yellow);
        assert_eq!(fill_color(89, 100), Color::Yellow);
        assert_eq!(fill_color(90, 100), Color::Red);
        assert_eq!(fill_color(0, 0), ACCENT);

        // A quarter of the CPUs, 29 of 32 GiB, and 4000 of 5000 requests used
        let mut snapshot = serving();
        snapshot.reserved_cpus = 4;
        snapshot.reserved_memory_bytes = 29 << 30;
        snapshot.rate_limit.as_mut().unwrap().remaining = 1000;
        let fill = |screen: &Buffer, name: &str| {
            let (row, column) = find(screen, &format!("{name} ━"));
            screen[(column + 4, row)].fg
        };
        // The color of a value and whether it is bold
        let value = |screen: &Buffer, text: &str| {
            let (row, column) = find(screen, text);
            let cell = &screen[(column, row)];
            (cell.fg, cell.modifier.contains(Modifier::BOLD))
        };
        let screen = drawn(&shown(&snapshot), 80, 24);
        assert_eq!(fill(&screen, "cpu"), ACCENT);
        assert_eq!(fill(&screen, "mem"), Color::Red);
        assert_eq!(fill(&screen, "api"), Color::Yellow);
        assert_eq!(value(&screen, "4/16"), (Color::Reset, false));
        assert_eq!(value(&screen, "29/32 GiB"), (Color::Red, true));
        assert_eq!(value(&screen, "1000 left"), (Color::Yellow, true));

        // A pause, as at 500 requests left or fewer, shows the value and the border in red,
        // even with an unknown limit, where no fill gives the color.
        let rate_limit = snapshot.rate_limit.as_mut().unwrap();
        rate_limit.limit = None;
        rate_limit.remaining = 400;
        rate_limit.paused = true;
        let screen = drawn(&shown(&snapshot), 80, 24);
        assert_eq!(value(&screen, "400 left"), (Color::Red, true));
        assert_eq!(color(&screen, "api paused for 41m"), Color::Red);
    }

    /// A job that only the probe after its end saw shows how it ended, before the VM's
    /// deletion, and no start.
    #[test]
    fn a_selected_vm_shows_how_its_job_ended() {
        let mut snapshot = serving();
        let name = "gh-runner-host-ubuntu22-4c-8g-abp7c3e1bb";
        snapshot.vms[2] = VmSnapshot {
            job_end: Some(message(
                Level::Info,
                None,
                65,
                "job finished, and the runner exited with exit status: 1; its output is in /l",
            )),
            ..vm(name, &[Phase::Launching, Phase::Waiting, Phase::Removing])
        };
        let selected = Shown {
            selected: Some(name),
            ..shown(&snapshot)
        };
        let screen = drawn(&selected, 80, 24);
        let text = rows(&screen).join("\n");

        let ended = find(&screen, "job finished, and the runner exited").0;
        assert!(ended < find(&screen, "· being removed").0, "{text}");
        assert!(!text.contains("job started"), "{text}");
    }

    /// With more VMs than fit, the window of rows keeps the selected VM in view and the border
    /// counts the VMs hidden above it.
    #[test]
    fn the_selected_vm_stays_in_view() {
        let mut snapshot = serving();
        snapshot.vms = (0..12)
            .map(|number| vm(&format!("gh-runner-vm-{number:08}"), &[Phase::Running]))
            .collect();
        let last = "gh-runner-vm-00000011";
        let selected = Shown {
            selected: Some(last),
            ..shown(&snapshot)
        };
        let screen = drawn(&selected, 80, 24);
        let text = rows(&screen).join("\n");

        assert!(text.contains("00000011"), "{text}");
        assert!(!text.contains("00000000"), "{text}");
        assert!(text.contains("↑ 6 more"), "{text}");
        assert_eq!(text.matches("more").count(), 1, "{text}");
    }

    /// The queue fits a 40-character label beside its numbers and a partial count at 80
    /// columns, cutting the label short.
    #[test]
    fn the_queue_fits_its_numbers_at_80_columns() {
        let mut snapshot = serving();
        snapshot.queue[0].label = "a-runner-kind-with-a-long-name-16c-32g".to_owned();
        snapshot.queue[0].partial = true;
        let screen = drawn(&shown(&snapshot), 80, 24);
        let text = rows(&screen).join("\n");

        assert!(text.contains("LABEL"), "{text}");
        assert!(text.contains("QUEUED  RUNNING  READ"), "{text}");
        assert!(
            text.contains("a-runner-kind-wi…       3        0  4s partial"),
            "{text}"
        );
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
        assert!(
            rows(&screen)[0].starts_with(" gh-runner   no answer   last status 12s ago"),
            "{}",
            rows(&screen)[0]
        );
        assert_eq!(color(&screen, "no answer"), Color::Red);
        assert_eq!(color(&screen, "• build"), Color::Reset);
        assert!(rows(&screen).join("\n").contains("16s"));

        // A selected VM's bar loses its background with its text color.
        let stale_selected = Shown {
            selected: Some(RUNNING),
            ..stale
        };
        let screen = drawn(&stale_selected, 80, 24);
        let (row, column) = find(&screen, "• build");
        let cell = &screen[(column, row)];
        assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        assert!(!cell.modifier.contains(Modifier::REVERSED));

        let waiting = Shown {
            snapshot: None,
            failure: None,
            since_answer: 0,
            selected: None,
        };
        let screen = drawn(&waiting, 80, 24);
        assert_eq!(rows(&screen)[0], " gh-runner  · not running");
        assert_eq!(
            rows(&screen)[11].trim(),
            "waiting for gh-runner up to start"
        );
        assert_eq!(rows(&screen)[23], " q quit");
    }

    /// The queue's title names the runners `up` skipped that fit and counts the rest, and
    /// `gh-runner ps` lists them all with the reason.
    #[test]
    fn skipped_runners_show_beside_the_queue() {
        let mut snapshot = serving();
        snapshot.skipped = ["macos-xcode-4c-8g", "macos-base-4c-8g", "macos-beta-4c-8g"]
            .map(|label| Skipped {
                label: label.to_owned(),
                provider: ProviderKind::Tart,
            })
            .to_vec();
        let screen = rows(&drawn(&shown(&snapshot), 80, 24)).join("\n");
        assert!(
            screen.contains(" skipped: macos-xcode-4c-8g +2 more "),
            "{screen}"
        );
        let wide = rows(&drawn(&shown(&snapshot), 160, 24)).join("\n");
        assert!(
            wide.contains(" skipped: macos-xcode-4c-8g, macos-base-4c-8g, macos-beta-4c-8g "),
            "{wide}"
        );
        assert!(
            crate::ps::render(&snapshot)
                .lines()
                .any(|line| line.starts_with("skipped: macos-xcode-4c-8g (tart ")),
        );
    }
}
