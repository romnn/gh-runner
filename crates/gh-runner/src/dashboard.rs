//! The dashboard of `gh-runner ps --watch`: the stage, the reservations, the rate limit, the
//! queue, the VMs and the latest messages of a [`Snapshot`], fitted to the screen.

use gh_runner_core::status::{Phase, Snapshot, Stage, VM_COLUMNS, VmSnapshot};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

/// The width of the headings of the summary lines.
const HEADING_WIDTH: usize = 10;

/// The rows every part of the dashboard keeps, which fill a screen of 14 rows with four rows
/// to spare: the title, the reservations and the rate limit, one label's queue, the VMs'
/// heading, column names and first VM, the overflow note, and the messages' heading and latest
/// message.
const KEPT_ROWS: u16 = 1 + 2 + 1 + 3 + 1 + 2;

/// The widths of the phase and age columns, which are never cut: `registering` and `23h59m`.
const PHASE_WIDTH: u16 = 11;
const AGE_WIDTH: u16 = 6;

/// The space between two columns of the VM table.
const COLUMN_SPACING: u16 = 2;

/// How many rows of the screen each part of the dashboard gets.
struct Rows {
    /// The labels shown.
    labels: u16,
    /// The VMs shown.
    vms: u16,
    /// The messages' rows, its heading included.
    messages: u16,
}

impl Rows {
    /// Shares a screen of `height` rows out: every part keeps its rows, and those to spare go
    /// to the VMs first, then to the labels, then to the messages.
    fn share(height: u16, vms: usize, labels: usize) -> Self {
        let mut spare = height.saturating_sub(KEPT_ROWS);
        let mut take = |wanted: usize| {
            let rows = u16::try_from(wanted).unwrap_or(u16::MAX).min(spare);
            spare -= rows;
            rows
        };
        let vms = 1 + take(vms.saturating_sub(1));
        let labels = 1 + take(labels.saturating_sub(1));
        Self {
            labels,
            vms,
            messages: 2 + spare,
        }
    }
}

/// Draws `snapshot`, the latest answer of `gh-runner up`, `None` before the first, and
/// `notice`, why the latest read got no answer, if it did not.
pub(crate) fn draw(frame: &mut Frame, snapshot: Option<&Snapshot>, notice: Option<&str>) {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let dim = Style::new().add_modifier(Modifier::DIM);
    let (vm_count, label_count) = snapshot.map_or((0, 0), |snapshot| {
        (snapshot.vms.len(), snapshot.queue.len())
    });
    let rows = Rows::share(frame.area().height, vm_count, label_count);
    let [title, summary, queue, vms, overflow, log] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(rows.labels),
        // The rule with the heading, the column names, and the VMs
        Constraint::Length(2 + rows.vms),
        Constraint::Length(1),
        Constraint::Length(rows.messages),
    ])
    .areas(frame.area());

    frame.render_widget(
        title_line(snapshot.map(|snapshot| snapshot.stage), notice),
        title,
    );
    let Some(status) = snapshot else {
        return;
    };

    // Summary and queue, which formats only the labels shown
    let heading = |text: &str| Span::styled(format!("{text:HEADING_WIDTH$}"), bold);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![heading("reserved"), Span::raw(status.reserved_text())]),
            Line::from(vec![heading("GitHub"), Span::raw(status.rate_limit_text())]),
        ]),
        summary,
    );
    let queue_lines: Vec<Line> = if status.queue.is_empty() {
        vec![Line::from(vec![
            heading("queued"),
            Span::raw("not read yet"),
        ])]
    } else {
        status
            .queue
            .iter()
            .take(usize::from(rows.labels))
            .enumerate()
            .map(|(index, label)| {
                let text = if index == 0 { "queued" } else { "" };
                Line::from(vec![heading(text), Span::raw(label.text())])
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(queue_lines), queue);

    // VMs
    let shown_vms = status.vms.len().min(usize::from(rows.vms));
    let block = Block::new()
        .borders(Borders::TOP)
        .border_style(dim)
        .title(Span::styled(format!(" VMs ({}) ", status.vms.len()), bold));
    let cut = if status.vms.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled("no VMs", dim)).block(block),
            vms,
        );
        false
    } else {
        draw_vms(
            frame,
            status.vms.get(..shown_vms).unwrap_or_default(),
            block,
            vms,
        )
    };

    let hidden_labels = status.queue.len().saturating_sub(usize::from(rows.labels));
    if let Some(note) = left_out(status.vms.len() - shown_vms, hidden_labels, cut) {
        frame.render_widget(Span::styled(note, dim), overflow);
    }

    // Messages
    let block = Block::new()
        .borders(Borders::TOP)
        .border_style(dim)
        .title(Span::styled(" messages ", bold));
    // The newest lines that fit, oldest first; a message of several lines takes a row each.
    let lines: Vec<Line> = status
        .messages
        .iter()
        .flat_map(|message| {
            let style = if message.error {
                Style::new().fg(Color::Red)
            } else {
                Style::new()
            };
            message
                .text
                .lines()
                .map(move |line| Line::styled(line, style))
        })
        .collect();
    let shown = usize::from(block.inner(log).height);
    let newest = lines.len().saturating_sub(shown);
    frame.render_widget(
        Paragraph::new(lines.get(newest..).unwrap_or_default().to_vec()).block(block),
        log,
    );
}

/// Returns the title: `notice` when there is one, else `stage`, and the keys that quit.
fn title_line(stage: Option<Stage>, notice: Option<&str>) -> Line<'static> {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let headline = match (notice, stage) {
        (Some(notice), _) => Span::styled(notice.to_owned(), bold.fg(Color::Red)),
        (None, Some(stage)) => {
            let color = match stage {
                Stage::Serving => Color::Green,
                Stage::Starting | Stage::CleaningUpLeftovers => Color::Cyan,
                Stage::Stopping | Stage::CleaningUpRegistrations { .. } => Color::Magenta,
            };
            Span::styled(stage.to_string(), bold.fg(color))
        }
        (None, None) => Span::raw(""),
    };
    Line::from(vec![
        Span::styled("gh-runner up", bold),
        Span::raw("  "),
        headline,
        Span::raw("  "),
        Span::styled("q quits", Style::new().add_modifier(Modifier::DIM)),
    ])
}

/// Describes what the screen leaves out, which `gh-runner ps` shows, if anything: `vms` VMs and
/// `labels` labels, and table cells cut short when `cut`.
fn left_out(vms: usize, labels: usize, cut: bool) -> Option<String> {
    let mut parts = Vec::new();
    match vms {
        0 => {}
        1 => parts.push("1 more VM".to_owned()),
        more => parts.push(format!("{more} more VMs")),
    }
    match labels {
        0 => {}
        1 => parts.push("1 more label".to_owned()),
        more => parts.push(format!("{more} more labels")),
    }
    if cut {
        parts.push("cells cut short".to_owned());
    }
    (!parts.is_empty()).then(|| format!("{}; `gh-runner ps` shows all", parts.join(", ")))
}

/// Draws the table of `vms` into `area`, inside `block`, and returns whether it cut a cell
/// short.
///
/// The phase and age columns keep their width; the name, repository and label columns share
/// the rest, each up to the widest of its cells.
fn draw_vms(frame: &mut Frame, vms: &[VmSnapshot], block: Block, area: Rect) -> bool {
    let rows: Vec<[String; 5]> = vms.iter().map(VmSnapshot::cells).collect();
    let widest = |column: usize| {
        let cells = rows.iter().filter_map(|row| row.get(column));
        let header = VM_COLUMNS
            .get(column)
            .map(|header| Span::raw(*header).width());
        cells
            .map(|cell| Span::raw(cell.as_str()).width())
            .chain(header)
            .max()
            .map_or(0, |width| u16::try_from(width).unwrap_or(u16::MAX))
    };
    let fixed = PHASE_WIDTH + AGE_WIDTH + 2 * COLUMN_SPACING;
    let shared = Rect {
        width: area.width.saturating_sub(fixed),
        ..area
    };
    let [name, repository, label] = Layout::horizontal([
        Constraint::Max(widest(0)),
        Constraint::Max(widest(1)),
        Constraint::Max(widest(2)),
    ])
    .spacing(COLUMN_SPACING)
    .areas(shared);
    let widths = [
        name.width,
        repository.width,
        label.width,
        PHASE_WIDTH,
        AGE_WIDTH,
    ];
    let cut = rows.iter().any(|row| {
        row.iter()
            .zip(widths)
            .any(|(cell, width)| Span::raw(cell.as_str()).width() > usize::from(width))
    });

    let table_rows = vms.iter().zip(rows).map(|(vm, cells)| {
        let phase = match vm.phase {
            Phase::Running => Style::new().fg(Color::Green),
            Phase::Removing => Style::new().add_modifier(Modifier::DIM),
            Phase::NotDeleted => Style::new().fg(Color::Red),
            Phase::Launching | Phase::Confirming | Phase::Registering | Phase::Waiting => {
                Style::new()
            }
        };
        Row::new(cells.into_iter().enumerate().map(|(column, cell)| {
            // The phase is the fourth column.
            let style = if column == 3 { phase } else { Style::new() };
            Cell::new(cell).style(style)
        }))
    });
    let header = Row::new(VM_COLUMNS).style(Style::new().add_modifier(Modifier::BOLD));
    frame.render_widget(
        Table::new(table_rows, widths.map(Constraint::Length))
            .header(header)
            .column_spacing(COLUMN_SPACING)
            .block(block),
        area,
    );
    cut
}

#[cfg(test)]
mod tests {
    use super::draw;
    use gh_runner_core::Message;
    use gh_runner_core::status::{
        Phase, QueueSnapshot, RateLimitSnapshot, Snapshot, Stage, VmSnapshot,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// Returns the text of each row of `terminal`'s screen, without trailing spaces.
    fn screen(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| {
                let line: String = row.iter().map(ratatui::buffer::Cell::symbol).collect();
                line.trim_end().to_owned()
            })
            .collect()
    }

    /// Draws `snapshot` and `notice` on a screen of `width` by `height`.
    fn drawn(
        snapshot: Option<&Snapshot>,
        notice: Option<&str>,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw(frame, snapshot, notice))
            .unwrap();
        screen(&terminal)
    }

    /// A serving `up` with one running VM and a message of each kind.
    fn serving() -> Snapshot {
        Snapshot {
            stage: Stage::Serving,
            vms: vec![VmSnapshot {
                name: "gh-runner-host-ubuntu22-16c-16g-a1b2c3".to_owned(),
                repository: Some("o/r".to_owned()),
                label: Some("ubuntu22-16c-16g".to_owned()),
                phase: Phase::Running,
                age_secs: Some(125),
            }],
            reserved_cpus: 16,
            cpu_budget: 48,
            reserved_memory_bytes: 16 << 30,
            memory_budget_bytes: 64 << 30,
            queue: vec![QueueSnapshot {
                label: "ubuntu22-16c-16g".to_owned(),
                queued: 1,
                partial: false,
                read_age_secs: Some(4),
            }],
            rate_limit: Some(RateLimitSnapshot {
                remaining: 4211,
                resets_in_secs: 23 * 60 + 5,
                paused: false,
            }),
            messages: vec![
                Message {
                    text: "gh-runner-host-ubuntu22-16c-16g-a1b2c3: job started".to_owned(),
                    error: false,
                },
                Message {
                    text: "reading the jobs of o/other failed".to_owned(),
                    error: true,
                },
            ],
        }
    }

    /// The dashboard and `gh-runner ps` show the same snapshot: the stage, the summaries, the
    /// VMs and the messages.
    #[test]
    fn draws_what_ps_prints() {
        let snapshot = serving();
        assert_eq!(
            drawn(Some(&snapshot), None, 96, 14),
            [
                "gh-runner up  serving  q quits",
                "reserved  16 of 48 CPUs, 16GiB of 64GiB memory",
                "GitHub    4211 requests left, resets in 23m",
                "queued    ubuntu22-16c-16g 1 (read 4s ago)",
                " VMs (1) ───────────────────────────────────────────────────────────────────────────────────────",
                "NAME                                    REPOSITORY  LABEL             PHASE        AGE",
                "gh-runner-host-ubuntu22-16c-16g-a1b2c3  o/r         ubuntu22-16c-16g  running      2m",
                "",
                " messages ──────────────────────────────────────────────────────────────────────────────────────",
                "gh-runner-host-ubuntu22-16c-16g-a1b2c3: job started",
                "reading the jobs of o/other failed",
                "",
                "",
                "",
            ]
        );
        assert_eq!(
            crate::ps::render(&snapshot),
            "gh-runner up: serving\n\
             reserved: 16 of 48 CPUs, 16GiB of 64GiB memory\n\
             queued: ubuntu22-16c-16g 1 (read 4s ago)\n\
             GitHub: 4211 requests left, resets in 23m\n\
             \n\
             NAME                                    REPOSITORY  LABEL             PHASE    AGE\n\
             gh-runner-host-ubuntu22-16c-16g-a1b2c3  o/r         ubuntu22-16c-16g  running  2m\n\
             \n\
             latest messages:\n\
             gh-runner-host-ubuntu22-16c-16g-a1b2c3: job started\n\
             reading the jobs of o/other failed\n"
        );
    }

    /// Without an answer, the title says why, over the latest snapshot or alone before the
    /// first.
    #[test]
    fn a_missing_answer_replaces_the_stage() {
        let notice = "no answer, last status 5s ago";
        let screen = drawn(Some(&serving()), Some(notice), 96, 14);
        assert_eq!(
            screen[0],
            "gh-runner up  no answer, last status 5s ago  q quits"
        );
        assert_eq!(screen[1], "reserved  16 of 48 CPUs, 16GiB of 64GiB memory");

        let screen = drawn(None, Some("no answer"), 96, 14);
        assert_eq!(screen[0], "gh-runner up  no answer  q quits");
        assert!(screen[1..].iter().all(String::is_empty), "{screen:#?}");
    }

    /// On an 80x14 screen with more labels and VMs than fit, the VM heading and a VM row with
    /// its phase and age stay visible, and the overflow note counts what is left out.
    #[test]
    fn keeps_the_vms_visible_on_an_80x14_screen() {
        let label = "ubuntu22-a-long-name-16c-16g";
        let snapshot = Snapshot {
            stage: Stage::Serving,
            vms: (0..8)
                .map(|number| VmSnapshot {
                    name: format!("gh-runner-a-long-host-name-{label}-{number}"),
                    repository: Some("an-organization/a-repository-with-a-long-name".to_owned()),
                    label: Some(label.to_owned()),
                    phase: Phase::Running,
                    age_secs: Some(190 * 60),
                })
                .collect(),
            queue: (0..6)
                .map(|number| QueueSnapshot {
                    label: format!("{label}-{number}"),
                    queued: 2,
                    partial: false,
                    read_age_secs: Some(12),
                })
                .collect(),
            ..Snapshot::default()
        };

        let screen = drawn(Some(&snapshot), None, 80, 14);

        assert!(
            screen.iter().any(|row| row.starts_with(" VMs (8) ")),
            "{screen:#?}"
        );
        // The four spare rows go to VMs, so five of eight show, each with phase and age.
        let vm_rows: Vec<&String> = screen
            .iter()
            .filter(|row| row.ends_with("running      3h10m"))
            .collect();
        assert_eq!(vm_rows.len(), 5, "{screen:#?}");
        assert!(
            screen
                .iter()
                .any(|row| row
                    == "3 more VMs, 5 more labels, cells cut short; `gh-runner ps` shows all"),
            "{screen:#?}"
        );
    }

    /// With more messages than its rows, the pane shows the newest that fit, oldest first, and
    /// a message of several lines takes a row for each.
    #[test]
    fn shows_the_newest_messages_that_fit() {
        let mut snapshot = serving();
        snapshot.messages = (0..29)
            .map(|number| Message {
                text: format!("message {number}"),
                error: false,
            })
            .collect();
        snapshot.messages.push(Message {
            text: "message 29\nmessage 30".to_owned(),
            error: true,
        });

        let screen = drawn(Some(&snapshot), None, 120, 22);

        let messages: Vec<&String> = screen
            .iter()
            .skip_while(|row| !row.starts_with(" messages "))
            .skip(1)
            .collect();
        let expected: Vec<String> = (31 - messages.len()..31)
            .map(|number| format!("message {number}"))
            .collect();
        assert!(messages.len() > 1, "{screen:#?}");
        assert_eq!(messages, expected.iter().collect::<Vec<_>>(), "{screen:#?}");
    }
}
