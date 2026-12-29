//! Rendering. All layout and animation lives here; `main.rs` owns state and input.

use crate::theme::{self, lerp};
use crate::{App, Tab, FIELDS, HISTORY, SPLASH};
use amber_proto::{now_secs, VmInfo};
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::symbols;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Axis, Block, BorderType, Borders, Cell, Chart, Clear, Dataset, GraphType, LegendPosition,
    LineGauge, Padding, Paragraph, Row, Table, Tabs,
};
use ratatui::Frame;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const LOGO: [&str; 5] = [
    " █████  ███    ███ ██████  ███████ ██████ ",
    "██   ██ ████  ████ ██   ██ ██      ██   ██",
    "███████ ██ ████ ██ ██████  █████   ██████ ",
    "██   ██ ██  ██  ██ ██   ██ ██      ██   ██",
    "██   ██ ██      ██ ██████  ███████ ██   ██",
];

fn mib(b: u64) -> String {
    let m = b as f64 / (1024.0 * 1024.0);
    if m >= 1024.0 {
        format!("{:.1}G", m / 1024.0)
    } else {
        format!("{m:.0}M")
    }
}

fn age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d{:02}h", s / 86400, (s % 86400) / 3600),
    }
}

/// Shorten an image reference for the table: the Docker Hub prefixes carry no
/// information and are exactly what gets truncated away otherwise.
pub fn short_ref(reference: &str) -> &str {
    for prefix in ["registry-1.docker.io/library/", "docker.io/library/", "docker.io/"] {
        if let Some(rest) = reference.strip_prefix(prefix) {
            return rest;
        }
    }
    reference
}

fn panel(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BORDER))
        .title(Line::from(vec![" ".into(), title.fg(theme::AMBER).bold(), " ".into()]))
        .padding(Padding::horizontal(1))
}

pub fn draw(f: &mut Frame, app: &App) {
    f.render_widget(Block::default().style(Style::default().bg(theme::BG).fg(theme::TEXT)), f.area());

    let [top, body, foot] =
        Layout::vertical([Constraint::Length(4), Constraint::Min(6), Constraint::Length(1)])
            .areas(f.area());

    draw_top(f, top, app);
    match app.tab {
        Tab::Fleet => draw_fleet(f, body, app),
        Tab::Console => draw_console(f, body, app),
        Tab::Metrics => draw_metrics(f, body, app),
        Tab::Templates => draw_templates(f, body, app),
    }
    draw_foot(f, foot, app);

    if app.help {
        draw_help(f, f.area());
    }
    if app.form.is_some() {
        draw_form(f, f.area(), app);
    }
    if let Some(c) = &app.confirm {
        draw_confirm(f, f.area(), &c.question);
    }
}

// ---- header: brand, tabs, load gauge, fleet sparkline ----

fn draw_top(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(theme::BORDER));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [brand, tabs, right] = Layout::horizontal([
        Constraint::Length(16),
        // Wide enough for every tab title; truncated tabs read as broken.
        Constraint::Length(46),
        Constraint::Min(24),
    ])
    .areas(inner);

    // Brand. The dot pulses with a slow sine so an idle dashboard still breathes.
    let pulse = ((app.frame as f32 / 12.0).sin() * 0.5 + 0.5).clamp(0.0, 1.0);
    let dot = if app.connected {
        Span::styled("◆", Style::default().fg(lerp(theme::AMBER_DIM, theme::AMBER, pulse)))
    } else {
        Span::styled("◇", Style::default().fg(theme::RED))
    };
    let spin = if app.connected {
        SPINNER[(app.frame / 3) % SPINNER.len()]
    } else {
        "×"
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![dot, " ".into(), "amber".fg(theme::AMBER).bold()]),
            Line::from(vec![
                format!("{spin} ").fg(theme::AMBER_DIM),
                format!("{} vm", app.vms.len()).fg(theme::MUTED),
            ]),
        ]),
        brand,
    );

    let titles: Vec<Line> = Tab::ALL.iter().map(|t| Line::from(format!(" {} ", t.title()))).collect();
    let idx = Tab::ALL.iter().position(|t| *t == app.tab).unwrap_or(0);
    f.render_widget(
        Tabs::new(titles)
            .select(idx)
            .style(Style::default().fg(theme::MUTED))
            .highlight_style(Style::default().fg(theme::BG).bg(theme::AMBER).bold())
            .divider(""),
        tabs.inner(Margin::new(0, 1)),
    );

    draw_load(f, right, app);
}

fn draw_load(f: &mut Frame, area: Rect, app: &App) {
    let (target, denom, real) = app.load();
    let (_, used, rss, _) = app.budget;
    let color = theme::load(app.gauge);
    let [line, spark] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);

    f.render_widget(
        LineGauge::default()
            .filled_symbol(symbols::line::THICK_HORIZONTAL)
            .unfilled_symbol(symbols::line::THICK_HORIZONTAL)
            .ratio(app.gauge)
            .filled_style(Style::default().fg(color))
            .unfilled_style(Style::default().fg(theme::SURFACE))
            .label(Line::from(vec![
                format!("{} / {} ", mib(used), mib(denom)).fg(theme::TEXT),
                if real { "budget".fg(theme::MUTED) } else { "host".fg(theme::MUTED) },
                format!(" {:>3.0}%", target * 100.0).fg(color),
            ])),
        line,
    );

    // A count, not a second trend line: the history lives on the metrics tab.
    let paused = app.vms.iter().filter(|v| v.paused).count();
    let running = app.vms.len() - paused;
    f.render_widget(
        Paragraph::new(Line::from(vec![
            format!("rss {}", mib(rss)).fg(theme::MUTED),
            "  ·  ".fg(theme::BORDER),
            format!("{running} running").fg(theme::GREEN),
            if paused > 0 {
                format!("  {paused} paused").fg(theme::YELLOW)
            } else {
                "".fg(theme::MUTED)
            },
        ])),
        spark,
    );
}

// ---- fleet tab ----

fn draw_fleet(f: &mut Frame, area: Rect, app: &App) {
    if app.vms.is_empty() {
        draw_empty(f, area, app);
        return;
    }
    let wide = area.width >= 100;
    if wide {
        let [list, detail] =
            Layout::horizontal([Constraint::Min(50), Constraint::Length(38)]).areas(area);
        draw_table(f, list, app);
        draw_detail(f, detail, app);
    } else {
        // Narrow terminal: the table earns the space, detail collapses to a strip.
        let [list, detail] =
            Layout::vertical([Constraint::Min(6), Constraint::Length(9)]).areas(area);
        draw_table(f, list, app);
        draw_detail(f, detail, app);
    }
}

fn draw_empty(f: &mut Frame, area: Rect, app: &App) {
    // The logo fades in over the first frames, then settles.
    let t = theme::ease((app.frame as f32 / SPLASH as f32).min(1.0));
    let mut lines: Vec<Line> = Vec::new();
    for (i, row) in LOGO.iter().enumerate() {
        // Each row trails the one above it, so the logo wipes downward.
        let delay = i as f32 * 0.12;
        let local = ((t - delay) / (1.0 - delay).max(0.01)).clamp(0.0, 1.0);
        lines.push(Line::from(Span::styled(
            *row,
            Style::default().fg(lerp(theme::BG, theme::AMBER, local)),
        )));
    }
    lines.push(Line::default());
    let msg = if app.connected {
        "no running VMs · start one with  amber run <image>"
    } else {
        "daemon unreachable · amber up"
    };
    lines.push(Line::from(Span::styled(
        msg,
        Style::default().fg(lerp(theme::BG, theme::MUTED, t)),
    )));

    let h = lines.len() as u16;
    let [_, mid, _] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(h),
        Constraint::Fill(1),
    ])
    .areas(area);
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), mid);
}

fn draw_table(f: &mut Frame, area: Rect, app: &App) {
    let now = now_secs();
    // The ports column only earns its width when something is forwarded, and
    // never at the cost of the id: a truncated id is useless for typing.
    let ports = app.vms.iter().any(|v| !v.ports.is_empty());
    let rows: Vec<Row> = app
        .vms
        .iter()
        .enumerate()
        .map(|(i, v)| row(v, i == app.selected, now, app.frame, ports))
        .collect();

    // Sized to fit the pane beside the detail panel: over-wide columns get
    // compressed proportionally, which truncates the id — the one field you have
    // to be able to read and retype.
    let widths: Vec<Constraint> = [
        Constraint::Length(2),
        Constraint::Length(12),
        Constraint::Length(6),
        Constraint::Length(7),
        Constraint::Length(6),
        Constraint::Length(5),
        Constraint::Length(5),
    ]
    .into_iter()
    .chain(ports.then_some(Constraint::Length(9)))
    .chain([Constraint::Fill(1)])
    .collect();
    f.render_widget(
        Table::new(rows, widths)
            .header(
                Row::new(
                    ["", "ID", "PID", "STATE", "AGE", "CAP", "RSS"]
                        .into_iter()
                        .chain(ports.then_some("PORTS"))
                        .chain(["IMAGE"])
                        .collect::<Vec<_>>(),
                )
                    .style(Style::default().fg(theme::MUTED).add_modifier(Modifier::BOLD)),
            )
            .column_spacing(1)
            .block(panel(&format!("fleet · {}", app.vms.len()))),
        area,
    );
}

fn row<'a>(v: &'a VmInfo, sel: bool, now: u64, frame: usize, ports: bool) -> Row<'a> {
    // Paused rows breathe, so a frozen fleet is obvious without reading the column.
    let state = if v.paused {
        let pulse = ((frame as f32 / 8.0).sin() * 0.5 + 0.5).clamp(0.0, 1.0);
        Span::styled("paused", Style::default().fg(lerp(theme::SURFACE, theme::YELLOW, pulse)))
    } else {
        Span::styled("running", Style::default().fg(theme::GREEN))
    };
    // The caret on the selected row pulses in the opposite phase to the brand dot.
    let caret = if sel {
        let pulse = ((frame as f32 / 6.0).cos() * 0.5 + 0.5).clamp(0.0, 1.0);
        Span::styled("▍", Style::default().fg(lerp(theme::AMBER_DIM, theme::AMBER, pulse)))
    } else {
        Span::raw(" ")
    };
    // Colour RSS against this VM's own cap, so a VM near its ceiling stands out.
    let fill = if v.ram_bytes > 0 { v.rss_bytes as f64 / v.ram_bytes as f64 } else { 0.0 };

    let port_cell = ports.then(|| {
        Cell::from(match v.ports.split_first() {
            None => "-".fg(theme::BORDER),
            // Host side only: that is the address the operator can actually use.
            Some((first, [])) => format!(":{}", first.host).fg(theme::AMBER),
            Some((first, rest)) => format!(":{}+{}", first.host, rest.len()).fg(theme::AMBER),
        })
    });
    let r = Row::new(
        [
            Cell::from(caret),
            Cell::from(v.id.as_str().fg(theme::TEXT)),
            Cell::from(v.pid.to_string().fg(theme::MUTED)),
            Cell::from(state),
            Cell::from(age(now.saturating_sub(v.started)).fg(theme::MUTED)),
            Cell::from(mib(v.ram_bytes).fg(theme::MUTED)),
            Cell::from(mib(v.rss_bytes).fg(theme::load(fill))),
        ]
        .into_iter()
        .chain(port_cell)
        .chain([Cell::from(short_ref(&v.reference).fg(theme::MUTED))])
        .collect::<Vec<_>>(),
    );
    if sel {
        r.style(Style::default().bg(theme::SEL).add_modifier(Modifier::BOLD))
    } else {
        r
    }
}

fn draw_detail(f: &mut Frame, area: Rect, app: &App) {
    let Some(vm) = app.current() else {
        f.render_widget(panel("detail"), area);
        return;
    };
    let [info, chart] = Layout::vertical([Constraint::Length(10), Constraint::Length(4)]).areas(area);

    let kv = |k: &str, v: Span<'static>| Line::from(vec![format!("{k:<7}").fg(theme::MUTED), v]);
    let state = if vm.paused {
        "paused".fg(theme::YELLOW)
    } else {
        "running".fg(theme::GREEN)
    };
    f.render_widget(
        Paragraph::new(vec![
            kv("id", vm.id.clone().fg(theme::AMBER).bold()),
            kv("image", vm.reference.clone().fg(theme::TEXT)),
            kv("state", state),
            kv("pid", vm.pid.to_string().fg(theme::TEXT)),
            kv("cap", mib(vm.ram_bytes).fg(theme::TEXT)),
            kv("rss", mib(vm.rss_bytes).fg(theme::TEXT)),
            kv("age", age(now_secs().saturating_sub(vm.started)).fg(theme::TEXT)),
            if vm.ports.is_empty() {
                // Say why, not just "none": the guest is on its own netstack, so
                // without a forward there is no address to reach it on at all.
                kv("reach", "no forward · start with ports".fg(theme::BORDER))
            } else {
                let first = vm.ports[0];
                let on = match first.addr {
                    a if a.is_loopback() || a.is_unspecified() => "localhost".to_string(),
                    a => a.to_string(),
                };
                kv("reach", format!("{on}:{} → :{}", first.host, first.guest).fg(theme::AMBER))
            },
        ])
        .block(panel("detail")),
        info,
    );

    // How full this VM is against its own cap. The trend over time is one key
    // away on the metrics tab, so this panel answers "right now" instead.
    let fill = if vm.ram_bytes > 0 { vm.rss_bytes as f64 / vm.ram_bytes as f64 } else { 0.0 };
    let peak = app.history.get(&vm.id).and_then(|h| h.iter().copied().max()).unwrap_or(0);
    let block = panel("memory");
    let [gauge, note] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)])
        .areas(block.inner(chart));
    f.render_widget(block, chart);
    f.render_widget(
        LineGauge::default()
            .filled_symbol(symbols::line::THICK_HORIZONTAL)
            .unfilled_symbol(symbols::line::THICK_HORIZONTAL)
            .ratio(fill)
            .filled_style(Style::default().fg(theme::load(fill)))
            .unfilled_style(Style::default().fg(theme::SURFACE))
            .label(format!("{:>3.0}% of cap ", fill * 100.0).fg(theme::TEXT)),
        gauge,
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            "peak ".fg(theme::MUTED),
            mib(peak).fg(theme::TEXT),
            format!("  ·  tab for the {}s trend", crate::HISTORY).fg(theme::MUTED),
        ])),
        note,
    );
}

// ---- console tab ----

fn draw_console(f: &mut Frame, area: Rect, app: &App) {
    let Some(tail) = &app.console else {
        f.render_widget(
            Paragraph::new("select a VM to attach to its console".fg(theme::MUTED))
                .alignment(Alignment::Center)
                .block(panel("console")),
            area,
        );
        return;
    };

    // Typing is a mode, so it has to be unmissable: the border goes amber and the
    // status says whose keyboard it is.
    let title = format!("console · {}", tail.id);
    let mut block = panel(&title).title_bottom(
        Line::from(if let Some(e) = &tail.error {
            vec![format!(" {e} ").fg(theme::RED)]
        } else if tail.typing {
            vec![
                " ● typing — keys go to the guest ".fg(theme::BG).bg(theme::AMBER).bold(),
                " esc to stop ".fg(theme::MUTED),
            ]
        } else if tail.following() {
            vec![
                " following ".fg(theme::GREEN),
                "· i to type · pgup to scroll back ".fg(theme::MUTED),
            ]
        } else {
            vec![
                format!(" {} lines back ", tail.scroll()).fg(theme::YELLOW),
                "· f to follow ".fg(theme::MUTED),
            ]
        })
        .right_aligned(),
    );
    if tail.typing {
        block = block.border_style(Style::default().fg(theme::AMBER));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);

    if !tail.has_output() {
        let spin = SPINNER[(app.frame / 3) % SPINNER.len()];
        f.render_widget(
            Paragraph::new(format!("{spin} attached · waiting for output").fg(theme::MUTED)),
            inner,
        );
        return;
    }

    // Render the emulator's screen cell by cell, merging runs that share a style
    // so one row is a handful of spans rather than one per column.
    let screen = tail.term.screen();
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    // When the grid is taller than the pane (a pane below the guest's own 24
    // rows), show the bottom: that is where the action is.
    let visible = (inner.height as usize).min(rows as usize);
    let first = rows as usize - visible;
    let mut lines: Vec<Line> = Vec::with_capacity(visible);
    let (cur_row, cur_col) = screen.cursor_position();
    for row in first as u16..rows {
        let mut spans: Vec<Span> = Vec::new();
        let mut run = String::new();
        let mut run_style: Option<Style> = None;
        for col in 0..cols {
            let cell = screen.cell(row, col);
            let text = cell.map(|c| c.contents()).unwrap_or_default();
            let text = if text.is_empty() { " " } else { text };
            let mut style = cell.map(cell_style).unwrap_or_default();
            // Draw the cursor as a block while typing, so it is clear where the
            // next keystroke lands.
            if tail.typing
                && tail.following()
                && row == cur_row
                && col == cur_col
                && (app.frame / 6).is_multiple_of(2)
            {
                style = style.bg(theme::AMBER).fg(theme::BG);
            }
            match run_style {
                Some(s) if s == style => run.push_str(text),
                Some(s) => {
                    spans.push(Span::styled(std::mem::take(&mut run), s));
                    run.push_str(text);
                    run_style = Some(style);
                }
                None => {
                    run.push_str(text);
                    run_style = Some(style);
                }
            }
        }
        if let Some(s) = run_style {
            spans.push(Span::styled(run, s));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Translate one emulated cell's attributes into a ratatui style.
fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default().fg(colour(cell.fgcolor(), theme::TEXT));
    if let Some(bg) = match cell.bgcolor() {
        vt100::Color::Default => None,
        c => Some(colour(c, theme::BG)),
    } {
        style = style.bg(bg);
    }
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

/// A terminal colour in this theme's terms. Indexed colours pass through to the
/// host terminal's own palette; only the default is ours to choose.
fn colour(c: vt100::Color, default: Color) -> Color {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// The console pane's size for a given terminal size, so the emulator can be
/// fitted to it before the frame is drawn. Mirrors `draw`'s layout: header and
/// footer rows, then the panel's border and padding.
pub fn console_pane(size: ratatui::layout::Size) -> (u16, u16) {
    let rows = size.height.saturating_sub(4 + 1 + 2);
    let cols = size.width.saturating_sub(2 + 2);
    (rows.max(1), cols.max(1))
}

// ---- metrics tab ----

/// A named, coloured line for the metrics chart.
type Series = (String, Vec<(f64, f64)>, Color);

/// Round an axis maximum up to a 1/2/5×10^n step so the gridlines land on
/// readable numbers instead of whatever the current peak happens to be.
fn nice_step(range: f64, divisions: u32) -> f64 {
    let raw = (range / divisions as f64).max(1.0);
    let mag = 10f64.powf(raw.log10().floor());
    let norm = raw / mag;
    let step = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    step * mag
}

fn draw_metrics(f: &mut Frame, area: Rect, app: &App) {
    if app.fleet.iter().all(|v| *v == 0) {
        f.render_widget(
            Paragraph::new("no samples yet".fg(theme::MUTED))
                .alignment(Alignment::Center)
                .block(panel("fleet rss")),
            area,
        );
        return;
    }

    // One series per VM plus the fleet total. Sorted by id so a line keeps its
    // colour from frame to frame.
    let mut ids: Vec<&String> = app.history.keys().collect();
    ids.sort();
    let mut series: Vec<Series> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let hist = &app.history[*id];
            let last = hist.last().copied().unwrap_or(0);
            // The legend carries the current value; reading a line's height off
            // the axis to answer "how much is it now" is work the UI should do.
            let label = format!("{:<8} {:>6}", id, mib(last));
            (label, points(hist), theme::SERIES[i % theme::SERIES.len()])
        })
        .collect();
    let fleet_now = app.fleet.last().copied().unwrap_or(0);
    series.push((format!("{:<8} {:>6}", "fleet", mib(fleet_now)), points(&app.fleet), theme::TEXT));

    let datasets: Vec<Dataset> = series
        .iter()
        .map(|(name, data, color)| {
            Dataset::default()
                .name(name.clone())
                .marker(symbols::Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(*color))
                .data(data)
        })
        .collect();

    // Y: five gridlines on round MiB values, with headroom above the peak so the
    // hottest line is not glued to the border.
    let peak = app.fleet.iter().copied().max().unwrap_or(1).max(1) as f64;
    let step = nice_step(peak * 1.1, 4);
    let top = (peak / step).floor() * step + step;
    let y_labels: Vec<Line> = (0..=4)
        .map(|i| mib((top * i as f64 / 4.0) as u64).fg(theme::MUTED).into())
        .collect();

    // X: one label per minute of history, oldest on the left.
    let span = HISTORY as f64; // one sample per second
    let x_labels: Vec<Line> = (0..=4)
        .map(|i| {
            let secs = span - span * i as f64 / 4.0;
            if secs < 1.0 {
                "now".fg(theme::TEXT).into()
            } else {
                format!("-{}s", secs as u64).fg(theme::MUTED).into()
            }
        })
        .collect();

    f.render_widget(
        Chart::new(datasets)
            .block(panel(&format!("rss over time · {}s window", HISTORY)))
            .x_axis(
                Axis::default()
                    .style(Style::default().fg(theme::BORDER))
                    .bounds([0.0, span])
                    .labels(x_labels)
                    .labels_alignment(Alignment::Center),
            )
            .y_axis(
                Axis::default()
                    .title("rss".fg(theme::MUTED))
                    .style(Style::default().fg(theme::BORDER))
                    .bounds([0.0, top])
                    .labels(y_labels),
            )
            .legend_position(Some(LegendPosition::TopLeft))
            .hidden_legend_constraints((Constraint::Ratio(1, 2), Constraint::Ratio(1, 3))),
        area,
    );
}

/// Right-align a series in the window, so every series shares a "now" at the edge.
fn points(hist: &[u64]) -> Vec<(f64, f64)> {
    let off = HISTORY.saturating_sub(hist.len());
    hist.iter().enumerate().map(|(i, v)| ((off + i) as f64, *v as f64)).collect()
}

// ---- templates tab ----

fn draw_templates(f: &mut Frame, area: Rect, app: &App) {
    if app.templates.is_empty() {
        f.render_widget(
            Paragraph::new(vec![
                Line::from("no templates".fg(theme::MUTED)),
                Line::default(),
                Line::from("templates come from amber.toml in the daemon's".fg(theme::BORDER)),
                Line::from("working directory · amber template <image> <dir>".fg(theme::BORDER)),
            ])
            .alignment(Alignment::Center)
            .block(panel("templates")),
            area,
        );
        return;
    }

    let target = app.pool_target;
    let rows: Vec<Row> = app
        .templates
        .iter()
        .map(|t| {
            // Warm forks are what make a fork cheap, so show the pool as a gauge
            // against its target rather than a bare count.
            let full = target > 0 && t.warm.is_some_and(|w| w >= target);
            let dots: String = t.warm.map_or(String::new(), |warm| {
                (0..target.max(1)).map(|i| if i < warm { '●' } else { '○' }).collect()
            });
            let count = t.warm.map_or(String::new(), |warm| format!("{warm}/{target}"));
            Row::new(vec![
                Cell::from(t.name.as_str().fg(theme::AMBER).bold()),
                Cell::from(t.image.as_str().fg(theme::TEXT)),
                Cell::from(mib(t.ram_bytes).fg(theme::MUTED)),
                Cell::from(t.vcpus.to_string().fg(theme::MUTED)),
                Cell::from(dots.fg(if full { theme::GREEN } else { theme::YELLOW })),
                Cell::from(count.fg(theme::MUTED)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(16),
        Constraint::Min(20),
        Constraint::Length(7),
        Constraint::Length(6),
        Constraint::Length(10),
        Constraint::Length(6),
    ];
    f.render_widget(
        Table::new(rows, widths)
            .header(
                Row::new(vec!["TEMPLATE", "IMAGE", "RAM", "VCPU", "WARM", ""])
                    .style(Style::default().fg(theme::MUTED).add_modifier(Modifier::BOLD)),
            )
            .column_spacing(1)
            .block(panel("templates").title_bottom(
                Line::from(" a warm fork resumes a snapshot instead of booting ".fg(theme::BORDER))
                    .right_aligned(),
            )),
        area,
    );
}

// ---- footer and help ----

fn draw_foot(f: &mut Frame, area: Rect, app: &App) {
    let key = |k: &str, what: &str| {
        let (k, what) = (k.to_string(), what.to_string());
        vec![
            Span::styled(k, Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {what}  "), Style::default().fg(theme::MUTED)),
        ]
    };
    let mut spans = vec![Span::raw(" ")];
    // The console tab earns its own hint: typing is the one mode you can get
    // stuck in, so the way in and out is always on screen.
    let keys: &[(&str, &str)] = if app.tab == Tab::Console {
        &[("i", "type"), ("f", "follow"), ("tab", "view"), ("?", "help")]
    } else {
        &[("j/k", "move"), ("n", "new"), ("p", "pause"), ("x", "kill"), ("tab", "view"), ("?", "help")]
    };
    for (k, w) in keys {
        spans.extend(key(k, w));
    }

    let [left, right] = Layout::horizontal([Constraint::Min(20), Constraint::Length(46)])
        .areas(area);
    f.render_widget(Paragraph::new(Line::from(spans)), left);

    // Toast fades out over its last third instead of vanishing.
    if let Some(t) = &app.toast {
        let life = app.frame.saturating_sub(t.born) as f32 / crate::TOAST_LIFE as f32;
        let fade = ((1.0 - life) * 3.0).clamp(0.0, 1.0);
        let base = if t.error { theme::RED } else { theme::GREEN };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(if t.error { "✗ " } else { "✓ " }, Style::default().fg(lerp(theme::BG, base, fade))),
                Span::styled(t.text.clone(), Style::default().fg(lerp(theme::BG, theme::TEXT, fade))),
            ]))
            .alignment(Alignment::Right),
            right,
        );
    } else if let Some(e) = &app.err {
        f.render_widget(
            Paragraph::new(e.as_str().fg(theme::RED)).alignment(Alignment::Right),
            right,
        );
    }
}

/// Centre a fixed-size box in `area`, clipped to what the terminal actually has.
fn centred(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    let [a] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(area);
    let [a] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(a);
    a
}

fn draw_form(f: &mut Frame, area: Rect, app: &App) {
    let Some(form) = &app.form else { return };
    let caret = if (app.frame / 8).is_multiple_of(2) { "█" } else { " " };
    let toggle = FIELDS.len();

    let mut lines = vec![Line::default()];
    for (i, (label, hint)) in FIELDS.iter().enumerate() {
        let active = form.cursor == i;
        let value = &form.fields[i];
        // An empty field shows its hint, so the defaults are visible without
        // having to remember them.
        let shown = if value.is_empty() && !active {
            Span::styled(*hint, Style::default().fg(theme::BORDER))
        } else {
            Span::styled(value.clone(), Style::default().fg(theme::TEXT))
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {label:>8}  "),
                Style::default().fg(if active { theme::AMBER } else { theme::MUTED }),
            ),
            shown,
            Span::styled(
                if active { caret } else { "" },
                Style::default().fg(theme::AMBER),
            ),
        ]));
    }
    let on = form.net;
    lines.push(Line::from(vec![
        Span::styled(
            "   network  ",
            Style::default()
                .fg(if form.cursor == toggle { theme::AMBER } else { theme::MUTED }),
        ),
        Span::styled(
            if on { "[on] " } else { "[off]" },
            Style::default().fg(if on { theme::GREEN } else { theme::RED }),
        ),
        Span::styled("  space to toggle", Style::default().fg(theme::BORDER)),
    ]));

    lines.push(Line::default());
    if let Some(e) = &form.error {
        lines.push(Line::from(format!("  ✗ {e}").fg(theme::RED)));
    } else {
        lines.push(Line::from(
            "  tab moves · enter runs · esc cancels".fg(theme::MUTED),
        ));
    }

    let target = centred(area, 62, lines.len() as u16 + 2);
    f.render_widget(Clear, target);
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .block(panel("new VM").style(Style::default().bg(theme::SURFACE))),
        target,
    );
}

fn draw_confirm(f: &mut Frame, area: Rect, question: &str) {
    let lines = vec![
        Line::default(),
        Line::from(format!("  {question}").fg(theme::TEXT)),
        Line::default(),
        Line::from(vec![
            "  y".fg(theme::RED).bold(),
            " to confirm  ·  ".fg(theme::MUTED),
            "any other key".fg(theme::TEXT),
            " to cancel".fg(theme::MUTED),
        ]),
    ];
    let target = centred(area, (question.len() as u16 + 8).max(40), lines.len() as u16 + 2);
    f.render_widget(Clear, target);
    f.render_widget(
        Paragraph::new(Text::from(lines)).block(
            panel("confirm")
                .border_style(Style::default().fg(theme::RED))
                .style(Style::default().bg(theme::SURFACE)),
        ),
        target,
    );
}

fn draw_help(f: &mut Frame, area: Rect) {
    let rows = [
        ("n", "run a new VM (type an image)"),
        ("j / k / ↓ ↑", "select a VM"),
        ("g / G", "first / last"),
        ("tab", "switch view (fleet / console / metrics / templates)"),
        ("i", "type into the guest console · esc to stop"),
        ("pgup / pgdn / f", "scroll back · follow again"),
        ("p", "pause or resume the selection"),
        ("b", "balloon it down to half its RSS"),
        ("x", "kill it (asks first)"),
        ("?", "this help"),
        ("q / esc", "quit"),
    ];
    let mut lines = vec![Line::default()];
    for (k, what) in rows {
        lines.push(Line::from(vec![
            format!("  {k:<14}").fg(theme::AMBER).bold(),
            what.fg(theme::TEXT),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from("  any key to close".fg(theme::MUTED)));

    let area = centred(area, 52, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .block(panel("keys").style(Style::default().bg(theme::SURFACE))),
        area,
    );
}
