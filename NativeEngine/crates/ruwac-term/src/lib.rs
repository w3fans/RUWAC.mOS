use alacritty_terminal::{
    Term,
    event::{Event, EventListener},
    grid::{Dimensions, Grid},
    index::{Column, Line, Point},
    term::{
        ClipboardType, Config, Osc52, TermMode,
        cell::{Cell, Flags},
    },
    vte::ansi::{Color, NamedColor, Processor},
};
use ruwac_protocol::render_cells::valid_cell;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
type Formatter = Arc<dyn Fn(&str) -> String + Sync + Send>;
/// Largest OSC 52 mouse selection a program may offer to the desktop.
pub const MAX_SELECTION: usize = 128 * 1024;
/// Fullwidth characters need a leading cell and a spacer, even in a narrow view.
pub const MIN_COLUMNS: u16 = alacritty_terminal::term::MIN_COLUMNS as u16;
#[derive(Default)]
struct Pending {
    replies: Vec<String>,
    store: Option<String>,
    clipboard: Option<String>,
    load: Option<Formatter>,
}
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Pending>>);
impl EventListener for Events {
    fn send_event(&self, e: Event) {
        let mut pending = self.0.lock().unwrap();
        match e {
            Event::PtyWrite(s) => pending.replies.push(s),
            // OSC 52 PRIMARY ("p"/"s"), e.g. a nested RUWAC client's mouse
            // selection, and CLIPBOARD ("c") writes, e.g. Claude Code's copy.
            // Both are only offers: the desktop decides whether a user gesture
            // backs them. CLIPBOARD reads are never answered.
            Event::ClipboardStore(ClipboardType::Selection, text) => pending.store = Some(text),
            Event::ClipboardStore(ClipboardType::Clipboard, text) => pending.clipboard = Some(text),
            Event::ClipboardLoad(ClipboardType::Selection, format) => pending.load = Some(format),
            _ => (),
        }
    }
}
#[derive(Clone, Copy)]
struct Size(usize, usize);
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.0
    }
    fn screen_lines(&self) -> usize {
        self.0
    }
    fn columns(&self) -> usize {
        self.1
    }
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Archive {
    pub rows: u16,
    pub cols: u16,
    pub epoch: u64,
    pub history: Vec<(String, bool)>,
    pub grid: Value,
    pub dropped_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<PrimaryArchive>,
}

impl Archive {
    /// The writer and reader apply the same bounds. Invalid live output must
    /// never replace the last readable durable checkpoint.
    pub fn validate(&self) -> std::result::Result<(), String> {
        validate_terminal_data(self.rows, self.cols, &self.history, &self.grid)?;
        if let Some(primary) = &self.primary {
            if self.grid["alternate_screen"] != true
                || primary.grid["alternate_screen"] != false
                || self.history.iter().map(|(s, _)| s.len()).sum::<usize>()
                    + primary.history.iter().map(|(s, _)| s.len()).sum::<usize>()
                    > 512 * 1024
            {
                return Err("invalid combined primary/alternate archive".into());
            }
            validate_terminal_data(primary.rows, primary.cols, &primary.history, &primary.grid)?;
        }
        Ok(())
    }
}
fn validate_terminal_data(
    rows: u16,
    cols: u16,
    history: &[(String, bool)],
    grid: &Value,
) -> std::result::Result<(), String> {
    if !ruwac_protocol::TerminalLimits::CURRENT.valid(rows, cols)
        || history.len() > 50000
        || history.iter().map(|(s, _)| s.len()).sum::<usize>() > 512 * 1024
        || history
            .iter()
            .any(|(s, _)| s.chars().any(|c| c.is_control() && c != '\t'))
    {
        return Err("invalid terminal archive dimensions/history".into());
    }
    validate_grid(grid, rows, cols)
}

/// Flat hidden-primary archive: no recursively nested buffers are accepted.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrimaryArchive {
    pub rows: u16,
    pub cols: u16,
    pub epoch: u64,
    pub history: Vec<(String, bool)>,
    pub grid: Value,
    pub dropped_lines: usize,
}
impl PrimaryArchive {
    fn from_archive(a: Archive) -> Self {
        Self {
            rows: a.rows,
            cols: a.cols,
            epoch: a.epoch,
            history: a.history,
            grid: a.grid,
            dropped_lines: a.dropped_lines,
        }
    }
    fn as_archive(&self) -> Archive {
        Archive {
            rows: self.rows,
            cols: self.cols,
            epoch: self.epoch,
            history: self.history.clone(),
            grid: self.grid.clone(),
            dropped_lines: self.dropped_lines,
            primary: None,
        }
    }
}

// Opt-in history styles use runs, never a second full cell grid. The cap is
// independent of text retention; exhausting it never drops canonical copy text.
const MAX_HISTORY_STYLE_RUNS: usize = 65_536;
#[derive(Clone, Copy, PartialEq, Eq)]
struct HistoryStyle {
    fg: Color,
    bg: Color,
    flags: Flags,
    underline: Option<Color>,
}
impl HistoryStyle {
    fn from_cell(cell: &Cell) -> Self {
        Self {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags
                & (Flags::BOLD
                    | Flags::INVERSE
                    | Flags::ITALIC
                    | Flags::DIM
                    | Flags::HIDDEN
                    | Flags::STRIKEOUT
                    | Flags::ALL_UNDERLINES),
            underline: cell.underline_color(),
        }
    }
    fn cell(self) -> Value {
        let underline = if self.flags.contains(Flags::UNDERCURL) {
            "curly"
        } else if self.flags.contains(Flags::DOUBLE_UNDERLINE) {
            "double"
        } else if self.flags.contains(Flags::DOTTED_UNDERLINE) {
            "dotted"
        } else if self.flags.contains(Flags::DASHED_UNDERLINE) {
            "dashed"
        } else if self.flags.contains(Flags::UNDERLINE) {
            "single"
        } else {
            "none"
        };
        json!(["",false,color(self.fg),color(self.bg),self.flags.contains(Flags::BOLD),
            self.flags.contains(Flags::INVERSE),{"italic":self.flags.contains(Flags::ITALIC),
            "dim":self.flags.contains(Flags::DIM),"hidden":self.flags.contains(Flags::HIDDEN),
            "strike":self.flags.contains(Flags::STRIKEOUT),"width":1,"underline":underline,
            "underline_color":self.underline.map(color)}])
    }
}
struct HistoryRun {
    byte: usize,
    style: HistoryStyle,
}

/// Immutable, bounded canonical copy view, independent of later output/resize.
pub struct HistorySnapshot {
    pub rows: Vec<(String, bool)>,
    pub bytes: usize,
    pub cols: u16,
    pub epoch: u64,
    pub dropped: usize,
    pub cursor: (usize, usize),
    pub alternate: bool,
    pub buffer: &'static str,
    styles: Option<Vec<Vec<HistoryRun>>>,
    styles_truncated: bool,
}
impl HistorySnapshot {
    pub fn metadata(&self) -> Value {
        let mut value = json!({"epoch":self.epoch,"total_lines":self.rows.len(),"cols":self.cols,
            "text_bytes":self.bytes,"dropped_lines":self.dropped,"cursor_row":self.cursor.0,"cursor_col":self.cursor.1,
            "alternate_screen":self.alternate,"buffer":self.buffer});
        if self.styles.is_some() {
            value["style_encoding"] = json!("runs-v1");
            value["styles_truncated"] = json!(self.styles_truncated);
        }
        value
    }
    pub fn page(&self, offset: usize, lines: usize) -> Value {
        let mut text = String::new();
        let mut rows = Vec::new();
        let mut wrapped = Vec::new();
        let mut style_bytes = 0;
        for (row, wrap) in self
            .rows
            .iter()
            .skip(offset.min(self.rows.len()))
            .take(lines.min(500))
        {
            if text.len() + row.len() + 1 > 128 * 1024 {
                break;
            }
            let index = offset.min(self.rows.len()) + rows.len();
            let mut value = json!({"text":row,"wrapped":wrap});
            if let Some(styles) = &self.styles {
                let runs = styles[index]
                    .iter()
                    .map(|r| json!([r.byte, r.style.cell()]))
                    .collect::<Vec<_>>();
                let bytes = serde_json::to_vec(&runs).unwrap().len();
                // One dense row is bounded by terminal columns. Keep pages
                // bounded too, while guaranteeing at least one row of progress.
                if style_bytes + bytes > 128 * 1024 && !rows.is_empty() {
                    break;
                }
                style_bytes += bytes;
                value["styles"] = json!(runs);
            }
            text.push_str(row);
            if !wrap {
                text.push('\n');
            }
            wrapped.push(*wrap);
            rows.push(value);
        }
        let mut result = self.metadata();
        result["offset"] = json!(offset);
        result["next_offset"] = json!(offset.saturating_add(rows.len()));
        result["text"] = json!(text);
        result["rows"] = json!(rows);
        result["wrapped"] = json!(wrapped);
        result
    }
}

// History row tokens point into the previous immutable primary checkpoint.
// Widening or reusing a grid row clears its token before mutation.
struct CheckpointHistory<'a> {
    epoch: u64,
    previous: Option<(u64, &'a [(String, bool)])>,
}

fn checkpoint_epoch_token(epoch: u64) -> Option<u64> {
    // Reserve zero for rows without a token. Never recycle an epoch token.
    (epoch < (u64::MAX >> 16)).then(|| (epoch + 1) << 16)
}

impl<'a> CheckpointHistory<'a> {
    fn new(epoch: u64, previous: Option<&'a Archive>) -> Option<Self> {
        let epoch = checkpoint_epoch_token(epoch)?;
        let previous = previous.and_then(|archive| {
            let previous_epoch = checkpoint_epoch_token(archive.epoch)?;
            if previous_epoch >= epoch {
                return None;
            }
            let history = match &archive.primary {
                Some(primary) => &primary.history,
                None if archive.grid["alternate_screen"] != true => &archive.history,
                None => return None,
            };
            Some((previous_epoch, history.as_slice()))
        });
        Some(Self { epoch, previous })
    }

    fn row(&self, token: u64) -> Option<&(String, bool)> {
        let (epoch, history) = self.previous?;
        if token & !u64::from(u16::MAX) != epoch {
            return None;
        }
        let offset = usize::from(token as u16) + 1;
        history.get(history.len().checked_sub(offset)?)
    }
}

pub struct Terminal {
    archived: Option<Archive>,
    term: Term<Events>,
    parser: Processor,
    events: Events,
    selection_serial: u64,
    selection: Option<(u64, String)>,
    clipboard: Option<(u64, String)>,
    selection_request: Option<(u64, Formatter)>,
    pub rows: u16,
    pub cols: u16,
    pub history_epoch: u64,
}
impl Terminal {
    pub fn new(rows: u16, cols: u16) -> Self {
        let cols = cols.max(MIN_COLUMNS);
        let events = Events::default();
        let config = Config {
            scrolling_history: history_limit(cols),
            osc52: Osc52::CopyPaste,
            ..Config::default()
        };
        let term = Term::new(config, &Size(rows as usize, cols as usize), events.clone());
        Self {
            archived: None,
            term,
            parser: Processor::new(),
            events,
            selection_serial: 0,
            selection: None,
            selection_request: None,
            clipboard: None,
            rows,
            cols,
            history_epoch: 0,
        }
    }
    pub fn feed(&mut self, b: &[u8]) -> Vec<String> {
        if self.archived.is_some() {
            return Vec::new();
        }
        self.history_epoch = self.history_epoch.wrapping_add(1);
        self.parser.advance(&mut self.term, b);
        let (replies, store, clipboard, load) = {
            let mut pending = self.events.0.lock().unwrap();
            (
                std::mem::take(&mut pending.replies),
                pending.store.take(),
                pending.clipboard.take(),
                pending.load.take(),
            )
        };
        let acceptable =
            |t: &String| !t.is_empty() && t.len() <= MAX_SELECTION && !t.contains('\0');
        if let Some(text) = store.filter(acceptable) {
            self.selection_serial += 1;
            self.selection = Some((self.selection_serial, text));
        }
        if let Some(text) = clipboard.filter(acceptable) {
            self.selection_serial += 1;
            self.clipboard = Some((self.selection_serial, text));
        }
        if let Some(format) = load {
            self.selection_serial += 1;
            self.selection_request = Some((self.selection_serial, format));
        }
        replies
    }
    /// Serials of the latest OSC 52 PRIMARY offer and read request.
    pub fn selection_serials(&self) -> (Option<u64>, Option<u64>) {
        (
            self.selection.as_ref().map(|(n, _)| *n),
            self.selection_request.as_ref().map(|(n, _)| *n),
        )
    }
    /// Serial of the latest OSC 52 CLIPBOARD write offered by the program.
    pub fn clipboard_serial(&self) -> Option<u64> {
        self.clipboard.as_ref().map(|(n, _)| *n)
    }
    pub fn clipboard_offer(&self, serial: u64) -> Option<&str> {
        self.clipboard
            .as_ref()
            .filter(|(n, _)| *n == serial)
            .map(|(_, t)| t.as_str())
    }
    pub fn selection_offer(&self, serial: u64) -> Option<&str> {
        self.selection
            .as_ref()
            .filter(|(n, _)| *n == serial)
            .map(|(_, t)| t.as_str())
    }
    pub fn selection_accepts_pending(&self, serial: u64) -> bool {
        self.selection_request
            .as_ref()
            .is_some_and(|(current, format)| {
                *current == serial && format("").starts_with("\x1b]52;r;")
            })
    }

    /// Inform a RUWAC client that an authorized PRIMARY read is in progress.
    pub fn selection_pending(&self, serial: u64) -> Option<&'static str> {
        self.selection_accepts_pending(serial)
            .then_some("\x1b]52;r;!\x07")
    }

    /// The program's OSC 52 answer for one outstanding read request.
    pub fn selection_reply(&mut self, serial: u64, text: &str) -> Option<String> {
        if self
            .selection_request
            .as_ref()
            .is_none_or(|(n, _)| *n != serial)
        {
            return None;
        }
        let (_, format) = self.selection_request.take()?;
        Some(format(text))
    }
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let cols = cols.max(MIN_COLUMNS);
        self.history_epoch = self.history_epoch.wrapping_add(1);
        self.rows = rows;
        self.cols = cols;
        if self.archived.is_some() {
            return;
        }
        self.term.set_options(Config {
            scrolling_history: history_limit(cols),
            osc52: Osc52::CopyPaste,
            ..Config::default()
        });
        self.term.resize(Size(rows as usize, cols as usize))
    }
    pub fn reset_input_modes(&mut self) {
        self.feed(
            b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b[?1049l\x1b[0m",
        );
    }
    pub fn sgr_mouse(&self) -> bool {
        self.archived.is_none() && self.term.mode().contains(TermMode::SGR_MOUSE)
    }
    pub fn mouse(&self) -> bool {
        self.archived.is_none()
            && self.term.mode().intersects(
                TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION,
            )
    }
    pub fn paste(&self) -> bool {
        self.archived.is_none() && self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }
    /// Persist canonical cells/text, never raw terminal escape sequences or input.
    /// Each pane gets a bounded tail; truncation is explicit on restored history.
    pub fn archive(&self) -> Archive {
        self.archive_encoded(false, None)
    }
    /// Compact durable grids; canonical state and the public render format stay unchanged.
    pub fn checkpoint_archive(&self) -> Archive {
        self.archive_encoded(true, None)
    }
    /// Reuse rows from the previous checkpoint of this terminal.
    pub fn checkpoint_archive_reusing(&self, previous: Option<&Archive>) -> Archive {
        self.archive_encoded(true, CheckpointHistory::new(self.history_epoch, previous))
    }
    fn archive_encoded(&self, compact: bool, reuse: Option<CheckpointHistory<'_>>) -> Archive {
        if let Some(a) = &self.archived {
            let mut archive = a.clone();
            archive.epoch = self.history_epoch;
            if !compact {
                expand_grid(&mut archive.grid);
                if let Some(primary) = archive.primary.as_mut() {
                    expand_grid(&mut primary.grid);
                }
            }
            return archive;
        }
        let alternate = self.term.mode().contains(TermMode::ALT_SCREEN);
        let mut active = self.archive_grid_with_history(
            self.term.grid(),
            alternate,
            512 * 1024,
            compact,
            if alternate { None } else { reuse.as_ref() },
        );
        if alternate {
            // Read the actual hidden canonical grid; no buffer swap, parser replay
            // or second live model. The text budget is shared by both buffers.
            let used = active
                .history
                .iter()
                .map(|(row, _)| row.len())
                .sum::<usize>();
            let primary = self.archive_grid_with_history(
                self.term.primary_grid(),
                false,
                (512_usize * 1024).saturating_sub(used),
                compact,
                reuse.as_ref(),
            );
            active.primary = Some(PrimaryArchive::from_archive(primary));
        }
        active
    }
    pub fn primary_available(&self) -> bool {
        self.archived
            .as_ref()
            .is_none_or(|a| a.grid["alternate_screen"] != true || a.primary.is_some())
    }
    pub fn primary_archive(&self) -> Option<Archive> {
        if let Some(a) = &self.archived {
            let mut value = if a.grid["alternate_screen"] == true {
                a.primary.as_ref()?.as_archive()
            } else {
                a.clone()
            };
            expand_grid(&mut value.grid);
            return Some(value);
        }
        Some(self.archive_grid(self.term.primary_grid(), false, 512 * 1024))
    }
    fn archive_grid(&self, g: &Grid<Cell>, alternate: bool, budget: usize) -> Archive {
        self.archive_grid_encoded(g, alternate, budget, false)
    }
    fn archive_grid_encoded(
        &self,
        g: &Grid<Cell>,
        alternate: bool,
        budget: usize,
        compact: bool,
    ) -> Archive {
        self.archive_grid_with_history(g, alternate, budget, compact, None)
    }
    fn archive_grid_with_history(
        &self,
        g: &Grid<Cell>,
        alternate: bool,
        budget: usize,
        compact: bool,
        reuse: Option<&CheckpointHistory<'_>>,
    ) -> Archive {
        let top = g.topmost_line().0;
        let bottom = g.bottommost_line().0;
        let mut history = Vec::new();
        let mut bytes = 0usize;
        // Reuse scratch storage while visiting history. The retained rows below
        // still own only their text, so blank/short rows do not retain a full
        // terminal-width allocation in every checkpoint.
        let mut row = String::with_capacity(self.cols as usize);
        for r in (top..=bottom).rev().take(50000) {
            let cells = &g[Line(r)];
            let rows = reuse.filter(|_| r < 0);
            let prior = rows.and_then(|reuse| reuse.row(cells.checkpoint_token()));
            let (text, wrap) = if let Some((text, wrap)) = prior {
                (text.as_str(), *wrap)
            } else {
                row.clear();
                for cell in &cells[..Column(self.cols as usize)] {
                    if !cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        row.push(if cell.c == '\t' { ' ' } else { cell.c });
                        if let Some(z) = cell.zerowidth() {
                            row.extend(z.iter());
                        }
                    }
                }
                let wrap = cells[Column(self.cols as usize - 1)]
                    .flags
                    .contains(Flags::WRAPLINE);
                (if wrap { row.as_str() } else { row.trim_end() }, wrap)
            };
            if bytes + text.len() > budget {
                break;
            }
            bytes += text.len();
            if let Some(rows) = rows {
                cells.set_checkpoint_token(rows.epoch | history.len() as u64);
            }
            history.push((text.to_owned(), wrap));
        }
        history.reverse();
        Archive {
            rows: self.rows,
            cols: self.cols,
            epoch: self.history_epoch,
            dropped_lines: (bottom - top + 1) as usize - history.len(),
            history,
            grid: self.grid_encoded(g, alternate, compact),
            primary: None,
        }
    }
    pub fn freeze_history(&self) -> HistorySnapshot {
        self.freeze_buffer(false, false).unwrap()
    }
    pub fn freeze_primary_history(&self) -> Option<HistorySnapshot> {
        self.freeze_buffer(true, false)
    }
    pub fn freeze_styled_history(&self, primary: bool) -> Option<HistorySnapshot> {
        self.freeze_buffer(primary, true)
    }
    fn freeze_buffer(&self, primary: bool, styled: bool) -> Option<HistorySnapshot> {
        let selected;
        let archived = if primary {
            if let Some(a) = &self.archived {
                selected = if a.grid["alternate_screen"] == true {
                    a.primary.as_ref()?.as_archive()
                } else {
                    a.clone()
                };
                Some(&selected)
            } else {
                None
            }
        } else {
            self.archived.as_ref()
        };
        if let Some(a) = archived {
            let cursor = a.history.len().saturating_sub(a.rows as usize)
                + a.grid["cursor"]["row"].as_u64().unwrap_or(0) as usize;
            return Some(HistorySnapshot {
                styles: None,
                styles_truncated: false,
                rows: a.history.clone(),
                bytes: a.history.iter().map(|(s, _)| s.len() + 1).sum(),
                cols: a.cols,
                epoch: self.history_epoch,
                dropped: a.dropped_lines,
                cursor: (
                    cursor,
                    a.grid["cursor"]["col"].as_u64().unwrap_or(0) as usize,
                ),
                alternate: a.grid["alternate_screen"] == true,
                buffer: if primary { "primary" } else { "active" },
            });
        }
        let g = if primary {
            self.term.primary_grid()
        } else {
            self.term.grid()
        };
        let top = g.topmost_line().0;
        let bottom = g.bottommost_line().0;
        let total = (bottom - top + 1) as usize;
        let mut rows = Vec::new();
        let mut bytes = 0;
        let mut styles = styled.then(Vec::new);
        let mut style_runs = 0;
        let mut styles_truncated = false;
        'history: for r in (top..=bottom).rev().take(50000) {
            let mut row = String::new();
            let mut runs = Vec::new();
            let mut previous = HistoryStyle::from_cell(&Cell::default());
            for c in 0..self.cols as usize {
                let cell = &g[Point::new(Line(r), Column(c))];
                if !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    if styled && !styles_truncated {
                        let style = HistoryStyle::from_cell(cell);
                        if style != previous {
                            runs.push(HistoryRun {
                                byte: row.len(),
                                style,
                            });
                            previous = style;
                        }
                    }
                    for ch in std::iter::once(if cell.c == '\t' { ' ' } else { cell.c })
                        .chain(cell.zerowidth().into_iter().flat_map(|z| z.iter().copied()))
                    {
                        if row.len() + ch.len_utf8()
                            > (8 * 1024 * 1024 - bytes).min(128 * 1024) + self.cols as usize * 4
                        {
                            break 'history;
                        }
                        row.push(ch);
                    }
                }
            }
            let wrap = g[Point::new(Line(r), Column(self.cols as usize - 1))]
                .flags
                .contains(Flags::WRAPLINE);
            if !wrap {
                // Match the visible cells used to bind a native selection.
                row.truncate(row.trim_end_matches(' ').len());
            }
            if row.len() + 1 > 128 * 1024 || bytes + row.len() + 1 > 8 * 1024 * 1024 {
                break;
            }
            row.shrink_to_fit();
            bytes += row.len() + 1;
            if let Some(styles) = &mut styles {
                runs.retain(|r| r.byte < row.len());
                if style_runs + runs.len() > MAX_HISTORY_STYLE_RUNS {
                    styles_truncated = true;
                    runs.clear();
                }
                style_runs += runs.len();
                runs.shrink_to_fit();
                styles.push(runs);
            }
            rows.push((row, wrap));
        }
        rows.reverse();
        if let Some(styles) = &mut styles {
            styles.reverse();
        }
        let dropped = total - rows.len();
        Some(HistorySnapshot {
            styles,
            styles_truncated,
            rows,
            bytes,
            cols: self.cols,
            epoch: self.history_epoch,
            dropped,
            cursor: (
                ((g.cursor.point.line.0 - top).max(0) as usize).saturating_sub(dropped),
                g.cursor.point.column.0,
            ),
            alternate: !primary && self.term.mode().contains(TermMode::ALT_SCREEN),
            buffer: if primary { "primary" } else { "active" },
        })
    }
    pub fn restore(mut a: Archive) -> std::result::Result<Self, String> {
        a.validate()?;
        if let Some(primary) = a.primary.as_mut() {
            for (row, _) in &mut primary.history {
                *row = row.replace('\t', " ");
            }
        }
        // Legacy checkpoints contain the tab placeholder plus already expanded cells.
        // One blank cell preserves displayed columns without expanding it twice.
        for (row, _) in &mut a.history {
            *row = row.replace('\t', " ");
        }
        let mut term = Self::new(a.rows, a.cols);
        term.history_epoch = a.epoch.wrapping_add(1);
        term.archived = Some(a);
        Ok(term)
    }
    pub fn capture(&self, lines: usize) -> String {
        self.capture_buffer(lines, false).unwrap()
    }
    pub fn capture_primary(&self, lines: usize) -> Option<String> {
        self.capture_buffer(lines, true)
    }
    /// Non-sizing capture with SGR styles only. Historical checkpoint text has no retained styles.
    /// Bound ANSI responses to 64 KiB, retaining complete newest rows.
    pub fn capture_ansi(&self, lines: usize, primary: bool) -> Option<String> {
        if self.archived.is_some() {
            let text = self.capture_buffer(lines, primary)?;
            let mut bytes = 0;
            let mut rows = Vec::new();
            for line in text.lines().rev() {
                if bytes + line.len() + 1 > 65536 {
                    break;
                }
                rows.push(format!("{line}\n"));
                bytes += line.len() + 1;
            }
            rows.reverse();
            return Some(rows.concat());
        }
        let g = if primary {
            self.term.primary_grid()
        } else {
            self.term.grid()
        };
        let bottom = g.bottommost_line().0;
        let start = (bottom + 1 - lines as i32).max(g.topmost_line().0);
        let mut rows = Vec::new();
        let mut bytes = 0;
        for r in (start..=bottom).rev() {
            let last = (0..self.cols as usize).rfind(|&c| {
                let cell = &g[Point::new(Line(r), Column(c))];
                (cell.c != ' '
                    || cell.bg != Color::Named(NamedColor::Background)
                    || cell.flags.contains(Flags::INVERSE))
                    && !cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            });
            let mut row = String::new();
            let mut previous = String::new();
            let mut previous_style = None;
            if let Some(last) = last {
                for c in 0..=last {
                    let cell = &g[Point::new(Line(r), Column(c))];
                    if cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        continue;
                    }
                    let style = (cell.fg, cell.bg, cell.flags);
                    if previous_style != Some(style) {
                        let sgr = capture_sgr(cell);
                        if sgr != previous {
                            row.push_str(&sgr);
                            previous = sgr;
                        }
                        previous_style = Some(style);
                    }
                    row.push(if cell.c.is_control() { ' ' } else { cell.c });
                    if let Some(z) = cell.zerowidth() {
                        row.extend(z.iter().filter(|c| !c.is_control()));
                    }
                }
                row.push_str("\x1b[0m");
            }
            row.push('\n');
            if bytes + row.len() > 65536 {
                break;
            }
            bytes += row.len();
            rows.push(row);
        }
        rows.reverse();
        Some(rows.concat())
    }
    fn capture_buffer(&self, lines: usize, primary: bool) -> Option<String> {
        let selected;
        let archived = if primary {
            if let Some(a) = &self.archived {
                selected = if a.grid["alternate_screen"] == true {
                    a.primary.as_ref()?.as_archive()
                } else {
                    a.clone()
                };
                Some(&selected)
            } else {
                None
            }
        } else {
            self.archived.as_ref()
        };
        if let Some(a) = archived {
            return Some(
                a.history
                    .iter()
                    .skip(a.history.len().saturating_sub(lines))
                    .map(|(s, _)| format!("{}\n", s.trim_end()))
                    .collect(),
            );
        }
        let g = if primary {
            self.term.primary_grid()
        } else {
            self.term.grid()
        };
        let bottom = g.bottommost_line().0;
        let start = (bottom + 1 - lines as i32).max(g.topmost_line().0);
        let mut out = String::new();
        for r in start..=bottom {
            let mut row = String::new();
            for c in 0..self.cols as usize {
                let cell = &g[Point::new(Line(r), Column(c))];
                if !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    row.push(if cell.c == '\t' { ' ' } else { cell.c });
                    if let Some(z) = cell.zerowidth() {
                        row.extend(z.iter())
                    }
                }
            }
            out.push_str(row.trim_end());
            out.push('\n');
        }
        Some(out)
    }
    pub fn history_page(&self, offset: usize, lines: usize) -> Value {
        self.history_buffer_page(offset, lines, false).unwrap()
    }
    pub fn primary_history_page(&self, offset: usize, lines: usize) -> Option<Value> {
        self.history_buffer_page(offset, lines, true)
    }
    fn history_buffer_page(&self, offset: usize, lines: usize, primary: bool) -> Option<Value> {
        let selected;
        let archived = if primary {
            if let Some(a) = &self.archived {
                selected = if a.grid["alternate_screen"] == true {
                    a.primary.as_ref()?.as_archive()
                } else {
                    a.clone()
                };
                Some(&selected)
            } else {
                None
            }
        } else {
            self.archived.as_ref()
        };
        if let Some(a) = archived {
            let mut text = String::new();
            let mut wrapped = Vec::new();
            let mut rows = Vec::new();
            for (row, wrap) in a
                .history
                .iter()
                .skip(offset.min(a.history.len()))
                .take(lines.min(500))
            {
                if text.len() + row.len() + 1 > 128 * 1024 {
                    break;
                }
                text.push_str(row);
                if !wrap {
                    text.push('\n');
                }
                wrapped.push(*wrap);
                rows.push(json!({"text":row,"wrapped":wrap}));
            }
            return Some(
                json!({"text":text,"offset":offset,"next_offset":offset.saturating_add(wrapped.len()),"epoch":self.history_epoch,"total_lines":a.history.len(),"wrapped":wrapped,"rows":rows,"alternate_screen":a.grid["alternate_screen"] == true,"restored":true,"dropped_lines":a.dropped_lines,"buffer":if primary {"primary"}else{"active"}}),
            );
        }
        let g = if primary {
            self.term.primary_grid()
        } else {
            self.term.grid()
        };
        let start = g.topmost_line().0;
        let bottom = g.bottommost_line().0;
        let total = (bottom - start + 1) as usize;
        let mut text = String::new();
        let mut count = 0;
        let mut wrapped = Vec::new();
        let mut rows = Vec::new();
        for r in (start + offset.min(total) as i32)..=bottom {
            if count >= lines.min(500) {
                break;
            }
            let mut row = String::new();
            for c in 0..self.cols as usize {
                let cell = &g[Point::new(Line(r), Column(c))];
                if !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    row.push(if cell.c == '\t' { ' ' } else { cell.c });
                    if let Some(z) = cell.zerowidth() {
                        row.extend(z.iter());
                    }
                }
            }
            let wrap = g[Point::new(Line(r), Column(self.cols as usize - 1))]
                .flags
                .contains(Flags::WRAPLINE);
            let row = if wrap {
                row.as_str()
            } else {
                row.trim_end_matches(' ')
            };
            if text.len() + row.len() + 1 > 128 * 1024 {
                break;
            }
            text.push_str(row);
            if !wrap {
                text.push('\n');
            }
            wrapped.push(wrap);
            rows.push(json!({"text":row,"wrapped":wrap}));
            count += 1;
        }
        Some(
            json!({"text":text,"offset":offset,"next_offset":offset.saturating_add(count),"epoch":self.history_epoch,"total_lines":total,"wrapped":wrapped,"rows":rows,"alternate_screen":!primary && self.term.mode().contains(TermMode::ALT_SCREEN),"buffer":if primary {"primary"}else{"active"}}),
        )
    }
    pub fn snapshot(&self) -> Value {
        if let Some(a) = &self.archived {
            let mut grid = a.grid.clone();
            expand_grid(&mut grid);
            // Restored cells are cropped/padded rather than reflowed. Wraps
            // only describe their original column width.
            if let Some(wrapped) = grid.get_mut("wrapped").and_then(Value::as_array_mut) {
                if self.cols as u64 != a.grid["cols"].as_u64().unwrap() {
                    wrapped.fill(json!(false));
                }
                wrapped.truncate(self.rows as usize);
                wrapped.resize(self.rows as usize, json!(false));
            }
            let blank = json!([" ", false, 256, 257, false, false]);
            let cells = grid["cells"].as_array_mut().unwrap();
            cells.truncate(self.rows as usize);
            cells.resize_with(self.rows as usize, || json!([]));
            for row in cells {
                let row = row.as_array_mut().unwrap();
                row.truncate(self.cols as usize);
                row.resize(self.cols as usize, blank.clone());
            }
            grid["rows"] = json!(self.rows);
            grid["cols"] = json!(self.cols);
            grid["cursor"]["visible"] = json!(false);
            for mode in [
                "mouse",
                "mouse_drag",
                "mouse_motion",
                "mouse_sgr",
                "application_cursor",
                "bracketed_paste",
            ] {
                grid[mode] = json!(false);
            }
            grid["restored"] = json!(true);
            return grid;
        }
        self.snapshot_grid(
            self.term.grid(),
            self.term.mode().contains(TermMode::ALT_SCREEN),
        )
    }
    /// Optional wire encoding; canonical snapshots and archive behavior stay plain.
    pub fn render_snapshot(&self, compact: bool) -> Value {
        if !compact || self.archived.is_some() {
            return self.snapshot();
        }
        self.grid_encoded(
            self.term.grid(),
            self.term.mode().contains(TermMode::ALT_SCREEN),
            true,
        )
    }
    /// Export only live OSC 8 ranges. Archive and cell-palette formats stay separate.
    pub fn visible_links(&self) -> Vec<Value> {
        if self.archived.is_some() {
            return Vec::new();
        }
        let grid = self.term.grid();
        let mut links = Vec::new();
        for row in 0..self.rows as usize {
            let mut col = 0;
            while col < self.cols as usize {
                let Some(link) = grid[Point::new(Line(row as i32), Column(col))].hyperlink() else {
                    col += 1;
                    continue;
                };
                let start = col;
                col += 1;
                while col < self.cols as usize
                    && grid[Point::new(Line(row as i32), Column(col))]
                        .hyperlink()
                        .as_ref()
                        == Some(&link)
                {
                    col += 1;
                }
                if link.uri().len() <= 2048 {
                    links.push(json!([row, start, col, link.uri()]));
                    if links.len() == 256 {
                        return links;
                    }
                }
            }
        }
        links
    }
    fn snapshot_grid(&self, g: &Grid<Cell>, alternate: bool) -> Value {
        self.grid_encoded(g, alternate, false)
    }
    fn grid_encoded(&self, g: &Grid<Cell>, alternate: bool, compact: bool) -> Value {
        let mut palette = Vec::new();
        let mut keys = std::collections::HashMap::new();
        let mut previous = None;
        let mut rows = Vec::with_capacity(self.rows as usize);
        for r in 0..self.rows as usize {
            let mut cells = Vec::with_capacity(self.cols as usize);
            for c in 0..self.cols as usize {
                let cell = &g[Point::new(Line(r as i32), Column(c))];
                let combining = cell.zerowidth().unwrap_or_default();
                // A palette hit can borrow the terminal cell. Build owned UTF-8
                // only for plain output or the first instance of a palette entry.
                let key = compact.then(|| {
                    (
                        cell.c,
                        combining,
                        packed_color(cell.fg),
                        packed_color(cell.bg),
                        cell.flags.bits(),
                        cell.underline_color().map(packed_color),
                    )
                });
                if let Some(key) = key {
                    // Consecutive cells often share a glyph and style, especially
                    // in blank space. Use the same key as the full dictionary.
                    if let Some((last, index)) = previous
                        && last == key
                    {
                        cells.push(Value::from(index));
                        continue;
                    }
                    if let Some(&index) = keys.get(&key) {
                        previous = Some((key, index));
                        cells.push(Value::from(index));
                        continue;
                    }
                }
                let mut s = cell.c.to_string();
                s.extend(combining);
                let mut value = json!([
                    s,
                    cell.flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER),
                    color(cell.fg),
                    color(cell.bg),
                    cell.flags.contains(Flags::BOLD),
                    cell.flags.contains(Flags::INVERSE)
                ]);
                let extended = cell.flags.intersects(
                    Flags::ITALIC
                        | Flags::DIM
                        | Flags::HIDDEN
                        | Flags::STRIKEOUT
                        | Flags::ALL_UNDERLINES
                        | Flags::WIDE_CHAR,
                ) || cell.underline_color().is_some();
                if extended {
                    let underline = if cell.flags.contains(Flags::UNDERCURL) {
                        "curly"
                    } else if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
                        "double"
                    } else if cell.flags.contains(Flags::DOTTED_UNDERLINE) {
                        "dotted"
                    } else if cell.flags.contains(Flags::DASHED_UNDERLINE) {
                        "dashed"
                    } else if cell.flags.contains(Flags::UNDERLINE) {
                        "single"
                    } else {
                        "none"
                    };
                    value.as_array_mut().unwrap().push(json!({
                        "italic":cell.flags.contains(Flags::ITALIC),"dim":cell.flags.contains(Flags::DIM),
                        "hidden":cell.flags.contains(Flags::HIDDEN),"strike":cell.flags.contains(Flags::STRIKEOUT),
                        "width":if cell.flags.contains(Flags::WIDE_CHAR) {2} else {1},
                        "underline":underline,"underline_color":cell.underline_color().map(color)
                    }));
                }
                if let Some(key) = key {
                    let index = palette.len();
                    keys.insert(key, index);
                    previous = Some((key, index));
                    palette.push(value);
                    cells.push(Value::from(index));
                } else {
                    cells.push(value);
                }
            }
            rows.push(Value::Array(cells))
        }
        let mut value = json!({"rows":self.rows,"cols":self.cols,"cursor":{"row":g.cursor.point.line.0,"col":g.cursor.point.column.0,"visible":self.term.mode().contains(TermMode::SHOW_CURSOR)},"mouse":self.mouse(),"mouse_drag":self.term.mode().contains(TermMode::MOUSE_DRAG),"mouse_motion":self.term.mode().contains(TermMode::MOUSE_MOTION),"mouse_sgr":self.term.mode().contains(TermMode::SGR_MOUSE),"alternate_screen":alternate,"application_cursor":self.term.mode().contains(TermMode::APP_CURSOR),"bracketed_paste":self.paste()});
        value["wrapped"] = json!(
            (0..self.rows as i32)
                .map(
                    |row| g[Point::new(Line(row), Column(self.cols as usize - 1))]
                        .flags
                        .contains(Flags::WRAPLINE)
                )
                .collect::<Vec<_>>()
        );
        if compact {
            let mostly_unique = palette.len() > self.rows as usize * self.cols as usize / 2;
            value["cell_encoding"] = json!("palette-v1");
            value["cell_palette"] = Value::Array(palette);
            value["cell_indices"] = Value::Array(rows);
            // Dictionaries are counterproductive for mostly unique cells.
            // Preserve the prior plain encoding in that case.
            if mostly_unique {
                expand_grid(&mut value);
            }
        } else {
            value["cells"] = Value::Array(rows);
        }
        value
    }
}
fn packed_color(c: Color) -> u32 {
    match c {
        Color::Spec(rgb) => {
            0x1000000 | ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32
        }
        Color::Indexed(i) => i as u32,
        Color::Named(n) => n as u32,
    }
}
fn validate_grid(grid: &Value, rows: u16, cols: u16) -> std::result::Result<(), String> {
    if grid["rows"] != rows || grid["cols"] != cols {
        return Err("invalid terminal archive grid".into());
    }
    if let Some(wrapped) = grid.get("wrapped") {
        if !wrapped
            .as_array()
            .is_some_and(|v| v.len() == rows as usize && v.iter().all(Value::is_boolean))
        {
            return Err("invalid terminal wrap metadata".into());
        }
    }
    if grid.get("cell_encoding").is_some() {
        if grid["cell_encoding"] != "palette-v1" || grid.get("cells").is_some() {
            return Err("invalid cell encoding".into());
        }
        let palette = grid["cell_palette"].as_array().ok_or("invalid palette")?;
        if palette.is_empty()
            || palette.len() > rows as usize * cols as usize
            || !palette.iter().all(valid_cell)
        {
            return Err("invalid palette cells".into());
        }
        let indices = grid["cell_indices"]
            .as_array()
            .ok_or("invalid palette rows")?;
        if indices.len() != rows as usize
            || !indices.iter().all(|row| {
                row.as_array().is_some_and(|r| {
                    r.len() == cols as usize
                        && r.iter()
                            .all(|i| i.as_u64().is_some_and(|i| i < palette.len() as u64))
                })
            })
        {
            return Err("invalid palette indices".into());
        }
    } else {
        if grid.get("cell_palette").is_some() || grid.get("cell_indices").is_some() {
            return Err("ambiguous cell encoding".into());
        }
        let matrix = grid["cells"].as_array().ok_or("invalid cells")?;
        if matrix.len() != rows as usize
            || !matrix.iter().all(|row| {
                row.as_array()
                    .is_some_and(|r| r.len() == cols as usize && r.iter().all(valid_cell))
            })
        {
            return Err("invalid terminal archive cells".into());
        }
    }
    Ok(())
}
/// Used only after the bounded palette was validated, when a renderer requests
/// its existing canonical six-field cell tuples. History reads avoid expansion.
fn expand_grid(grid: &mut Value) {
    if grid["cell_encoding"] != "palette-v1" {
        return;
    }
    let palette = grid["cell_palette"].as_array().unwrap();
    let rows: Vec<Vec<Value>> = grid["cell_indices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_array()
                .unwrap()
                .iter()
                .map(|i| palette[i.as_u64().unwrap() as usize].clone())
                .collect()
        })
        .collect();
    let object = grid.as_object_mut().unwrap();
    object.remove("cell_encoding");
    object.remove("cell_palette");
    object.remove("cell_indices");
    object.insert("cells".into(), json!(rows));
}
fn history_limit(cols: u16) -> usize {
    let lines = std::env::var("RUWAC_SCROLLBACK_LINES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50000)
        .clamp(2000, 1000000);
    let budget = std::env::var("RUWAC_SCROLLBACK_MIB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(256)
        .clamp(8, 512)
        * 1024
        * 1024;
    lines
        .min(
            budget
                / (cols.max(1) as usize
                    * std::mem::size_of::<alacritty_terminal::term::cell::Cell>()),
        )
        .max(1)
}
fn capture_sgr(cell: &Cell) -> String {
    let mut codes = vec!["0".to_string()];
    for (flag, code) in [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::ALL_UNDERLINES, "4"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ] {
        if cell.flags.intersects(flag) {
            codes.push(code.into());
        }
    }
    for (color, foreground) in [(cell.fg, true), (cell.bg, false)] {
        let prefix = if foreground { 38 } else { 48 };
        match color {
            Color::Spec(rgb) => codes.push(format!("{prefix};2;{};{};{}", rgb.r, rgb.g, rgb.b)),
            Color::Indexed(i) => codes.push(format!("{prefix};5;{i}")),
            Color::Named(n) => {
                let n = n as u16;
                match n {
                    0..=15 => codes.push(format!(
                        "{}",
                        if n < 8 {
                            if foreground { 30 + n } else { 40 + n }
                        } else if foreground {
                            90 + n - 8
                        } else {
                            100 + n - 8
                        }
                    )),
                    259..=266 => {
                        codes.push("2".into());
                        codes.push(format!(
                            "{}",
                            if foreground {
                                30 + n - 259
                            } else {
                                40 + n - 259
                            }
                        ));
                    }
                    _ => {
                        if n == 267 {
                            codes.push("1".into());
                        } else if n == 268 {
                            codes.push("2".into());
                        }
                        codes.push(if foreground { "39" } else { "49" }.into());
                    }
                }
            }
        }
    }
    format!("\x1b[{}m", codes.join(";"))
}
fn color(c: Color) -> Value {
    match c {
        Color::Spec(rgb) => json!([rgb.r, rgb.g, rgb.b]),
        Color::Indexed(i) => json!(i),
        Color::Named(n) => json!(n as u16),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn osc8_targets_are_exported_as_live_ranges() {
        let mut term = Terminal::new(4, 40);
        term.feed(b"pre \x1b]8;;https://example.test/a\x1b\\label\x1b]8;;\x1b\\ post");
        assert_eq!(
            term.visible_links(),
            vec![json!([0, 4, 9, "https://example.test/a"])]
        );
        assert!(term.snapshot().get("links").is_none());
        term.feed(b"\x1b[2J");
        assert!(term.visible_links().is_empty());
    }
    #[test]
    fn narrow_terminal_keeps_wide_characters_and_valid_cursor() {
        for initial in [1, 2, 80] {
            let mut t = Terminal::new(4, initial);
            for requested in [1, 2, 80, 1] {
                t.resize(4, requested);
                assert_eq!(t.cols, requested.max(MIN_COLUMNS));
                for alternate in [false, true] {
                    t.feed(if alternate {
                        b"\x1b[?1049h"
                    } else {
                        b"\x1b[?1049l"
                    });
                    t.feed("\x1b[2J\x1b[H界e\u{301}".as_bytes());
                    assert!(t.capture(20).contains('界'));
                    assert!(t.capture(20).contains("e\u{301}"));
                    let grid = t.snapshot();
                    assert_eq!(grid["cols"], t.cols);
                    assert!(grid["cursor"]["col"].as_u64().unwrap() < u64::from(t.cols));
                    assert_eq!(grid["cells"][0].as_array().unwrap().len(), t.cols as usize);
                    let archive = t.archive();
                    assert_eq!(archive.cols, t.cols);
                }
            }
        }
    }
    #[test]
    fn history_preserves_nonbreaking_space_at_end_of_a_row() {
        let mut term = Terminal::new(4, 24);
        let prompt = "❯\u{a0}";
        term.feed(format!("response\r\n{prompt}").as_bytes());

        assert_eq!(term.history_page(0, 4)["rows"][1]["text"], prompt);
        assert_eq!(term.freeze_history().page(0, 4)["rows"][1]["text"], prompt);
        assert_eq!(
            term.freeze_styled_history(false).unwrap().page(0, 4)["rows"][1]["text"],
            prompt
        );
    }
    #[test]
    fn styled_history_preserves_scrolled_unicode_and_snapshot_identity() {
        let mut t = Terminal::new(3, 20);
        t.feed("\x1b[1;31mž界e\u{301}\x1b[0m plain\r\nsecond\r\nthird\r\nfourth".as_bytes());
        let frozen = t.freeze_styled_history(false).unwrap();
        let before = frozen.page(0, 500);
        let first = &before["rows"][0];
        assert!(first["text"].as_str().unwrap().contains("ž界e\u{301}"));
        assert_eq!(first["styles"][0][0], 0);
        assert_eq!(first["styles"][0][1][2], 1);
        assert_eq!(first["styles"][0][1][4], true);
        assert_eq!(before["style_encoding"], "runs-v1");
        assert!(
            t.freeze_history().page(0, 500)["rows"][0]
                .get("styles")
                .is_none()
        );
        t.feed(b"\r\nchanged\x1b[32mgreen");
        assert_eq!(frozen.page(0, 500), before);
        assert_eq!(
            frozen
                .rows
                .iter()
                .map(|(text, _)| text.len() + 1)
                .sum::<usize>(),
            frozen.bytes
        );
    }
    #[test]
    fn style_budget_preserves_plain_history_and_page_progress() {
        let mut t = Terminal::new(3, 200);
        let line = "\x1b[31ma\x1b[32mb".repeat(100) + "\r\n";
        for _ in 0..400 {
            t.feed(line.as_bytes());
        }
        let frozen = t.freeze_styled_history(false).unwrap();
        assert!(frozen.styles_truncated);
        assert_eq!(frozen.rows, t.freeze_history().rows);
        let styles = frozen.styles.as_ref().unwrap();
        let newest_text_row = frozen.rows.iter().rposition(|(row, _)| !row.is_empty()).unwrap();
        assert!(styles[0].is_empty());
        assert_eq!(styles[newest_text_row].len(), 200);
        let mut offset = 0;
        while offset < frozen.rows.len() {
            let page = frozen.page(offset, 500);
            let next = page["next_offset"].as_u64().unwrap() as usize;
            assert!(next > offset);
            assert!(page.to_string().len() < 512 * 1024);
            offset = next;
        }
    }
    #[test]
    fn ansi_capture_preserves_styles_without_resizing_or_controls() {
        let mut t = Terminal::new(3, 40);
        t.feed(b"\x1b[38;2;12;34;56;48;5;24;1mRGB\x1b[0m plain\r\n\x1b[31mred\x1b[0m");
        let before = t.snapshot();
        let styled = t.capture_ansi(3, false).unwrap();
        assert!(styled.contains("38;2;12;34;56"));
        assert!(styled.contains("48;5;24"));
        assert!(styled.contains("RGB"));
        assert!(styled.contains("31;49mred"));
        assert_eq!(t.snapshot(), before);
        let mut replay = Terminal::new(3, 40);
        replay.feed(
            styled
                .trim_end_matches('\n')
                .replace('\n', "\r\n")
                .as_bytes(),
        );
        assert_eq!(replay.capture(3), t.capture(3));
        assert_eq!(
            replay.snapshot()["cells"][0][0][2],
            before["cells"][0][0][2]
        );
    }
    #[test]
    fn ansi_capture_bounds_latest_rows_and_respects_primary_buffer() {
        let mut t = Terminal::new(3, 80);
        for _ in 0..1000 {
            t.feed(b"\x1b[32mhistory\x1b[0m\r\n");
        }
        t.feed(b"latest");
        let styled = t.capture_ansi(2000, false).unwrap();
        assert!(styled.len() <= 65536);
        assert!(styled.contains("latest"));
        t.feed(b"\x1b[?1049hALT");
        assert!(t.capture_ansi(3, false).unwrap().contains("ALT"));
        assert!(t.capture_ansi(3, true).unwrap().contains("latest"));
    }
    #[test]
    fn ansi_capture_keeps_unicode_and_only_exports_sgr_controls() {
        let mut t = Terminal::new(3, 80);
        t.feed("\x1b]0;private-title\x07\x1b]8;;https://example.invalid/hidden\x1b\\\x1b[3;4;7;9mž界e\u{301}👩\u{200d}💻\x1b[0m\x1b]8;;\x1b\\".as_bytes());
        let before = t.snapshot();
        let text = t.capture_ansi(3, false).unwrap();
        assert!(text.contains("ž界e\u{301}"));
        assert!(!text.contains("private-title"));
        assert!(!text.contains("https://"));
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                assert_eq!(chars.next(), Some('['));
                loop {
                    let code = chars.next().expect("complete SGR");
                    if code == 'm' {
                        break;
                    }
                    assert!(code.is_ascii_digit() || code == ';');
                }
            } else {
                assert!(!c.is_control() || c == '\n');
            }
        }
        let mut replay = Terminal::new(3, 80);
        replay.feed(text.trim_end_matches('\n').replace('\n', "\r\n").as_bytes());
        assert_eq!(replay.capture(3), t.capture(3));
        assert_eq!(t.snapshot(), before);
    }
    #[test]
    fn ansi_capture_truncates_at_complete_rows_with_independent_styles() {
        let mut t = Terminal::new(3, 80);
        for n in 0..1600 {
            t.feed(
                format!(
                    "\x1b[38;2;{};20;30mrow-{n:04}-{}\x1b[0m\r\n",
                    n % 255,
                    "界".repeat(25)
                )
                .as_bytes(),
            );
        }
        t.feed(b"LATEST-ANSI-END");
        let text = t.capture_ansi(2000, false).unwrap();
        assert!(text.len() <= 65536);
        assert!(text.len() > 60000);
        assert!(text.contains("LATEST-ANSI-END"));
        assert!(!text.contains("row-0000-"));
        assert!(text.ends_with("\x1b[0m\n"));
        assert!(text.lines().all(|row| row.is_empty()
            || (row.starts_with("\x1b[") && row.ends_with("\x1b[0m"))));
    }
    #[test]
    fn ansi_capture_of_restored_archives_retains_plain_primary_fallback() {
        let mut t = Terminal::new(3, 30);
        t.feed(b"\x1b[31mPRIMARY\x1b[0m\x1b[?1049h\x1b[32mALTERNATE\x1b[0m");
        let restored = Terminal::restore(t.checkpoint_archive()).unwrap();
        assert_eq!(
            restored.capture_ansi(3, false).unwrap(),
            restored.capture(3)
        );
        assert_eq!(restored.capture_ansi(3, true), restored.capture_primary(3));
        assert!(!restored.capture_ansi(3, false).unwrap().contains('\x1b'));
        assert!(restored.capture_ansi(3, true).unwrap().contains("PRIMARY"));
    }
    #[test]
    fn grid_modes_unicode() {
        let mut t = Terminal::new(4, 20);
        t.feed("ž界e\u{301}🧪".as_bytes());
        assert!(t.capture(4).contains("ž界e\u{301}🧪"));
        t.feed(b"\x1b[38;2;1;2;3mX\x1b[?1000h\x1b[?2004h");
        let s = t.snapshot();
        assert_eq!(s["cells"][0][6][2], json!([1, 2, 3]));
        assert!(t.mouse() && t.paste());
        t.feed(b"\x1b[?1000l\x1b[?2004l");
        assert!(!t.mouse() && !t.paste());
        t.feed(b"\x1b[?1049hALT");
        assert!(t.capture(4).contains("ALT"));
        t.feed(b"\x1b[?1049l");
        assert!(t.capture(4).contains("ž界"));
    }
    #[test]
    fn tabs_copy_at_canonical_columns() {
        let mut t = Terminal::new(4, 16);
        t.feed(b"A\tB\r\n");
        assert_eq!(t.capture(4).lines().next(), Some("A       B"));
        let page = t.history_page(0, 500);
        assert_eq!(page["rows"][0]["text"], "A       B");
        assert_eq!(page["rows"][0]["wrapped"], false);
        assert_eq!(t.snapshot()["cells"][0][1][0], "\t");
        let restored = Terminal::restore(t.archive()).unwrap();
        assert_eq!(restored.history_page(0, 500)["rows"], page["rows"]);
        assert_eq!(restored.capture(4), t.capture(4));
    }
    #[test]
    fn paged_scrollback_and_wrapping() {
        let mut t = Terminal::new(4, 80);
        for n in 0..51000 {
            t.feed(format!("line-{n:05} ž界\r\n").as_bytes());
        }
        let p = t.history_page(0, 500);
        assert!(p["total_lines"].as_u64().unwrap() >= 50000);
        assert_eq!(p["next_offset"], 500);
        let next = t.history_page(500, 500);
        assert_ne!(p["text"], next["text"]);
        assert!(next["text"].as_str().unwrap().contains("ž界"));
        t.feed(b"\x1b[?1049hALT");
        assert_eq!(t.history_page(0, 500)["total_lines"], 4);
        t.feed(b"\x1b[?1049l");
        assert!(t.history_page(0, 500)["total_lines"].as_u64().unwrap() >= 50000);
        let mut wrapped = Terminal::new(2, 4);
        wrapped.feed(b"abcdefghX");
        let p = wrapped.history_page(0, 500);
        assert!(p["wrapped"].as_array().unwrap().iter().any(|v| v == true));
        assert!(p["text"].as_str().unwrap().contains("abcdefghX"));
    }
    #[test]
    fn archived_canonical_unicode_cells_and_read_only_modes() {
        let mut t = Terminal::new(4, 10);
        t.feed(
            "ž界e\u{301}🧪abcdefghijk\r\n\x1b[38;2;1;2;3mCOLOUR\x1b[?1000h\x1b[?2004h".as_bytes(),
        );
        t.feed(b"\r\nTAB\tEND");
        let before = t.history_page(0, 500);
        assert!(before["text"].as_str().unwrap().contains("TAB"));
        assert!(!before["text"].as_str().unwrap().contains('\t'));
        let a: Archive =
            serde_json::from_slice(&serde_json::to_vec(&t.archive()).unwrap()).unwrap();
        let mut restored = Terminal::restore(a.clone()).unwrap();
        assert_eq!(restored.capture(4), t.capture(4));
        assert_eq!(restored.snapshot()["cells"], t.snapshot()["cells"]);
        assert_eq!(restored.history_page(0, 500)["text"], before["text"]);
        assert_eq!(restored.history_page(0, 500)["wrapped"], before["wrapped"]);
        assert!(!restored.mouse() && !restored.paste());
        restored.feed(b"FORGED-INPUT");
        assert_eq!(restored.capture(4), t.capture(4));
        restored.resize(6, 20);
        assert_eq!(restored.snapshot()["cells"].as_array().unwrap().len(), 6);
        assert_eq!(
            restored.snapshot()["cells"][0].as_array().unwrap().len(),
            20
        );
        let mut bad = a;
        bad.grid["cells"][0][0][0] = json!("\x1b");
        assert!(Terminal::restore(bad).is_err());
    }
    #[test]
    fn archive_has_explicit_bounded_tail() {
        let mut t = Terminal::new(4, 80);
        for i in 0..20000 {
            t.feed(format!("line-{i:05} {}\r\n", "X".repeat(60)).as_bytes());
        }
        let a = t.archive();
        assert!(a.dropped_lines > 0);
        assert!(a.history.iter().map(|(s, _)| s.len()).sum::<usize>() <= 512 * 1024);
        let restored = Terminal::restore(a).unwrap();
        assert!(restored.capture(4).contains("line-19999"));
        assert!(
            restored.history_page(0, 500)["dropped_lines"]
                .as_u64()
                .unwrap()
                > 0
        );
    }
    #[test]
    fn frozen_history_survives_output_resize_and_enforces_tail_bound() {
        let mut t = Terminal::new(4, 10);
        t.feed("ž界e\u{301}abcdefghijk\r\nMARK\r\n".as_bytes());
        let frozen = t.freeze_history();
        let before = frozen.page(0, 500);
        t.feed(b"LIVE-OUTPUT\r\n");
        t.resize(8, 25);
        assert_eq!(frozen.page(0, 500), before);
        assert_eq!(frozen.metadata()["cols"], 10);
        assert_ne!(t.history_page(0, 500)["epoch"], before["epoch"]);
        let mut large = Terminal::new(4, 80);
        for n in 0..51000 {
            large.feed(format!("line-{n:05}\r\n").as_bytes());
        }
        let tail = large.freeze_history();
        assert_eq!(tail.metadata()["total_lines"], 50000);
        assert!(tail.metadata()["dropped_lines"].as_u64().unwrap() > 0);
        assert!(tail.metadata()["text_bytes"].as_u64().unwrap() <= 8 * 1024 * 1024);
        assert!(
            tail.page(49500, 500)["text"]
                .as_str()
                .unwrap()
                .contains("line-50999")
        );
    }
    #[test]
    fn canonical_primary_survives_alt_and_checkpoint_without_mutation() {
        let mut t = Terminal::new(4, 24);
        t.feed("PRIMARY Živjo 界e\u{301}\r\nline two\r\n".as_bytes());
        t.feed(b"\x1b[?1049hALT application\x1b[38;2;1;2;3m");
        let before = t.snapshot();
        let a = t.archive();
        assert_eq!(t.snapshot(), before);
        assert!(
            a.primary
                .as_ref()
                .unwrap()
                .history
                .iter()
                .any(|(s, _)| s.contains("PRIMARY Živjo"))
        );
        assert!(!a.history.iter().any(|(s, _)| s.contains("PRIMARY")));
        let restored = Terminal::restore(a).unwrap();
        assert!(restored.capture(20).contains("ALT application"));
        assert!(
            restored
                .capture_primary(20)
                .unwrap()
                .contains("PRIMARY Živjo 界e\u{301}")
        );
        assert_eq!(
            restored.freeze_primary_history().unwrap().metadata()["alternate_screen"],
            false
        );
        assert_eq!(
            restored.freeze_primary_history().unwrap().metadata()["buffer"],
            "primary"
        );
    }
    #[test]
    fn primary_uses_canonical_resize_and_alt_exit_state() {
        let mut t = Terminal::new(4, 40);
        t.feed(b"PRIMARY-resize-keeps-this-text\r\n");
        for byte in b"\x1b[?1049hALT-only" {
            t.feed(&[*byte]);
        }
        t.resize(6, 18);
        let primary = t.primary_archive().unwrap();
        assert_eq!(primary.cols, 18);
        assert_eq!(primary.rows, 6);
        let text = primary
            .history
            .iter()
            .map(|(s, wrap)| format!("{s}{}", if *wrap { "" } else { "\n" }))
            .collect::<String>();
        assert!(text.contains("PRIMARY-resize-keeps-this-text"), "{text:?}");
        let alt = t.capture(10);
        t.archive();
        assert_eq!(t.capture(10), alt);
        t.feed(b"\x1b[?1049l");
        assert!(
            t.capture(20)
                .replace('\n', "")
                .contains("PRIMARY-resize-keeps-this-text")
        );
        assert!(t.archive().primary.is_none());
    }
    #[test]
    fn dual_history_budget_and_legacy_missing_primary_are_explicit() {
        let mut t = Terminal::new(4, 80);
        for n in 0..10000 {
            t.feed(format!("{n:05}-{}\r\n", "x".repeat(65)).as_bytes());
        }
        t.feed(b"\x1b[?1049hALT");
        let mut a = t.archive();
        let p = a.primary.as_ref().unwrap();
        assert!(p.dropped_lines > 0);
        let bytes = a
            .history
            .iter()
            .chain(&p.history)
            .map(|(s, _)| s.len())
            .sum::<usize>();
        assert!(bytes <= 512 * 1024);
        let json = serde_json::to_value(&a).unwrap();
        assert!(json["primary"].get("primary").is_none());
        a.primary = None;
        let legacy = Terminal::restore(a).unwrap();
        assert!(!legacy.primary_available());
        assert!(legacy.capture_primary(20).is_none());
        assert!(legacy.capture(20).contains("ALT"));
    }
    #[test]
    fn corrupt_hidden_primary_is_rejected_without_replaying_controls() {
        let mut t = Terminal::new(4, 20);
        t.feed(b"primary\x1b[?1049hALT");
        let mut a = t.archive();
        a.primary
            .as_mut()
            .unwrap()
            .history
            .push(("\x1b[2J".into(), false));
        assert!(Terminal::restore(a).is_err());
        let mut a = t.archive();
        a.primary.as_mut().unwrap().grid["alternate_screen"] = json!(true);
        assert!(Terminal::restore(a).is_err());
        let mut json = serde_json::to_value(t.archive()).unwrap();
        json["primary"]["primary"] = json!({});
        assert!(serde_json::from_value::<Archive>(json).is_err());
    }
    #[test]
    fn replies_and_clipboard() {
        let mut t = Terminal::new(4, 20);
        assert!(!t.feed(b"\x1b[6n").is_empty());
        // CLIPBOARD writes become offers; reads are never answered.
        assert!(t.feed(b"\x1b]52;c;QUJD\x07").is_empty());
        assert_eq!(t.selection_serials(), (None, None));
        let copied = t.clipboard_serial().expect("clipboard offer expected");
        assert_eq!(t.clipboard_offer(copied), Some("ABC"));
        assert_eq!(t.clipboard_offer(copied + 1), None);
        assert!(t.feed(b"\x1b]52;c;?\x07").is_empty());
        assert_eq!(t.selection_serials(), (None, None));
        assert!(t.feed(b"\x1b]52;c;\x07").is_empty());
        assert_eq!(t.clipboard_serial(), Some(copied));
        // PRIMARY offers and read requests wait for the desktop; nothing is
        // answered by the engine itself.
        assert!(t.feed(b"\x1b]52;p;QUJD\x07").is_empty());
        let (Some(offer), None) = t.selection_serials() else {
            panic!("offer expected")
        };
        assert_eq!(t.selection_offer(offer), Some("ABC"));
        assert_eq!(t.selection_offer(offer + 1), None);
        assert!(t.feed(b"\x1b]52;p;?\x07").is_empty());
        let (_, Some(request)) = t.selection_serials() else {
            panic!("request expected")
        };
        assert_eq!(t.selection_reply(request + 1, "x"), None);
        assert_eq!(
            t.selection_reply(request, "hi").as_deref(),
            Some("\x1b]52;p;aGk=\x07")
        );
        assert_eq!(t.selection_reply(request, "hi"), None);
    }

    #[test]
    fn private_primary_can_acknowledge_without_consuming_the_read() {
        let mut t = Terminal::new(4, 20);
        t.feed(b"\x1b]52;p;?\x07");
        let legacy = t.selection_serials().1.unwrap();
        assert_eq!(t.selection_pending(legacy), None);
        t.feed(b"\x1b]52;r;QUJD\x07");
        assert_eq!(t.selection_serials(), (None, Some(legacy)));
        assert!(t.feed(b"\x1b]52;r;?\x07").is_empty());
        let request = t.selection_serials().1.unwrap();
        assert_eq!(t.selection_pending(legacy), None);
        assert_eq!(t.selection_pending(request), Some("\x1b]52;r;!\x07"));
        assert_eq!(
            t.selection_reply(request, "hi").as_deref(),
            Some("\x1b]52;r;aGk=\x07")
        );
        assert_eq!(t.selection_pending(request), None);
    }

    #[test]
    fn compact_live_render_matches_plain_with_color_unicode_modes_and_restore() {
        let mut t = Terminal::new(12, 60);
        for bytes in [
            b"\x1b[38;2;1;2;3m\x1b[48;2;4;5;6m\x1b[1;3;4;7m".as_slice(),
            "Že\u{301}界\r\n".as_bytes(),
            b"\x1b[?1000h\x1b[?2004h",
            b"\x1b[?1049hALT",
        ] {
            t.feed(bytes);
            let mut compact = json!({"panes":[{"grid":t.render_snapshot(true)}]});
            ruwac_protocol::render_cells::expand_frame(&mut compact).unwrap();
            assert_eq!(compact["panes"][0]["grid"], t.snapshot());
            assert_eq!(t.render_snapshot(false), t.snapshot());
        }
        let t = Terminal::restore(t.checkpoint_archive()).unwrap();
        assert_eq!(t.render_snapshot(true), t.snapshot());
    }
    #[test]
    fn compact_dual_grid_preserves_canonical_cells_and_history() {
        let mut t = Terminal::new(100, 200);
        let line = "Že\u{301}界".repeat(40);
        for r in 1..=100 {
            t.feed(format!("\x1b[{r};1H\x1b[38;2;1;2;3m\x1b[48;2;4;5;6m{line}").as_bytes());
        }
        t.feed(b"\x1b[?1049h\x1b[1;7m");
        for r in 1..=100 {
            t.feed(format!("\x1b[{r};1H{line}").as_bytes());
        }
        let plain = t.archive();
        let compact = t.checkpoint_archive();
        assert_eq!(compact.grid["cell_encoding"], "palette-v1");
        let plain_bytes = serde_json::to_vec(&plain).unwrap().len();
        let compact_bytes = serde_json::to_vec(&compact).unwrap().len();
        assert!(
            compact_bytes * 8 < plain_bytes,
            "{compact_bytes} / {plain_bytes}"
        );
        let restored = Terminal::restore(compact).unwrap();
        assert_eq!(restored.snapshot()["cells"], t.snapshot()["cells"]);
        assert_eq!(restored.capture(2000), t.capture(2000));
        assert_eq!(restored.capture_primary(2000), t.capture_primary(2000));
        assert_eq!(
            restored.primary_archive().unwrap().grid["cells"],
            plain.primary.as_ref().unwrap().grid["cells"]
        );
        assert_eq!(restored.archive().grid["cells"], plain.grid["cells"]);
        assert_eq!(
            restored.archive().primary.unwrap().grid["cells"],
            plain.primary.unwrap().grid["cells"]
        );
    }
    #[test]
    fn reused_history_row_matches_legacy_encoding_at_budget_boundaries() {
        // Frozen pre-optimization row encoder: compare content and byte-budget
        // decisions across wraps, Unicode spacers/combining marks and blanks.
        fn legacy(t: &Terminal, g: &Grid<Cell>, budget: usize) -> Vec<(String, bool)> {
            let mut history = Vec::new();
            let mut bytes = 0usize;
            for r in (g.topmost_line().0..=g.bottommost_line().0)
                .rev()
                .take(50000)
            {
                let mut row = String::new();
                for c in 0..t.cols as usize {
                    let cell = &g[Point::new(Line(r), Column(c))];
                    if !cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        row.push(if cell.c == '\t' { ' ' } else { cell.c });
                        if let Some(z) = cell.zerowidth() {
                            row.extend(z.iter());
                        }
                    }
                }
                let wrap = g[Point::new(Line(r), Column(t.cols as usize - 1))]
                    .flags
                    .contains(Flags::WRAPLINE);
                let row = if wrap { row } else { row.trim_end().to_owned() };
                if bytes + row.len() > budget {
                    break;
                }
                bytes += row.len();
                history.push((row, wrap));
            }
            history.reverse();
            history
        }
        for cols in [1, 2, 7, 80, 1024] {
            let mut t = Terminal::new(6, cols);
            for _ in 0..40 {
                let text = if cols == 1 {
                    "\x1b[31mASCII e\u{301}  \r\n\r\n"
                } else {
                    "\x1b[31mASCII \t界e\u{301}🙂\u{2003}  \r\n\r\n"
                };
                t.feed(text.as_bytes());
            }
            for step in 0..4 {
                match step {
                    1 => {
                        t.feed(b"\x1b[?1049hAlt buffer \t\r\n");
                    }
                    2 => {
                        t.feed(b"\x1b[?1049l");
                    }
                    3 => {
                        t.resize(4, cols);
                    }
                    _ => {}
                }
                let grid = t.term.grid();
                for budget in [0, 1, 2, 3, 4, 7, 17, 80, 511, 4096, 512 * 1024] {
                    let expected = legacy(&t, grid, budget);
                    for compact in [false, true] {
                        let actual = t.archive_grid_encoded(grid, false, budget, compact);
                        assert_eq!(
                            actual.history, expected,
                            "cols={cols} step={step} budget={budget}"
                        );
                        assert_eq!(
                            actual.dropped_lines,
                            (grid.bottommost_line().0 - grid.topmost_line().0 + 1) as usize
                                - expected.len()
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn checkpoint_history_reuse_matches_fresh_encoding_after_reflow_reset_and_buffer_switch() {
        let mut t = Terminal::new(8, 67);
        t.term.set_options(Config {
            scrolling_history: 174,
            osc52: Osc52::CopyPaste,
            ..Config::default()
        });
        for line in 0..170 {
            t.feed(format!("{line} name\t界 e\u{301}\r\n").as_bytes());
        }
        let mut previous = t.checkpoint_archive_reusing(None);
        assert_ne!(t.term.grid()[Line(-12)].checkpoint_token(), 0);
        for step in 0..120 {
            let clean = |t: &Terminal, snapshot: &Archive| {
                assert_eq!(
                    serde_json::to_vec(snapshot).unwrap(),
                    serde_json::to_vec(&t.checkpoint_archive()).unwrap(),
                    "mutation step {step}"
                );
            };
            match step % 12 {
                0 => {
                    assert!(
                        CheckpointHistory::new(t.history_epoch + 1, Some(&previous))
                            .unwrap()
                            .row(t.term.primary_grid()[Line(-1)].checkpoint_token())
                            .is_some()
                    );
                    for _ in 0..20 {
                        t.feed(b"scrolling\r\n");
                    }
                }
                1 => {
                    t.feed(b"\x1b[?1049hALT\r\n\x1b[38;2;2;3;4m");
                }
                2 => t.resize(10, 19),
                3 => {
                    t.feed(b"\x1b[?1049l");
                }
                4 => t.resize(7, 70),
                5 => {
                    t.feed(b"\x1b[3J\x1b[2J");
                }
                6 => {
                    for line in 0..100 {
                        t.feed(format!("{line} text\r\n").as_bytes());
                    }
                }
                7 => {
                    t.feed(b"\x1b[1;4r\x1b[1;1H\x1b[12S\x1b[3T\x1b[r");
                }
                8 => t.resize(13, 70),
                9 => {
                    t.feed(b"\x1bc");
                }
                10 => {
                    for line in 0..100 {
                        t.feed(format!("{line} refill\r\n").as_bytes());
                    }
                }
                _ => {
                    t.feed(b"\x1b[1;1H\x1b[2K");
                }
            }
            let next = t.checkpoint_archive_reusing(Some(&previous));
            clean(&t, &next);
            previous = next;
        }
    }

    #[test]
    fn compact_unique_cells_keep_plain_encoding() {
        let mut t = Terminal::new(4, 20);
        for r in 1..=4 {
            for c in 1..=20 {
                t.feed(format!("\x1b[{r};{c}H\x1b[38;2;{r};{c};42mX").as_bytes());
            }
        }
        let archive = t.checkpoint_archive();
        assert!(archive.grid.get("cell_encoding").is_none());
        let restored = Terminal::restore(archive).unwrap();
        assert_eq!(restored.snapshot()["cells"], t.snapshot()["cells"]);
    }
    #[test]
    fn compact_corrupt_or_ambiguous_grids_fail_closed() {
        let t = Terminal::new(4, 20);
        let a = t.checkpoint_archive();
        assert_eq!(a.grid["cell_encoding"], "palette-v1");
        for variant in 0..8 {
            let mut bad = a.clone();
            match variant {
                0 => bad.grid["cell_indices"][0][0] = json!(-1),
                1 => bad.grid["cell_indices"][0][0] = json!(u64::MAX),
                2 => bad.grid["cell_palette"][0][0] = json!("\x1b[2J"),
                3 => bad.grid["cell_encoding"] = json!("unknown"),
                4 => bad.grid["cells"] = json!([]),
                5 => {
                    bad.grid.as_object_mut().unwrap().remove("cell_palette");
                }
                6 => {
                    bad.grid["cell_indices"][0].as_array_mut().unwrap().pop();
                }
                _ => {
                    bad.grid["cell_palette"] =
                        json!(vec![json!(["x", false, 0, 0, false, false]); 81])
                }
            }
            assert!(Terminal::restore(bad).is_err(), "variant {variant}");
        }
    }
    #[test]
    fn unreadable_live_glyph_is_rejected_before_checkpoint_replacement() {
        let mut t = Terminal::new(4, 20);
        t.feed(("e".to_owned() + &"\u{301}".repeat(3000)).as_bytes());
        let value = t.checkpoint_archive();
        assert!(value.validate().is_err());
        assert!(Terminal::restore(value).is_err());
        t.feed(b"\x1b[2J\x1b[HRECOVERED");
        assert!(t.checkpoint_archive().validate().is_ok());
    }
    #[test]
    fn extended_sgr_styles_survive_both_archive_encodings() {
        for (code, name) in [
            ("4", "single"),
            ("4:2", "double"),
            ("4:3", "curly"),
            ("4:4", "dotted"),
            ("4:5", "dashed"),
        ] {
            let mut t = Terminal::new(4, 20);
            t.feed(format!("\x1b[2;3;8;9;{code};58:2::7:8:9me\u{301}").as_bytes());
            let snapshot = t.snapshot();
            let style = &snapshot["cells"][0][0][6];
            for field in ["italic", "dim", "hidden", "strike"] {
                assert_eq!(style[field], true);
            }
            assert_eq!(style["underline"], name);
            assert_eq!(style["underline_color"], json!([7, 8, 9]));
            for archive in [t.archive(), t.checkpoint_archive()] {
                assert_eq!(
                    Terminal::restore(archive).unwrap().snapshot()["cells"],
                    snapshot["cells"]
                );
            }
            t.feed(b"\x1b[0mA");
            assert_eq!(t.snapshot()["cells"][0][1].as_array().unwrap().len(), 6);
        }
    }
    #[test]
    fn adjacent_palette_hits_preserve_combining_text_and_styles() {
        let mut t = Terminal::new(4, 24);
        t.feed(
            concat!(
                "\x1b[4;58;2;1;2;3me\u{301}e\u{301}e\u{302}",
                "\x1b[58;2;4;5;6me\u{301}e\u{301}",
                "\x1b[58;2;1;2;3me\u{301}e\u{301}",
                "\x1b[0me\u{301}e\u{301}",
            )
            .as_bytes(),
        );

        let plain = t.snapshot();
        let compact = t.render_snapshot(true);
        assert_eq!(compact["cell_encoding"], "palette-v1");
        assert_eq!(
            &compact["cell_indices"][0].as_array().unwrap()[..9],
            json!([0, 0, 1, 2, 2, 0, 0, 3, 3]).as_array().unwrap(),
        );
        let mut frame = json!({"panes": [{"grid": compact}]});
        ruwac_protocol::render_cells::expand_frame(&mut frame).unwrap();
        assert_eq!(frame["panes"][0]["grid"], plain);
        assert_eq!(
            Terminal::restore(t.checkpoint_archive()).unwrap().snapshot()["cells"],
            plain["cells"],
        );
    }

    #[test]
    fn underline_color_participates_in_palette_identity() {
        let mut t = Terminal::new(4, 20);
        t.feed(b"\x1b[4;58;2;1;2;3mX\x1b[58;2;4;5;6mX");
        let expected = t.snapshot();
        assert_ne!(expected["cells"][0][0][6], expected["cells"][0][1][6]);
        assert_eq!(
            Terminal::restore(t.checkpoint_archive())
                .unwrap()
                .snapshot()["cells"],
            expected["cells"]
        );
    }
    #[test]
    fn invalid_extended_styles_are_rejected() {
        let mut t = Terminal::new(4, 20);
        t.feed(b"\x1b[3mX");
        let good = t.archive();
        for field in [
            "italic",
            "dim",
            "hidden",
            "strike",
            "width",
            "underline",
            "underline_color",
            "unexpected",
        ] {
            let mut bad = good.clone();
            bad.grid["cells"][0][0][6][field] = json!([999]);
            assert!(Terminal::restore(bad).is_err(), "{field}");
        }
        let mut bad = good.clone();
        let style = bad.grid["cells"][0][0][6].as_object_mut().unwrap();
        style.remove("underline_color");
        style.insert("unexpected".into(), json!(null));
        assert!(Terminal::restore(bad).is_err());
    }
}

#[cfg(test)]
mod selection_wrap_tests {
    use super::*;
    #[test]
    fn restored_wraps_follow_visible_rows_and_original_column_width() {
        let mut t = Terminal::new(4, 8);
        t.feed(b"abcdefghijkl\r\nnext");
        let original = t.archive();
        let mut restored = Terminal::restore(original.clone()).unwrap();
        restored.resize(2, 8);
        assert_eq!(restored.snapshot()["wrapped"], json!([true, false]));
        restored.resize(6, 8);
        assert_eq!(
            restored.snapshot()["wrapped"],
            json!([true, false, false, false, false, false])
        );
        restored.resize(6, 12);
        assert_eq!(restored.snapshot()["wrapped"], json!(vec![false; 6]));
        assert_eq!(restored.archive().grid, original.grid);
        assert!(restored.checkpoint_archive().validate().is_ok());
    }
    #[test]
    fn actual_parser_distinguishes_soft_wrap_from_explicit_line_break() {
        let mut t = Terminal::new(4, 8);
        t.feed(b"abcdefghijkl\r\nnext");
        assert_eq!(t.snapshot()["wrapped"], json!([true, false, false, false]));
        let a = t.archive();
        assert_eq!(
            Terminal::restore(a).unwrap().snapshot()["wrapped"],
            json!([true, false, false, false])
        );
    }
    #[test]
    fn malformed_wrap_metadata_is_rejected_but_legacy_archives_remain_readable() {
        let t = Terminal::new(3, 8);
        let mut a = t.archive();
        a.grid["wrapped"] = json!([true]);
        assert!(Terminal::restore(a).is_err());
        let mut a = t.archive();
        a.grid["wrapped"] = json!([false, 0, false]);
        assert!(Terminal::restore(a).is_err());
        let mut a = t.archive();
        a.grid.as_object_mut().unwrap().remove("wrapped");
        assert!(Terminal::restore(a).is_ok());
    }
}
