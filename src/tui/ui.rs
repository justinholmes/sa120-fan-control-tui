use super::app::{App, DaemonMode, DeviceReading};
use super::poller::device_name;
use crate::curve::{Decision, Failsafe, Reason};
use crate::ses::{Element, ElementKind, Status, StatusCode};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Tabs, Wrap};
use std::mem::MaybeUninit;

use Constraint::{Length, Min, Percentage};

pub(super) fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }
    let device = app.devices.get(app.selected);
    let reading = device.and_then(|device| device.reading.as_ref());
    let status = reading.map(|reading| &reading.status);
    let drives = drive_line(app);
    let messages = message_lines(app);
    let help = Line::from(format!(
        "q/Esc quit  1–7 set  m/n max/min  r refresh  d drives  c clear  +/- {} min  ←/→/Tab ESM",
        app.override_minutes,
    ));
    let compact = area.height < 14;
    let drive_height = if app.show_drives {
        wrapped_height(
            std::slice::from_ref(&drives),
            area.width,
            if compact { 1 } else { 3 },
        )
    } else {
        0
    };
    let message_height = wrapped_height(
        &messages,
        area.width,
        if compact { 1 } else { area.height / 5 },
    );
    let help_height = wrapped_height(
        std::slice::from_ref(&help),
        area.width,
        if compact { 1 } else { 2 },
    );
    let [header, body, slots, drive_area, message_area, help_area] = Layout::vertical([
        Length(3),
        Min(0),
        Length(1),
        Length(drive_height),
        Length(message_height),
        Length(help_height),
    ])
    .areas(area);

    render_header(frame, header, app, status);
    if let Some(reading) = reading {
        let [left, right] = Layout::horizontal([Percentage(50), Percentage(50)]).areas(body);
        let psu_height =
            (reading.status.psus().count() + 2).min(usize::from(right.height / 2)) as u16;
        let [temp_area, psu_area] = Layout::vertical([Min(0), Length(psu_height)]).areas(right);
        render_fans(frame, left, reading, app.max_rpm);
        render_temps(frame, temp_area, reading);
        render_psus(frame, psu_area, &reading.status);
    }
    frame.render_widget(Paragraph::new(slot_line(status)), slots);
    frame.render_widget(Paragraph::new(drives).wrap(Wrap { trim: true }), drive_area);
    frame.render_widget(
        Paragraph::new(messages).wrap(Wrap { trim: true }),
        message_area,
    );
    frame.render_widget(
        Paragraph::new(help.dim()).wrap(Wrap { trim: true }),
        help_area,
    );
}

fn wrapped_height(lines: &[Line<'_>], width: u16, limit: u16) -> u16 {
    lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(usize::from(width)))
        .sum::<usize>()
        .clamp(1, usize::from(limit)) as u16
}

fn render_header(frame: &mut Frame, area: Rect, app: &App, status: Option<&Status>) {
    let [tabs, flags, daemon] = Layout::vertical([Length(1), Length(1), Length(1)]).areas(area);
    let titles = app.devices.iter().map(|device| {
        if device.error.is_some() {
            Line::from(format!("{} !", device.name)).red()
        } else {
            Line::from(device.name.as_str())
        }
    });
    frame.render_widget(
        Tabs::new(titles)
            .select(app.selected)
            .highlight_style(Style::new().reversed().bold()),
        tabs,
    );

    let mut badges = Line::from("Enclosure ");
    if let Some(status) = status {
        let flags = status.flags;
        for (set, name, color) in [
            (flags.unrecov, "UNRECOV", Color::Red),
            (flags.crit, "CRIT", Color::Red),
            (flags.non_crit, "NONCRIT", Color::Yellow),
            (flags.invop, "INVOP", Color::Yellow),
            (flags.info, "INFO", Color::Cyan),
        ] {
            if set {
                badges.push_span(format!(" {name} ").fg(Color::Black).bg(color).bold());
                badges.push_span(" ");
            }
        }
        if badges.spans.len() == 1 {
            badges.push_span("OK".green());
        }
    } else {
        badges.push_span("—".dim());
    }
    frame.render_widget(Paragraph::new(badges), flags);
    frame.render_widget(Paragraph::new(daemon_line(&app.daemon)), daemon);
}

fn daemon_line(mode: &DaemonMode) -> Line<'static> {
    let Decision { code, reason } = match mode {
        DaemonMode::Checking => return Line::from("daemon: checking…"),
        DaemonMode::Off => return Line::from("daemon: off"),
        DaemonMode::Waiting => return Line::from("daemon: waiting for state").yellow(),
        DaemonMode::Active(decision) => *decision,
    };
    let (reason, color) = match reason {
        Reason::Override { until } => {
            return Line::from(format!(
                "daemon: override code {code} until {}",
                local_time(until)
            ))
            .cyan();
        }
        Reason::Curve => ("curve".into(), Color::Reset),
        Reason::HoldingDown { remaining } => {
            (format!("cooldown, {remaining} ticks"), Color::Yellow)
        }
        Reason::Failsafe(cause) => {
            let cause = match cause {
                Failsafe::ReadFailures => "read failures",
                Failsafe::FanFailure => "fan failure",
                Failsafe::EnclosureCritical => "enclosure critical",
                Failsafe::CriticalTemperature => "critical temperature",
            };
            (format!("failsafe: {cause}"), Color::Red)
        }
    };
    Line::from(format!("daemon: auto code {code} ({reason})")).fg(color)
}

fn local_time(unix: u64) -> String {
    let Ok(unix) = libc::time_t::try_from(unix) else {
        return "--:--".into();
    };
    let mut local = MaybeUninit::uninit();
    // SAFETY: localtime_r writes to our own result buffer on success.
    if unsafe { libc::localtime_r(&unix, local.as_mut_ptr()) }.is_null() {
        return "--:--".into();
    }
    // SAFETY: the non-null return above confirms that the buffer was initialized.
    let local = unsafe { local.assume_init() };
    format!("{:02}:{:02}", local.tm_hour, local.tm_min)
}

fn render_fans(frame: &mut Frame, area: Rect, reading: &DeviceReading, max_rpm: u32) {
    let compact = area.width < 30;
    let bar_width = if compact { 0 } else { (area.width / 6).min(10) };
    let rows = reading
        .thermal
        .fans
        .iter()
        .zip(
            reading
                .status
                .fans()
                .filter_map(|element| match element.kind {
                    ElementKind::Cooling { requested_on, .. } => Some(requested_on),
                    _ => None,
                }),
        )
        .map(|(fan, requested_on)| {
            let filled =
                (u64::from(fan.rpm) * u64::from(bar_width)).div_ceil(u64::from(max_rpm)) as usize;
            let bar = Line::from(vec![
                "█".repeat(filled).cyan(),
                "░"
                    .repeat(usize::from(bar_width).saturating_sub(filled))
                    .dim(),
            ]);
            Row::new([
                Cell::from(fan.label.as_str()),
                Cell::from(bar),
                Cell::from(fan.rpm.to_string()),
                Cell::from(fan.actual_code.to_string()),
                Cell::from(match (requested_on, compact) {
                    (true, false) => "ON",
                    (false, false) => "—",
                    (true, true) => "+",
                    (false, true) => "-",
                }),
                Cell::from(if fan.fail {
                    "FAIL".red().bold()
                } else if fan.off {
                    "OFF".yellow()
                } else {
                    "".into()
                }),
            ])
        });
    let (head, widths, spacing) = if compact {
        (
            ["Fan", "", "RPM", "C", "R", "Fault"],
            [
                Min(2),
                Length(0),
                Length(6),
                Length(2),
                Length(2),
                Length(5),
            ],
            0,
        )
    } else {
        (
            ["Fan", "", "RPM", "Code", "RQST", "Fault"],
            [
                Min(3),
                Length(bar_width),
                Length(6),
                Length(4),
                Length(4),
                Length(5),
            ],
            1,
        )
    };
    let table = Table::new(rows, widths)
        .column_spacing(spacing)
        .header(Row::new(head).dim())
        .block(panel("Fans"));
    frame.render_widget(table, area);
}

fn render_temps(frame: &mut Frame, area: Rect, reading: &DeviceReading) {
    let compact = area.width < 35;
    let rows = reading.thermal.temps.iter().map(|temp| {
        let flags = active_flags([
            (temp.fail, "FAIL", Color::Red),
            (
                temp.ot_failure,
                if compact { "OT!" } else { "OT FAIL" },
                Color::Red,
            ),
            (
                temp.ot_warning,
                if compact { "OT?" } else { "OT WARN" },
                Color::Yellow,
            ),
        ]);
        Row::new([
            Cell::from(temp.label.as_str()),
            Cell::from(temperature(temp.temp_c)),
            Cell::from(flags),
        ])
    });
    let max = reading.status.max_temp_c();
    let title = Line::from(vec!["Temps · max ".bold(), temperature(max)]);
    let table = Table::new(
        rows,
        [Min(3), Length(6), Length(if compact { 7 } else { 17 })],
    )
    .header(Row::new(["Sensor", "Temp", "Flags"]).dim())
    .block(panel(title));
    frame.render_widget(table, area);
}

fn render_psus(frame: &mut Frame, area: Rect, status: &Status) {
    let compact = area.width < 30;
    let rows = status.psus().filter_map(|psu| {
        let ElementKind::PowerSupply {
            fail,
            ac_fail,
            dc_fail,
            ..
        } = psu.kind
        else {
            return None;
        };
        let flags = active_flags([
            (fail, "FAIL", Color::Red),
            (ac_fail, if compact { "AC!" } else { "AC FAIL" }, Color::Red),
            (dc_fail, "DC!", Color::Red),
        ]);
        Some(Row::new([
            Cell::from(label(psu)),
            Cell::from(psu_status(psu.status_code)),
            Cell::from(flags),
        ]))
    });
    let table = Table::new(
        rows,
        [
            Min(3),
            Length(if compact { 5 } else { 8 }),
            Length(if compact { 7 } else { 16 }),
        ],
    )
    .header(Row::new(["Supply", "Status", "Flags"]).dim())
    .block(panel("PSUs"));
    frame.render_widget(table, area);
}

fn panel<'a>(title: impl Into<Line<'a>>) -> Block<'a> {
    Block::new()
        .borders(Borders::TOP)
        .border_style(Style::new().dark_gray())
        .title(title.into().bold())
}

fn label(element: &Element) -> &str {
    element
        .label
        .as_deref()
        .unwrap_or_else(|| element.elem_type.name())
}

fn psu_status(code: StatusCode) -> Span<'static> {
    match code {
        StatusCode::Ok => "OK".green(),
        StatusCode::Critical => "CRIT".red(),
        StatusCode::Unrecoverable => "UNRECOV".red(),
        StatusCode::NonCritical => "NONCRIT".yellow(),
        StatusCode::NotInstalled => "Absent".dim(),
        StatusCode::NotAvailable => "No data".dim(),
        StatusCode::NoAccessAllowed => "No access".dim(),
        StatusCode::Unsupported => "Unsupp.".dim(),
        StatusCode::Unknown | StatusCode::Other(_) => "Unknown".dim(),
    }
}

fn active_flags<const N: usize>(flags: [(bool, &'static str, Color); N]) -> Line<'static> {
    let mut line = Line::default();
    for (set, label, color) in flags {
        if set {
            if !line.spans.is_empty() {
                line.push_span(" ");
            }
            line.push_span(label.fg(color).bold());
        }
    }
    line
}

fn temperature(temp: Option<i16>) -> Span<'static> {
    match temp {
        Some(temp) => format!("{temp}°C").fg(match temp {
            ..40 => Color::Green,
            40..50 => Color::Yellow,
            _ => Color::Red,
        }),
        None => "—".dim(),
    }
}

fn slot_line(status: Option<&Status>) -> Line<'static> {
    let Some(status) = status else {
        return Line::from("Slots —").dim();
    };
    let faults = status
        .slots()
        .filter(|slot| {
            matches!(
                slot.kind,
                ElementKind::Slot {
                    fault_sensed: true,
                    ..
                }
            ) || matches!(
                slot.status_code,
                StatusCode::Critical | StatusCode::NonCritical | StatusCode::Unrecoverable
            )
        })
        .count();
    Line::from(vec![
        format!(
            "Slots {}/{} occupied · ",
            status.occupied_count(),
            status.slots().count()
        )
        .into(),
        format!("{faults} fault").fg(if faults == 0 {
            Color::Reset
        } else {
            Color::Red
        }),
    ])
}

fn drive_line(app: &App) -> Line<'static> {
    let mut line = Line::from("Drives  ".bold());
    match &app.drives {
        Some(report) if report.drives.is_empty() => {
            line.push_span("No temperatures available".dim())
        }
        Some(report) => {
            for drive in &report.drives {
                line.push_span(format!("{} ", device_name(&drive.dev)));
                line.push_span(temperature(Some(drive.temp_c)));
                line.push_span("  ");
            }
        }
        None => line.push_span("Waiting for SMART…".dim()),
    }
    line
}

fn message_lines(app: &App) -> Vec<Line<'_>> {
    let mut lines: Vec<_> = app
        .messages
        .iter()
        .map(|message| {
            Line::from(message.text.as_str()).fg(if message.error {
                Color::Red
            } else {
                Color::Reset
            })
        })
        .collect();
    lines.extend(app.devices.iter().filter_map(|device| {
        device
            .error
            .as_ref()
            .map(|error| Line::from(format!("{}: {error}", device.name)).red())
    }));
    if let Some(error) = &app.daemon_error {
        lines.push(Line::from(error.as_str()).red());
    }
    if app.show_drives
        && let Some(report) = &app.drives
    {
        lines.extend(
            report
                .warnings
                .iter()
                .map(|warning| Line::from(warning.as_str()).yellow()),
        );
    }
    if lines.is_empty() && app.devices.iter().any(|device| device.reading.is_none()) {
        lines.push(Line::from("Waiting for enclosure status…").dim());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ses::{
        read_all,
        test_util::{FakeTransport, OK, config_page, names_page, status_page},
    };
    use crate::smart::{DriveReport, DriveTemperature};
    use crate::tui::app::Update;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample() -> App {
        let config = config_page(&[(
            0,
            &[
                (3, 2, "Cooling"),
                (4, 3, "Temperature"),
                (2, 1, "Power"),
                (0x17, 2, "Slots"),
            ],
        )]);
        let status = status_page(
            0x04,
            &[
                OK,
                [1, 0, 200, 0x23],
                [2, 0, 150, 0x62],
                OK,
                [1, 0, 59, 0],
                [1, 0, 60, 0x04],
                [2, 0, 70, 0x08],
                OK,
                [3, 0, 0, 0x42],
                OK,
                [1, 0, 0, 0x40],
                [5, 0, 0, 0],
            ],
        );
        let names = names_page(&[
            "",
            "Rear Fan",
            "Front Fan",
            "",
            "Inlet",
            "Outlet",
            "Board",
            "",
            "PSU 1",
            "",
            "",
            "",
        ]);
        let status = read_all(&mut FakeTransport::new([
            (1, config),
            (2, status),
            (7, names),
        ]))
        .unwrap();
        let mut app = App::new(["sg2".into(), "sg3".into()], true);
        app.update(Update::Device(0, Ok(status)));
        app.update(Update::Daemon(DaemonMode::Off, None));
        app.update(Update::Drives(DriveReport {
            drives: vec![DriveTemperature {
                dev: "/dev/sda".into(),
                model: None,
                serial: None,
                temp_c: 35,
            }],
            warnings: Vec::new(),
        }));
        app
    }

    #[test]
    fn renders_fake_enclosure_at_standard_and_small_sizes() {
        let app = sample();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = buffer
            .content
            .chunks(80)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let screen = rows.join("\n");
        for text in [
            "sg2",
            "sg3",
            "daemon: off",
            "NONCRIT",
            "Rear Fan",
            "Front Fan",
            "2000",
            "1500",
            "█",
            "░",
            "RQST",
            "ON",
            "FAIL",
            "Inlet",
            "39°C",
            "40°C",
            "50°C",
            "OT WARN",
            "OT FAIL",
            "PSU 1",
            "AC FAIL",
            "1/2 occupied",
            "sda 35°C",
            "q/Esc quit",
        ] {
            assert!(screen.contains(text), "missing {text:?} in\n{screen}");
        }
        for (text, color) in [
            ("39°C", Color::Green),
            ("40°C", Color::Yellow),
            ("50°C", Color::Red),
            ("FAIL", Color::Red),
        ] {
            let (y, row) = rows
                .iter()
                .enumerate()
                .find(|(_, row)| row.contains(text))
                .unwrap();
            let x = row.split_once(text).unwrap().0.chars().count();
            assert_eq!(buffer.content[y * 80 + x].fg, color, "{text}");
        }

        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| render(frame, &app)).unwrap();
    }

    #[test]
    fn renders_daemon_decisions() {
        let line =
            |code, reason| daemon_line(&DaemonMode::Active(Decision { code, reason })).to_string();
        assert_eq!(line(3, Reason::Curve), "daemon: auto code 3 (curve)");
        assert_eq!(
            line(7, Reason::Failsafe(Failsafe::FanFailure)),
            "daemon: auto code 7 (failsafe: fan failure)"
        );
        let override_line = line(5, Reason::Override { until: 3600 });
        let time = override_line
            .strip_prefix("daemon: override code 5 until ")
            .unwrap();
        assert_eq!(time.len(), 5);
        assert_eq!(time.as_bytes()[2], b':');
    }
}
