//! `amber-tui`: a live dashboard for the amberd fleet.
//!
//! Read-mostly by design: it polls `List`/`Budget` on a background thread and
//! renders; the only writes are pause/resume/kill, each behind a keypress.

mod client;
mod theme;
mod ui;

use amber_proto::{PortMap, Reply, Request, RunOpts, TemplateInfo, VmInfo};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// RSS samples kept per VM. At one sample a second this is four minutes of chart.
const HISTORY: usize = 240;
const POLL: Duration = Duration::from_millis(1000);
/// Frame budget. Fast enough for the easing to read as motion, idle otherwise.
const TICK: Duration = Duration::from_millis(50);
/// Frames a toast stays up before it fades out.
const TOAST_LIFE: usize = 60;
/// Frames the opening logo fade lasts.
const SPLASH: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Fleet,
    Console,
    Metrics,
    Templates,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Fleet, Tab::Console, Tab::Metrics, Tab::Templates];
    pub fn title(self) -> &'static str {
        match self {
            Tab::Fleet => "fleet",
            Tab::Console => "console",
            Tab::Metrics => "metrics",
            Tab::Templates => "templates",
        }
    }
    fn next(self) -> Tab {
        let i = Tab::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Tab::ALL[(i + 1) % Tab::ALL.len()]
    }
}

/// A console attached to one VM. Dropping it closes the connection, which also
/// stops the reader thread.
pub struct Console {
    pub id: String,
    /// A real terminal, not a line buffer: the guest may run anything, and a
    /// full-screen program (vi, top) is only legible if cursor movement, erase
    /// and scrolling are executed rather than filtered out.
    pub term: vt100::Parser,
    rx: mpsc::Receiver<Vec<u8>>,
    /// The write half, when the attach succeeded. None means output-only.
    keys: Option<std::os::unix::net::UnixStream>,
    /// True while keystrokes go to the guest instead of the UI.
    pub typing: bool,
    pub error: Option<String>,
}

/// Scrollback rows kept per console. A chatty guest must not grow the UI without
/// bound.
const SCROLLBACK: usize = 2000;

impl Console {
    fn open(id: &str) -> Console {
        let (tx, rx) = mpsc::channel();
        let mut console = Console::new(id, rx);
        match client::attach(id, tx) {
            Ok(keys) => console.keys = Some(keys),
            Err(e) => console.error = Some(e.to_string()),
        }
        console
    }

    /// A console fed by `rx`, with nobody to type to yet.
    fn new(id: &str, rx: mpsc::Receiver<Vec<u8>>) -> Console {
        let (rows, cols) = Console::guest_size();
        Console {
            id: id.into(),
            term: vt100::Parser::new(rows, cols, SCROLLBACK),
            rx,
            keys: None,
            typing: false,
            error: None,
        }
    }

    /// The size the guest believes its console is.
    ///
    /// It is a PL011 UART, not a pty: there is no `TIOCSWINSZ` to send, so the
    /// guest draws at whatever the kernel assumed at boot — 80x24 for a serial
    /// console. `AMBER_TUI_SIZE=COLSxROWS` overrides it for a guest booted with a
    /// different geometry.
    fn guest_size() -> (NonZeroU16, NonZeroU16) {
        let parsed = std::env::var("AMBER_TUI_SIZE").ok().and_then(|v| {
            let (c, r) = v.split_once(['x', 'X'])?;
            Some((r.trim().parse().ok()?, c.trim().parse().ok()?))
        });
        const DEFAULT: (NonZeroU16, NonZeroU16) =
            (NonZeroU16::new(24).unwrap(), NonZeroU16::new(80).unwrap());
        parsed.unwrap_or(DEFAULT)
    }

    /// Grow the emulated screen to fill the pane, but never shrink it below what
    /// the guest assumes.
    ///
    /// Bigger is harmless: the guest wraps its own long lines at 80 and positions
    /// full-screen output with absolute coordinates, so extra room is simply
    /// unused — while ordinary output gets the whole width instead of a 80-column
    /// strip in the corner. Smaller is not: the guest would still emit 80-column
    /// lines and they would wrap in the wrong place, so a narrow pane keeps the
    /// full grid and shows the part that fits.
    pub fn fit(&mut self, pane_rows: u16, pane_cols: u16) {
        let (min_rows, min_cols) = Console::guest_size();
        let grown = |pane, min: NonZeroU16| NonZeroU16::new(pane).map_or(min, |p| p.max(min));
        let want = (grown(pane_rows, min_rows), grown(pane_cols, min_cols));
        if self.term.screen().size() != want {
            self.term.set_size(want.0, want.1);
        }
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let rows = self.scroll().saturating_add_signed(delta);
        self.term.screen_mut().set_scrollback(rows);
    }

    /// Rows scrolled back. The emulator owns this: it stops at the oldest row it
    /// has, and holds the view still while new output arrives.
    pub fn scroll(&self) -> usize {
        self.term.screen().scrollback()
    }

    /// Send one keypress to the guest. Anything unmappable is dropped rather
    /// than guessed at: a wrong escape sequence in a shell is worse than a
    /// missing keystroke.
    fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let bytes: Vec<u8> = match code {
            KeyCode::Char(c) if mods.contains(KeyModifiers::CONTROL) => {
                // Ctrl-A..Ctrl-Z are 0x01..0x1a.
                let c = c.to_ascii_lowercase();
                if c.is_ascii_lowercase() {
                    vec![c as u8 - b'a' + 1]
                } else {
                    return;
                }
            }
            KeyCode::Char(c) => c.to_string().into_bytes(),
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Tab => vec![b'\t'],
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            _ => return,
        };
        if let Some(k) = &mut self.keys {
            if let Err(e) = client::send_keys(k, &bytes) {
                self.error = Some(e.to_string());
                self.typing = false;
            }
        }
    }

    fn drain(&mut self) {
        while let Ok(bytes) = self.rx.try_recv() {
            self.term.process(&bytes);
        }
    }

    pub fn following(&self) -> bool {
        self.scroll() == 0
    }

    /// True once the guest has printed anything at all.
    pub fn has_output(&self) -> bool {
        self.term.screen().contents().chars().any(|c| !c.is_whitespace())
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if let Some(s) = &self.keys {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

pub struct Toast {
    pub text: String,
    pub born: usize,
    pub error: bool,
}

/// The launch form. Every field is text except `net`, which toggles: parsing
/// happens on submit so a half-typed value never blocks a keystroke.
pub struct Form {
    pub fields: [String; 5],
    pub net: bool,
    pub cursor: usize,
    pub error: Option<String>,
}

pub const FIELDS: [(&str, &str); 5] = [
    ("image", "alpine:3"),
    ("command", "default from the image"),
    ("vcpus", "1"),
    ("ram MiB", "512"),
    ("ports", "8080:80, 2222:22"),
];

impl Form {
    fn new() -> Form {
        Form { fields: Default::default(), net: true, cursor: 0, error: None }
    }

    /// Validate into a request. Returns the error to show under the form.
    fn build(&self) -> Result<(String, Vec<String>, RunOpts), String> {
        let image = self.fields[0].trim();
        if image.is_empty() {
            return Err("an image is required".into());
        }
        let argv = split_words(&self.fields[1]).ok_or("command: a quote is not closed")?;

        let num = |s: &str, what: &str| -> Result<Option<u64>, String> {
            let s = s.trim();
            if s.is_empty() {
                return Ok(None);
            }
            s.parse::<u64>().map(Some).map_err(|_| format!("{what}: {s:?} is not a number"))
        };
        let vcpus = num(&self.fields[2], "vcpus")?.map(|v| v as u32);
        if let Some(v) = vcpus {
            if !(1..=8).contains(&v) {
                return Err("vcpus: 1-8".into());
            }
        }
        let ram_mib = num(&self.fields[3], "ram")?;

        let mut ports = Vec::new();
        for p in self.fields[4].split(',').map(str::trim).filter(|s| !s.is_empty()) {
            ports.push(p.parse::<PortMap>()?);
        }

        Ok((image.to_string(), argv, RunOpts { vcpus, ram_mib, ports, no_net: !self.net }))
    }
}

/// Split a command line into arguments the way a shell does: quotes and backslashes
/// group, nothing is expanded. None if a quote is left open.
fn split_words(line: &str) -> Option<Vec<String>> {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '\\') => word.get_or_insert_default().push(chars.next()?),
            (Some('"'), '\\') => {
                let next = chars.next()?;
                let word = word.get_or_insert_default();
                if !matches!(next, '"' | '\\' | '$' | '`') {
                    word.push('\\');
                }
                word.push(next);
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

/// An action held back for a yes/no. Only destructive ones get one.
pub struct Confirm {
    pub question: String,
    pub request: Request,
    pub what: &'static str,
}

pub struct App {
    pub vms: Vec<VmInfo>,
    /// RSS history per VM id, oldest first.
    pub history: HashMap<String, Vec<u64>>,
    /// Fleet-wide RSS, same cadence — the header sparkline.
    pub fleet: Vec<u64>,
    pub budget: (u64, u64, u64, u64),
    pub selected: usize,
    pub tab: Tab,
    pub help: bool,
    pub form: Option<Form>,
    pub confirm: Option<Confirm>,
    pub templates: Vec<TemplateInfo>,
    pub pool_target: usize,
    pub console: Option<Console>,
    pub toast: Option<Toast>,
    pub connected: bool,
    pub err: Option<String>,
    /// Advances every frame; drives every animation.
    pub frame: usize,
    /// The gauge chases the real ratio instead of snapping to it.
    pub gauge: f64,
}

impl App {
    fn new() -> Self {
        App {
            vms: Vec::new(),
            history: HashMap::new(),
            fleet: Vec::new(),
            budget: (0, 0, 0, 0),
            selected: 0,
            tab: Tab::Fleet,
            help: false,
            form: None,
            confirm: None,
            templates: Vec::new(),
            pool_target: 0,
            console: None,
            toast: None,
            connected: false,
            err: None,
            frame: 0,
            gauge: 0.0,
        }
    }

    pub fn current(&self) -> Option<&VmInfo> {
        self.vms.get(self.selected)
    }

    /// Fraction of the fleet ceiling in use, and whether that ceiling is a real
    /// budget (`AMBER_BUDGET`) or just host RAM.
    pub fn load(&self) -> (f64, u64, bool) {
        let (budget, used, _, machine) = self.budget;
        let (denom, real) = if budget > 0 { (budget, true) } else { (machine.max(1), false) };
        ((used as f64 / denom as f64).clamp(0.0, 1.0), denom, real)
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast { text: text.into(), born: self.frame, error });
    }

    /// Adopt the daemon's samples as the starting history. Only at startup: after
    /// that the poller's own samples are the series, and mixing the two would
    /// double-count.
    fn seed(&mut self, series: Vec<(String, Vec<u64>)>) {
        if !self.history.is_empty() {
            return;
        }
        let longest = series.iter().map(|(_, h)| h.len()).max().unwrap_or(0);
        for (id, mut hist) in series {
            if hist.len() > HISTORY {
                hist.drain(..hist.len() - HISTORY);
            }
            self.history.insert(id, hist);
        }
        // Rebuild the fleet total from the per-VM series, right-aligned so the
        // newest sample of each lines up at "now".
        let n = longest.min(HISTORY);
        self.fleet = (0..n)
            .map(|i| {
                self.history
                    .values()
                    .map(|h| {
                        let off = n.saturating_sub(h.len());
                        i.checked_sub(off).and_then(|j| h.get(j)).copied().unwrap_or(0)
                    })
                    .sum()
            })
            .collect();
    }

    fn ingest(&mut self, vms: Vec<VmInfo>, budget: (u64, u64, u64, u64)) {
        for vm in &vms {
            let h = self.history.entry(vm.id.clone()).or_default();
            h.push(vm.rss_bytes);
            if h.len() > HISTORY {
                h.remove(0);
            }
        }
        // Drop history for VMs that are gone, or the map grows without bound.
        let live: Vec<_> = vms.iter().map(|v| v.id.clone()).collect();
        self.history.retain(|id, _| live.contains(id));

        self.fleet.push(vms.iter().map(|v| v.rss_bytes).sum());
        if self.fleet.len() > HISTORY {
            self.fleet.remove(0);
        }

        self.vms = vms;
        self.budget = budget;
        self.connected = true;
        self.err = None;
        if self.selected >= self.vms.len() {
            self.selected = self.vms.len().saturating_sub(1);
        }
    }

    /// Ease the gauge toward its target once per frame.
    fn animate(&mut self) {
        self.frame = self.frame.wrapping_add(1);
        self.sync_console();
        let (target, _, _) = self.load();
        self.gauge += (target - self.gauge) * 0.15;
        if (target - self.gauge).abs() < 0.001 {
            self.gauge = target;
        }
        if let Some(t) = &self.toast {
            if self.frame.saturating_sub(t.born) > TOAST_LIFE {
                self.toast = None;
            }
        }
    }

    /// Keep the console pointed at the selection, attaching and detaching as it
    /// moves. Only while the console tab is up: a background attach on every
    /// selection change would hold the guest's stdin nobody is typing into.
    fn sync_console(&mut self) {
        let want =
            if self.tab == Tab::Console { self.current().map(|v| v.id.clone()) } else { None };
        match (&self.console, &want) {
            (Some(c), Some(id)) if c.id == *id => {}
            (_, Some(id)) => self.console = Some(Console::open(id)),
            (_, None) => self.console = None,
        }
        if let Some(c) = &mut self.console {
            c.drain();
        }
    }

    fn step(&mut self, delta: isize) {
        if self.vms.is_empty() {
            return;
        }
        let n = self.vms.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(n)) as usize;
    }
}

enum Msg {
    Snapshot(Vec<VmInfo>, (u64, u64, u64, u64)),
    /// The daemon's own RSS series, fetched once at startup so the charts open
    /// with history instead of a blank window.
    Backlog(Vec<(String, Vec<u64>)>),
    Templates(Vec<TemplateInfo>, usize),
    Down(String),
}

/// Poll the daemon off the UI thread so a slow reply never stalls rendering.
fn poller(tx: mpsc::Sender<Msg>) {
    // The daemon has been sampling since it started; take what it has first.
    if let Ok(Reply::History { series, .. }) = client::request(&Request::History) {
        if tx.send(Msg::Backlog(series)).is_err() {
            return;
        }
    }
    loop {
        let msg = match (client::request(&Request::List), client::request(&Request::Budget)) {
            (Ok(Reply::Vms { vms }), Ok(Reply::Budget { budget, used, rss, machine })) => {
                Msg::Snapshot(vms, (budget, used, rss, machine))
            }
            (Err(e), _) | (_, Err(e)) => Msg::Down(e.to_string()),
            _ => Msg::Down("unexpected reply".into()),
        };
        if tx.send(msg).is_err() {
            return; // UI gone
        }
        // Templates change only when the manifest or the pool does, so they ride
        // the same tick rather than getting a poller of their own.
        if let Ok(Reply::Templates { templates, pool_target }) =
            client::request(&Request::Templates)
        {
            if tx.send(Msg::Templates(templates, pool_target)).is_err() {
                return;
            }
        }
        std::thread::sleep(POLL);
    }
}

/// Start a detached VM from the form.
fn launch(app: &mut App) {
    let Some(form) = &app.form else { return };
    let (reference, argv, opts) = match form.build() {
        Ok(x) => x,
        Err(e) => {
            // Keep the form open on a bad field so the value can be corrected.
            if let Some(f) = &mut app.form {
                f.error = Some(e);
            }
            return;
        }
    };
    app.form = None;
    match client::request(&Request::RunDetached { reference, argv, opts }) {
        Ok(Reply::Started { id, .. }) => app.toast(format!("started {id}"), false),
        Ok(Reply::BudgetExceeded { budget, used, requested }) => app.toast(
            format!(
                "budget: {}M used + {}M requested > {}M",
                used >> 20,
                requested >> 20,
                budget >> 20
            ),
            true,
        ),
        Ok(Reply::Error { message }) => app.toast(message, true),
        Ok(_) => app.toast("run: unexpected reply", true),
        Err(e) => app.toast(format!("run: {e}"), true),
    }
}

fn act(app: &mut App, req: Request, what: &str) {
    match client::request(&req) {
        Ok(Reply::Ok) => app.toast(format!("{what} ok"), false),
        Ok(Reply::Error { message }) => app.toast(format!("{what}: {message}"), true),
        Ok(_) => app.toast(format!("{what}: unexpected reply"), true),
        Err(e) => app.toast(format!("{what}: {e}"), true),
    }
}

fn main() -> std::io::Result<()> {
    if !client::running() {
        eprintln!("no amberd (run 'amber up')");
        std::process::exit(1);
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || poller(tx));

    let mut terminal = ratatui::init();
    let mut app = App::new();
    let mut last = Instant::now();

    let res = loop {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Snapshot(vms, b) => app.ingest(vms, b),
                Msg::Backlog(series) => app.seed(series),
                Msg::Templates(t, target) => {
                    app.templates = t;
                    app.pool_target = target;
                }
                Msg::Down(e) => {
                    app.connected = false;
                    app.err = Some(e);
                }
            }
        }

        // Only the layout knows how big the console pane is, so fit the emulator
        // to it here, before the frame that renders it.
        if app.tab == Tab::Console {
            let (rows, cols) = ui::console_pane(terminal.size()?);
            if let Some(c) = &mut app.console {
                c.fit(rows, cols);
            }
        }
        if let Err(e) = terminal.draw(|f| ui::draw(f, &app)) {
            break Err(e);
        }

        if event::poll(TICK)? {
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                // Help swallows keys: any key closes it, nothing else fires.
                if app.help {
                    app.help = false;
                    continue;
                }
                // So does the form, or typing "q" in an image name would quit.
                if let Some(form) = &mut app.form {
                    let last = FIELDS.len(); // the net toggle sits after the text fields
                    match k.code {
                        KeyCode::Esc => app.form = None,
                        KeyCode::Enter => launch(&mut app),
                        KeyCode::Tab | KeyCode::Down => {
                            form.cursor = (form.cursor + 1) % (last + 1)
                        }
                        KeyCode::BackTab | KeyCode::Up => {
                            form.cursor = (form.cursor + last) % (last + 1)
                        }
                        KeyCode::Char(' ') if form.cursor == last => form.net = !form.net,
                        KeyCode::Backspace => {
                            if let Some(f) = form.fields.get_mut(form.cursor) {
                                f.pop();
                            }
                        }
                        KeyCode::Char(c) => {
                            if let Some(f) = form.fields.get_mut(form.cursor) {
                                f.push(c);
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                // While typing, every key belongs to the guest — esc gives it back.
                if let Some(c) = &mut app.console {
                    if c.typing {
                        if k.code == KeyCode::Esc {
                            c.typing = false;
                        } else {
                            c.key(k.code, k.modifiers);
                        }
                        continue;
                    }
                }
                // A pending confirmation takes the keyboard: y does it, anything
                // else does not.
                if let Some(c) = app.confirm.take() {
                    if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                        act(&mut app, c.request, c.what);
                    } else {
                        app.toast(format!("{} cancelled", c.what), false);
                    }
                    continue;
                }
                let id = app.current().map(|v| v.id.clone());
                match k.code {
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        break Ok(())
                    }
                    KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                    KeyCode::Char('?') => app.help = true,
                    KeyCode::Char('n') => app.form = Some(Form::new()),
                    KeyCode::Tab => app.tab = app.tab.next(),
                    KeyCode::Char('i') if app.tab == Tab::Console => {
                        if let Some(c) = &mut app.console {
                            c.typing = c.keys.is_some();
                            c.scroll_by(-(SCROLLBACK as isize)); // typing means watching the live end
                        }
                    }
                    KeyCode::PageUp | KeyCode::PageDown if app.tab == Tab::Console => {
                        if let Some(t) = &mut app.console {
                            let page = 10;
                            t.scroll_by(if k.code == KeyCode::PageUp { page } else { -page });
                        }
                    }
                    KeyCode::Char('f') if app.tab == Tab::Console => {
                        if let Some(t) = &mut app.console {
                            t.scroll_by(-(SCROLLBACK as isize)); // follow the live screen again
                        }
                    }
                    KeyCode::Char('j') | KeyCode::Down => app.step(1),
                    KeyCode::Char('k') | KeyCode::Up => app.step(-1),
                    KeyCode::Char('g') | KeyCode::Home => app.selected = 0,
                    KeyCode::Char('G') | KeyCode::End => {
                        app.selected = app.vms.len().saturating_sub(1)
                    }
                    KeyCode::Char('p') => {
                        // One key toggles: the VM's own state decides the direction,
                        // so the UI never carries a mode of its own to get out of sync.
                        if let (Some(id), Some(paused)) = (id, app.current().map(|v| v.paused)) {
                            let (req, what) = if paused {
                                (Request::Resume { id }, "resume")
                            } else {
                                (Request::Pause { id }, "pause")
                            };
                            act(&mut app, req, what);
                        }
                    }
                    KeyCode::Char('x') => {
                        // Killing a VM cannot be undone, so it asks first.
                        if let Some(id) = id {
                            app.confirm = Some(Confirm {
                                question: format!("kill {id}? its state is lost"),
                                request: Request::Kill { id },
                                what: "kill",
                            });
                        }
                    }
                    KeyCode::Char('b') => {
                        // Reclaim half of what the VM currently holds — a visible
                        // effect without a prompt to type a number into.
                        if let (Some(id), Some(rss)) = (id, app.current().map(|v| v.rss_bytes)) {
                            let mib = (rss / (1024 * 1024) / 2).max(16);
                            act(&mut app, Request::Balloon { id, mib }, "balloon");
                        }
                    }
                    _ => {}
                }
            }
        }

        if last.elapsed() >= TICK {
            app.animate();
            last = Instant::now();
        }
    };

    ratatui::restore();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm(id: &str, rss: u64) -> VmInfo {
        VmInfo {
            id: id.into(),
            reference: "img".into(),
            pid: 1,
            started: 0,
            ram_bytes: 0,
            rss_bytes: rss,
            paused: false,
            ports: Vec::new(),
        }
    }

    #[test]
    fn a_command_is_split_like_a_shell_does() {
        let words = |s| split_words(s).unwrap();
        assert_eq!(words("  ls   -l "), ["ls", "-l"]);
        assert_eq!(words("sh -c 'echo \"a  b\"'"), ["sh", "-c", "echo \"a  b\""]);
        assert_eq!(words(r#"x "a 'b' \" c"d '' \ e"#), ["x", "a 'b' \" cd", "", " e"]);
        assert_eq!(words(r#"printf "a\n\"\\" 'b\n'"#), ["printf", r#"a\n"\"#, r"b\n"]);
        assert!(words("  ").is_empty());
        assert_eq!(split_words("sh -c 'oops"), None);
    }

    #[test]
    fn history_is_bounded_and_drops_dead_vms() {
        let mut app = App::new();
        for i in 0..(HISTORY as u64 + 10) {
            app.ingest(vec![vm("a", i)], (0, 0, 0, 0));
        }
        let h = &app.history["a"];
        assert_eq!(h.len(), HISTORY);
        assert_eq!(*h.last().unwrap(), HISTORY as u64 + 9); // newest kept
        assert_eq!(h[0], 10); // oldest dropped
        assert_eq!(app.fleet.len(), HISTORY);

        app.ingest(vec![vm("b", 1)], (0, 0, 0, 0));
        assert!(!app.history.contains_key("a"));
    }

    #[test]
    fn the_daemons_backlog_seeds_the_charts_once() {
        let mut app = App::new();
        app.seed(vec![("a".into(), vec![10, 20, 30]), ("b".into(), vec![5, 5])]);
        assert_eq!(app.history["a"], vec![10, 20, 30]);
        // b is shorter, so it lines up at the recent end: [_, 5, 5].
        assert_eq!(app.fleet, vec![10, 25, 35]);

        // A second backlog must not land on top of live samples.
        app.seed(vec![("c".into(), vec![1])]);
        assert!(!app.history.contains_key("c"));

        // Over-long series are trimmed to the window.
        let mut fresh = App::new();
        fresh.seed(vec![("a".into(), (0..(HISTORY as u64 + 50)).collect())]);
        assert_eq!(fresh.history["a"].len(), HISTORY);
        assert_eq!(*fresh.history["a"].last().unwrap(), HISTORY as u64 + 49);
    }

    #[test]
    fn selection_clamps_when_the_fleet_shrinks() {
        let mut app = App::new();
        app.ingest(vec![vm("a", 1), vm("b", 1), vm("c", 1)], (0, 0, 0, 0));
        app.selected = 2;
        app.ingest(vec![vm("a", 1)], (0, 0, 0, 0));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn selection_wraps_both_ways_and_is_safe_when_empty() {
        let mut app = App::new();
        app.step(1); // empty fleet: must not panic or index
        assert_eq!(app.selected, 0);
        app.ingest(vec![vm("a", 1), vm("b", 1)], (0, 0, 0, 0));
        app.step(-1);
        assert_eq!(app.selected, 1); // wrapped backwards past zero
        app.step(1);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn gauge_eases_toward_the_target_without_overshooting() {
        let mut app = App::new();
        app.budget = (1000, 500, 0, 1000); // target 0.5
        for _ in 0..200 {
            app.animate();
        }
        assert!((app.gauge - 0.5).abs() < 1e-6);
    }

    #[test]
    fn toasts_expire() {
        let mut app = App::new();
        app.toast("hi", false);
        for _ in 0..(TOAST_LIFE + 2) {
            app.animate();
        }
        assert!(app.toast.is_none());
    }
}

#[cfg(test)]
mod render_tests {
    use super::tests_support::*;
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn render(app: &App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| ui::draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Layout maths panics on undersized rects; every view must survive the
    /// small end as well as the wide one.
    #[test]
    fn every_view_renders_at_any_size() {
        for (w, h) in [(120, 40), (80, 24), (40, 12), (20, 8)] {
            for tab in Tab::ALL {
                for help in [false, true] {
                    let mut app = populated();
                    app.tab = tab;
                    app.help = help;
                    render(&app, w, h);
                    app.form = Some(Form::new());
                    render(&app, w, h);
                    app.form = None;
                    app.confirm = Some(Confirm {
                        question: "kill vm-alpha? its state is lost".into(),
                        request: Request::Kill { id: "vm-alpha".into() },
                        what: "kill",
                    });
                    render(&app, w, h);
                    render(&App::new(), w, h); // empty fleet, disconnected
                }
            }
        }
    }

    /// `cargo test -p amber-tui -- --ignored --nocapture preview` to eyeball the
    /// layout without a terminal.
    #[test]
    #[ignore]
    fn preview() {
        for tab in Tab::ALL {
            let mut app = populated();
            app.tab = tab;
            println!("{}\n", render(&app, 110, 26));
        }
        println!("{}", render(&App::new(), 110, 20));
    }

    /// End-to-end against a live daemon: attach to a running VM, type, and read
    /// the echo back. Ignored by default (needs `amber up` plus a VM running a
    /// shell); run with `cargo test -p amber-tui -- --ignored live_console`.
    #[test]
    #[ignore]
    fn live_console() {
        let id = std::env::var("AMBER_TEST_VM").unwrap_or_else(|_| "vm1".into());
        let mut c = Console::open(&id);
        c.fit(40, 120); // as a real pane would
        assert!(c.error.is_none(), "attach failed: {:?}", c.error);
        assert!(c.keys.is_some(), "no write half");

        // Type without pressing enter: the echo must show up as `pending`.
        for ch in "echo LIVE-OK".chars() {
            c.key(KeyCode::Char(ch), KeyModifiers::NONE);
        }
        let screen = |c: &Console| c.term.screen().contents();
        let mut saw_echo = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            c.drain();
            if screen(&c).contains("echo LIVE-OK") {
                saw_echo = true;
                break;
            }
        }
        assert!(saw_echo, "echo never appeared before enter; screen={:?}", screen(&c));

        // Rubbing out must shrink the line, not extend it.
        c.key(KeyCode::Backspace, KeyModifiers::NONE);
        let mut erased = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            c.drain();
            if !screen(&c).contains("echo LIVE-OK") && screen(&c).contains("echo LIVE-O") {
                erased = true;
                break;
            }
        }
        assert!(erased, "backspace did not erase; screen={:?}", screen(&c));
        c.key(KeyCode::Char('K'), KeyModifiers::NONE);

        c.key(KeyCode::Enter, KeyModifiers::NONE);
        let mut saw_output = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            c.drain();
            // The echo of the command is on one line, its output on the next.
            if screen(&c).lines().filter(|l| l.contains("LIVE-OK")).count() >= 2 {
                saw_output = true;
                break;
            }
        }
        assert!(saw_output, "command never ran; screen={:?}", screen(&c));
    }

    #[test]
    fn hub_prefixes_are_dropped_from_image_names() {
        for full in [
            "docker.io/library/alpine:3",
            "registry-1.docker.io/library/alpine:3",
            "docker.io/alpine:3",
        ] {
            assert_eq!(ui::short_ref(full), "alpine:3");
        }
        // Anything else is left alone: the registry is part of the identity.
        assert_eq!(ui::short_ref("ghcr.io/org/img:1"), "ghcr.io/org/img:1");
    }

    #[test]
    fn the_terminal_applies_escapes_instead_of_showing_them() {
        let mut t = vt100::Parser::new(NonZeroU16::new(4).unwrap(), NonZeroU16::new(20).unwrap(), 0);
        // A busybox prompt: colour, a cursor query, then text.
        t.process(b"\x1b[1;32m~ #\x1b[0m \x1b[6nls");
        assert_eq!(t.screen().contents().lines().next().unwrap(), "~ # ls");
        // Erase: back up, blank it, back up again — the deleted text must go.
        // (The blanked cell stays on the row as a space; the "s" is gone.)
        t.process(b"\x08 \x08");
        assert_eq!(t.screen().contents().lines().next().unwrap().trim_end(), "~ # l");
        // Cursor movement is executed, not printed.
        t.process(b"\r\x1b[Kdone");
        assert_eq!(t.screen().contents().lines().next().unwrap(), "done");
    }

    #[test]
    fn the_form_validates_before_it_launches() {
        let mut form = Form::new();
        assert!(form.build().is_err(), "an empty image must not launch");

        form.fields[0] = "alpine:3".into();
        form.fields[1] = "sh -c 'true'".into();
        form.fields[4] = "8080:80, 2222".into();
        let (image, argv, opts) = form.build().unwrap();
        assert_eq!(image, "alpine:3");
        assert_eq!(argv.len(), 3);
        assert_eq!(opts.ports, ["8080:80", "2222"].map(|p| p.parse::<PortMap>().unwrap()));
        assert!(!opts.no_net);

        form.net = false;
        assert!(form.build().unwrap().2.no_net);

        form.fields[2] = "99".into();
        assert!(form.build().unwrap_err().contains("1-8"));
        form.fields[2] = "two".into();
        assert!(form.build().unwrap_err().contains("not a number"));
        form.fields[2] = "2".into();
        form.fields[4] = "nope".into();
        assert!(form.build().unwrap_err().contains("bad port"));
    }

    #[test]
    fn the_console_pane_shows_the_emulated_screen() {
        let mut app = populated();
        app.tab = Tab::Console;
        app.console = Some(Console::new("vm-alpha", mpsc::channel().1));
        let c = app.console.as_mut().unwrap();
        for i in 0..40 {
            c.term.process(format!("line {i}\r\n").as_bytes());
        }
        let out = render(&app, 100, 30);
        assert!(out.contains("line 39"), "must show the live screen:\n{out}");
        assert!(out.contains("following"), "{out}");

        // Scrolling back reaches rows that have left the screen.
        let c = app.console.as_mut().unwrap();
        c.scroll_by(6);
        let out = render(&app, 100, 30);
        assert!(!out.contains("line 39"), "scrolled back must leave the live end:\n{out}");
        assert!(out.contains("line 12"), "scrollback must reach older rows:\n{out}");
        assert!(out.contains("6 lines back"), "{out}");

        // ...and f returns to the live end.
        app.console.as_mut().unwrap().scroll_by(-(SCROLLBACK as isize));
        assert!(render(&app, 100, 30).contains("line 39"));

        // The emulator grows to a big pane...
        let size = |c: &Console| {
            let (rows, cols) = c.term.screen().size();
            (rows.get(), cols.get())
        };
        let c = app.console.as_mut().unwrap();
        c.fit(40, 200);
        assert_eq!(size(c), (40, 200));
        // ...but never shrinks below what the guest assumes it has.
        c.fit(10, 40);
        assert_eq!(size(c), (24, 80));
    }

    #[test]
    fn scrolling_past_the_oldest_row_stops_there() {
        let mut app = populated();
        app.tab = Tab::Console;
        app.console = Some(Console::new("vm-alpha", mpsc::channel().1));
        let c = app.console.as_mut().unwrap();
        for i in 0..100 {
            c.term.process(format!("line {i}\r\n").as_bytes());
        }
        c.scroll_by(500);
        let oldest = c.scroll();
        assert!(oldest < 100);
        assert!(render(&app, 100, 40).contains("line 0 "));

        // One step forward moves at once, and new output does not move the view.
        let c = app.console.as_mut().unwrap();
        c.scroll_by(-1);
        assert_eq!(c.scroll(), oldest - 1);
        c.term.process(b"more\r\n");
        assert_eq!(c.scroll(), oldest);
    }

    #[test]
    fn the_table_shows_the_fleet() {
        let out = render(&populated(), 120, 30);
        assert!(out.contains("vm-alpha"), "ids must not be truncated:\n{out}");
        // The tag survives the column, because the hub prefix is dropped.
        assert!(out.contains("alpine:3"), "{out}");
        assert!(out.contains("running"), "{out}");
        assert!(out.contains("paused"), "{out}");
    }

    #[test]
    fn an_empty_fleet_shows_the_logo_and_a_hint() {
        let mut app = App::new();
        app.connected = true;
        for _ in 0..SPLASH {
            app.animate();
        }
        let out = render(&app, 100, 30);
        assert!(out.contains("amber run <image>"), "{out}");
    }
}

#[cfg(test)]
mod tests_support {
    use super::*;

    pub fn vm(id: &str, rss: u64, paused: bool) -> VmInfo {
        VmInfo {
            id: id.into(),
            reference: "docker.io/library/alpine:3".into(),
            pid: 4242,
            started: now(),
            ram_bytes: 512 * 1024 * 1024,
            rss_bytes: rss,
            paused,
            ports: vec!["8080:80".parse().unwrap()],
        }
    }

    fn now() -> u64 {
        amber_proto::now_secs().saturating_sub(90)
    }

    pub fn populated() -> App {
        let mut app = App::new();
        for i in 0..30u64 {
            app.ingest(
                vec![
                    vm("vm-alpha", 100 * 1024 * 1024 + i * 1024 * 1024, false),
                    vm("vm-beta", 300 * 1024 * 1024, true),
                ],
                (4 << 30, 1 << 30, 400 << 20, 16 << 30),
            );
        }
        for _ in 0..40 {
            app.animate();
        }
        app
    }
}
