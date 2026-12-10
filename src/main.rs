#![windows_subsystem = "windows"]
//! Ruler — a fast, GPU-rendered file manager.
//!
//! Design rules that keep it from freezing on huge folders:
//! - Directory listing / search / copy / delete / dir-size / thumbnails all run
//!   on background threads; the UI thread only renders.
//! - Lists and grids are virtualized (`ScrollArea::show_rows`): only the rows
//!   on screen are ever built, so 100k files cost the same as 10.
//! - Stale background results are dropped via a monotonically increasing id.

mod clipboard;
mod shell;
mod theme;

use eframe::egui;
use egui::{Align2, Color32, CornerRadius, FontId, Key, Modifiers, Pos2, Rect, Sense, TextureHandle, Vec2};
use theme::{ic, Palette};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, UNIX_EPOCH};

const ACCENT: Color32 = theme::ACCENT;
const IMAGE_EXTS: [&str; 6] = ["jpg", "jpeg", "png", "gif", "bmp", "webp"];
/// Extensions previewed as text (read in background, capped at 512 KB).
const TEXT_EXTS: &[&str] = &[
    "txt", "md", "log", "json", "toml", "yaml", "yml", "csv", "ini", "cfg", "xml", "html", "css",
    "rs", "py", "js", "ts", "c", "cpp", "h", "java", "go",
];

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    name: String,
    ext: String, // lowercase, no dot, "" for dirs/no ext
    is_dir: bool,
    size: u64,
    modified: i64, // secs since epoch, 0 = unknown
    modified_str: String,
    recycled_from: Option<PathBuf>, // original path when listed from the recycle bin
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Grid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Size,
    Date,
    Type,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupBy {
    None,
    Date,
    Type,
    Size,
}

/// One row of the (virtualized) list: a group header or an item
/// (index into `visible`). Headers are exactly one item-row tall (34pt)
/// so the uniform-height `show_rows` virtualization stays intact.
#[derive(Clone)]
enum RowKind {
    Header { key: String, label: String },
    Item(usize),
}

#[derive(Clone, Default)]
struct CellData {
    text: String,
    bold: bool,
    italic: bool,
    size: f32,
}

#[derive(Clone)]
struct RunData {
    text: String,
    bold: bool,
    italic: bool,
    size: f32,
    color: Option<Color32>,
}

impl Default for RunData {
    fn default() -> Self {
        Self { text: String::new(), bold: false, italic: false, size: 12.0, color: None }
    }
}

#[derive(Clone)]
struct SlideText {
    x_frac: f32,
    y_frac: f32,
    size_pt: f32,
    bold: bool,
    italic: bool,
    color: Option<Color32>,
    text: String,
}

#[derive(Clone)]
struct SlideData {
    aspect: f32,   // width / height of the slide
    width_pt: f32, // slide width in points (EMU / 12700), for scaling fonts
    texts: Vec<SlideText>,
}

enum Msg {
    // tab_id first on every per-tab result: routed in poll_msgs, dropped if tab closed.
    Listing(u64, u64, Vec<Entry>, Option<String>),
    OpProgress { done: u64, total: u64, label: String },
    OpDone(Option<String>), // Err message if any
    DirInfo(u64, u64, u64, u64), // tab_id, props id, bytes, file count
    Thumb(PathBuf, Arc<egui::ColorImage>),
    PreviewText(u64, u64, PathBuf, String),
    PreviewTable(u64, u64, PathBuf, Vec<Vec<CellData>>),
    PreviewDoc(u64, u64, PathBuf, Vec<Vec<RunData>>),
    PreviewSlides(u64, u64, PathBuf, Vec<SlideData>),
    PreviewPdfBegin(u64, u64, PathBuf, usize),
    PreviewPdfPage(u64, u64, PathBuf, Arc<egui::ColorImage>),
    PreviewPdfDone(u64, u64, PathBuf),
    TreeChildren(PathBuf, Vec<PathBuf>), // sidebar tree: parent → child dirs (App-level cache)
    Completions(u64, String, Vec<PathBuf>), // path-edit completion: gen, text snapshot, hits
}

struct BrowseTab {
    id: u64,
    current: PathBuf,
    entries: Vec<Entry>,
    visible: Vec<usize>,
    visible_dirty: bool,
    from_search: bool,
    loading: bool,
    list_id: u64,
    selected: HashSet<PathBuf>,
    anchor: Option<PathBuf>,
    back: Vec<PathBuf>,
    fwd: Vec<PathBuf>,
    view: View,
    sort_key: SortKey,
    sort_desc: bool,
    search_text: String,
    recursive: bool,
    editing_path: bool,
    path_text: String,
    rename_target: Option<PathBuf>,
    rename_text: String,
    recycle_mode: bool,
    scroll_to_index: Option<usize>,
    grid_cols: usize,
    view_h: f32,
    type_buf: String,
    type_buf_at: Option<Instant>,
    rename_pick_stem: bool,
    preview_gen: u64,
    preview_gen_target: Option<PathBuf>,
    preview_text: Option<(PathBuf, String)>,
    preview_pending: Option<PathBuf>,
    preview_table: Option<(PathBuf, Vec<Vec<CellData>>)>,
    preview_doc: Option<(PathBuf, Vec<Vec<RunData>>)>,
    preview_slides: Option<(PathBuf, Vec<SlideData>)>,
    preview_pdf_path: Option<PathBuf>,
    preview_pdf_textures: Vec<TextureHandle>,
    preview_pdf_total: usize,
    preview_pdf_done: bool,
    path_select_all: bool,
    // Last ScrollArea state (for rubber-band auto-scroll + press detection).
    scroll_off: f32,
    list_rect: Option<Rect>,
    manual_scroll: Option<f32>,
    // Grouping (list view; collapsed keys are bucket labels). Session-only.
    group_by: GroupBy,
    collapsed: HashSet<String>,
    row_seq: Vec<RowKind>,
    row_of_vi: Vec<usize>,
    // Grid zoom step into GRID_STEPS. Session-only.
    grid_zoom: usize,
    // Cached status-bar free-space segment: (volume root key, text if any).
    free_cache: Option<(String, Option<String>)>,
    // Path-edit completion: generation, text it was requested for, hits.
    complete_gen: u64,
    complete_for: String,
    complete_items: Vec<PathBuf>,
}

impl BrowseTab {
    fn new(id: u64, current: PathBuf, list_id: u64) -> Self {
        Self {
            id, current, list_id,
            entries: Vec::new(), visible: Vec::new(), visible_dirty: true,
            from_search: false, loading: false,
            selected: HashSet::new(), anchor: None, back: Vec::new(), fwd: Vec::new(),
            view: View::List, sort_key: SortKey::Name, sort_desc: false,
            search_text: String::new(), recursive: false, editing_path: false, path_text: String::new(),
            rename_target: None, rename_text: String::new(), recycle_mode: false,
            scroll_to_index: None, grid_cols: 4, view_h: 600.0,
            type_buf: String::new(), type_buf_at: None, rename_pick_stem: false,
            preview_gen: 0, preview_gen_target: None, preview_text: None, preview_pending: None,
            preview_table: None, preview_doc: None, preview_slides: None,
            preview_pdf_path: None, preview_pdf_textures: Vec::new(), preview_pdf_total: 0, preview_pdf_done: false,
            path_select_all: false,
            scroll_off: 0.0, list_rect: None, manual_scroll: None,
            group_by: GroupBy::None, collapsed: HashSet::new(),
            row_seq: Vec::new(), row_of_vi: Vec::new(),
            grid_zoom: 2, free_cache: None,
            complete_gen: 0, complete_for: String::new(), complete_items: Vec::new(),
        }
    }

    fn invalidate_preview(&mut self) {
        self.preview_gen += 1;
        self.preview_gen_target = None;
        self.preview_pending = None;
        self.preview_text = None;
        self.preview_table = None;
        self.preview_doc = None;
        self.preview_slides = None;
        self.preview_pdf_path = None;
        self.preview_pdf_textures.clear();
        self.preview_pdf_total = 0;
        self.preview_pdf_done = false;
    }

    fn rebuild_visible(&mut self) {
        let mut idx: Vec<usize> = Vec::with_capacity(self.entries.len());
        if self.search_text.is_empty() {
            idx.extend(0..self.entries.len());
        } else {
            let q = self.search_text.to_lowercase();
            for (i, e) in self.entries.iter().enumerate() {
                if e.name.to_lowercase().contains(&q) {
                    idx.push(i);
                }
            }
        }
        let (key, desc) = (self.sort_key, self.sort_desc);
        let entries = &self.entries;
        // Lowercased names once (natural sort compares run-by-run below).
        let lowers: Vec<String> = entries.iter().map(|e| e.name.to_lowercase()).collect();
        idx.sort_by(|&a, &b| {
            let (x, y) = (&entries[a], &entries[b]);
            if x.is_dir != y.is_dir {
                return y.is_dir.cmp(&x.is_dir); // folders first
            }
            let ord = match key {
                SortKey::Name => natural_cmp(&lowers[a], &lowers[b]),
                SortKey::Size => x.size.cmp(&y.size),
                SortKey::Date => x.modified.cmp(&y.modified),
                SortKey::Type => x.ext.cmp(&y.ext).then_with(|| natural_cmp(&lowers[a], &lowers[b])),
            };
            if desc { ord.reverse() } else { ord }
        });
        let anchor_gone = self.anchor.as_ref().is_some_and(|a| !self.entries.iter().any(|e| &e.path == a));
        if anchor_gone { self.anchor = None; }
        // Grouping: stable block-sort by bucket (within-group order = the
        // sort above), then drop collapsed groups' items from `visible` so
        // keyboard/type-ahead/rubber all operate on displayable items only.
        // `row_seq` interleaves headers for the list renderer.
        let by = self.group_by;
        if by != GroupBy::None {
            let today = today_num();
            let entries = &self.entries;
            if by == GroupBy::Type {
                idx.sort_by(|&a, &b| {
                    group_bucket(by, &entries[a], today).1.cmp(&group_bucket(by, &entries[b], today).1)
                });
            } else {
                idx.sort_by(|&a, &b| {
                    group_bucket(by, &entries[a], today).0.cmp(&group_bucket(by, &entries[b], today).0)
                });
            }
        }
        let today = today_num();
        let mut rows: Vec<RowKind> = Vec::with_capacity(idx.len() + 8);
        let mut vis: Vec<usize> = Vec::with_capacity(idx.len());
        let mut row_of: Vec<usize> = Vec::with_capacity(idx.len());
        let mut i = 0;
        while i < idx.len() {
            let label = if by == GroupBy::None {
                String::new()
            } else {
                group_bucket(by, &self.entries[idx[i]], today).1
            };
            let mut j = i + 1;
            if by != GroupBy::None {
                while j < idx.len() && group_bucket(by, &self.entries[idx[j]], today).1 == label {
                    j += 1;
                }
                rows.push(RowKind::Header {
                    key: label.clone(),
                    label: format!("{label} ({})", j - i),
                });
            }
            if by == GroupBy::None || !self.collapsed.contains(&label) {
                for k in i..j {
                    row_of.push(rows.len());
                    rows.push(RowKind::Item(vis.len()));
                    vis.push(idx[k]);
                }
            }
            i = j;
        }
        self.visible = vis;
        self.row_seq = rows;
        self.row_of_vi = row_of;
        self.visible_dirty = false;
    }

    /// Cached "C:\ 剩余 …" segment for the current volume (recomputed only
    /// when the volume root changes); None hides the segment.
    fn free_segment(&mut self) -> Option<String> {
        let root = self
            .current
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        if root.is_empty() {
            return None;
        }
        let hit = matches!(&self.free_cache, Some((k, _)) if *k == root);
        if !hit {
            let seg = disk_free_segment(&self.current);
            self.free_cache = Some((root, seg));
        }
        match &self.free_cache {
            Some((_, seg)) => seg.clone(),
            None => None,
        }
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        // visible order first, then anything else selected
        let mut out: Vec<PathBuf> = self
            .visible
            .iter()
            .filter_map(|&i| {
                let e = &self.entries[i];
                self.selected.contains(&e.path).then(|| e.path.clone())
            })
            .collect();
        for p in &self.selected {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
        out
    }

    fn preview_target(&self) -> Option<PathBuf> {
        if self.selected.len() == 1 {
            self.selected.iter().next().cloned()
        } else {
            None
        }
    }

    fn preview_loaded(&self, path: &Path) -> bool {
        matches!(&self.preview_text, Some((p, _)) if p == path)
            || matches!(&self.preview_table, Some((p, _)) if p == path)
            || matches!(&self.preview_doc, Some((p, _)) if p == path)
            || matches!(&self.preview_slides, Some((p, _)) if p == path)
            || (self.preview_pdf_path.as_deref() == Some(path)
                && (self.preview_pdf_done || !self.preview_pdf_textures.is_empty() || self.preview_pdf_total > 0))
    }

}

fn tab_title(t: &BrowseTab) -> String {
    if t.recycle_mode {
        return "回收站".into();
    }
    match t.current.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => t.current.display().to_string(),
    }
}

#[derive(Clone, PartialEq)]
enum DropDest {
    Dir(PathBuf),
    Recycle,
}

struct RubberDrag {
    start: Pos2,
    tab_id: u64,
    prior: HashSet<PathBuf>,
    active: bool,
    ctrl_at_start: bool,
}

struct FileDrag {
    start: Pos2,
    item: PathBuf,
    tab_id: u64,
    alt: bool,
    active: bool,
    payload: Vec<PathBuf>,
}

/// Shell texture cache key: path + kind + mtime/secs + size, so external
/// edits (new mtime/size) naturally miss and re-request.
type ShellKey = (PathBuf, shell::ShellKind, i64, u64);

struct App {
    ctx: egui::Context,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    thumb_tx: mpsc::Sender<PathBuf>,

    tabs: Vec<BrowseTab>,
    active: usize,
    next_tab_id: u64,
    next_list_id: u64,

    clipboard: Vec<PathBuf>,
    cut: bool,
    ext_clip_at: Instant,
    ext_clip_ok: bool,
    internal_stamp: Option<Instant>,
    last_ext_snapshot: Option<(Vec<PathBuf>, bool)>,
    ext_newer: bool,

    props_target: Option<PathBuf>,
    props_dir_info: Option<(u64, u64)>,
    props_id: u64,
    confirm_perm_delete: bool,
    confirm_empty_bin: bool,
    dark: bool,
    titlebar_synced: bool,
    titlebar_at: Option<Instant>,

    op_running: bool,
    op_done: u64,
    op_total: u64,
    op_label: String,
    op_cancel: Arc<AtomicBool>,

    error: Option<String>,
    thumbs: std::collections::HashMap<PathBuf, TextureHandle>,
    thumb_requested: HashSet<PathBuf>,
    preview_on: bool,
    // Animations (all time-boxed; repaints requested only while running).
    theme_anim: Option<(bool, Instant)>, // (from_dark, start)
    preview_anim: Option<(Instant, f32, f32)>, // (start, from_w, to_w)
    preview_width: f32,
    tab_fade: Option<Instant>,
    last_tab_id: u64,

    /// Persisted explicit widths: [名称， 日期， 类型， 大小].
    cols: [f32; 4],
    col_name_set: bool,
    drive_cache: Vec<char>,
    drive_at: Option<Instant>,
    // Sidebar tree (session-only): loaded children, in-flight/done dedupe, expanded nodes.
    tree_cache: std::collections::HashMap<PathBuf, Vec<PathBuf>>,
    tree_requested: HashSet<PathBuf>,
    tree_expanded: HashSet<PathBuf>,
    // Real shell icons/thumbnails (STA worker in shell.rs).
    shell_handle: shell::ShellHandle,
    shell_rx: mpsc::Receiver<shell::Response>,
    shell_cache: std::collections::HashMap<ShellKey, TextureHandle>,
    shell_requested: HashSet<ShellKey>,
    shell_pending: std::collections::HashMap<u64, ShellKey>,
    shell_nonce: u64,
    // IFileOperation engine state (see shell.rs): readiness, legacy retry
    // closure for the in-flight op, post-op-success hook, succeeded list.
    shell_progress_rx: mpsc::Receiver<shell::OpProgress>,
    engine_ready: Option<bool>,
    op_retry: Option<Box<dyn FnOnce(&mut Self)>>,
    op_after: Option<Box<dyn FnOnce(&mut Self, &[PathBuf])>>,
    pending_succeeded: Vec<PathBuf>,

    // Drag & drop (rubber band + internal file drag). Drop-target rects are
    // re-registered by sidebar/tab-strip/breadcrumb every frame.
    rubber: Option<RubberDrag>,
    file_drag: Option<FileDrag>,
    drop_targets: Vec<(Rect, DropDest)>,
    item_rects: Vec<(Rect, PathBuf)>,
}

/// App code keeps using `self.current` etc.: they resolve through Deref to
/// the ACTIVE tab. Global fields (clipboard, dark, cols, ...) shadow nothing
/// because BrowseTab has no fields of those names.
impl std::ops::Deref for App {
    type Target = BrowseTab;
    fn deref(&self) -> &BrowseTab { &self.tabs[self.active] }
}
impl std::ops::DerefMut for App {
    fn deref_mut(&mut self) -> &mut BrowseTab { &mut self.tabs[self.active] }
}

// ---------------------------------------------------------------- helpers

fn fmt_size(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut val = n as f64;
    let mut u = 0;
    while val >= 1024.0 && u < UNITS.len() - 1 {
        val /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{val:.1} {}", UNITS[u])
    }
}

#[repr(C)]
struct FileTimeFt { lo: u32, hi: u32 }
#[repr(C)]
struct SystemTimeSt { year: u16, month: u16, _dow: u16, day: u16, hour: u16, minute: u16, _sec: u16, _ms: u16 }

/// UTC unix secs -> local "YYYY-MM-DD HH:MM" via FileTimeToLocalFileTime +
/// FileTimeToSystemTime (accurate incl. DST); falls back to UTC civil math.
fn fmt_time(secs: i64) -> String {
    if secs > 0 {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn FileTimeToLocalFileTime(src: *const FileTimeFt, dst: *mut FileTimeFt) -> i32;
            fn FileTimeToSystemTime(src: *const FileTimeFt, dst: *mut SystemTimeSt) -> i32;
        }
        let ft100 = (secs as i128 + 11_644_473_600) * 10_000_000;
        let src = FileTimeFt { lo: (ft100 as u64 & 0xFFFF_FFFF) as u32, hi: (ft100 as u64 >> 32) as u32 };
        let mut local = FileTimeFt { lo: 0, hi: 0 };
        let mut st = SystemTimeSt { year: 0, month: 0, _dow: 0, day: 0, hour: 0, minute: 0, _sec: 0, _ms: 0 };
        unsafe {
            if FileTimeToLocalFileTime(&src, &mut local) != 0
                && FileTimeToSystemTime(&local, &mut st) != 0
                && st.year > 0
            {
                return format!("{:04}-{:02}-{:02} {:02}:{:02}", st.year, st.month, st.day, st.hour, st.minute);
            }
        }
    }
    fmt_time_utc(secs)
}

fn fmt_time_utc(secs: i64) -> String {
    if secs <= 0 {
        return "—".into();
    }
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", tod / 3600, (tod % 3600) / 60)
}

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Small right-pointing triangle rotated by `frac`×90° (0=▸, 1=▾), driven
/// by egui's animate_bool at the call site (~system animation duration).
fn paint_chevron(p: &egui::Painter, center: Pos2, frac: f32, color: Color32) {
    let ang = frac.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
    let (s, c) = ang.sin_cos();
    let pts: Vec<Pos2> = [(5.0, 0.0), (-4.0, -5.0), (-4.0, 5.0)]
        .iter()
        .map(|&(x, y)| Pos2::new(center.x + x * c - y * s, center.y + x * s + y * c))
        .collect();
    p.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
}

/// Natural-order comparison of already-lowercased names: digit runs
/// compare by numeric value (file2 < file10); equal values tie-break on
/// fewer leading zeros. Non-digit chars compare directly.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    let mut tie = Equal;
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return tie,
            (None, Some(_)) => return Less,
            (Some(_), None) => return Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let (mut na, mut nb) = (ca.to_string(), cb.to_string());
                    while ai.peek().is_some_and(|c| c.is_ascii_digit()) {
                        na.push(ai.next().unwrap());
                    }
                    while bi.peek().is_some_and(|c| c.is_ascii_digit()) {
                        nb.push(bi.next().unwrap());
                    }
                    let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                    let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if ord != Equal {
                        return ord;
                    }
                    if tie == Equal {
                        tie = na.len().cmp(&nb.len());
                    }
                } else if ca != cb {
                    return ca.cmp(&cb);
                }
            }
        }
    }
}

/// Days since 1970-01-01 for a civil date (Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Day number of a local "YYYY-MM-DD…" prefix (same local basis as fmt_time).
fn date_num(s: &str) -> Option<i64> {
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let m: i64 = s.get(5..7)?.parse().ok()?;
    let d: i64 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

fn today_num() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    date_num(&fmt_time(now)).unwrap_or(0)
}

/// Monday of the week containing day `n` (day 0 = 1970-01-01, a Thursday).
fn week_start(n: i64) -> i64 {
    n - (n + 3).rem_euclid(7)
}

/// Grid card (width, height) per zoom step; index 2 = the original size.
const GRID_STEPS: [(f32, f32); 6] = [
    (96.0, 118.0),
    (112.0, 134.0),
    (130.0, 148.0),
    (156.0, 176.0),
    (190.0, 214.0),
    (232.0, 260.0),
];

/// "C:\ 剩余 123 GB" for the volume holding `current`, via GetDiskFreeSpaceExW.
fn disk_free_segment(current: &Path) -> Option<String> {
    let root = current.components().next()?.as_os_str().to_string_lossy().into_owned();
    if root.is_empty() {
        return None;
    }
    let mut label = root;
    if !label.ends_with('\\') {
        label.push('\\');
    }
    let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(dir: *const u16, free_avail: *mut u64, total: *mut u64, total_free: *mut u64) -> i32;
    }
    let (mut avail, mut total, mut total_free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut total_free) };
    if ok == 0 {
        return None;
    }
    Some(format!("{label} 剩余 {}", fmt_size(avail)))
}

fn entry_from(path: PathBuf, md: &std::fs::Metadata) -> Entry {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let modified = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Entry {
        path,
        name,
        ext,
        is_dir: md.is_dir(),
        size: if md.is_dir() { 0 } else { md.len() },
        modified,
        modified_str: fmt_time(modified),
        recycled_from: None,
    }
}

fn read_listing(dir: &Path) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let rd = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    for e in rd.flatten() {
        // symlink_metadata keeps broken links (metadata() would skip them);
        // real-dir-ness for a symlink still follows the target when it exists.
        let Ok(md) = e.path().symlink_metadata() else { continue };
        let mut entry = entry_from(e.path(), &md);
        if md.file_type().is_symlink() {
            entry.is_dir = std::fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false);
            if entry.is_dir { entry.size = 0; }
        }
        out.push(entry);
    }
    Ok(out)
}

/// Parse a `$Ixxxxxx` metadata file. Returns (original path, original size, deletion unix secs).
/// v2 layout (verified on this machine): u64 version=2 @0, u64 size @8, u64 FILETIME @16,
/// u32 char count @24, UTF-16LE path @28. Fallback: scan for a UTF-16 string whose char[1]==':'.
fn parse_recycled_info(b: &[u8]) -> Option<(PathBuf, u64, i64)> {
    let u64at = |o: usize| -> Option<u64> {
        Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
    };
    let decode_path = |start: usize| -> Option<PathBuf> {
        let mut units: Vec<u16> = Vec::new();
        let mut i = start;
        while i + 1 < b.len() {
            let u = u16::from_le_bytes([b[i], b[i + 1]]);
            if u == 0 {
                break;
            }
            units.push(u);
            i += 2;
            if units.len() > 4096 {
                break;
            }
        }
        let s = String::from_utf16_lossy(&units);
        let p = PathBuf::from(&s);
        // Accept drive paths, UNC, and relative-ish paths that parse to at
        // least one real component (restore blocks parent-less originals).
        let is_drive = units.len() >= 3 && units[1] == b':' as u16 && units[2] == b'\\' as u16;
        let is_unc = units.len() >= 2 && units[0] == b'\\' as u16 && units[1] == b'\\' as u16;
        let has_comp = p.components().count() >= 1;
        if !units.is_empty() && (is_drive || is_unc || has_comp) && p.file_name().is_some() {
            Some(p)
        } else {
            None
        }
    };
    if b.len() >= 28 && u64at(0) == Some(2) {
        let size = u64at(8).unwrap_or(0);
        let ft = u64at(16).unwrap_or(0);
        let secs = if ft > 11_644_473_600_000_000 {
            (ft / 10_000_000) as i64 - 11_644_473_600
        } else {
            0
        };
        if let Some(p) = decode_path(28) {
            return Some((p, size, secs));
        }
    }
    // fallback (v1 / unknown layout): first plausible drive-letter path
    let mut start = 16;
    while start + 6 <= b.len() && start <= 44 {
        if let Some(p) = decode_path(start) {
            return Some((p, 0, 0));
        }
        start += 2;
    }
    None
}

/// `$Rxxxx` data file <-> `$Ixxxxxx` metadata file in the same SID dir.
fn recycle_info_path(data: &Path) -> Option<PathBuf> {
    let name = data.file_name()?.to_string_lossy();
    let swapped = name.replacen("$R", "$I", 1);
    if swapped == name {
        return None;
    }
    Some(data.parent()?.join(swapped))
}

/// Current user's SID string via advapi32; None -> caller scans all SIDs.
fn current_user_sid() -> Option<String> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
        fn CloseHandle(obj: *mut c_void) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(proc: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(token: *mut c_void, class: u32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, out: *mut *mut u16) -> i32;
    }
    unsafe {
        let mut token: *mut c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), 0x0008, &mut token) == 0 { return None; }
        let mut need: u32 = 0;
        GetTokenInformation(token, 1, std::ptr::null_mut(), 0, &mut need);
        if need == 0 { CloseHandle(token); return None; }
        let mut words = vec![0usize; (need as usize + 7) / 8];
        let ok = GetTokenInformation(token, 1, words.as_mut_ptr() as *mut c_void, need, &mut need);
        CloseHandle(token);
        if ok == 0 { return None; }
        let sid = words[0] as *const c_void; // TOKEN_USER.User.Sid is first field
        if sid.is_null() { return None; }
        let mut p: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut p) == 0 || p.is_null() { return None; }
        let mut len = 0usize;
        while *p.add(len) != 0 { len += 1; }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
        LocalFree(p as *mut c_void);
        Some(s)
    }
}

fn scan_recycle_bin() -> Vec<Entry> {
    let mut out = Vec::new();
    let user_sid = current_user_sid();
    for c in b'A'..=b'Z' {
        let bin = PathBuf::from(format!("{}:\\$Recycle.Bin", c as char));
        let Ok(sids) = std::fs::read_dir(&bin) else { continue };
        for sid in sids.flatten() {
            if !sid.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            if let Some(u) = &user_sid {
                if sid.file_name().to_string_lossy() != *u { continue; }
            }
            let Ok(files) = std::fs::read_dir(sid.path()) else { continue };
            for f in files.flatten() {
                let fname = f.file_name().to_string_lossy().into_owned();
                if !fname.starts_with("$I") {
                    continue;
                }
                let data = sid.path().join(format!("$R{}", &fname[2..]));
                let Ok(md) = std::fs::metadata(&data) else { continue };
                let bytes = {
                    use std::io::Read;
                    let mut b = Vec::new();
                    if let Ok(fh) = std::fs::File::open(f.path()) {
                        let _ = fh.take(64 * 1024).read_to_end(&mut b);
                    }
                    b
                };
                let (orig, orig_size, deleted) = parse_recycled_info(&bytes).unwrap_or_else(|| {
                    (PathBuf::from(fname.trim_start_matches("$I")), 0, 0)
                });
                let name = orig
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| orig.display().to_string());
                let ext = orig
                    .extension()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                out.push(Entry {
                    path: data,
                    name,
                    ext,
                    is_dir: md.is_dir(),
                    size: if md.is_dir() { orig_size } else if orig_size > 0 { orig_size } else { md.len() },
                    modified: deleted,
                    modified_str: fmt_time(deleted),
                    recycled_from: Some(orig),
                });
            }
        }
    }
    out
}

/// Iterative recursive search. Skips symlinked dirs (loop safety), caps results.
fn search_listing(root: &Path, query_lower: &str) -> Vec<Entry> {
    const CAP: usize = 100_000;
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                let name_hit = e.file_name().to_string_lossy().to_lowercase().contains(query_lower);
                if name_hit {
                    if let Ok(md) = e.metadata() {
                        out.push(entry_from(p.clone(), &md));
                    }
                }
                if out.len() < CAP {
                    stack.push(p);
                }
            } else if e.file_name().to_string_lossy().to_lowercase().contains(query_lower) {
                if let Ok(md) = e.metadata() {
                    out.push(entry_from(p, &md));
                }
                if out.len() >= CAP {
                    return out;
                }
            }
        }
    }
    out
}

fn walk_size(root: &Path) -> (u64, u64) {
    let (mut bytes, mut count) = (0u64, 0u64);
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else {
                count += 1;
                if let Ok(md) = e.metadata() {
                    bytes += md.len();
                }
            }
        }
    }
    (bytes, count)
}

fn total_size(paths: &[PathBuf]) -> u64 {
    paths
        .iter()
        .map(|p| {
            if p.is_dir() {
                walk_size(p).0
            } else {
                std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
            }
        })
        .sum()
}

fn unique_dest(dir: &Path, name: &str) -> PathBuf {
    let mut cand = dir.join(name);
    if !cand.exists() {
        return cand;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2.. {
        cand = dir.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    cand
}

/// Copy semantics: symlinks/junctions are RECREATED as links (never followed,
/// so cycles cannot loop); dirs recurse; files copy bytes.
fn copy_recursive(src: &Path, dst: &Path, cancel: &AtomicBool, done: &mut u64) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    let md = std::fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    let ft = md.file_type();
    if ft.is_symlink() {
        let target = std::fs::read_link(src).map_err(|e| e.to_string())?;
        let resolved = if target.is_absolute() { target.clone() } else { src.parent().map(|p| p.join(&target)).unwrap_or(target.clone()) };
        let res = if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(&target, dst)
        } else {
            std::os::windows::fs::symlink_file(&target, dst)
        };
        res.map_err(|e| e.to_string())?;
        *done += md.len();
        Ok(())
    } else if ft.is_dir() {
        std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        for e in std::fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
            copy_recursive(&e.path(), &dst.join(e.file_name()), cancel, done)?;
        }
        Ok(())
    } else {
        let len = md.len();
        std::fs::copy(src, dst).map_err(|e| e.to_string())?;
        *done += len;
        Ok(())
    }
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() && !md.file_type().is_symlink() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) => Err(e),
    }
}

fn valid_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." { return false; }
    if name.ends_with('.') || name.ends_with(' ') { return false; }
    if name.chars().any(|c| c.is_control() || matches!(c, '*' | '?' | '"' | '<' | '>' | '|' | ':' | '/' | '\\')) {
        return false;
    }
    let base = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") { return false; }
    if base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) {
        let d = base.as_bytes()[3];
        if (b'1'..=b'9').contains(&d) { return false; }
    }
    true
}

/// Heuristic: lossy-decoded bytes that are really binary (many U+FFFD / NULs).
fn looks_binary(s: &str) -> bool {
    if s.contains('\0') {
        return true;
    }
    let total = s.chars().count();
    if total == 0 {
        return false;
    }
    let bad = s.chars().filter(|c| *c == '\u{FFFD}').count();
    bad * 20 > total // >5% replacement chars
}

/// Single-pass XML entity decoding (named + numeric).
fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let ent = &after[..semi];
        let decoded: Option<char> = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => out.push(c),
            None => {
                out.push('&');
                out.push_str(ent);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

const OFFICE_CAP: usize = 32 * 1024 * 1024;

fn read_capped(path: &Path, cap: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take((cap + 1) as u64).read_to_end(&mut buf).ok()?;
    if buf.len() > cap { None } else { Some(buf) }
}

fn zip_entry<R: std::io::Read + std::io::Seek>(ar: &mut zip::ZipArchive<R>, name: &str) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    ar.by_name(name).ok()?.take((OFFICE_CAP + 1) as u64).read_to_end(&mut buf).ok()?;
    if buf.len() > OFFICE_CAP { None } else { Some(buf) }
}

fn local_name(n: &[u8]) -> &[u8] {
    match n.iter().rposition(|&b| b == b':') {
        Some(i) => &n[i + 1..],
        None => n,
    }
}

fn attr_val(e: &quick_xml::events::BytesStart<'_>, local: &str) -> Option<String> {
    e.attributes().filter_map(|a| a.ok()).find(|a| local_name(a.key.as_ref().as_bytes()) == local.as_bytes())
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok())
        .map(|c| c.into_owned())
}

fn ref_text(name: &[u8]) -> String {
    // quick-xml 0.42 surfaces &amp; etc. as GeneralRef events.
    match name {
        b"amp" => "&".into(),
        b"lt" => "<".into(),
        b"gt" => ">".into(),
        b"quot" => "\"".into(),
        b"apos" => "'".into(),
        _ => {
            let s = String::from_utf8_lossy(name);
            if let Some(num) = s.strip_prefix('#') {
                let cp = i64::from_str_radix(num.strip_prefix('x').unwrap_or(num), if num.starts_with('x') { 16 } else { 10 }).unwrap_or(-1);
                if cp >= 0 { return char::from_u32(cp as u32).map(|c| c.to_string()).unwrap_or_default(); }
            }
            String::new()
        }
    }
}

/// Render PDF pages to images on the caller (worker) thread: page width
/// scaled to ~640 px, at most 30 pages, input capped at 32 MB. Pages stream
/// back one by one. The pixmap buffer is premultiplied, but with an opaque
/// WHITE page background every pixel's alpha is 255, so premultiplied ==
/// unmultiplied and can be handed to egui as-is.
fn render_pdf_preview(path: &Path, tx: &mpsc::Sender<Msg>, ctx: &egui::Context, tab_id: u64, pgen: u64) {
    let fail = || {
        let _ = tx.send(Msg::PreviewText(tab_id, pgen, path.to_path_buf(), "（无法预览此 PDF）".into()));
        ctx.request_repaint();
    };
    let Some(bytes) = read_capped(path, OFFICE_CAP) else { return fail() };
    let Ok(pdf) = hayro::hayro_syntax::Pdf::new(bytes) else { return fail() };
    let total = pdf.pages().len().min(30);
    let _ = tx.send(Msg::PreviewPdfBegin(tab_id, pgen, path.to_path_buf(), total));
    ctx.request_repaint();
    let cache = hayro::RenderCache::new();
    let interpreter = hayro::hayro_interpret::InterpreterSettings::default();
    let render_settings = hayro::RenderSettings::default();
    for page in pdf.pages().iter().take(30) {
        let (w, h) = page.render_dimensions();
        if w <= 0.0 || h <= 0.0 { continue; }
        let scale = 640.0 / w;
        let pixmap = hayro::render(
            page,
            &cache,
            &interpreter,
            &render_settings,
            &hayro::PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: hayro::vello_cpu::color::palette::css::WHITE,
            },
        );
        let img = egui::ColorImage::from_rgba_unmultiplied(
            [pixmap.width() as usize, pixmap.height() as usize],
            pixmap.data_as_u8_slice(),
        );
        let _ = tx.send(Msg::PreviewPdfPage(tab_id, pgen, path.to_path_buf(), Arc::new(img)));
        ctx.request_repaint();
    }
    let _ = tx.send(Msg::PreviewPdfDone(tab_id, pgen, path.to_path_buf()));
    ctx.request_repaint();
}

fn parse_csv_text(text: &str) -> Vec<Vec<CellData>> {
    let first = text.lines().next().unwrap_or("");
    let delim = if first.contains(',') { ',' } else if first.contains(';') { ';' } else { ',' };
    let mut rows: Vec<Vec<CellData>> = text.lines().take(200).map(|line| {
        split_csv_line(line, delim).into_iter().take(13)
            .map(|t| CellData { text: t, bold: false, italic: false, size: 11.0 })
            .collect()
    }).collect();
    while rows.last().is_some_and(|r| r.iter().all(|c| c.text.is_empty())) {
        rows.pop();
    }
    rows
}

fn split_csv_line(line: &str, delim: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') { cur.push('"'); chars.next(); } else { quoted = false; }
            } else { cur.push(c); }
        } else if c == '"' {
            quoted = true;
        } else if c == delim {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn parse_xlsx(path: &Path) -> Option<Vec<Vec<CellData>>> {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) > OFFICE_CAP as u64 { return None; }
    use calamine::Reader;
    let mut wb: calamine::Xlsx<std::io::BufReader<std::fs::File>> = calamine::open_workbook(path).ok()?;
    let sheet = wb.sheet_names().first()?.clone();
    let range = wb.worksheet_range(&sheet).ok()?;
    let styles = wb.worksheet_style(&sheet).ok();
    let (sr, sc) = range.start().unwrap_or((0, 0));
    let mut rows = Vec::new();
    for (r, row) in range.rows().take(200).enumerate() {
        let mut cells = Vec::new();
        for (c, cell) in row.iter().take(13).enumerate() {
            let text = match cell {
                calamine::Data::Int(i) => i.to_string(),
                calamine::Data::Float(f) => f.to_string(),
                calamine::Data::String(s) => s.clone(),
                calamine::Data::Bool(b) => b.to_string(),
                calamine::Data::DateTime(dt) => fmt_excel_dt(dt),
                calamine::Data::DateTimeIso(s) | calamine::Data::DurationIso(s) => s.clone(),
                calamine::Data::Error(e) => format!("{e:?}"),
                calamine::Data::Empty => String::new(),
            };
            let (mut bold, mut italic, mut size) = (false, false, 11.0f32);
            if let Some(st) = styles.as_ref().and_then(|s| s.get((sr + r as u32, sc + c as u32))) {
                if let Some(f) = &st.font {
                    bold = f.is_bold();
                    italic = f.is_italic();
                    if let Some(sz) = f.size { size = sz as f32; }
                }
            }
            cells.push(CellData { text, bold, italic, size });
        }
        rows.push(cells);
    }
    while rows.last().is_some_and(|r| r.iter().all(|c| c.text.is_empty())) {
        rows.pop();
    }
    Some(rows)
}

fn fmt_excel_dt(dt: &calamine::ExcelDateTime) -> String {
    if dt.is_duration() {
        let secs = (dt.as_f64() * 86400.0).round() as i64;
        return format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60);
    }
    let (y, m, d, hh, mm, ss, _) = dt.to_ymd_hms_milli();
    if hh == 0 && mm == 0 && ss == 0 {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
    }
}

fn bool_attr(v: Option<String>) -> bool {
    !matches!(v.as_deref(), Some("false" | "0" | "off"))
}

fn parse_hex_color(v: &str) -> Option<Color32> {
    if v.len() != 6 { return None; }
    let r = u8::from_str_radix(&v[0..2], 16).ok()?;
    let g = u8::from_str_radix(&v[2..4], 16).ok()?;
    let b = u8::from_str_radix(&v[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

/// DOCX via streaming quick-xml events over word/document.xml.
/// Ceiling: paragraphs inside a table cell are joined into one paragraph
/// with " | " separators (one output line per cell); theme colors,
/// textboxes and floating shapes are ignored.
fn parse_docx(path: &Path) -> Option<Vec<Vec<RunData>>> {
    use quick_xml::events::Event;
    let bytes = read_capped(path, OFFICE_CAP)?;
    let mut ar = zip::ZipArchive::new(std::io::Cursor::new(&bytes[..])).ok()?;
    let xml = zip_entry(&mut ar, "word/document.xml")?;
    let mut reader = quick_xml::Reader::from_reader(std::io::Cursor::new(xml));
    reader.config_mut().allow_dangling_amp = true;
    let mut paras: Vec<Vec<RunData>> = Vec::new();
    let mut cur: Vec<RunData> = Vec::new();
    let mut cell_buf: Vec<RunData> = Vec::new();
    let mut cell_has = false;
    let mut tc_depth = 0usize;
    let (mut para_size, mut para_bold) = (12.0f32, false);
    let (mut run_bold, mut run_italic, mut run_color) = (false, false, None::<Color32>);
    let mut run_size: Option<f32> = None;
    let (mut in_rpr, mut in_t) = (false, false);
    let mut buf = Vec::new();
    loop {
        let ev = reader.read_event_into(&mut buf).ok()?;
        let empty = matches!(ev, Event::Empty(_));
        match ev {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => {
                match local_name(e.name().as_ref().as_bytes()) {
                    b"p" if !empty => {
                        cur.clear();
                        para_size = 12.0; para_bold = false;
                        run_bold = false; run_italic = false; run_size = None; run_color = None;
                    }
                    b"pStyle" => {
                        let v = attr_val(&e, "val").unwrap_or_default().to_lowercase();
                        let compact: String = v.chars().filter(|c| !c.is_whitespace()).collect();
                        if compact.contains("heading1") { para_size = 20.0; para_bold = true; }
                        else if compact.contains("heading2") { para_size = 16.0; para_bold = true; }
                        else if compact.contains("heading3") { para_size = 14.0; para_bold = true; }
                        else if compact.contains("title") { para_size = 26.0; para_bold = true; }
                    }
                    b"tc" if !empty => { tc_depth += 1; cell_buf.clear(); cell_has = false; }
                    b"r" if !empty => {
                        run_bold = para_bold; run_italic = false; run_size = None; run_color = None; in_rpr = false;
                    }
                    b"rPr" => in_rpr = !empty,
                    b"b" if in_rpr => run_bold = bool_attr(attr_val(&e, "val")),
                    b"i" if in_rpr => run_italic = bool_attr(attr_val(&e, "val")),
                    b"sz" if in_rpr => {
                        if let Some(v) = attr_val(&e, "val").and_then(|s| s.parse::<f32>().ok()) { run_size = Some(v / 2.0); }
                    }
                    b"color" if in_rpr => {
                        run_color = attr_val(&e, "val").and_then(|d| parse_hex_color(&d));
                    }
                    b"t" if !empty => in_t = true,
                    b"br" => cur.push(RunData { text: "\n".into(), bold: run_bold, italic: run_italic, size: run_size.unwrap_or(para_size), color: run_color }),
                    b"tab" => cur.push(RunData { text: " ".into(), bold: run_bold, italic: run_italic, size: run_size.unwrap_or(para_size), color: run_color }),
                    _ => {}
                }
            }
            Event::End(e) => {
                match local_name(e.name().as_ref().as_bytes()) {
                    b"t" => in_t = false,
                    b"rPr" => in_rpr = false,
                    b"p" => {
                        if tc_depth > 0 {
                            if cell_has {
                                cell_buf.push(RunData { text: " | ".into(), bold: false, italic: false, size: para_size, color: None });
                            }
                            cell_buf.extend(std::mem::take(&mut cur));
                            cell_has = true;
                        } else {
                            paras.push(std::mem::take(&mut cur));
                        }
                    }
                    b"tc" => {
                        tc_depth = tc_depth.saturating_sub(1);
                        if cell_has || !cell_buf.is_empty() {
                            paras.push(std::mem::take(&mut cell_buf));
                        }
                        cell_has = false;
                    }
                    _ => {}
                }
            }
            Event::Text(t) if in_t => {
                cur.push(RunData { text: xml_unescape(t.as_ref()), bold: run_bold, italic: run_italic, size: run_size.unwrap_or(para_size), color: run_color });
            }
            Event::GeneralRef(r) if in_t => {
                let text = ref_text(r.as_ref().as_bytes());
                if !text.is_empty() {
                    cur.push(RunData { text, bold: run_bold, italic: run_italic, size: run_size.unwrap_or(para_size), color: run_color });
                }
            }
            Event::CData(c) if in_t => {
                cur.push(RunData { text: xml_unescape(c.as_ref()), bold: run_bold, italic: run_italic, size: run_size.unwrap_or(para_size), color: run_color });
            }
            _ => {}
        }
        buf.clear();
        if paras.len() > 1000 { break; }
    }
    Some(paras)
}

/// PPTX via quick-xml: slide size from presentation.xml, per-shape text runs
/// with a:off position fractions. Ceiling: no theme inheritance, charts,
/// pictures, groups or table positioning; successive paragraphs in one
/// shape stack with a fixed 0.085 slide-height step.
fn parse_pptx(path: &Path) -> Option<Vec<SlideData>> {
    use quick_xml::events::Event;
    let bytes = read_capped(path, OFFICE_CAP)?;
    let mut ar = zip::ZipArchive::new(std::io::Cursor::new(&bytes[..])).ok()?;
    let (mut slide_cx, mut slide_cy) = (12192000i64, 6858000i64);
    if let Some(xml) = zip_entry(&mut ar, "ppt/presentation.xml") {
        let mut reader = quick_xml::Reader::from_reader(std::io::Cursor::new(xml));
        reader.config_mut().allow_dangling_amp = true;
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e) | Event::Empty(e)) => {
                    if local_name(e.name().as_ref().as_bytes()) == b"sldSz" {
                        if let Some(v) = attr_val(&e, "cx").and_then(|s| s.parse::<i64>().ok()) { slide_cx = v; }
                        if let Some(v) = attr_val(&e, "cy").and_then(|s| s.parse::<i64>().ok()) { slide_cy = v; }
                    }
                    buf.clear();
                }
                Ok(Event::Eof) => break,
                Ok(_) => buf.clear(),
                Err(_) => break,
            }
        }
    }
    let slide_num = |name: &str| -> Option<u32> {
        name.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?.parse().ok()
    };
    let mut names: Vec<(u32, String)> = Vec::new();
    for i in 0..ar.len() {
        if let Ok(f) = ar.by_index(i) {
            let nm = f.name().map(|n| n.into_owned()).unwrap_or_default();
            if let Some(n) = slide_num(&nm) {
                names.push((n, nm));
            }
        }
    }
    names.sort();
    let mut slides = Vec::new();
    for (_, name) in names {
        let Some(xml) = zip_entry(&mut ar, &name) else { continue };
        let mut reader = quick_xml::Reader::from_reader(std::io::Cursor::new(xml));
        reader.config_mut().allow_dangling_amp = true;
        let mut texts: Vec<SlideText> = Vec::new();
        let (mut cur_x, mut cur_y) = (0i64, 0i64);
        let mut para_idx = 0usize;
        let (mut run_bold, mut run_italic) = (false, false);
        let mut run_size = 18.0f32;
        let mut run_color: Option<Color32> = None;
        let mut in_rpr = false;
        let mut in_t = false;
        let mut buf = Vec::new();
        loop {
            let Ok(ev) = reader.read_event_into(&mut buf) else { break };
            let empty = matches!(ev, Event::Empty(_));
            match ev {
                Event::Eof => break,
                Event::Start(e) | Event::Empty(e) => {
                    match local_name(e.name().as_ref().as_bytes()) {
                        b"sp" if !empty => { cur_x = 0; cur_y = 0; para_idx = 0; }
                        b"off" => {
                            if let Some(v) = attr_val(&e, "x").and_then(|s| s.parse::<i64>().ok()) { cur_x = v; }
                            if let Some(v) = attr_val(&e, "y").and_then(|s| s.parse::<i64>().ok()) { cur_y = v; }
                        }
                        b"r" if !empty => { run_bold = false; run_italic = false; run_size = 18.0; run_color = None; }
                        b"rPr" => {
                            in_rpr = !empty;
                            if let Some(v) = attr_val(&e, "sz").and_then(|s| s.parse::<f32>().ok()) { run_size = v / 100.0; }
                            if let Some(v) = attr_val(&e, "b") { run_bold = bool_attr(Some(v)); }
                            if let Some(v) = attr_val(&e, "i") { run_italic = bool_attr(Some(v)); }
                        }
                        b"srgbClr" if in_rpr => {
                            run_color = attr_val(&e, "val").and_then(|d| parse_hex_color(&d));
                        }
                        b"t" if !empty => in_t = true,
                        _ => {}
                    }
                }
                Event::End(e) => {
                    match local_name(e.name().as_ref().as_bytes()) {
                        b"t" => in_t = false,
                        b"rPr" => in_rpr = false,
                        b"p" => para_idx += 1,
                        _ => {}
                    }
                }
                Event::Text(t) if in_t => {
                    let text = xml_unescape(t.as_ref());
                    if !text.trim().is_empty() {
                        texts.push(SlideText {
                            x_frac: cur_x as f32 / slide_cx as f32,
                            y_frac: cur_y as f32 / slide_cy as f32 + para_idx as f32 * 0.085,
                            size_pt: run_size,
                            bold: run_bold,
                            italic: run_italic,
                            color: run_color,
                            text,
                        });
                    }
                }
                Event::GeneralRef(r) if in_t => {
                    let text = ref_text(r.as_ref().as_bytes());
                    if !text.is_empty() {
                        texts.push(SlideText {
                            x_frac: cur_x as f32 / slide_cx as f32,
                            y_frac: cur_y as f32 / slide_cy as f32 + para_idx as f32 * 0.085,
                            size_pt: run_size, bold: run_bold, italic: run_italic, color: run_color, text,
                        });
                    }
                }
                _ => {}
            }
            buf.clear();
        }
        slides.push(SlideData {
            aspect: slide_cx as f32 / slide_cy.max(1) as f32,
            width_pt: slide_cx as f32 / 12700.0,
            texts,
        });
    }
    Some(slides)
}

/// Group bucket (rank, label) for an entry. Date labels use the same local
/// dates as `modified_str`; missing/invalid times fall into 未知.
fn group_bucket(by: GroupBy, e: &Entry, today: i64) -> (i32, String) {
    match by {
        GroupBy::None => (0, String::new()),
        GroupBy::Date => {
            let Some(num) = date_num(&e.modified_str).filter(|_| e.modified > 0) else {
                return (5, "未知".into());
            };
            let diff = today - num;
            if diff <= 0 {
                (0, "今天".into())
            } else if diff == 1 {
                (1, "昨天".into())
            } else if week_start(num) == week_start(today) {
                (2, "本周".into())
            } else if week_start(num) == week_start(today) - 7 {
                (3, "上周".into())
            } else {
                (4, "更早".into())
            }
        }
        GroupBy::Type => (0, kind_label(e)),
        GroupBy::Size => {
            const KB: u64 = 1 << 10;
            const MB: u64 = 1 << 20;
            const GB: u64 = 1 << 30;
            if e.size >= GB {
                (0, "大于 1 GB".into())
            } else if e.size >= 100 * MB {
                (1, "100 MB – 1 GB".into())
            } else if e.size >= MB {
                (2, "1 MB – 100 MB".into())
            } else if e.size >= 100 * KB {
                (3, "100 KB – 1 MB".into())
            } else {
                (4, "小于 100 KB".into())
            }
        }
    }
}

/// Sidebar-tree children of `dir`: directories only, natural name order.
/// Unreadable/missing dirs yield an empty list (cached by the caller).
fn load_tree_children(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
        let is_dir = md.is_dir()
            || (md.file_type().is_symlink() && std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false));
        if is_dir {
            let lower = p.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            out.push((lower, p));
        }
    }
    out.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    out.into_iter().map(|(_, p)| p).collect()
}

/// Split typed path text into (parent dir to enumerate, lowercase prefix).
/// Relative parents resolve against `current`, mirroring Enter navigation.
fn completion_parent(text: &str, current: &Path) -> Option<(PathBuf, String)> {
    let t = text.trim().trim_matches('"');
    if t.is_empty() {
        return None;
    }
    let (parent_part, last): (&str, &str) = if t.ends_with('\\') || t.ends_with('/') {
        (t, "")
    } else if let Some(i) = t.rfind(['\\', '/']) {
        (&t[..i], &t[i + 1..])
    } else {
        ("", t)
    };
    let parent = if parent_part.is_empty() {
        current.to_path_buf()
    } else if Path::new(parent_part).is_absolute() || (parent_part.len() >= 2 && parent_part.as_bytes()[1] == b':') {
        PathBuf::from(parent_part)
    } else {
        current.join(parent_part)
    };
    Some((parent, last.to_lowercase()))
}

/// Completion hits in `dir` for `prefix` (lowercase): prefix matches first,
/// then substring matches; directories before files; natural name order.
fn load_completions(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut hits: Vec<(bool, bool, String, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let lower = name.to_lowercase();
        if prefix.is_empty() || lower.starts_with(prefix) || lower.contains(prefix) {
            let is_dir = std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false);
            hits.push((is_dir, lower.starts_with(prefix), lower, p));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then_with(|| natural_cmp(&a.2, &b.2)));
    hits.truncate(10);
    hits.into_iter().map(|h| h.3).collect()
}

fn kind_label(e: &Entry) -> String {
    if e.is_dir {
        "文件夹".into()
    } else if e.ext.is_empty() {
        "文件".into()
    } else {
        format!("{} 文件", e.ext.to_uppercase())
    }
}

fn ext_color(ext: &str, is_dir: bool) -> Color32 {
    if is_dir {
        return Color32::from_rgb(232, 178, 75);
    }
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "ico" => Color32::from_rgb(168, 120, 255),
        "mp3" | "wav" | "flac" | "aac" | "ogg" => Color32::from_rgb(240, 120, 180),
        "mp4" | "mkv" | "mov" | "avi" | "webm" => Color32::from_rgb(90, 180, 250),
        "zip" | "rar" | "7z" | "tar" | "gz" => Color32::from_rgb(250, 200, 90),
        "pdf" => Color32::from_rgb(235, 90, 90),
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" => Color32::from_rgb(110, 190, 255),
        "exe" | "msi" | "dll" => Color32::from_rgb(150, 160, 175),
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "java" | "go" | "json" | "toml" | "html" | "css" => {
            Color32::from_rgb(110, 210, 160)
        }
        _ => Color32::from_rgb(125, 135, 155),
    }
}

/// `--path <dir>` or a bare path arg sets the first tab; else home.
fn initial_dir() -> PathBuf {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--path=") {
            let p = PathBuf::from(v);
            return if p.is_dir() { p } else { home_dir() };
        }
        if a == "--path" {
            if let Some(v) = args.get(i + 1) {
                let p = PathBuf::from(v);
                return if p.is_dir() { p } else { home_dir() };
            }
            break;
        }
        if !a.starts_with('-') {
            let p = PathBuf::from(a);
            return if p.is_dir() { p } else { home_dir() };
        }
        i += 1;
    }
    home_dir()
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\"))
}

fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"));
    base.join("Ruler").join("settings.txt")
}

/// Column layout for [名称， 日期， 类型， 大小].
pub const COL_MINS: [f32; 4] = [60.0, 100.0, 80.0, 70.0];
pub const COL_GUTTER: f32 = 44.0;
pub const COL_GAP: f32 = 12.0;
pub const COL_DATE_DEF: f32 = 150.0;
pub const COL_TYPE_DEF: f32 = 110.0;
pub const COL_SIZE_DEF: f32 = 90.0;

/// Default name width when nothing is persisted yet: whatever the first
/// frame's available width leaves after the other three defaults.
pub const COL_MAX: f32 = 480.0;

fn default_name_width(avail_w: f32) -> f32 {
    (avail_w - COL_GUTTER - COL_GAP * 3.0 - COL_DATE_DEF - COL_TYPE_DEF - COL_SIZE_DEF)
        .clamp(COL_MINS[0], COL_MAX)
}

fn col_default(i: usize, avail_w: f32) -> f32 {
    match i {
        0 => default_name_width(avail_w),
        1 => COL_DATE_DEF,
        2 => COL_TYPE_DEF,
        _ => COL_SIZE_DEF,
    }
}

/// The ONE layout source: display widths for a content width `w`
/// (incl. the 44px icon gutter) from stored widths. Explorer-like rules:
/// slack goes to 名称; overflow shrinks 名称 first (floor 60), then
/// 日期/类型/大小 proportionally toward their mins (display-only — stored
/// widths are untouched here); below the mins everything scales to fit so
/// columns never overlap. When `name_set` is false, 名称 starts from its
/// derived default (absorb mode) instead of a stored value.
fn effective_cols(w: f32, cols: [f32; 4], name_set: bool) -> [f32; 4] {
    let usable = (w - COL_GUTTER - COL_GAP * 3.0).max(0.0);
    let mut eff: [f32; 4] = [
        if name_set { cols[0].clamp(COL_MINS[0], COL_MAX) } else { default_name_width(w) },
        cols[1].clamp(COL_MINS[1], COL_MAX),
        cols[2].clamp(COL_MINS[2], COL_MAX),
        cols[3].clamp(COL_MINS[3], COL_MAX),
    ];
    let total: f32 = eff.iter().sum();
    if total < usable {
        eff[0] += usable - total;
    } else if total > usable {
        let mut excess = total - usable;
        let shrink_name = (eff[0] - COL_MINS[0]).max(0.0).min(excess);
        eff[0] -= shrink_name;
        excess -= shrink_name;
        if excess > 0.0 {
            let caps: [f32; 3] = std::array::from_fn(|k| (eff[k + 1] - COL_MINS[k + 1]).max(0.0));
            let total_cap: f32 = caps.iter().sum();
            if total_cap >= excess && total_cap > 0.0 {
                for k in 0..3 {
                    eff[k + 1] -= excess * caps[k] / total_cap;
                }
            } else {
                for k in 0..3 {
                    eff[k + 1] = COL_MINS[k + 1];
                }
                let sum: f32 = eff.iter().sum();
                if sum > usable && sum > 0.0 {
                    let f = usable / sum;
                    for v in &mut eff {
                        *v *= f;
                    }
                }
            }
        }
    }
    eff
}

struct Settings {
    dark: bool,
    /// None when the file has no col_name yet (old settings): derive on first frame.
    col_name: Option<f32>,
    col_date: f32,
    col_type: f32,
    col_size: f32,
}

/// Parse %APPDATA%\Ruler\settings.txt (`key=value` lines) once.
/// Old files with only `dark=0/1` (or without col_name) still work.
fn load_settings() -> Settings {
    let mut s = Settings { dark: true, col_name: None, col_date: COL_DATE_DEF, col_type: COL_TYPE_DEF, col_size: COL_SIZE_DEF };
    if let Ok(txt) = std::fs::read_to_string(settings_path()) {
        for line in txt.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "dark" => s.dark = match v.trim() { "1" => true, "0" => false, _ => true },
                "col_name" => {
                    if let Ok(n) = v.trim().parse::<f32>() {
                        s.col_name = Some(n.clamp(COL_MINS[0], COL_MAX));
                    }
                }
                "col_date" => {
                    if let Ok(n) = v.trim().parse::<f32>() {
                        s.col_date = n.clamp(COL_MINS[1], COL_MAX);
                    }
                }
                "col_type" => {
                    if let Ok(n) = v.trim().parse::<f32>() {
                        s.col_type = n.clamp(COL_MINS[2], COL_MAX);
                    }
                }
                "col_size" => {
                    if let Ok(n) = v.trim().parse::<f32>() {
                        s.col_size = n.clamp(COL_MINS[3], COL_MAX);
                    }
                }
                _ => {}
            }
        }
    }
    s
}

// ---------------------------------------------------------------- app

/// Force the OS titlebar to follow the app theme (DWM immersive dark mode).
/// Returns false if the window wasn't found yet (caller retries next frame).
#[cfg(windows)]
fn set_titlebar_dark(dark: bool) -> bool {
    use std::ffi::c_void;
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(hwnd: *mut c_void, attr: u32, value: *const c_void, size: u32) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    }
    unsafe {
        let title: Vec<u16> = "Ruler 文件管理器"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        let v: i32 = dark as i32;
        DwmSetWindowAttribute(hwnd, 20, &v as *const i32 as *const c_void, 4);
        true
    }
}

#[cfg(not(windows))]
fn set_titlebar_dark(_dark: bool) -> bool {
    false
}

impl App {
    fn apply_theme(ctx: &egui::Context, dark: bool) {
        theme::apply(ctx, dark);
    }

    /// Single settings writer: ALWAYS writes every key from the live App
    /// fields, so a theme toggle can never clobber column widths (or the
    /// reverse), no matter which action triggered the save.
    fn save_settings(&self) {
        let p = settings_path();
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut txt = format!("dark={}\n", if self.dark { 1 } else { 0 });
        if self.col_name_set && self.cols[0] >= COL_MINS[0] {
            txt.push_str(&format!("col_name={:.0}\n", self.cols[0].clamp(COL_MINS[0], COL_MAX)));
        }
        txt.push_str(&format!(
            "col_date={:.0}\ncol_type={:.0}\ncol_size={:.0}\n",
            self.cols[1], self.cols[2], self.cols[3]
        ));
        let tmp = p.with_extension("txt.tmp");
        if std::fs::write(&tmp, &txt).is_ok() && std::fs::rename(&tmp, &p).is_err() {
            let _ = std::fs::write(&p, &txt);
        }
    }

    fn palette(&self) -> Palette {
        if let Some((from_dark, start)) = self.theme_anim {
            let t = (start.elapsed().as_secs_f32() / 0.25).clamp(0.0, 1.0);
            if t < 1.0 {
                return theme::lerp_palette(&theme::palette(from_dark), &theme::palette(self.dark), ease_out(t));
            }
        }
        theme::palette(self.dark)
    }

    /// Current preview-panel width: animated value mid-slide, else the
    /// stored (possibly user-resized) width, else 0 when fully closed.
    fn preview_cur_width(&self) -> f32 {
        if let Some((start, from, to)) = self.preview_anim {
            let t = (start.elapsed().as_secs_f32() / 0.20).clamp(0.0, 1.0);
            from + (to - from) * ease_out(t)
        } else if self.preview_on {
            self.preview_width
        } else {
            0.0
        }
    }

    fn toggle_preview(&mut self) {
        let from = self.preview_cur_width();
        self.preview_on = !self.preview_on;
        let to = if self.preview_on {
            if self.preview_width > 1.0 { self.preview_width } else { 320.0 }
        } else {
            0.0
        };
        self.preview_anim = Some((Instant::now(), from, to));
    }

    fn cur_tab_id(&self) -> u64 { self.tabs[self.active].id }
    fn tab_idx_by_id(&self, tab_id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == tab_id)
    }

    fn new_tab(&mut self, dir: PathBuf) {
        let tid = self.next_tab_id;
        self.next_tab_id += 1;
        self.next_list_id += 1;
        let lid = self.next_list_id;
        self.tabs.push(BrowseTab::new(tid, dir.clone(), lid));
        self.active = self.tabs.len() - 1;
        self.start_listing_for(tid, &dir, None, false, lid);
    }

    /// Closing the last tab exits the app (Explorer does the same).
    fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.tabs.remove(idx);
        if idx < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
    }

    /// Ctrl+N: a brand-new process window at the active tab's folder.
    fn spawn_new_window(&mut self) {
        let dir = {
            let t = &self.tabs[self.active];
            if t.recycle_mode { home_dir() } else { t.current.clone() }
        };
        match std::env::current_exe() {
            Ok(exe) => {
                if let Err(e) = std::process::Command::new(exe).arg("--path").arg(&dir).spawn() {
                    self.error = Some(format!("无法打开新窗口：{e}"));
                }
            }
            Err(e) => self.error = Some(format!("无法打开新窗口：{e}")),
        }
    }

    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let settings = load_settings();
        let dark = settings.dark;
        theme::apply_fonts(&ctx);
        Self::apply_theme(&ctx, dark);

        let (tx, rx) = mpsc::channel::<Msg>();
        let (thumb_tx, thumb_rx) = mpsc::channel::<PathBuf>();
        {
            let tx = tx.clone();
            let ctx2 = ctx.clone();
            std::thread::spawn(move || {
                while let Ok(p) = thumb_rx.recv() {
                    let img = (|| {
                        let dyn_img = image::ImageReader::open(&p).ok()?.decode().ok()?;
                        let small = dyn_img.thumbnail(320, 320);
                        let (w, h) = (small.width(), small.height());
                        let rgba = small.to_rgba8();
                        Some(egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw()))
                    })();
                    if let Some(img) = img {
                        let _ = tx.send(Msg::Thumb(p, Arc::new(img)));
                        ctx2.request_repaint();
                    }
                }
            });
        }

        let home = initial_dir();
        let (shell_handle, shell_rx, shell_progress_rx) = shell::spawn();
        let mut app = Self {
            ctx,
            tx,
            rx,
            thumb_tx,
            tabs: vec![BrowseTab::new(1, home.clone(), 1)],
            active: 0,
            next_tab_id: 2,
            next_list_id: 1,
            clipboard: Vec::new(),
            cut: false,
            ext_clip_at: Instant::now(),
            ext_clip_ok: false,
            internal_stamp: None,
            last_ext_snapshot: None,
            ext_newer: false,
            props_target: None,
            props_dir_info: None,
            props_id: 0,
            confirm_perm_delete: false,
            confirm_empty_bin: false,
            dark,
            titlebar_synced: false,
            titlebar_at: None,
            op_running: false,
            op_done: 0,
            op_total: 0,
            op_label: String::new(),
            op_cancel: Arc::new(AtomicBool::new(false)),
            error: None,
            thumbs: std::collections::HashMap::new(),
            thumb_requested: HashSet::new(),
            preview_on: true,
            theme_anim: None,
            preview_anim: None,
            preview_width: 320.0,
            tab_fade: None,
            last_tab_id: 1,
            cols: [
                settings.col_name.unwrap_or(0.0),
                settings.col_date,
                settings.col_type,
                settings.col_size,
            ],
            col_name_set: settings.col_name.is_some(),
            drive_cache: Vec::new(),
            drive_at: None,
            tree_cache: std::collections::HashMap::new(),
            tree_requested: HashSet::new(),
            tree_expanded: HashSet::new(),
            shell_handle,
            shell_rx,
            shell_cache: std::collections::HashMap::new(),
            shell_requested: HashSet::new(),
            shell_pending: std::collections::HashMap::new(),
            shell_nonce: 0,
            shell_progress_rx,
            engine_ready: None,
            op_retry: None,
            op_after: None,
            pending_succeeded: Vec::new(),
            rubber: None,
            file_drag: None,
            drop_targets: Vec::new(),
            item_rects: Vec::new(),
        };
        app.start_listing(&home, None, false, 1);
        app
    }

    fn start_listing(&mut self, dir: &Path, query: Option<String>, search: bool, id: u64) {
        let tid = self.cur_tab_id();
        self.start_listing_for(tid, dir, query, search, id);
    }

    fn start_listing_for(&mut self, tab_id: u64, dir: &Path, query: Option<String>, search: bool, id: u64) {
        if let Some(idx) = self.tab_idx_by_id(tab_id) {
            self.tabs[idx].loading = true;
            self.tabs[idx].from_search = search;
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let (v, err) = match &query {
                Some(q) => (search_listing(&dir, &q.to_lowercase()), None),
                None => match read_listing(&dir) {
                    Ok(v) => (v, None),
                    Err(e) => (Vec::new(), Some(format!("无法读取目录： {e}"))),
                },
            };
            let _ = tx.send(Msg::Listing(tab_id, id, v, err));
            ctx.request_repaint();
        });
    }

    fn start_recycle_listing(&mut self, id: u64) {
        let tid = self.cur_tab_id();
        self.start_recycle_for(tid, id);
    }

    fn start_recycle_for(&mut self, tab_id: u64, id: u64) {
        if let Some(idx) = self.tab_idx_by_id(tab_id) {
            self.tabs[idx].loading = true;
            self.tabs[idx].from_search = false;
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let v = scan_recycle_bin();
            let _ = tx.send(Msg::Listing(tab_id, id, v, None));
            ctx.request_repaint();
        });
    }

    fn enter_recycle(&mut self) {
        self.recycle_mode = true;
        self.rename_target = None;
        self.rename_pick_stem = false;
        self.selected.clear();
        self.anchor = None;
        self.search_text.clear();
        self.from_search = false;
        self.editing_path = false;
        self.next_list_id += 1;
        let id = self.next_list_id;
        self.list_id = id;
        self.start_recycle_listing(id);
    }

    /// Kick off a background child-dir load for a sidebar tree node (once).
    fn ensure_tree(&mut self, path: &Path) {
        if self.tree_cache.contains_key(path) || self.tree_requested.contains(path) {
            return;
        }
        self.tree_requested.insert(path.to_path_buf());
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let p = path.to_path_buf();
        std::thread::spawn(move || {
            let kids = load_tree_children(&p);
            let _ = tx.send(Msg::TreeChildren(p, kids));
            ctx.request_repaint();
        });
    }

    /// History jump with precomputed stacks (see the dropdown builders):
    /// identical state reset to do_back/do_fwd, stacks supplied by caller.
    fn jump_history(&mut self, target: PathBuf, new_back: Vec<PathBuf>, new_fwd: Vec<PathBuf>) {
        self.recycle_mode = false;
        self.back = new_back;
        self.fwd = new_fwd;
        self.current = target;
        self.rename_target = None;
        self.rename_pick_stem = false;
        self.selected.clear();
        self.anchor = None;
        self.search_text.clear();
        self.from_search = false;
        self.next_list_id += 1;
        let id = self.next_list_id;
        self.list_id = id;
        let cur = self.current.clone();
        self.start_listing(&cur, None, false, id);
    }

    /// Small ▾ menu next to the back/forward buttons listing that stack,
    /// most recent first. Picking an entry computes the truncated/rebuilt
    /// stacks (same semantics as repeated do_back/do_fwd) into `jump`.
    fn history_menu(&mut self, ui: &mut egui::Ui, is_back: bool, jump: &mut Option<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)>) {
        let (stack, cur) = if is_back {
            (self.back.clone(), self.current.clone())
        } else {
            (self.fwd.clone(), self.current.clone())
        };
        if stack.is_empty() {
            ui.add_enabled(false, egui::Button::new("▾"))
                .on_hover_text(if is_back { "后退历史" } else { "前进历史" });
            return;
        }
        ui.add_enabled_ui(!self.drag_active(), |ui| {
            ui.menu_button("▾", |ui| {
                for k in (0..stack.len()).rev() {
                    let lbl = ellipsize(
                        ui.painter(),
                        &stack[k].display().to_string(),
                        &FontId::proportional(13.0),
                        self.palette().text,
                        420.0,
                    );
                    if ui.selectable_label(false, lbl).clicked() {
                        if is_back {
                            let mut nf = self.fwd.clone();
                            nf.push(cur.clone());
                            for i in (k + 1..stack.len()).rev() {
                                nf.push(stack[i].clone());
                            }
                            *jump = Some((stack[k].clone(), stack[..k].to_vec(), nf));
                        } else {
                            let mut nb = self.back.clone();
                            nb.push(cur.clone());
                            for i in (k + 1..stack.len()).rev() {
                                nb.push(stack[i].clone());
                            }
                            *jump = Some((stack[k].clone(), nb, stack[..k].to_vec()));
                        }
                    }
                }
            });
        });
    }

    /// Spawn a completion query when the edited path text changed since the
    /// last request (and IME is not composing). Results arrive stale-checked
    /// by generation + exact text snapshot in poll_msgs.
    fn maybe_spawn_completion(&mut self, ctx: &egui::Context) {
        let composing = ctx.input(|i| {
            i.events.iter().any(|e| matches!(e, egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) if !text.is_empty()))
        });
        if composing {
            return;
        }
        let (text, cur) = {
            let t = &self.tabs[self.active];
            (t.path_text.clone(), t.current.clone())
        };
        if text.trim().is_empty() || text == self.tabs[self.active].complete_for {
            return;
        }
        match completion_parent(&text, &cur) {
            Some((parent, prefix)) if parent.is_dir() => {
                let tab = &mut self.tabs[self.active];
                tab.complete_gen += 1;
                let generation = tab.complete_gen;
                tab.complete_for = text.clone();
                let tx = self.tx.clone();
                let ctx2 = self.ctx.clone();
                std::thread::spawn(move || {
                    let items = load_completions(&parent, &prefix);
                    let _ = tx.send(Msg::Completions(generation, text, items));
                    ctx2.request_repaint();
                });
            }
            _ => {
                let tab = &mut self.tabs[self.active];
                tab.complete_for = text;
                tab.complete_items.clear();
            }
        }
    }

    fn navigate(&mut self, path: PathBuf, record: bool) {
        self.recycle_mode = false;
        if path.is_file() {
            let _ = open::that(&path);
            return;
        }
        if record {
            let c = self.current.clone();
            self.back.push(c);
            self.fwd.clear();
        }
        self.current = path.clone();
        self.rename_target = None;
        self.rename_pick_stem = false;
        self.scroll_to_index = None;
        self.type_buf.clear();
        self.selected.clear();
        self.anchor = None;
        self.search_text.clear();
        self.from_search = false;
        self.next_list_id += 1;
        let id = self.next_list_id;
        self.list_id = id;
        self.start_listing(&path, None, false, id);
    }

    fn refresh(&mut self) {
        let idx = self.active;
        self.refresh_tab_idx(idx);
    }

    fn refresh_tab_idx(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.next_list_id += 1;
        let id = self.next_list_id;
        let (tab_id, recycle, cur, q) = {
            let tab = &mut self.tabs[idx];
            tab.invalidate_preview();
            tab.list_id = id;
            let q = if tab.recursive && tab.from_search && !tab.search_text.is_empty() {
                Some(tab.search_text.clone())
            } else {
                None
            };
            (tab.id, tab.recycle_mode, tab.current.clone(), q)
        };
        if recycle {
            self.start_recycle_for(tab_id, id);
        } else {
            let search = q.is_some();
            self.start_listing_for(tab_id, &cur, q, search, id);
        }
    }

    fn poll_msgs(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Listing(tab_id, id, v, err) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let applied = {
                            let tab = &mut self.tabs[idx];
                            if id == tab.list_id {
                                tab.entries = v;
                                tab.loading = false;
                                tab.visible_dirty = true;
                                let have: HashSet<PathBuf> = tab.entries.iter().map(|e| e.path.clone()).collect();
                                tab.selected.retain(|p| have.contains(p));
                                true
                            } else {
                                false
                            }
                        };
                        if applied {
                            if let Some(e) = err {
                                self.error = Some(e);
                            }
                        }
                    }
                }
                Msg::OpProgress { done, total, label } => {
                    self.op_done = done;
                    self.op_total = total;
                    self.op_label = label;
                }
                Msg::OpDone(err) => {
                    self.op_running = false;
                    if let Some(e) = err {
                        if e != "已取消" {
                            self.error = Some(e);
                        }
                    }
                    // Refresh the active tab plus any tab showing the same
                    // folder (recycle tabs together), so a paste/delete is
                    // visible everywhere it matters.
                    let (adir, arec) = {
                        let t = &self.tabs[self.active];
                        (t.current.clone(), t.recycle_mode)
                    };
                    let targets: Vec<usize> = (0..self.tabs.len())
                        .filter(|&i| {
                            i == self.active
                                || (self.tabs[i].recycle_mode == arec
                                    && (arec || self.tabs[i].current == adir))
                        })
                        .collect();
                    for idx in targets {
                        self.refresh_tab_idx(idx);
                    }
                    // Engine post-op hook (e.g. $I cleanup after restore):
                    // runs once, for the op that just finished.
                    if let Some(hook) = self.op_after.take() {
                        let succ = std::mem::take(&mut self.pending_succeeded);
                        hook(self, &succ);
                    } else {
                        self.pending_succeeded.clear();
                    }
                    self.op_retry = None;
                }
                Msg::DirInfo(tab_id, id, bytes, count) => {
                    if id == self.props_id && self.tab_idx_by_id(tab_id).is_some() {
                        self.props_dir_info = Some((bytes, count));
                    }
                }
                Msg::Thumb(path, img) => {
                    if self.thumbs.len() > 400 {
                        self.thumbs.clear(); // bounded GPU memory
                        self.thumb_requested.clear();
                    }
                    let handle = self.ctx.load_texture(
                        format!("thumb_{}", path.display()),
                        (*img).clone(),
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumbs.insert(path, handle);
                }
                Msg::TreeChildren(parent, kids) => {
                    self.tree_cache.insert(parent, kids);
                }
                Msg::Completions(generation, snapshot, items) => {
                    let tab = &mut self.tabs[self.active];
                    if tab.editing_path && generation == tab.complete_gen && snapshot == tab.path_text {
                        tab.complete_items = items;
                    }
                }
                Msg::PreviewText(tab_id, pgen, path, text) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let tab = &mut self.tabs[idx];
                        if pgen == tab.preview_gen && tab.preview_pending.as_ref() == Some(&path) {
                            tab.preview_pending = None;
                        }
                        if pgen == tab.preview_gen && tab.preview_target().as_ref() == Some(&path) {
                            tab.preview_text = Some((path, text));
                        }
                    }
                }
                Msg::PreviewTable(tab_id, pgen, path, rows) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let tab = &mut self.tabs[idx];
                        if pgen == tab.preview_gen && tab.preview_pending.as_ref() == Some(&path) {
                            tab.preview_pending = None;
                        }
                        if pgen == tab.preview_gen && tab.preview_target().as_ref() == Some(&path) {
                            tab.preview_table = Some((path, rows));
                        }
                    }
                }
                Msg::PreviewDoc(tab_id, pgen, path, paras) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let tab = &mut self.tabs[idx];
                        if pgen == tab.preview_gen && tab.preview_pending.as_ref() == Some(&path) {
                            tab.preview_pending = None;
                        }
                        if pgen == tab.preview_gen && tab.preview_target().as_ref() == Some(&path) {
                            tab.preview_doc = Some((path, paras));
                        }
                    }
                }
                Msg::PreviewSlides(tab_id, pgen, path, slides) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let tab = &mut self.tabs[idx];
                        if pgen == tab.preview_gen && tab.preview_pending.as_ref() == Some(&path) {
                            tab.preview_pending = None;
                        }
                        if pgen == tab.preview_gen && tab.preview_target().as_ref() == Some(&path) {
                            tab.preview_slides = Some((path, slides));
                        }
                    }
                }
                Msg::PreviewPdfBegin(tab_id, pgen, path, total) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let tab = &mut self.tabs[idx];
                        if pgen == tab.preview_gen && tab.preview_target().as_ref() == Some(&path) {
                            tab.preview_pdf_path = Some(path);
                            tab.preview_pdf_total = total;
                            tab.preview_pdf_textures.clear();
                            tab.preview_pdf_done = false;
                        }
                    }
                }
                Msg::PreviewPdfPage(tab_id, pgen, path, img) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let ok = {
                            let tab = &self.tabs[idx];
                            pgen == tab.preview_gen
                                && tab.preview_target().as_ref() == Some(&path)
                                && tab.preview_pdf_path.as_ref() == Some(&path)
                        };
                        if ok {
                            let name = format!("pdf_{}_{}", path.display(), self.tabs[idx].preview_pdf_textures.len());
                            let handle = self.ctx.load_texture(name, (*img).clone(), egui::TextureOptions::LINEAR);
                            self.tabs[idx].preview_pdf_textures.push(handle);
                        }
                    }
                }
                Msg::PreviewPdfDone(tab_id, pgen, path) => {
                    if let Some(idx) = self.tab_idx_by_id(tab_id) {
                        let tab = &mut self.tabs[idx];
                        if pgen == tab.preview_gen && tab.preview_pending.as_ref() == Some(&path) {
                            tab.preview_pending = None;
                        }
                        if pgen == tab.preview_gen && tab.preview_pdf_path.as_ref() == Some(&path) {
                            tab.preview_pdf_done = true;
                        }
                    }
                }
            }
        }
        for tab in &mut self.tabs {
            if tab.visible_dirty {
                tab.rebuild_visible();
            }
        }
    }
    fn run_op(&mut self, label: &str, work: impl FnOnce(mpsc::Sender<Msg>, Arc<AtomicBool>) + Send + 'static) {
        if self.op_running {
            self.error = Some("已有操作正在进行".into());
            return;
        }
        self.op_running = true;
        self.op_done = 0;
        self.op_total = 0;
        self.op_label = label.to_string();
        self.op_cancel.store(false, Ordering::Relaxed);
        let tx = self.tx.clone();
        let cancel = self.op_cancel.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            work(tx.clone(), cancel);
            ctx.request_repaint();
        });
    }

    fn paste_ready(&mut self) -> bool {
        if self.recycle_mode {
            return false;
        }
        if self.ext_clip_at.elapsed() >= Duration::from_millis(500) {
            self.ext_clip_at = Instant::now();
            match clipboard::get_files() {
                Some(snap) => {
                    self.ext_clip_ok = true;
                    if self.last_ext_snapshot.as_ref() != Some(&snap) {
                        self.last_ext_snapshot = Some(snap.clone());
                        if self.internal_stamp.is_some() && snap.0 != self.clipboard {
                            self.ext_newer = true;
                        }
                    }
                }
                None => {
                    self.ext_clip_ok = false;
                    self.last_ext_snapshot = None;
                }
            }
        }
        !self.clipboard.is_empty() || self.ext_clip_ok
    }

    fn publish_clipboard(&mut self, cut: bool) {
        if self.clipboard.is_empty() {
            return;
        }
        if clipboard::set_files(&self.clipboard, cut) {
            self.internal_stamp = Some(Instant::now());
            self.last_ext_snapshot = Some((self.clipboard.clone(), cut));
            self.ext_newer = false;
        } else {
            self.error = Some("无法写入系统剪贴板（内部复制仍可用）".into());
        }
    }

    fn do_paste(&mut self) {
        if self.recycle_mode {
            self.error = Some("回收站中不能粘贴,请先还原".into());
            return;
        }
        if self.ext_newer || self.clipboard.is_empty() {
            if let Some((paths, ext_cut)) = clipboard::get_files() {
                if !paths.is_empty() {
                    self.clipboard = paths;
                    self.cut = ext_cut;
                }
            }
        }
        self.ext_newer = false;
        if self.clipboard.is_empty() || self.op_running {
            return;
        }
        // refuse pasting a folder into itself / a descendant
        let cur = self.current.clone();
        for src in &self.clipboard {
            if src.is_dir() && (cur == *src || cur.starts_with(src)) {
                self.error = Some("不能粘贴到自身内部".into());
                return;
            }
        }
        if self.cut {
            let cur2 = cur.clone();
            self.clipboard.retain(|s| s.parent() != Some(cur2.as_path()));
            if self.clipboard.is_empty() {
                self.error = Some("源与目标相同，已取消".into());
                return;
            }
        }
        let srcs = self.clipboard.clone();
        let cut = self.cut;
        let dest_dir = cur.clone();
        let items: Vec<shell::OpItem> = srcs
            .iter()
            .map(|s| shell::OpItem {
                src: s.clone(),
                dest: dest_dir.clone(),
                new_name: None,
            })
            .collect();
        let job = if cut { shell::OpJob::Move(items) } else { shell::OpJob::Copy(items) };
        let lsrcs = srcs.clone();
        let ldest = dest_dir.clone();
        self.run_shell_op(
            if cut { "移动中…" } else { "复制中…" },
            job,
            Box::new(move |s: &mut Self| s.legacy_copy_move(lsrcs, ldest, cut)),
        );
        if cut {
            self.clipboard.clear();
            self.cut = false;
        }
    }

    fn do_delete(&mut self, permanent: bool) {
        let srcs = self.selected_paths();
        if srcs.is_empty() || self.op_running {
            return;
        }
        if self.recycle_mode {
            // entries here are $R data files; delete each pair permanently
            self.run_op("彻底删除中…", move |tx, cancel| {
                let mut errs: Vec<String> = Vec::new();
                for p in &srcs {
                    if cancel.load(Ordering::Relaxed) {
                        errs.push("已取消".into());
                        break;
                    }
                    if let Err(x) = remove_any(p) {
                        errs.push(x.to_string());
                        continue;
                    }
                    if let Some(info) = recycle_info_path(p) {
                        if let Err(x) = std::fs::remove_file(&info) {
                            errs.push(x.to_string());
                        }
                    }
                }
                let _ = tx.send(Msg::OpDone(if errs.is_empty() { None } else { Some(errs.join("; ")) }));
            });
            return;
        }
        let lsrcs = srcs.clone();
        let legacy: Box<dyn FnOnce(&mut Self)> = if permanent {
            Box::new(move |s: &mut Self| s.legacy_permanent_delete(lsrcs))
        } else {
            Box::new(move |s: &mut Self| s.legacy_trash_delete(lsrcs))
        };
        self.run_shell_op(
            if permanent { "彻底删除中…" } else { "删除中…" },
            shell::OpJob::Delete(srcs, !permanent),
            legacy,
        );
        self.selected.clear();
    }

    /// Legacy restore body (fallback when the engine is unavailable):
    /// $I pair is deleted only for items that actually moved.
    fn legacy_restore(&mut self, items: Vec<(PathBuf, PathBuf)>) {
        let total = items.len() as u64;
        self.run_op("还原中…", move |tx, cancel| {
            let mut errs: Vec<String> = Vec::new();
            for (i, (data, orig)) in items.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    errs.push("已取消".into());
                    break;
                }
                let Some(parent) = orig.parent().filter(|p| !p.as_os_str().is_empty()) else {
                    errs.push(format!("无法还原 {}：原始路径无父目录", orig.display()));
                    continue;
                };
                let name = orig.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                if let Err(e) = std::fs::create_dir_all(parent) {
                    errs.push(e.to_string());
                    continue;
                }
                let dst = unique_dest(parent, &name);
                let moved = match std::fs::rename(data, &dst) {
                    Ok(()) => true,
                    Err(_) => {
                        let mut done = 0u64;
                        match copy_recursive(data, &dst, &cancel, &mut done) {
                            Ok(()) => match remove_any(data) {
                                Ok(()) => true,
                                Err(e) => { errs.push(e.to_string()); false }
                            },
                            Err(e2) => {
                                let _ = remove_any(&dst);
                                errs.push(e2);
                                false
                            }
                        }
                    }
                };
                if !moved {
                    continue; // keep $I/$R pair intact
                }
                if let Some(info) = recycle_info_path(data) {
                    if let Err(x) = std::fs::remove_file(&info) {
                        errs.push(x.to_string());
                    }
                }
                let _ = tx.send(Msg::OpProgress {
                    done: (i + 1) as u64,
                    total,
                    label: format!("还原 {}", orig.display()),
                });
            }
            let _ = tx.send(Msg::OpDone(if errs.is_empty() { None } else { Some(errs.join("; ")) }));
        });
    }

    /// Legacy empty-bin body (fallback): delete each $R, then its $I pair.
    fn legacy_empty_recycle(&mut self, srcs: Vec<PathBuf>) {
        self.run_op("清空回收站中…", move |tx, cancel| {
            let mut errs: Vec<String> = Vec::new();
            for p in &srcs {
                if cancel.load(Ordering::Relaxed) {
                    errs.push("已取消".into());
                    break;
                }
                if let Err(x) = remove_any(p) {
                    errs.push(x.to_string());
                    continue;
                }
                if let Some(info) = recycle_info_path(p) {
                    if let Err(x) = std::fs::remove_file(&info) {
                        errs.push(x.to_string());
                    }
                }
            }
            let _ = tx.send(Msg::OpDone(if errs.is_empty() { None } else { Some(errs.join("; ")) }));
        });
    }

    fn restore_selected(&mut self) {
        if !self.recycle_mode || self.op_running {
            return;
        }
        let sel = self.selected_paths();
        let items: Vec<(PathBuf, PathBuf)> = sel
            .iter()
            .filter_map(|p| {
                let e = self.entries.iter().find(|e| &e.path == p)?;
                let orig = e.recycled_from.clone()?;
                Some((p.clone(), orig))
            })
            .collect();
        if items.is_empty() {
            self.error = Some("没有可还原的项目".into());
            return;
        }
        // Pre-create original parents (engine MoveItem needs existing dest
        // folders); parent-less originals are refused, never into the CWD.
        let mut job_items: Vec<shell::OpItem> = Vec::new();
        let mut skipped = false;
        for (data, orig) in &items {
            let Some(parent) = orig.parent().filter(|p| !p.as_os_str().is_empty()).map(|p| p.to_path_buf()) else {
                skipped = true;
                continue;
            };
            if std::fs::create_dir_all(&parent).is_err() {
                skipped = true;
                continue;
            }
            job_items.push(shell::OpItem {
                src: data.clone(),
                dest: parent,
                new_name: Some(orig.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()),
            });
        }
        if job_items.is_empty() {
            self.error = Some("没有可还原的项目".into());
            return;
        }
        if skipped {
            self.error = Some("部分项目无法还原：原始路径无父目录或无法创建".into());
        }
        // $I cleanup only for items the engine actually moved.
        self.op_after = Some(Box::new(|s: &mut Self, succeeded: &[PathBuf]| {
            for p in succeeded {
                if let Some(info) = recycle_info_path(p) {
                    let _ = std::fs::remove_file(info);
                }
            }
        }));
        let legacy_items = items.clone();
        self.run_shell_op(
            "还原中…",
            shell::OpJob::Move(job_items),
            Box::new(move |s: &mut Self| s.legacy_restore(legacy_items)),
        );
        // selection intentionally kept; the post-op refresh retain() drops
        // entries that actually moved (partial failure keeps them).
    }

    fn empty_recycle(&mut self) {
        if self.op_running {
            return;
        }
        let srcs: Vec<PathBuf> = self.entries.iter().map(|e| e.path.clone()).collect();
        if srcs.is_empty() {
            return;
        }
        self.op_after = Some(Box::new(|s: &mut Self, succeeded: &[PathBuf]| {
            for p in succeeded {
                if let Some(info) = recycle_info_path(p) {
                    let _ = std::fs::remove_file(info);
                }
            }
        }));
        let lsrcs = srcs.clone();
        self.run_shell_op(
            "清空回收站中…",
            shell::OpJob::Delete(srcs, false),
            Box::new(move |s: &mut Self| s.legacy_empty_recycle(lsrcs)),
        );
        self.selected.clear();
    }

    fn open_props(&mut self, path: PathBuf) {
        self.props_target = Some(path.clone());
        self.props_dir_info = None;
        self.props_id += 1;
        if path.is_dir() {
            let id = self.props_id;
            let tab_id = self.cur_tab_id();
            let tx = self.tx.clone();
            let ctx = self.ctx.clone();
            std::thread::spawn(move || {
                let (bytes, count) = walk_size(&path);
                let _ = tx.send(Msg::DirInfo(tab_id, id, bytes, count));
                ctx.request_repaint();
            });
        }
    }

    fn start_rename(&mut self, path: PathBuf) {
        if self.op_running {
            self.error = Some("操作进行中，无法重命名".into());
            return;
        }
        if self.recycle_mode {
            self.error = Some("回收站中不能重命名,请先还原".into());
            return;
        }
        self.rename_text = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.rename_pick_stem = true;
        self.selected.clear();
        self.selected.insert(path.clone());
        if let Some(vi) = self.visible.iter().position(|&i| self.entries[i].path == path) {
            self.anchor = Some(path.clone());
            self.scroll_to_index = Some(vi);
        }
        self.rename_target = Some(path);
    }

    fn apply_rename(&mut self) {
        self.rename_pick_stem = false;
        let (Some(old), new_name) = (self.rename_target.take(), self.rename_text.trim().to_string()) else {
            return;
        };
        if self.rename_text.ends_with('.') || self.rename_text.ends_with(' ') || !valid_name(&new_name) {
            self.error = Some(format!("名称无效：{new_name}"));
            return;
        }
        let dest = old.parent().map(|p| p.join(&new_name)).unwrap_or_else(|| PathBuf::from(&new_name));
        if dest.exists() && dest != old {
            self.error = Some("已存在同名文件".into());
            return;
        }
        match std::fs::rename(&old, &dest) {
            Ok(()) => {
                self.selected.remove(&old);
                self.selected.insert(dest);
                self.refresh();
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn new_folder(&mut self) {
        if self.recycle_mode {
            self.error = Some("回收站中不能新建,请先还原".into());
            return;
        }
        if self.op_running {
            self.error = Some("已有操作正在进行".into());
            return;
        }
        // Explorer-like enough: creating while filtering clears the query so
        // the new folder is actually visible in the resulting listing.
        self.search_text.clear();
        self.from_search = false;
        self.visible_dirty = true;
        let n = unique_dest(&self.current, "新建文件夹");
        match std::fs::create_dir(&n) {
            Ok(()) => {
                self.refresh();
                self.start_rename(n);
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn new_file(&mut self) {
        if self.recycle_mode {
            self.error = Some("回收站中不能新建,请先还原".into());
            return;
        }
        if self.op_running {
            self.error = Some("已有操作正在进行".into());
            return;
        }
        self.search_text.clear();
        self.from_search = false;
        self.visible_dirty = true;
        let n = unique_dest(&self.current, "新建文件.txt");
        match std::fs::write(&n, b"") {
            Ok(()) => {
                self.refresh();
                self.start_rename(n);
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn shell_key(e: &Entry, kind: shell::ShellKind) -> ShellKey {
        (e.path.clone(), kind, e.modified, e.size)
    }

    /// Ask the STA worker for a shell icon/thumbnail (deduped by key). The
    /// nonce ties the async reply back to this exact key.
    fn maybe_request_shell(&mut self, e: &Entry, kind: shell::ShellKind, px: i32) {
        let key = Self::shell_key(e, kind);
        if self.shell_cache.contains_key(&key) || self.shell_requested.contains(&key) {
            return;
        }
        self.shell_requested.insert(key.clone());
        self.shell_nonce += 1;
        let nonce = self.shell_nonce;
        self.shell_pending.insert(nonce, key);
        self.shell_handle.request(nonce, e.path.clone(), kind, px);
    }

    fn shell_tex(&self, e: &Entry, kind: shell::ShellKind) -> Option<TextureHandle> {
        self.shell_cache.get(&Self::shell_key(e, kind)).cloned()
    }

    /// Drain finished shell images; upload textures on the UI thread.
    /// Eviction mirrors the image-thumb cache (>400 → drop half, and their
    /// requested marks so they can be re-asked when seen again).
    /// Also drains engine progress/completion and forwards them into the
    /// ordinary Msg channel so poll_msgs' OpDone handling (refresh etc.)
    /// stays the single completion path.
    fn drain_shell(&mut self) {
        while let Ok(resp) = self.shell_rx.try_recv() {
            let Some(key) = self.shell_pending.remove(&resp.nonce) else { continue };
            let Some(img) = resp.image else { continue };
            if self.shell_cache.len() > 400 {
                let drop: Vec<ShellKey> = self.shell_cache.keys().take(self.shell_cache.len() / 2).cloned().collect();
                for k in drop {
                    self.shell_cache.remove(&k);
                    self.shell_requested.remove(&k);
                }
            }
            let tex = self.ctx.load_texture(
                format!("shell_{}_{:?}", key.0.display(), key.1),
                (*img).clone(),
                egui::TextureOptions::LINEAR,
            );
            self.shell_cache.insert(key, tex);
        }
        while let Ok(p) = self.shell_progress_rx.try_recv() {
            match p {
                shell::OpProgress::EngineReady(ok) => {
                    self.engine_ready = Some(ok);
                }
                shell::OpProgress::Update { done, total, label } => {
                    let _ = self.tx.send(Msg::OpProgress { done, total, label });
                }
                shell::OpProgress::Done { errors, succeeded, .. } => {
                    if errors.len() == 1 && errors[0] == "__ENGINE_UNSUPPORTED__" {
                        // Engine creation failed at worker startup: fall back
                        // to the legacy thread implementation for this op.
                        self.engine_ready = Some(false);
                        self.op_running = false;
                        if let Some(retry) = self.op_retry.take() {
                            retry(self);
                        }
                        self.op_after = None;
                        continue;
                    }
                    self.pending_succeeded = succeeded;
                    let err = if errors.is_empty() { None } else { Some(errors.join("; ")) };
                    let _ = self.tx.send(Msg::OpDone(err));
                }
            }
        }
    }

    /// Dispatch a file operation to the IFileOperation engine on the STA
    /// worker; `legacy` (run_op-based) is kept as the retry/fallback path
    /// when the engine is unavailable. Externally identical to run_op:
    /// progress window, OpDone refresh, error toast.
    fn run_shell_op(&mut self, label: &str, job: shell::OpJob, legacy: Box<dyn FnOnce(&mut Self)>) {
        if self.op_running {
            self.error = Some("已有操作正在进行".into());
            return;
        }
        if self.engine_ready == Some(false) {
            legacy(self);
            return;
        }
        self.op_running = true;
        self.op_done = 0;
        self.op_total = 0;
        self.op_label = label.to_string();
        self.op_cancel.store(false, Ordering::Relaxed);
        self.shell_nonce += 1;
        let nonce = self.shell_nonce;
        self.op_retry = Some(legacy);
        self.shell_handle.file_op(shell::OpRequest {
            nonce,
            label: label.to_string(),
            job,
        });
    }

    /// Legacy (pre-engine) copy/move body, kept as the fallback path.
    fn legacy_copy_move(&mut self, srcs: Vec<PathBuf>, dest_dir: PathBuf, mv: bool) {
        self.run_op(
            if mv { "移动中…" } else { "复制中…" },
            move |tx, cancel| {
                let total = total_size(&srcs);
                let mut done = 0u64;
                let mut err: Option<String> = None;
                'outer: for src in &srcs {
                    let name = src.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    let dst = unique_dest(&dest_dir, &name);
                    if mv {
                        match std::fs::rename(src, &dst) {
                            Ok(()) => {
                                if let Ok(md) = std::fs::symlink_metadata(&dst) {
                                    done += if md.is_dir() { 0 } else { md.len() };
                                }
                            }
                            Err(_) => match copy_recursive(src, &dst, &cancel, &mut done) {
                                Ok(()) => {
                                    if let Err(e) = remove_any(src) {
                                        err = Some(format!("已复制到目标，但删除源失败： {e}"));
                                    }
                                }
                                Err(e) => {
                                    let _ = remove_any(&dst);
                                    err = Some(e);
                                    break 'outer;
                                }
                            },
                        }
                    } else if let Err(e) = copy_recursive(src, &dst, &cancel, &mut done) {
                        let _ = remove_any(&dst);
                        err = Some(e);
                        break 'outer;
                    }
                    let _ = tx.send(Msg::OpProgress {
                        done,
                        total,
                        label: format!("{} → {}", src.display(), dest_dir.display()),
                    });
                    if cancel.load(Ordering::Relaxed) {
                        err = Some("已取消".into());
                        break;
                    }
                }
                let _ = tx.send(Msg::OpDone(err));
            },
        );
    }

    fn legacy_trash_delete(&mut self, srcs: Vec<PathBuf>) {
        self.run_op("删除中…", move |tx, _cancel| {
            let err = trash::delete_all(&srcs).err().map(|e| e.to_string());
            let _ = tx.send(Msg::OpDone(err));
        });
    }

    fn legacy_permanent_delete(&mut self, srcs: Vec<PathBuf>) {
        self.run_op("彻底删除中…", move |tx, _cancel| {
            let mut e: Option<String> = None;
            for p in &srcs {
                let r = if p.is_dir() {
                    std::fs::remove_dir_all(p)
                } else {
                    std::fs::remove_file(p)
                };
                if let Err(x) = r {
                    e = Some(x.to_string());
                    break;
                }
            }
            let _ = tx.send(Msg::OpDone(e));
        });
    }

    fn request_thumb(&mut self, path: &Path) {
        if !self.thumbs.contains_key(path) && !self.thumb_requested.contains(path) {
            self.thumb_requested.insert(path.to_path_buf());
            let _ = self.thumb_tx.send(path.to_path_buf());
        }
    }

    /// The single selected path to preview, if exactly one item is selected.
    /// Parse/render the preview on a background thread (deduped via
    /// preview_pending / preview_loaded); stale results are dropped in poll_msgs.
    /// Caps: plain text & CSV 512 KB read, office/PDF 32 MB read.
    fn request_preview(&mut self, path: &Path) {
        if self.preview_pending.as_deref() == Some(path) || self.preview_loaded(path) {
            return;
        }
        if self.preview_gen_target.as_deref() != Some(path) {
            self.preview_gen += 1;
            self.preview_gen_target = Some(path.to_path_buf());
        }
        let pgen = self.preview_gen;
        let tab_id = self.cur_tab_id();
        self.preview_pending = Some(path.to_path_buf());
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            use std::io::Read;
            const MAX: usize = 512 * 1024;
            let ext = path.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            match ext.as_str() {
                "pdf" => render_pdf_preview(&path, &tx, &ctx, tab_id, pgen),
                "xlsx" => match parse_xlsx(&path) {
                    Some(rows) if !rows.is_empty() => { let _ = tx.send(Msg::PreviewTable(tab_id, pgen, path, rows)); }
                    _ => { let _ = tx.send(Msg::PreviewText(tab_id, pgen, path, "（无法读取该表格文件）".into())); }
                },
                "csv" => {
                    let text = std::fs::File::open(&path)
                        .map(|f| {
                            let mut buf = Vec::new();
                            let _ = f.take(MAX as u64).read_to_end(&mut buf);
                            String::from_utf8_lossy(&buf).into_owned()
                        })
                        .unwrap_or_default();
                    let mut rows = parse_csv_text(&text);
                    let truncated = text.lines().count() > 200
                        || text.lines().any(|l| l.matches(',').count() > 12 || l.matches(';').count() > 12);
                    if truncated && !rows.is_empty() {
                        rows.push(vec![CellData { text: "…（已截断，仅显示前 200 行 / 13 列）".into(), bold: false, italic: false, size: 11.0 }]);
                    }
                    if rows.is_empty() {
                        let _ = tx.send(Msg::PreviewText(tab_id, pgen, path, "（空文件）".into()));
                    } else {
                        let _ = tx.send(Msg::PreviewTable(tab_id, pgen, path, rows));
                    }
                }
                "docx" => match parse_docx(&path) {
                    Some(paras) if !paras.is_empty() => { let _ = tx.send(Msg::PreviewDoc(tab_id, pgen, path, paras)); }
                    _ => { let _ = tx.send(Msg::PreviewText(tab_id, pgen, path, "（无法读取该 Word 文档）".into())); }
                },
                "pptx" => match parse_pptx(&path) {
                    Some(slides) if !slides.is_empty() => { let _ = tx.send(Msg::PreviewSlides(tab_id, pgen, path, slides)); }
                    _ => { let _ = tx.send(Msg::PreviewText(tab_id, pgen, path, "（无法读取该演示文稿）".into())); }
                },
                _ => {
                    let text = match std::fs::File::open(&path) {
                        Ok(f) => {
                            let mut buf = Vec::new();
                            let _ = f.take((MAX + 1) as u64).read_to_end(&mut buf);
                            let truncated = buf.len() > MAX;
                            if truncated {
                                buf.truncate(MAX);
                            }
                            let mut s = String::from_utf8_lossy(&buf).into_owned();
                            if truncated {
                                s.push_str("\n…（文件较大，已截断，仅显示前 512 KB）");
                            }
                            s
                        }
                        Err(_) => String::new(),
                    };
                    let _ = tx.send(Msg::PreviewText(tab_id, pgen, path, text));
                }
            }
            ctx.request_repaint();
        });
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Last-chance persist of the exact theme + columns in effect at exit.
        self.save_settings();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Theme crossfade end: only now sync the DWM titlebar (deferred via
        // the anim check below), then drop the animation state.
        if let Some((_, start)) = self.theme_anim {
            if start.elapsed() >= Duration::from_millis(250) {
                self.theme_anim = None;
                self.titlebar_at = Some(Instant::now());
                self.titlebar_synced = set_titlebar_dark(self.dark);
            }
        }
        if !self.titlebar_synced
            && self.theme_anim.is_none()
            && self.titlebar_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            self.titlebar_at = Some(Instant::now());
            self.titlebar_synced = set_titlebar_dark(self.dark);
        }
        let ctx = ui.ctx().clone();
        self.drop_targets.clear();
        // Files dragged in from Explorer/desktop (needs with_drag_and_drop).
        let dropped_in: Vec<PathBuf> = ctx.input(|i| {
            i.raw.dropped_files.iter().map(|d| d.path().to_path_buf()).collect()
        });
        if !dropped_in.is_empty() {
            self.handle_external_drop(dropped_in);
        }
        self.drain_shell();
        self.poll_msgs();
        if self.op_running || self.tabs.iter().any(|t| t.loading || t.preview_pending.is_some()) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // Tab-switch fade trigger (any path that changes the active tab).
        let cur_tab = self.tabs[self.active].id;
        if cur_tab != self.last_tab_id {
            self.last_tab_id = cur_tab;
            self.tab_fade = Some(Instant::now());
        }
        if self.tab_fade.is_some_and(|s| s.elapsed() >= Duration::from_millis(180)) {
            self.tab_fade = None;
        }
        if self.theme_anim.is_some() || self.preview_anim.is_some() || self.tab_fade.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        self.handle_shortcuts(&ctx);
        self.top_bar(ui);
        self.sidebar(ui);
        self.status_bar(ui);
        if self.preview_on || self.preview_anim.is_some() {
            self.preview_panel(ui);
        }
        self.main_area(ui);
        self.dialogs(&ctx);
    }
}

impl App {
    fn do_back(&mut self) {
        if let Some(p) = self.back.pop() {
            self.recycle_mode = false;
            let c = self.current.clone();
            self.fwd.push(c);
            self.current = p;
            self.rename_target = None;
            self.rename_pick_stem = false;
            self.selected.clear();
            self.anchor = None;
            self.search_text.clear();
            self.from_search = false;
            self.next_list_id += 1;
            let id = self.next_list_id;
            self.list_id = id;
            let cur = self.current.clone();
            self.start_listing(&cur, None, false, id);
        }
    }

    fn do_fwd(&mut self) {
        if let Some(p) = self.fwd.pop() {
            self.recycle_mode = false;
            let c = self.current.clone();
            self.back.push(c);
            self.current = p;
            self.rename_target = None;
            self.rename_pick_stem = false;
            self.selected.clear();
            self.anchor = None;
            self.search_text.clear();
            self.from_search = false;
            self.next_list_id += 1;
            let id = self.next_list_id;
            self.list_id = id;
            let cur = self.current.clone();
            self.start_listing(&cur, None, false, id);
        }
    }

    fn anchor_index(&self) -> Option<usize> {
        let a = self.anchor.as_ref()?;
        self.visible.iter().position(|&i| &self.entries[i].path == a)
    }

    fn focus_index(&self) -> Option<usize> {
        self.anchor_index().or_else(|| {
            self.visible
                .iter()
                .position(|&i| self.selected.contains(&self.entries[i].path))
        })
    }

    fn select_only(&mut self, vi: usize) {
        if vi >= self.visible.len() {
            return;
        }
        self.selected.clear();
        let p = self.entries[self.visible[vi]].path.clone();
        self.selected.insert(p.clone());
        self.anchor = Some(p);
        self.scroll_to_index = Some(vi);
    }

    fn extend_to(&mut self, vi: usize) {
        if self.visible.is_empty() {
            return;
        }
        let vi = vi.min(self.visible.len() - 1);
        let a = self.anchor_index()
            .unwrap_or_else(|| self.focus_index().unwrap_or(vi))
            .min(self.visible.len() - 1);
        if let Some(&i) = self.visible.get(a) {
            self.anchor = Some(self.entries[i].path.clone());
        }
        self.selected.clear();
        let paths: Vec<PathBuf> = (a.min(vi)..=a.max(vi))
            .filter_map(|k| self.visible.get(k))
            .map(|&i| self.entries[i].path.clone())
            .collect();
        for p in paths {
            self.selected.insert(p);
        }
        self.scroll_to_index = Some(vi);
    }

    fn move_focus(&mut self, delta: i32, extend: bool) {
        if self.visible.is_empty() {
            return;
        }
        let cur = self.focus_index().unwrap_or(0) as i32;
        let last = self.visible.len() as i32 - 1;
        let target = (cur + delta).clamp(0, last) as usize;
        if extend {
            self.extend_to(target);
        } else {
            self.select_only(target);
        }
    }

    fn page_delta(&self) -> i32 {
        match self.view {
            View::List => ((self.view_h / 34.0) as i32).max(1),
            View::Grid => (self.grid_cols.max(1) * 3) as i32, // approx: 3 card rows
        }
    }

    fn type_ahead(&mut self, ctx: &egui::Context) {
        let texts: Vec<String> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| if let egui::Event::Text(s) = e { Some(s.clone()) } else { None })
                .collect()
        });
        if texts.is_empty() {
            return;
        }
        let now = Instant::now();
        if self.type_buf_at.is_none_or(|t| now.duration_since(t) > Duration::from_millis(800)) {
            self.type_buf.clear();
        }
        for t in &texts {
            for c in t.chars() {
                if !c.is_control() {
                    self.type_buf.push(c);
                }
            }
        }
        if self.type_buf.is_empty() {
            return;
        }
        self.type_buf_at = Some(now);
        if self.visible.is_empty() {
            return;
        }
        let q = self.type_buf.to_lowercase();
        // Repeated same letter ("aaa") cycles single-letter matches.
        let q = if q.len() > 1 && q.chars().all(|c| Some(c) == q.chars().next()) {
            q[..1].to_string()
        } else {
            q
        };
        let start = self.focus_index().map(|i| i + 1).unwrap_or(0);
        let n = self.visible.len();
        for off in 0..n {
            let vi = (start + off) % n;
            if self.entries[self.visible[vi]].name.to_lowercase().starts_with(&q) {
                self.select_only(vi);
                break;
            }
        }
    }

    /// Inline rename editor over the row/card being renamed.
    /// Returns Some(true) to commit, Some(false) to cancel.
    fn rename_edit(&mut self, ui: &mut egui::Ui, rect: Rect, grid: bool, layout: [f32; 4]) -> Option<bool> {
        let edit_rect = if grid {
            Rect::from_min_size(
                Pos2::new(rect.min.x + 5.0, rect.min.y + rect.height() * 0.68),
                Vec2::new((rect.width() - 10.0).max(40.0), 26.0),
            )
        } else {
            Rect::from_min_size(
                Pos2::new(rect.min.x + 42.0, rect.min.y + 4.0),
                Vec2::new((layout[0] + 4.0).max(60.0), 26.0),
            )
        };
        let resp = ui.put(
            edit_rect,
            egui::TextEdit::singleline(&mut self.rename_text)
                .id_source("rename_edit")
                .desired_width(edit_rect.width())
                .font(FontId::proportional(if grid { 12.5 } else { 13.5 })),
        );
        if self.rename_pick_stem {
            if let Some(mut st) = egui::widgets::text_edit::TextEditState::load(ui.ctx(), resp.id) {
                let total = self.rename_text.chars().count();
                let stem = self
                    .rename_text
                    .rfind('.')
                    .filter(|&i| i > 0)
                    .map(|i| self.rename_text[..i].chars().count())
                    .unwrap_or(total);
                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(stem),
                )));
                st.store(ui.ctx(), resp.id);
                self.rename_pick_stem = false;
            }
        }
        let lost = resp.lost_focus();
        let done = if lost && ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
            Some(false)
        } else if lost {
            Some(true) // Enter surrenders focus; plain focus loss also commits (Explorer)
        } else {
            None
        };
        if done.is_none() {
            resp.request_focus();
        }
        done
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // Tab keys work everywhere (even in dialogs / search box), Explorer-style.
        {
            let m0: Modifiers = ctx.input(|i| i.modifiers);
            if (m0.ctrl || m0.command) && !m0.shift && !m0.alt {
                if ctx.input(|i| i.key_pressed(Key::T)) {
                    let d = self.tabs[self.active].current.clone();
                    self.new_tab(d);
                    return;
                }
                if ctx.input(|i| i.key_pressed(Key::W)) {
                    let a = self.active;
                    self.close_tab(a);
                    return;
                }
                if ctx.input(|i| i.key_pressed(Key::N)) {
                    self.spawn_new_window();
                    return;
                }
                let nums = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
                for (i, k) in nums.iter().enumerate() {
                    if ctx.input(|i2| i2.key_pressed(*k)) {
                        let idx = if i == 8 { self.tabs.len() - 1 } else { i };
                        if idx < self.tabs.len() {
                            self.active = idx;
                        }
                        return;
                    }
                }
            }
        }
        // Modal gate: while a dialog / op is up, only Esc (close/cancel) works.
        if self.props_target.is_some() || self.confirm_perm_delete || self.confirm_empty_bin || self.op_running {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                if self.props_target.is_some() {
                    self.props_target = None;
                } else if self.confirm_perm_delete {
                    self.confirm_perm_delete = false;
                } else if self.confirm_empty_bin {
                    self.confirm_empty_bin = false;
                } else if self.op_running {
                    self.op_cancel.store(true, Ordering::Relaxed);
                }
            }
            return;
        }
        // Nav keys work even while the search box is focused, but never
        // while the rename editor is active.
        if self.rename_target.is_none() {
            let pre = |k: Key| ctx.input(|i| i.key_pressed(k));
            let m: Modifiers = ctx.input(|i| i.modifiers);
            let pctrl = m.ctrl || m.command;
            if m.alt && pre(Key::ArrowLeft) {
                self.do_back();
                return;
            } else if m.alt && pre(Key::ArrowRight) {
                self.do_fwd();
                return;
            } else if m.alt && pre(Key::ArrowUp) {
                if !self.recycle_mode {
                    if let Some(p) = self.current.parent() {
                        let p = p.to_path_buf();
                        self.navigate(p, true);
                    }
                }
                return;
            } else if pctrl && m.shift && pre(Key::N) {
                self.new_folder();
                return;
            } else if pctrl && pre(Key::L) {
                if !self.recycle_mode {
                    self.editing_path = true;
                    self.path_text = self.current.display().to_string();
                    self.path_select_all = true;
                }
                return;
            } else if pre(Key::F4) {
                if !self.recycle_mode {
                    self.editing_path = true;
                    self.path_text = self.current.display().to_string();
                    self.path_select_all = true;
                }
                return;
            } else if pre(Key::F5) {
                self.refresh();
                return;
            }
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let pressed = |k: Key| ctx.input(|i| i.key_pressed(k));
        let mods: Modifiers = ctx.input(|i| i.modifiers);
        let ctrl = mods.ctrl || mods.command;
        let shift = mods.shift;
        let alt = mods.alt;
        let grid = self.view == View::Grid;

        if alt && pressed(Key::ArrowLeft) {
            self.do_back();
        } else if alt && pressed(Key::ArrowRight) {
            self.do_fwd();
        } else if alt && pressed(Key::ArrowUp) {
            if !self.recycle_mode {
                if let Some(p) = self.current.parent() {
                    let p = p.to_path_buf();
                    self.navigate(p, true);
                }
            }
        } else if alt && pressed(Key::Enter) {
            if let Some(p) = self.selected_paths().into_iter().next() {
                self.open_props(p);
            }
        } else if alt && pressed(Key::P) {
            self.toggle_preview();
        } else if ctrl && shift && pressed(Key::N) {
            self.new_folder();
        } else if ctrl && pressed(Key::C) {
            if !self.recycle_mode {
                self.clipboard = self.selected_paths();
                self.cut = false;
                self.publish_clipboard(false);
            }
        } else if ctrl && pressed(Key::X) {
            if !self.recycle_mode {
                self.clipboard = self.selected_paths();
                self.cut = true;
                self.publish_clipboard(true);
            }
        } else if ctrl && pressed(Key::V) {
            self.do_paste();
        } else if ctrl && pressed(Key::A) {
            let vis: Vec<usize> = self.visible.clone();
            for i in vis {
                let p = self.entries[i].path.clone();
                self.selected.insert(p);
            }
            if let Some(&i) = self.visible.first() {
                if let Some(e) = self.entries.get(i) {
                    self.anchor = Some(e.path.clone());
                }
            }
        } else if ctrl && pressed(Key::L) {
            if !self.recycle_mode {
                self.editing_path = true;
                self.path_text = self.current.display().to_string();
                self.path_select_all = true;
            }
        } else if pressed(Key::F4) {
            if !self.recycle_mode {
                self.editing_path = true;
                self.path_text = self.current.display().to_string();
                self.path_select_all = true;
            }
        } else if pressed(Key::F2) {
            if let Some(p) = self.selected_paths().into_iter().next() {
                self.start_rename(p);
            }
        } else if pressed(Key::Delete) {
            if mods.shift || self.recycle_mode {
                self.confirm_perm_delete = true;
            } else {
                self.do_delete(false);
            }
        } else if pressed(Key::F5) {
            self.refresh();
        } else if pressed(Key::Escape) {
            if self.rubber.is_some() || self.file_drag.is_some() {
                // Cancelled in drag_logic (rubber restores prior selection).
            } else if self.rename_target.is_some() {
                self.rename_target = None;
                self.rename_pick_stem = false;
            } else if !self.search_text.is_empty() {
                self.search_text.clear();
                if self.from_search {
                    self.refresh();
                } else {
                    self.visible_dirty = true;
                }
            } else {
                self.selected.clear();
                self.anchor = None;
            }
        } else if pressed(Key::Enter) {
            // Open every selected file; if dirs are selected, navigate to
            // the first dir and open the rest (Explorer-like multi-open).
            let paths = self.selected_paths();
            if let Some(first_dir) = paths.iter().find(|p| p.is_dir()).cloned() {
                for p in &paths {
                    if p.is_dir() {
                        continue;
                    }
                    if let Err(e) = open::that(p) {
                        self.error = Some(e.to_string());
                        break;
                    }
                }
                self.navigate(first_dir, true);
            } else {
                for p in &paths {
                    if let Err(e) = open::that(p) {
                        self.error = Some(e.to_string());
                        break;
                    }
                }
            }
        } else if pressed(Key::Home) {
            if shift {
                self.extend_to(0);
            } else {
                self.select_only(0);
            }
        } else if pressed(Key::End) {
            let last = self.visible.len().saturating_sub(1);
            if shift {
                self.extend_to(last);
            } else {
                self.select_only(last);
            }
        } else if pressed(Key::PageUp) {
            let d = self.page_delta();
            self.move_focus(-d, shift);
        } else if pressed(Key::PageDown) {
            let d = self.page_delta();
            self.move_focus(d, shift);
        } else if pressed(Key::ArrowUp) {
            let d = if grid { self.grid_cols.max(1) as i32 } else { 1 };
            self.move_focus(-d, shift);
        } else if pressed(Key::ArrowDown) {
            let d = if grid { self.grid_cols.max(1) as i32 } else { 1 };
            self.move_focus(d, shift);
        } else if pressed(Key::ArrowLeft) {
            if grid {
                self.move_focus(-1, shift);
            }
        } else if pressed(Key::ArrowRight) {
            if grid {
                self.move_focus(1, shift);
            }
        } else if pressed(Key::Backspace) {
            if !self.recycle_mode {
            if let Some(p) = self.current.parent() {
                self.navigate(p.to_path_buf(), true);
            }
            }
        }

        if !ctrl && !alt && !mods.command {
            self.type_ahead(ctx);
        }
    }

    fn tab_strip(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette();
        let mut switch_to: Option<usize> = None;
        let mut close_idx: Option<usize> = None;
        let mut new_clicked = false;
        egui::ScrollArea::horizontal()
            .id_salt("tabstrip")
            .max_height(30.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
                    for i in 0..self.tabs.len() {
                        let tab = &self.tabs[i];
                        let is_active = i == self.active;
                        let title = tab_title(tab);
                        let tooltip = if tab.recycle_mode {
                            "回收站".to_string()
                        } else {
                            tab.current.display().to_string()
                        };
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(168.0, 26.0), Sense::click());
                        let p = ui.painter();
                        let fill = if is_active {
                            pal.center
                        } else if resp.hovered() {
                            pal.hover
                        } else {
                            Color32::TRANSPARENT
                        };
                        // Active tab merges into the content below (pal.center).
                        p.rect_filled(
                            rect,
                            CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 },
                            fill,
                        );
                        if tab.recycle_mode {
                            p.text(
                                Pos2::new(rect.min.x + 16.0, rect.center().y),
                                Align2::CENTER_CENTER,
                                ic::TRASH,
                                FontId::proportional(14.0),
                                pal.dim,
                            );
                        } else {
                            let dummy = Entry {
                                path: tab.current.clone(),
                                name: title.clone(),
                                ext: String::new(),
                                is_dir: true,
                                size: 0,
                                modified: 0,
                                modified_str: String::new(),
                                recycled_from: None,
                            };
                            Self::paint_icon(p, Pos2::new(rect.min.x + 16.0, rect.center().y), &dummy, 17.0);
                        }
                        let shown = ellipsize(
                            p,
                            &title,
                            &FontId::proportional(13.0),
                            pal.text,
                            104.0,
                        );
                        p.text(
                            Pos2::new(rect.min.x + 30.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            shown,
                            FontId::proportional(13.0),
                            pal.text,
                        );
                        let crect = Rect::from_center_size(
                            Pos2::new(rect.max.x - 14.0, rect.center().y),
                            Vec2::new(18.0, 18.0),
                        );
                        let cresp = ui.interact(crect, ui.scope_id().with(("tabclose", tab.id)), Sense::click());
                        if cresp.hovered() {
                            p.rect_filled(crect, CornerRadius::same(4), pal.hover);
                        }
                        p.text(
                            crect.center(),
                            Align2::CENTER_CENTER,
                            "×",
                            FontId::proportional(14.0),
                            pal.dim,
                        );
                        resp.clone().on_hover_text(tooltip);
                        self.drop_targets.push((rect, if tab.recycle_mode { DropDest::Recycle } else { DropDest::Dir(tab.current.clone()) }));
                        if resp.clicked() && !self.drag_active() {
                            switch_to = Some(i);
                        }
                        if !self.drag_active() && (resp.clicked_by(egui::PointerButton::Middle) || cresp.clicked()) {
                            close_idx = Some(i);
                        }
                    }
                    if ui.button("+").on_hover_text("新建标签页 (Ctrl+T)").clicked() {
                        new_clicked = true;
                    }
                });
            });
        if let Some(i) = close_idx {
            self.close_tab(i);
        } else if new_clicked {
            let d = self.tabs[self.active].current.clone();
            self.new_tab(d);
        } else if let Some(i) = switch_to {
            self.active = i;
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette();
        let frame = egui::Frame::side_top_panel(ui.style())
            .fill(pal.top)
            .stroke(egui::Stroke::new(1.0, theme::frame_line(self.dark)));
        egui::Panel::top("top").frame(frame).show(ui, |ui| {
            self.tab_strip(ui);
            ui.add_space(4.0);

            // Row 1: command bar (Explorer order; wraps on narrow windows).
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                if self.recycle_mode {
                    if ui.button(format!("{} 还原", ic::ARROW_COUNTER_CLOCKWISE)).clicked() {
                        self.restore_selected();
                    }
                    if ui.button(format!("{} 彻底删除", ic::TRASH)).clicked() && !self.selected.is_empty() {
                        self.confirm_perm_delete = true;
                    }
                    if ui.button(format!("{} 清空回收站", ic::BROOM)).clicked() && !self.entries.is_empty() {
                        self.confirm_empty_bin = true;
                    }
                    ui.separator();
                    if ui.button(format!("{} 属性", ic::INFO)).clicked() {
                        if let Some(p) = self.selected_paths().into_iter().next() {
                            self.open_props(p);
                        }
                    }
                } else {
                    if ui.button(format!("{} 新建文件夹", ic::FOLDER_PLUS)).clicked() {
                        self.new_folder();
                    }
                    if ui.button(format!("{} 新建文件", ic::FILE_PLUS)).clicked() {
                        self.new_file();
                    }
                    ui.separator();
                    if ui.button(format!("{} 剪切", ic::SCISSORS)).on_hover_text("剪切 (Ctrl+X)").clicked() {
                        self.clipboard = self.selected_paths();
                        self.cut = true;
                        self.publish_clipboard(true);
                    }
                    if ui.button(format!("{} 复制", ic::COPY)).on_hover_text("复制 (Ctrl+C)").clicked() {
                        self.clipboard = self.selected_paths();
                        self.cut = false;
                        self.publish_clipboard(false);
                    }
                    let paste_enabled = self.paste_ready();
                    if ui.add_enabled(paste_enabled, egui::Button::new(format!("{} 粘贴", ic::CLIPBOARD))).on_hover_text("粘贴 (Ctrl+V)").clicked() {
                        self.do_paste();
                    }
                    ui.separator();
                    if ui.button(format!("{} 重命名", ic::PENCIL)).on_hover_text("重命名 (F2)").clicked() {
                        if let Some(p) = self.selected_paths().into_iter().next() {
                            self.start_rename(p);
                        }
                    }
                    if ui.button(format!("{} 删除", ic::TRASH)).clicked() {
                        self.do_delete(false);
                    }
                    if ui.button(format!("{} 属性", ic::INFO)).clicked() {
                        if let Some(p) = self.selected_paths().into_iter().next() {
                            self.open_props(p);
                        }
                    }
                }
                let mut group_pick: Option<GroupBy> = None;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let theme_label = if self.dark {
                        format!("{} 深色", ic::MOON)
                    } else {
                        format!("{} 浅色", ic::SUN)
                    };
                    if ui.button(theme_label).on_hover_text("切换深色 / 浅色").clicked() {
                        let from_dark = self.dark;
                        self.dark = !self.dark;
                        Self::apply_theme(ui.ctx(), self.dark);
                        // Palette crossfades over 250ms; DWM titlebar sync is
                        // deferred to animation end in ui() (see theme_anim).
                        self.theme_anim = Some((from_dark, Instant::now()));
                        self.titlebar_synced = true;
                        self.save_settings();
                    }
                    if ui.add(egui::Button::new(format!("{} 网格", ic::SQUARES_FOUR)).selected(self.view == View::Grid)).clicked() {
                        self.view = View::Grid;
                    }
                    if ui.add(egui::Button::new(format!("{} 列表", ic::LIST)).selected(self.view == View::List)).clicked() {
                        self.view = View::List;
                    }
                    if ui.add(egui::Button::new(ic::EYE).selected(self.preview_on)).on_hover_text("预览窗格 (Alt+P)").clicked() {
                        self.toggle_preview();
                    }
                    ui.menu_button(format!("{} 分组", ic::LIST), |ui| {
                        let cur = self.group_by;
                        for (g, label) in [
                            (GroupBy::None, "无分组"),
                            (GroupBy::Date, "按日期"),
                            (GroupBy::Type, "按类型"),
                            (GroupBy::Size, "按大小"),
                        ] {
                            if ui.selectable_label(cur == g, label).clicked() {
                                group_pick = Some(g);
                            }
                        }
                    });
                });
                if let Some(g) = group_pick {
                    if g != self.group_by {
                        self.group_by = g;
                        self.collapsed.clear();
                        self.visible_dirty = true;
                    }
                }
            });

            // Row 2: nav buttons, address pill, refresh, search.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                // Anchor for ALL row-2 widths: derive pill/search from the
                // full row width with fixed reserves, never from cursor math.
                let row_rect = ui.max_rect();

                let mut hist_jump: Option<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)> = None;
                if ui.button(ic::ARROW_LEFT).on_hover_text("后退 (Alt+Left)").clicked() && !self.drag_active() {
                    self.do_back();
                }
                self.history_menu(ui, true, &mut hist_jump);
                if ui.button(ic::ARROW_RIGHT).on_hover_text("前进 (Alt+Right)").clicked() && !self.drag_active() {
                    self.do_fwd();
                }
                self.history_menu(ui, false, &mut hist_jump);
                if ui.button(ic::ARROW_UP).on_hover_text("上一级 (Alt+Up)").clicked() && !self.recycle_mode && !self.drag_active() {
                    if let Some(p) = self.current.parent() {
                        let p = p.to_path_buf();
                        self.navigate(p, true);
                    }
                }
                if self.loading {
                    ui.spinner();
                }
                if let Some((target, nb, nf)) = hist_jump {
                    self.jump_history(target, nb, nf);
                }

                // Search box reserved FIRST (fixed clamp on the row width);
                // the pill takes the rest and its breadcrumb elides to fit.
                // 215 ≈ nav buttons + 2 history dropdowns + spinner slot +
                // spacings + panel margins;
                // 110 ≈ pill margins + refresh + magnifier + spacings + slack.
                let search_w = (row_rect.width() * 0.32).clamp(120.0, 300.0);
                let pill_w = (row_rect.width() - 215.0 - search_w - 110.0).max(90.0);
                // Exact-size allocation: a Frame scope sizes to the full
                // remaining row width, which starved the search box off-window.
                let (pill_rect, _) = ui.allocate_exact_size(Vec2::new(pill_w + 16.0, 32.0), Sense::hover());
                {
                    let pp = ui.painter();
                    pp.rect_filled(pill_rect, CornerRadius::same(6), ui.visuals().extreme_bg_color);
                    pp.rect_stroke(pill_rect, CornerRadius::same(6), egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
                }
                let pill_inner = pill_rect.shrink2(Vec2::new(8.0, 4.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(pill_inner), |ui| {
                    ui.horizontal(|ui| {
                        if self.editing_path {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.path_text)
                                    .desired_width((pill_w - 24.0).max(80.0))
                                    .hint_text("输入路径后回车"),
                            );
                            if self.path_select_all {
                                if let Some(mut st) = egui::widgets::text_edit::TextEditState::load(ui.ctx(), resp.id) {
                                    let len = self.path_text.chars().count();
                                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(0),
                                        egui::text::CCursor::new(len),
                                    )));
                                    st.store(ui.ctx(), resp.id);
                                }
                                self.path_select_all = false;
                            }
                            // Check before request_focus: re-requesting would
                            // immediately un-lose the focus Enter surrendered.
                            let lost = resp.lost_focus();
                            let enter = lost && ui.ctx().input(|i| i.key_pressed(Key::Enter));
                            let esc = lost && ui.ctx().input(|i| i.key_pressed(Key::Escape));
                            if enter {
                                let raw = self.path_text.trim().trim_matches('"');
                                let bytes = raw.as_bytes();
                                let drive_relative = bytes.len() >= 2 && bytes[1] == b':';
                                let p = if drive_relative || Path::new(raw).is_absolute() {
                                    PathBuf::from(raw)
                                } else {
                                    self.current.join(raw)
                                };
                                self.editing_path = false;
                                if p.is_dir() || p.is_file() {
                                    self.navigate(p, true);
                                } else {
                                    self.error = Some("路径不存在".into());
                                }
                            } else if esc {
                                self.editing_path = false;
                            } else {
                                resp.request_focus();
                            }
                            if self.editing_path {
                                self.maybe_spawn_completion(ui.ctx());
                            }
                        } else {
                            self.breadcrumb(ui, (pill_w - 10.0).max(40.0));
                        }
                    });
                });

                // Path-edit completion popup (hits enumerated on a background
                // thread; shown only for the exact text they were asked for,
                // and never while IME is composing a preedit).
                if self.editing_path && !self.recycle_mode {
                    let show_items: Vec<PathBuf> = if self.complete_for == self.path_text {
                        self.complete_items.clone()
                    } else {
                        Vec::new()
                    };
                    let composing = ui.ctx().input(|i| {
                        i.events.iter().any(|e| matches!(e, egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) if !text.is_empty()))
                    });
                    if !show_items.is_empty() && !composing {
                        let mut picked: Option<PathBuf> = None;
                        egui::Area::new(egui::Id::new("path_complete"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(Pos2::new(pill_rect.min.x, pill_rect.max.y + 2.0))
                            .show(ui.ctx(), |ui| {
                                egui::Frame::popup(ui.style()).show(ui, |ui| {
                                    ui.set_min_width(pill_w);
                                    for item in &show_items {
                                        let name = item
                                            .file_name()
                                            .map(|s| s.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| item.display().to_string());
                                        let icon = if item.is_dir() { ic::FOLDER_OPEN } else { ic::FILE_TEXT };
                                        let lbl = ellipsize(ui.painter(), &format!("{icon}  {name}"), &FontId::proportional(13.0), pal.text, pill_w);
                                        if ui.selectable_label(false, lbl).clicked() {
                                            picked = Some(item.clone());
                                        }
                                    }
                                });
                            });
                        if let Some(p) = picked {
                            let mut s = p.display().to_string();
                            if p.is_dir() {
                                s.push('\\');
                            }
                            self.path_text = s;
                            self.complete_for = String::new();
                            self.complete_items.clear();
                        }
                    }
                }

                if ui.button(ic::ARROW_CLOCKWISE).on_hover_text("刷新 (F5)").clicked() && !self.drag_active() {
                    self.refresh();
                }

                ui.label(egui::RichText::new(ic::MAGNIFYING_GLASS).color(pal.dim));
                let hint = if self.recycle_mode {
                    "筛选回收站项目"
                } else {
                    "在当前文件夹中搜索"
                };
                // Flow placement is safe now that pill_w derives from
                // row_rect.width() (not the bogus available_width()); the
                // fixed reserves above keep the total inside the row.
                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_text)
                        .desired_width(search_w)
                        .hint_text(hint),
                );
                if !self.recycle_mode
                    && search_resp.lost_focus()
                    && ui.ctx().input(|i| i.key_pressed(Key::Enter))
                    && !self.search_text.trim().is_empty()
                {
                    self.recursive = true;
                    self.selected.clear();
                    self.anchor = None;
                    self.next_list_id += 1;
                    let id = self.next_list_id;
                    self.list_id = id;
                    let cur = self.current.clone();
                    let q = self.search_text.clone();
                    self.start_listing(&cur, Some(q), true, id);
                }
                if search_resp.changed() {
                    if self.search_text.is_empty() && self.from_search && !self.recycle_mode {
                        self.refresh();
                    } else {
                        self.visible_dirty = true;
                    }
                }
            });
            ui.add_space(4.0);
        });
    }

    /// Breadcrumb that elides the MIDDLE (`root › … › tail`) to fit `max_w`,
    /// so the pill can never push the search box off-window. The `…` segment
    /// opens a dropdown of the hidden segments; path editing is Ctrl+L/F4.
    fn breadcrumb(&mut self, ui: &mut egui::Ui, max_w: f32) {
        if self.recycle_mode {
            ui.strong("回收站");
            return;
        }
        let mut chain: Vec<PathBuf> = Vec::new();
        let mut cur: Option<&Path> = Some(&self.current);
        while let Some(p) = cur {
            chain.push(p.to_path_buf());
            cur = p.parent();
        }
        chain.reverse();
        let pal = self.palette();
        let font = ui.style().text_styles.get(&egui::TextStyle::Body).cloned().unwrap_or_else(|| FontId::proportional(13.0));
        let p = ui.painter();
        let tw = |s: &str| p.layout_no_wrap(s.to_string(), font.clone(), pal.text).size().x;
        let seg_label = |path: &Path, first: bool| -> String {
            if first {
                path.display().to_string()
            } else {
                path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
            }
        };
        const PAD: f32 = 10.0; // selectable_label padding safety per segment
        const JOIN: f32 = 18.0; // "›" + item spacing on both sides
        let sep_cost = tw("›") + JOIN;
        let labels: Vec<String> = chain.iter().enumerate().map(|(i, c)| seg_label(c, i == 0)).collect();
        let costs: Vec<f32> = labels.iter().map(|l| tw(l) + PAD).collect();
        let total_all: f32 = costs.iter().sum::<f32>() + sep_cost * (costs.len().saturating_sub(1) as f32);
        // Display entries: (path or None=ellipsis, final label)
        let mut display: Vec<(Option<PathBuf>, String)> = Vec::new();
        // Segments hidden behind the ellipsis (for its dropdown menu).
        let mut hidden: Vec<PathBuf> = Vec::new();
        if total_all <= max_w {
            display = chain.iter().enumerate().map(|(i, c)| (Some(c.clone()), labels[i].clone())).collect();
        } else if chain.len() == 2 {
            // root › current: ellipsize only the current segment to the room left.
            let room = (max_w - costs[0] - sep_cost - PAD).max(16.0);
            display.push((Some(chain[0].clone()), labels[0].clone()));
            display.push((Some(chain[1].clone()), ellipsize(p, &labels[1], &font, pal.text, room)));
        } else if chain.len() == 1 {
            display.push((Some(chain[0].clone()), ellipsize(p, &labels[0], &font, pal.text, (max_w - PAD).max(16.0))));
        } else {
            let ell_cost = tw("…") + PAD;
            let mut used = costs[0] + sep_cost + ell_cost; // root + › + …
            let mut tail: Vec<usize> = Vec::new(); // chain indices shown after …
            for i in (1..chain.len()).rev() {
                let add = sep_cost + costs[i];
                if used + add <= max_w {
                    used += add;
                    tail.push(i);
                } else if tail.is_empty() && i == chain.len() - 1 {
                    // Even the current folder alone doesn't fit: ellipsize it.
                    let room = (max_w - used - sep_cost).max(16.0);
                    display.push((Some(chain[0].clone()), ellipsize(p, &labels[0], &font, pal.text, (costs[0] - PAD).max(16.0))));
                    display.push((None, "…".to_string()));
                    display.push((Some(chain[i].clone()), ellipsize(p, &labels[i], &font, pal.text, room)));
                    hidden = chain[1..chain.len() - 1].to_vec();
                    tail.clear();
                    break;
                } else {
                    break;
                }
            }
            if display.is_empty() {
                tail.reverse();
                let first_tail = tail.first().copied().unwrap_or(chain.len());
                hidden = chain[1..first_tail].to_vec();
                display.push((Some(chain[0].clone()), labels[0].clone()));
                display.push((None, "…".to_string()));
                for &i in &tail {
                    display.push((Some(chain[i].clone()), labels[i].clone()));
                }
            }
        }
        let last_idx = display.len() - 1;
        let mut clicked: Option<PathBuf> = None;
        for (i, (item, label)) in display.iter().enumerate() {
            match item {
                Some(path) => {
                    let is_cur = i == last_idx;
                    let resp = ui.selectable_label(is_cur, label.clone());
                    if !is_cur {
                        self.drop_targets.push((resp.rect, DropDest::Dir(path.clone())));
                    }
                    if resp.clicked() && !is_cur && !self.drag_active() {
                        clicked = Some(path.clone());
                    }
                }
                None => {
                    // Ellipsis dropdown: the path segments hidden by elision.
                    let hidden_items = hidden.clone();
                    let mut menu_click: Option<PathBuf> = None;
                    ui.add_enabled_ui(!self.drag_active(), |ui| {
                        ui.menu_button("…", |ui| {
                            if hidden_items.is_empty() {
                                ui.label("（无省略路径）");
                            }
                            for hp in &hidden_items {
                                let lbl = hp
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| hp.display().to_string());
                                if ui.selectable_label(false, lbl).clicked() {
                                    menu_click = Some(hp.clone());
                                }
                            }
                        });
                    });
                    if let Some(hp) = menu_click {
                        clicked = Some(hp);
                    }
                }
            }
            if i + 1 < display.len() {
                ui.label(egui::RichText::new("›").color(pal.dim));
            }
        }
        if let Some(path) = clicked {
            self.navigate(path, true);
        }
    }

    /// One sidebar tree row: expand arrow + name. Arrow toggles expansion
    /// (children load lazily on a background thread); name navigates.
    /// Recursion is depth-capped; expanded state is session-only.
    fn draw_tree_node(&mut self, ui: &mut egui::Ui, path: PathBuf, label: String, depth: usize, nav: &mut Option<PathBuf>) {
        if depth > 12 {
            return;
        }
        let expanded = self.tree_expanded.contains(&path);
        let is_cur = !self.recycle_mode && self.current == path;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
            if depth > 0 {
                ui.add_space(depth as f32 * 16.0);
            }
            let (arect, aresp) = ui.allocate_exact_size(Vec2::new(18.0, 20.0), Sense::click());
            let pal = self.palette();
            if aresp.hovered() {
                ui.painter().rect_filled(arect, CornerRadius::same(4), pal.hover);
            }
            let frac = ui.ctx().animate_bool(ui.id().with(format!("tree_arrow_{}", path.display())), expanded);
            paint_chevron(ui.painter(), arect.center(), frac, pal.dim);
            if aresp.clicked() && !self.drag_active() {
                if expanded {
                    self.tree_expanded.remove(&path);
                } else {
                    self.tree_expanded.insert(path.clone());
                    self.ensure_tree(&path);
                }
            }
            let resp = ui.selectable_label(is_cur, label);
            self.drop_targets.push((resp.rect, DropDest::Dir(path.clone())));
            if resp.clicked() && !self.drag_active() {
                *nav = Some(path.clone());
            }
        });
        if expanded {
            if let Some(children) = self.tree_cache.get(&path).cloned() {
                for child in children {
                    let name = child
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| child.display().to_string());
                    self.draw_tree_node(ui, child, format!("{}  {name}", ic::FOLDER_OPEN), depth + 1, nav);
                }
            }
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let mut nav: Option<PathBuf> = None;
        let mut go_recycle = false;
        let pal = self.palette();
        let dim = pal.dim;
        let recycle_mode = self.recycle_mode;
        let frame = egui::Frame::side_top_panel(ui.style())
            .fill(pal.side)
            .stroke(egui::Stroke::new(1.0, theme::frame_line(self.dark)));
        egui::Panel::left("sidebar")
            .frame(frame)
            .default_size(190.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(egui::RichText::new("快速访问").size(12.0).color(dim));
                ui.add_space(2.0);
                let home = home_dir();
                let places: Vec<(&str, &str, PathBuf)> = [
                    (ic::HOUSE, "主文件夹", home.clone()),
                    (ic::DESKTOP, "桌面", home.join("Desktop")),
                    (ic::DOWNLOAD, "下载", home.join("Downloads")),
                    (ic::FILE_TEXT, "文档", home.join("Documents")),
                    (ic::IMAGE, "图片", home.join("Pictures")),
                    (ic::MUSIC_NOTES, "音乐", home.join("Music")),
                    (ic::VIDEO, "视频", home.join("Videos")),
                ]
                .into_iter()
                .filter(|(_, _, p)| p.is_dir())
                .collect();
                egui::ScrollArea::vertical()
                    .id_salt("sidebar_scroll")
                    .auto_shrink([false, false])
                    .max_height((ui.available_height() - 26.0).max(60.0))
                    .show(ui, |ui| {
                for (icon, label, p) in &places {
                    self.draw_tree_node(ui, p.clone(), format!("{icon}  {label}"), 0, &mut nav);
                }
                ui.add_space(8.0);
                ui.label(egui::RichText::new("驱动器").size(12.0).color(dim));
                ui.add_space(2.0);
                if self.drive_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                    self.drive_at = Some(Instant::now());
                    self.drive_cache = (b'A'..=b'Z')
                        .map(|c| c as char)
                        .filter(|c| PathBuf::from(format!("{c}:\\")).is_dir())
                        .collect();
                }
                for c in self.drive_cache.clone() {
                    let p = PathBuf::from(format!("{}:\\", c));
                    self.draw_tree_node(ui, p.clone(), format!("{} {}:\\", ic::HARD_DRIVE, c), 0, &mut nav);
                }
                ui.add_space(8.0);
                let rresp = ui.selectable_label(recycle_mode, format!("{}  回收站", ic::TRASH));
                self.drop_targets.push((rresp.rect, DropDest::Recycle));
                if rresp.clicked() && !self.drag_active() {
                    go_recycle = true;
                }
                    });
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(egui::RichText::new("Ruler · GPU 文件管理器").size(11.0).color(dim));
                });
            });
        if go_recycle {
            self.enter_recycle();
        }
        if let Some(p) = nav {
            self.navigate(p, true);
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette();
        let frame = egui::Frame::side_top_panel(ui.style())
            .fill(pal.side)
            .stroke(egui::Stroke::new(1.0, theme::frame_line(self.dark)));
        egui::Panel::bottom("status").frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.loading {
                    ui.label("加载中…");
                } else if self.recycle_mode {
                    ui.label(format!("回收站: {} 个项目", self.entries.len()));
                } else if self.from_search {
                    ui.label(format!("搜索结果: {} 个", self.entries.len()));
                } else {
                    ui.label(format!("共 {} 个项目", self.entries.len()));
                }
                ui.separator();
                let sel = self.selected_paths();
                if !sel.is_empty() {
                    let bytes: u64 = sel
                        .iter()
                        .filter_map(|p| self.entries.iter().find(|e| &e.path == p))
                        .filter(|e| !e.is_dir)
                        .map(|e| e.size)
                        .sum();
                    ui.label(format!("已选 {} 个项目 · {}", sel.len(), fmt_size(bytes)));
                }
                if !self.recycle_mode {
                    if let Some(seg) = self.free_segment() {
                        ui.separator();
                        ui.label(seg);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(e) = &self.error {
                        ui.colored_label(Color32::from_rgb(255, 100, 100), e.clone());
                        if ui.small_button("x").clicked() {
                            // cleared below via take (handled after panel)
                        }
                    } else {
                        ui.label("就绪");
                    }
                });
            });
        });
        if ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
            self.error = None;
        }
    }

    fn preview_panel(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette();
        let frame = egui::Frame::side_top_panel(ui.style())
            .fill(pal.center)
            .stroke(egui::Stroke::new(1.0, theme::frame_line(self.dark)));
        // Slide animation: while animating, drive the width from the tween
        // (resize locked, min 0 so it can reach fully closed); otherwise
        // the panel is user-resizable with the usual 280 floor.
        let animating = self.preview_anim.is_some();
        let cur_w = self.preview_cur_width();
        let desired = if cur_w > 1.0 { cur_w } else { 320.0 };
        let pout = egui::Panel::right("preview")
            .frame(frame)
            .default_size(desired)
            .min_size(if animating { 0.0 } else { 280.0 })
            .resizable(!animating)
            .show(ui, |ui| {
                ui.add_space(2.0);
                if self.selected.is_empty() {
                    ui.label(egui::RichText::new("选择文件以预览").color(pal.dim));
                    return;
                }
                if self.selected.len() > 1 {
                    ui.label(egui::RichText::new(format!("已选 {} 个项目", self.selected.len())).strong());
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("选择单个文件以预览内容").color(pal.dim));
                    return;
                }
                let Some(target) = self.preview_target() else { return };
                let Some(e) = self.entries.iter().find(|e| e.path == target).cloned() else {
                    ui.label(egui::RichText::new("选择文件以预览").color(pal.dim));
                    return;
                };
                // Selection moved on: drop the previous document's PDF pages.
                if self.preview_pdf_path.as_deref() != Some(target.as_path()) {
                    self.preview_pdf_textures.clear();
                    self.preview_pdf_total = 0;
                    self.preview_pdf_done = false;
                    self.preview_pdf_path = None;
                }
                let is_img = !e.is_dir && IMAGE_EXTS.contains(&e.ext.as_str());
                let is_parsed = matches!(e.ext.as_str(), "pdf" | "docx" | "xlsx" | "pptx" | "csv");
                let mut pending = self.preview_pending.as_deref() == Some(target.as_path());
                let thumb = if is_img {
                    let t = self.thumbs.get(&e.path).cloned();
                    if t.is_none() {
                        self.request_thumb(&e.path);
                    }
                    t
                } else {
                    None
                };
                // Shell thumbnail fallback for types not handled natively
                // (video/zip/exe/...); the painted icon stays behind it.
                let shell_thumb = if !e.is_dir && !is_img && !is_parsed && !TEXT_EXTS.contains(&e.ext.as_str()) {
                    self.maybe_request_shell(&e, shell::ShellKind::Thumb, 256);
                    self.shell_tex(&e, shell::ShellKind::Thumb)
                } else {
                    None
                };
                let text_snap = match &self.preview_text {
                    Some((p, t)) if *p == target && !looks_binary(t) => Some(t.clone()),
                    _ => None,
                };
                let table_snap = match &self.preview_table {
                    Some((p, rows)) if *p == target => Some(rows.clone()),
                    _ => None,
                };
                let doc_snap = match &self.preview_doc {
                    Some((p, paras)) if *p == target => Some(paras.clone()),
                    _ => None,
                };
                let slides_snap = match &self.preview_slides {
                    Some((p, slides)) if *p == target => Some(slides.clone()),
                    _ => None,
                };
                let pdf_snap: Vec<TextureHandle> = self.preview_pdf_textures.clone();
                let pdf_total = self.preview_pdf_total;
                let pdf_done_snap = self.preview_pdf_done;
                if !e.is_dir
                    && !is_img
                    && (TEXT_EXTS.contains(&e.ext.as_str()) || is_parsed)
                    && !self.preview_loaded(&target)
                    && !pending
                {
                    self.request_preview(&target);
                    pending = true;
                }
                let recycle = self.recycle_mode;
                let shown_path = if recycle {
                    e.recycled_from.clone().unwrap_or_else(|| e.path.clone())
                } else {
                    e.path.clone()
                };
                let ext = e.ext.clone();
                // ONE vertical scroll area for the whole preview content.
                egui::ScrollArea::vertical()
                    .id_salt(format!("preview_{}", self.tabs[self.active].id))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(2.0);
                        if is_img {
                            if let Some(tex) = &thumb {
                                let tex_size = tex.resolution_vec2();
                                let avail_w = ui.available_width();
                                let scale = (avail_w / tex_size.x).min(380.0 / tex_size.y).min(1.0);
                                let disp = tex_size * scale;
                                let (rect, _) = ui.allocate_exact_size(disp, Sense::hover());
                                ui.painter().image(tex.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                            } else {
                                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
                                Self::paint_icon(ui.painter(), rect.center(), &e, 72.0);
                                ui.label(egui::RichText::new("加载中…").color(pal.dim));
                            }
                        } else if ext == "pdf" {
                            if let Some(t) = &text_snap {
                                ui.label(egui::RichText::new(t.clone()).font(FontId::monospace(12.0)));
                            } else if !pdf_snap.is_empty() {
                                for (i, tex) in pdf_snap.iter().enumerate() {
                                    let streaming = pending && i + 1 == pdf_snap.len();
                                    ui.label(egui::RichText::new(format!(
                                        "第 {} / {} 页{}",
                                        i + 1,
                                        if pdf_done_snap { pdf_snap.len() } else { pdf_total.max(pdf_snap.len()) },
                                        if streaming { " · 加载中…" } else { "" }
                                    )).color(pal.dim).small());
                                    let res = tex.resolution_vec2();
                                    let w = ui.available_width();
                                    let h = (w * res.y / res.x.max(1.0)).max(1.0);
                                    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
                                    let p = ui.painter();
                                    p.image(tex.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                                    p.rect_stroke(rect, CornerRadius::same(2), egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
                                    ui.add_space(4.0);
                                }
                            } else if pending {
                                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
                                Self::paint_icon(ui.painter(), rect.center(), &e, 72.0);
                                ui.label(egui::RichText::new(if pdf_total > 0 {
                                    format!("第 0 / {pdf_total} 页 · 加载中…")
                                } else {
                                    "加载中…".to_string()
                                }).color(pal.dim));
                            } else {
                                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
                                Self::paint_icon(ui.painter(), rect.center(), &e, 72.0);
                            }
                        } else if let Some(rows) = &table_snap {
                            Self::show_table(ui, rows, &pal);
                        } else if let Some(paras) = &doc_snap {
                            Self::show_doc(ui, paras, &pal);
                        } else if let Some(slides) = &slides_snap {
                            Self::show_slides(ui, slides, &pal);
                        } else if let Some(t) = &text_snap {
                            if t.is_empty() {
                                ui.label(egui::RichText::new("（空文件）").color(pal.dim));
                            } else {
                                ui.label(egui::RichText::new(t.clone()).font(FontId::monospace(12.0)));
                            }
                        } else if pending {
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
                            Self::paint_icon(ui.painter(), rect.center(), &e, 72.0);
                            ui.label(egui::RichText::new("加载中…").color(pal.dim));
                        } else if let Some(tex) = &shell_thumb {
                            let res = tex.resolution_vec2();
                            let w = ui.available_width();
                            let h = (w * res.y / res.x.max(1.0)).max(1.0);
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
                            ui.painter().image(tex.id(), rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                        } else {
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
                            Self::paint_icon(ui.painter(), rect.center(), &e, 72.0);
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(e.name.clone()).strong());
                        ui.label(format!("类型：{}", kind_label(&e)));
                        ui.label(format!("大小：{}", if e.is_dir { "—".to_string() } else { fmt_size(e.size) }));
                        ui.label(format!("修改时间：{}", e.modified_str));
                        ui.label(egui::RichText::new(format!("路径：{}", shown_path.display())).color(pal.dim).small());
                    });
            });
        if animating {
            if let Some((start, _from, to)) = self.preview_anim {
                if start.elapsed() >= Duration::from_millis(200) {
                    self.preview_anim = None;
                    if to > 1.0 {
                        self.preview_width = to;
                    }
                }
            }
        } else {
            self.preview_width = pout.response.rect.width();
        }
    }

    fn show_table(ui: &mut egui::Ui, rows: &[Vec<CellData>], pal: &Palette) {
        if rows.is_empty() {
            ui.label(egui::RichText::new("（空表格）").color(pal.dim));
            return;
        }
        let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let mut widths = vec![56.0f32; ncols];
        for row in rows {
            for (c, cell) in row.iter().enumerate() {
                if c >= ncols { break; }
                let f = theme::styled_font(cell.bold, cell.italic, cell.size.clamp(9.0, 16.0));
                let w = ui.painter().layout_no_wrap(cell.text.clone(), f, pal.text).size().x + 12.0;
                widths[c] = widths[c].max(w.clamp(56.0, 180.0));
            }
        }
        let total_w: f32 = widths.iter().sum();
        let row_h = 22.0f32;
        let total_h = row_h * rows.len() as f32 + 1.0;
        egui::ScrollArea::horizontal()
            .max_height(total_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::hover());
                let p = ui.painter();
                let line = egui::Stroke::new(1.0, pal.line);
                let mut y = rect.min.y;
                for (r, row) in rows.iter().enumerate() {
                    if r == 0 {
                        p.rect_filled(
                            Rect::from_min_size(Pos2::new(rect.min.x, y), Vec2::new(total_w, row_h)),
                            CornerRadius::same(0),
                            pal.hover,
                        );
                    }
                    let mut x = rect.min.x;
                    for c in 0..ncols {
                        p.vline(x, y..=(y + row_h), line);
                        if let Some(cell) = row.get(c) {
                            let f = theme::styled_font(cell.bold, cell.italic, cell.size.clamp(9.0, 16.0));
                            let txt = ellipsize(p, &cell.text, &f, pal.text, (widths[c] - 10.0).max(8.0));
                            p.text(Pos2::new(x + 5.0, y + row_h / 2.0), Align2::LEFT_CENTER, txt, f, pal.text);
                        }
                        x += widths[c];
                    }
                    p.vline(rect.min.x + total_w, y..=(y + row_h), line);
                    p.hline(rect.min.x..=rect.max.x, y, line);
                    y += row_h;
                }
                p.hline(rect.min.x..=rect.max.x, rect.max.y - 1.0, line);
            });
    }

    fn show_doc(ui: &mut egui::Ui, paras: &[Vec<RunData>], pal: &Palette) {
        let mut any = false;
        for para in paras {
            if para.iter().all(|r| r.text.trim().is_empty()) {
                ui.add_space(4.0);
                continue;
            }
            any = true;
            let mut job = egui::text::LayoutJob::default();
            for run in para {
                let fmt = egui::text::TextFormat {
                    font_id: theme::styled_font(run.bold, run.italic, run.size.clamp(9.0, 32.0)),
                    color: run.color.unwrap_or(pal.text),
                    ..Default::default()
                };
                job.append(&run.text, 0.0, fmt);
            }
            ui.label(job);
            ui.add_space(2.0);
        }
        if !any {
            ui.label(egui::RichText::new("（文档中没有可显示的文本）").color(pal.dim));
        }
    }

    fn show_slides(ui: &mut egui::Ui, slides: &[SlideData], pal: &Palette) {
        let ink = pal.text;
        for (i, slide) in slides.iter().enumerate() {
            ui.label(egui::RichText::new(format!("第 {} 页", i + 1)).strong());
            let w = ui.available_width().max(1.0);
            let h = (w / slide.aspect.max(0.1)).max(1.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
            let p = ui.painter().with_clip_rect(rect);
            p.rect_filled(rect, CornerRadius::same(4), Color32::WHITE);
            p.rect_stroke(rect, CornerRadius::same(4), egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
            for t in &slide.texts {
                let disp = (t.size_pt * rect.width() / slide.width_pt.max(1.0)).clamp(6.0, 40.0);
                let pos = Pos2::new(
                    rect.min.x + t.x_frac.clamp(0.0, 1.0) * rect.width(),
                    rect.min.y + t.y_frac.clamp(0.0, 1.0) * rect.height(),
                );
                p.text(pos, Align2::LEFT_TOP, &t.text, theme::styled_font(t.bold, t.italic, disp), t.color.unwrap_or(ink));
            }
            ui.add_space(8.0);
        }
    }

    fn activate(&mut self, path: &Path) {
        if self.recycle_mode {
            self.error = Some("请先将项目还原,再打开".into());
            return;
        }
        if path.is_dir() {
            self.navigate(path.to_path_buf(), true);
        } else if let Err(e) = open::that(path) {
            self.error = Some(e.to_string());
        }
    }

    /// True when the physical cursor is more than `margin_pt` outside our
    /// client area (used to hand an internal drag off to OLE drag-out;
    /// egui pointer positions freeze at the window edge without capture).
    fn cursor_far_outside(&self, ctx: &egui::Context, margin_pt: f32) -> bool {
        #[repr(C)]
        struct Point { x: i32, y: i32 }
        #[repr(C)]
        struct RectRaw { left: i32, top: i32, right: i32, bottom: i32 }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetCursorPos(p: *mut Point) -> i32;
            fn GetClientRect(h: *mut std::ffi::c_void, r: *mut RectRaw) -> i32;
            fn ClientToScreen(h: *mut std::ffi::c_void, p: *mut Point) -> i32;
            fn FindWindowW(cls: *const u16, title: *const u16) -> *mut std::ffi::c_void;
        }
        unsafe {
            let title: Vec<u16> = "Ruler 文件管理器".encode_utf16().chain(std::iter::once(0)).collect();
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if hwnd.is_null() {
                return false;
            }
            let mut cur = Point { x: 0, y: 0 };
            if GetCursorPos(&mut cur) == 0 {
                return false;
            }
            let mut cr = RectRaw { left: 0, top: 0, right: 0, bottom: 0 };
            if GetClientRect(hwnd, &mut cr) == 0 {
                return false;
            }
            let mut tl = Point { x: cr.left, y: cr.top };
            let mut br = Point { x: cr.right, y: cr.bottom };
            ClientToScreen(hwnd, &mut tl);
            ClientToScreen(hwnd, &mut br);
            let m = (margin_pt * ctx.pixels_per_point()) as i32;
            cur.x < tl.x - m || cur.y < tl.y - m || cur.x > br.x + m || cur.y > br.y + m
        }
    }

    fn drag_active(&self) -> bool {
        self.file_drag.as_ref().is_some_and(|d| d.active)
    }

    fn same_volume(a: &Path, b: &Path) -> bool {
        let vol = |p: &Path| {
            p.components()
                .next()
                .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
                .unwrap_or_default()
        };
        let (ka, kb) = (vol(a), vol(b));
        !ka.is_empty() && ka == kb
    }

    /// Shared copy/move used by internal drag-drop and external drop-in.
    /// Conflicts resolve via `unique_dest` ("name (2).ext"), like paste.
    fn run_move_copy(&mut self, srcs: Vec<PathBuf>, dest_dir: PathBuf, mv: bool) {
        if self.op_running {
            self.error = Some("已有操作正在进行".into());
            return;
        }
        if !dest_dir.is_dir() {
            self.error = Some("目标文件夹不存在".into());
            return;
        }
        for src in &srcs {
            if src.is_dir() && (dest_dir == *src || dest_dir.starts_with(src)) {
                self.error = Some("不能移动到自身内部".into());
                return;
            }
        }
        let mut list: Vec<PathBuf> = srcs
            .iter()
            .filter(|s| s.symlink_metadata().is_ok())
            .cloned()
            .collect();
        if mv {
            list.retain(|s| s.parent() != Some(dest_dir.as_path()));
        }
        if list.is_empty() {
            return;
        }
        let moved_selection: Vec<PathBuf> = if mv { list.clone() } else { Vec::new() };
        let items: Vec<shell::OpItem> = list
            .iter()
            .map(|s| shell::OpItem {
                src: s.clone(),
                dest: dest_dir.clone(),
                new_name: None,
            })
            .collect();
        let job = if mv { shell::OpJob::Move(items) } else { shell::OpJob::Copy(items) };
        let llist = list.clone();
        let ldest = dest_dir.clone();
        self.run_shell_op(
            if mv { "移动中…" } else { "复制中…" },
            job,
            Box::new(move |s: &mut Self| s.legacy_copy_move(llist, ldest, mv)),
        );
        for p in moved_selection {
            self.selected.remove(&p);
        }
    }

    fn drop_to_recycle(&mut self, srcs: Vec<PathBuf>) {
        if self.recycle_mode || srcs.is_empty() {
            return;
        }
        if self.op_running {
            self.error = Some("已有操作正在进行".into());
            return;
        }
        let list: Vec<PathBuf> = srcs.iter().filter(|s| s.symlink_metadata().is_ok()).cloned().collect();
        if list.is_empty() {
            return;
        }
        let for_sel = list.clone();
        let llist = list.clone();
        self.run_shell_op(
            "删除中…",
            shell::OpJob::Delete(list, true),
            Box::new(move |s: &mut Self| s.legacy_trash_delete(llist)),
        );
        for p in for_sel {
            self.selected.remove(&p);
        }
    }

    fn handle_external_drop(&mut self, srcs: Vec<PathBuf>) {
        if self.recycle_mode {
            self.error = Some("回收站中不能拖入,请先还原".into());
            return;
        }
        let dest = self.current.clone();
        self.run_move_copy(srcs, dest, false);
    }

    fn drop_hover_at(&self, pos: Pos2) -> Option<(Rect, DropDest)> {
        let cur = self.tabs[self.active].current.clone();
        for (rect, dest) in self.drop_targets.iter().rev() {
            if rect.contains(pos) {
                if let DropDest::Dir(d) = dest {
                    if *d == cur {
                        return None; // current folder: no-op cancel, no highlight
                    }
                }
                return Some((*rect, dest.clone()));
            }
        }
        None
    }

    fn finish_drop(&mut self, payload: Vec<PathBuf>, target: Option<DropDest>, rel_mods: Modifiers) {
        match target {
            None => {}
            Some(DropDest::Recycle) => self.drop_to_recycle(payload),
            Some(DropDest::Dir(dest)) => {
                if self.recycle_mode || dest == self.current {
                    return;
                }
                let ctrl = rel_mods.ctrl || rel_mods.command;
                let mv = if ctrl {
                    false
                } else if rel_mods.shift {
                    true
                } else {
                    payload.first().map(|s| Self::same_volume(s, &dest)).unwrap_or(true)
                };
                self.run_move_copy(payload, dest, mv);
            }
        }
    }

    /// Rubber-band + internal file-drag state machine. Runs once per frame
    /// after the list/grid is built (item rects + drop targets are current).
    fn drag_logic(&mut self, ctx: &egui::Context, header_bottom: f32) {
        let (events, hover_pos, mods_now, esc, any_down) = ctx.input(|i| {
            (i.events.clone(), i.pointer.hover_pos(), i.modifiers, i.key_pressed(Key::Escape), i.pointer.any_down())
        });
        let mut press: Option<(Pos2, Modifiers)> = None;
        let mut release: Option<(Pos2, Modifiers)> = None;
        for e in &events {
            if let egui::Event::PointerButton { pos, button, pressed, modifiers } = e {
                if *button == egui::PointerButton::Primary {
                    if *pressed {
                        press = Some((*pos, *modifiers));
                    } else {
                        release = Some((*pos, *modifiers));
                    }
                }
            }
        }
        let cur_pos = hover_pos.or(release.map(|r| r.0)).or(press.map(|p| p.0));
        let tab_id = self.tabs[self.active].id;

        // A state from another tab (tab switched mid-drag) is meaningless.
        if self.rubber.as_ref().is_some_and(|r| r.tab_id != tab_id) {
            self.rubber = None;
        }
        if self.file_drag.as_ref().is_some_and(|d| d.tab_id != tab_id) {
            self.file_drag = None;
        }
        let busy = self.rubber.is_some() || self.file_drag.is_some();

        // Pointer vanished (released outside the window): cancel silently.
        if busy && press.is_none() && release.is_none() && !any_down {
            self.rubber = None;
            self.file_drag = None;
            self.tabs[self.active].manual_scroll = None;
            return;
        }
        if esc && busy {
            if let Some(rb) = self.rubber.take() {
                self.selected = rb.prior.clone();
            }
            self.file_drag = None;
            self.tabs[self.active].manual_scroll = None;
            return;
        }

        // --- press: start rubber band (empty area) or pending file drag (on item)
        if !busy {
            if let Some((p, pmods)) = press {
                if self.rename_target.is_none() && !self.op_running {
                    let lr = self.list_rect;
                    if let Some(lr) = lr {
                        if lr.contains(p) && p.y >= header_bottom {
                            if let Some((_, path)) = self.item_rects.iter().find(|(r, _)| r.contains(p)).cloned() {
                                if !self.recycle_mode {
                                    self.file_drag = Some(FileDrag {
                                        start: p,
                                        item: path,
                                        tab_id,
                                        alt: pmods.alt,
                                        active: false,
                                        payload: Vec::new(),
                                    });
                                }
                            } else {
                                self.rubber = Some(RubberDrag {
                                    start: p,
                                    tab_id,
                                    prior: self.selected.clone(),
                                    active: false,
                                    ctrl_at_start: pmods.ctrl || pmods.command,
                                });
                            }
                        }
                    }
                }
            }
        }

        // --- rubber band: live selection + auto-scroll
        if let Some(rb) = self.rubber.take() {
            let mut rb = rb;
            if let Some(pos) = cur_pos {
                if !rb.active && pos.distance(rb.start) > 4.0 {
                    rb.active = true;
                }
                if rb.active {
                    ctx.request_repaint_after(Duration::from_millis(16));
                    if let Some(lr) = self.list_rect {
                        let band = Rect::from_two_pos(rb.start, pos).intersect(lr);
                        let enclosed: Vec<PathBuf> = self
                            .item_rects
                            .iter()
                            .filter(|(r, _)| r.intersects(band))
                            .map(|(_, p)| p.clone())
                            .collect();
                        let ctrl_now = mods_now.ctrl || mods_now.command;
                        let mut sel: HashSet<PathBuf> = if ctrl_now { rb.prior.clone() } else { HashSet::new() };
                        for p in &enclosed {
                            sel.insert(p.clone());
                        }
                        self.selected = sel;
                        if let Some(first) = enclosed.first() {
                            self.anchor = Some(first.clone());
                        }
                        // Auto-scroll near list top/bottom (~24px zone).
                        if pos.x >= lr.min.x && pos.x <= lr.max.x {
                            let (near_top, near_bot) = (pos.y < lr.min.y + 24.0, pos.y > lr.max.y - 24.0);
                            if near_top || near_bot {
                                let (content_h, view_h, off) = {
                                    let t = &self.tabs[self.active];
                                    let ch = match t.view {
                                        View::List => t.row_seq.len() as f32 * 34.0,
                                        View::Grid => t.visible.len().div_ceil(t.grid_cols.max(1)) as f32 * GRID_STEPS[t.grid_zoom].1,
                                    };
                                    (ch, t.view_h, t.scroll_off)
                                };
                                let max_off = (content_h - view_h).max(0.0);
                                let depth = if near_bot {
                                    (pos.y - (lr.max.y - 24.0)).clamp(0.0, 24.0)
                                } else {
                                    ((lr.min.y + 24.0) - pos.y).clamp(0.0, 24.0)
                                };
                                let step = 3.0 + depth * 0.45;
                                let next = if near_bot { off + step } else { off - step };
                                self.tabs[self.active].manual_scroll = Some(next.clamp(0.0, max_off));
                            }
                        }
                    }
                }
            }
            if let Some((_, rmods)) = release {
                if !rb.active && !rb.ctrl_at_start && !(rmods.ctrl || rmods.command) {
                    // Plain click on empty area: clear selection (Explorer).
                    self.selected.clear();
                    self.anchor = None;
                }
                self.tabs[self.active].manual_scroll = None;
                // rb dropped
            } else {
                self.rubber = Some(rb);
            }
        }

        // --- internal file drag: activate past ~4px, ghost + drop highlight
        if let Some(fd) = self.file_drag.take() {
            let mut fd = fd;
            if !fd.active {
                if let Some(pos) = cur_pos {
                    if pos.distance(fd.start) > 4.0 {
                        fd.active = true;
                        if fd.alt {
                            fd.payload = vec![fd.item.clone()];
                        } else if self.selected.contains(&fd.item) {
                            fd.payload = self.selected_paths();
                        } else {
                            self.selected.clear();
                            self.selected.insert(fd.item.clone());
                            self.anchor = Some(fd.item.clone());
                            fd.payload = vec![fd.item.clone()];
                        }
                    }
                }
            }
            // OLE drag-out handoff: cursor well outside the window hands the
            // payload to DoDragDrop on the STA thread (modal there) and
            // suppresses the internal drop for this drag.
            let mut handed_off = false;
            if fd.active && !fd.payload.is_empty() && release.is_none() && self.cursor_far_outside(ctx, 8.0) {
                self.shell_handle.drag_out(fd.payload.clone());
                handed_off = true;
            }
            if handed_off {
                // fd dropped: internal drop suppressed this drag
            } else if let Some((_, rmods)) = release {
                let was_active = fd.active;
                let payload = fd.payload.clone();
                let target = if was_active {
                    cur_pos.and_then(|pos| self.drop_hover_at(pos)).map(|(_, d)| d)
                } else {
                    None
                };
                if was_active {
                    self.finish_drop(payload, target, rmods);
                }
                // fd dropped
            } else {
                self.file_drag = Some(fd);
            }
        }

        // --- overlays (foreground layer: band, drop highlight, drag ghost)
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drag_overlay")));
        if let Some(rb) = &self.rubber {
            if rb.active {
                if let (Some(lr), Some(pos)) = (self.list_rect, cur_pos) {
                    let band = Rect::from_two_pos(rb.start, pos).intersect(lr);
                    painter.rect_filled(
                        band,
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(47, 111, 235, if self.dark { 34 } else { 24 }),
                    );
                    painter.rect_stroke(band, CornerRadius::same(2), egui::Stroke::new(1.0, ACCENT), egui::StrokeKind::Inside);
                }
            }
        }
        if self.drag_active() {
            if let Some(pos) = cur_pos {
                if let Some((rect, _)) = self.drop_hover_at(pos) {
                    let hl = rect.expand(1.5);
                    painter.rect_filled(hl, CornerRadius::same(6), Color32::from_rgba_unmultiplied(47, 111, 235, 42));
                    painter.rect_stroke(hl, CornerRadius::same(6), egui::Stroke::new(2.0, ACCENT), egui::StrokeKind::Inside);
                }
            }
            if let (Some(fd), Some(pos)) = (&self.file_drag, cur_pos) {
                let pal = self.palette();
                let mut gp = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drag_overlay")));
                gp.multiply_opacity(0.7);
                let raw_label = if fd.payload.len() == 1 {
                    fd.payload[0]
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| fd.payload[0].display().to_string())
                } else {
                    format!("{} 个项目", fd.payload.len())
                };
                let label = if mods_now.ctrl || mods_now.command {
                    format!("+ {raw_label}")
                } else {
                    raw_label
                };
                let font = FontId::proportional(12.5);
                let text_w = gp.layout_no_wrap(label.clone(), font.clone(), pal.text).size().x;
                let w = (text_w + 52.0).clamp(90.0, 240.0);
                let rect = Rect::from_min_size(pos + Vec2::new(12.0, 10.0), Vec2::new(w, 30.0));
                gp.rect_filled(rect, CornerRadius::same(8), if self.dark { Color32::from_rgb(38, 40, 50) } else { Color32::WHITE });
                gp.rect_stroke(rect, CornerRadius::same(8), egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
                let first_path = fd.payload.first().cloned();
                let dummy = first_path.clone().map(|fp| {
                    self.entries
                        .iter()
                        .find(|e| e.path == fp)
                        .cloned()
                        .unwrap_or(Entry {
                            path: fp.clone(),
                            name: label.clone(),
                            ext: fp.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default(),
                            is_dir: fp.is_dir(),
                            size: 0,
                            modified: 0,
                            modified_str: String::new(),
                            recycled_from: None,
                        })
                });
                if let Some(entry) = &dummy {
                    Self::paint_icon(&gp, Pos2::new(rect.min.x + 18.0, rect.center().y), entry, 20.0);
                }
                let shown = ellipsize(&gp, &label, &font, pal.text, (w - 42.0).max(20.0));
                gp.text(Pos2::new(rect.min.x + 34.0, rect.center().y), Align2::LEFT_CENTER, shown, font, pal.text);
            }
        }
    }

    fn main_area(&mut self, ui: &mut egui::Ui) {
        let center = self.palette().center;
        let frame = egui::Frame::central_panel(ui.style()).fill(center);
        let mut over_row = false;
        let mut header_bottom = 0.0_f32;
        let mut empty_action: Option<EmptyAction> = None;
        let panel_out = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let content_top = ui.max_rect().min.y;
            // ONE layout source for this frame: header, rows, rename editor
            // and drag strips all receive these same effective widths.
            // 14px is reserved for the list ScrollArea's vertical scrollbar,
            // whose width the header cannot see (that mismatch used to shift
            // every drag strip relative to the rows).
            let layout_basis = (ui.available_width() - 14.0).max(1.0);
            if self.view == View::List {
                let layout = effective_cols(layout_basis, self.cols, self.col_name_set);
                self.list_header(ui, layout, layout_basis);
                header_bottom = ui.cursor().min.y;
            } else {
                header_bottom = content_top;
            }
            let layout: [f32; 4] = effective_cols(layout_basis, self.cols, self.col_name_set);
            let mods: Modifiers = ui.ctx().input(|i| i.modifiers);
            let mut action: Option<RowAction> = None;
            let mut rename_done: Option<bool> = None;

            // Late-arriving listing (new folder/file): keep aiming at the
            // rename target until its editor has been shown once.
            if self.rename_pick_stem {
                let found = self.rename_target.as_ref().and_then(|p| {
                    self.visible
                        .iter()
                        .position(|&i| &self.entries[i].path == p)
                });
                if let Some(vi) = found {
                    self.scroll_to_index = Some(vi);
                }
            }
            self.view_h = ui.available_height().max(1.0);
            self.item_rects.clear();
            let manual_scroll = self.manual_scroll.take();
            let no_text_drag_scroll = egui::scroll_area::ScrollSource { drag: egui::scroll_area::DragScroll::Never, ..Default::default() };

            let mut group_toggle: Option<String> = None;
            if self.view == View::List {
                let row_h = 34.0;
                // Rows = items interleaved with group headers (headers are
                // one row tall, so uniform show_rows still holds). All
                // selection/keyboard logic keeps using item indices (`vi`).
                let total = self.row_seq.len();
                let mut sa = egui::ScrollArea::vertical().id_salt(format!("main_{}", self.tabs[self.active].id)).auto_shrink([false, false]).scroll_source(no_text_drag_scroll.clone());
                if let Some(vi) = self.scroll_to_index {
                    let ri = self.row_of_vi.get(vi).copied().unwrap_or(vi);
                    let off = (ri as f32 * row_h - self.view_h / 2.0).max(0.0);
                    sa = sa.vertical_scroll_offset(off);
                } else if let Some(off) = manual_scroll {
                    sa = sa.vertical_scroll_offset(off);
                }
                let out = sa.show_rows(ui, row_h, total, |ui, range| {
                    for ri in range {
                        let row = self.row_seq[ri].clone();
                        let w = ui.available_width();
                        match row {
                            RowKind::Header { key, label } => {
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click());
                                if resp.hovered() {
                                    over_row = true;
                                }
                                let pal = self.palette();
                                let p = ui.painter();
                                p.rect_filled(rect.shrink(1.0), CornerRadius::same(6), pal.hover);
                                let collapsed = self.collapsed.contains(&key);
                                let frac = ui.ctx().animate_bool(
                                    ui.id().with(("grp_arrow", self.tabs[self.active].id, key.clone())),
                                    !collapsed,
                                );
                                paint_chevron(p, Pos2::new(rect.min.x + 52.0, rect.center().y), frac, pal.dim);
                                p.text(
                                    Pos2::new(rect.min.x + 62.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    label.clone(),
                                    FontId::proportional(13.0),
                                    pal.text,
                                );
                                if resp.clicked() && !self.drag_active() {
                                    group_toggle = Some(key);
                                }
                            }
                            RowKind::Item(vi) => {
                                let e = self.entries[self.visible[vi]].clone();
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click());
                                self.item_rects.push((rect, e.path.clone()));
                                if resp.hovered() {
                                    over_row = true;
                                }
                                let editing = self.rename_target.as_ref() == Some(&e.path);
                                self.paint_row(ui, rect, &e, self.selected.contains(&e.path), layout);
                                self.maybe_request_shell(&e, shell::ShellKind::Icon, 48);
                                if self.scroll_to_index == Some(vi) {
                                    ui.scroll_to_rect(rect, Some(egui::Align::Center));
                                    self.scroll_to_index = None;
                                }
                                if let Some(a) = self.row_interact(&resp, vi, &e, mods) {
                                    action = Some(a);
                                }
                                if editing {
                                    if let Some(done) = self.rename_edit(ui, rect, false, layout) {
                                        rename_done = Some(done);
                                    }
                                }
                            }
                        }
                    }
                });
                self.scroll_off = out.state.clamped_offset().y;
                self.list_rect = Some(out.inner_rect);
                if let Some(key) = group_toggle {
                    if !self.collapsed.remove(&key) {
                        self.collapsed.insert(key);
                    }
                    self.visible_dirty = true;
                }
            } else {
                // Ctrl+wheel zoom (one step per frame by wheel sign). The
                // ScrollArea still wheel-scrolls that frame (egui gives no
                // way to eat the delta); we re-anchor to the first visible
                // item so the view stays put across the resize.
                let mut eff_manual = manual_scroll;
                let zoom_delta: i32 = ui.ctx().input(|i| {
                    let mut s = 0i32;
                    for e in &i.events {
                        if let egui::Event::MouseWheel { delta, modifiers, .. } = e {
                            if modifiers.ctrl || modifiers.command {
                                s += if delta.y > 0.0 { 1 } else if delta.y < 0.0 { -1 } else { 0 };
                            }
                        }
                    }
                    s
                });
                if zoom_delta != 0 {
                    let old_step = self.grid_zoom;
                    let new_step = (old_step as i32 + zoom_delta).clamp(0, GRID_STEPS.len() as i32 - 1) as usize;
                    if new_step != old_step {
                        let (_, old_h) = GRID_STEPS[old_step];
                        let anchor_vi = ((self.scroll_off / old_h) as usize) * self.grid_cols.max(1);
                        self.grid_zoom = new_step;
                        let (nw, nh) = GRID_STEPS[new_step];
                        let nc = (((ui.available_width() + 10.0) / (nw + 10.0)) as usize).max(1);
                        eff_manual = Some(((anchor_vi / nc) as f32 * nh).max(0.0));
                    }
                }
                let (card_w, card_h) = GRID_STEPS[self.grid_zoom];
                let cols = (((ui.available_width() + 10.0) / (card_w + 10.0)) as usize).max(1);
                self.grid_cols = cols;
                let rows = self.visible.len().div_ceil(cols);
                let mut sa = egui::ScrollArea::vertical().id_salt(format!("main_{}", self.tabs[self.active].id)).auto_shrink([false, false]).scroll_source(no_text_drag_scroll.clone());
                if let Some(vi) = self.scroll_to_index {
                    let off = ((vi / cols) as f32 * card_h - self.view_h / 2.0).max(0.0);
                    sa = sa.vertical_scroll_offset(off);
                } else if let Some(off) = eff_manual {
                    sa = sa.vertical_scroll_offset(off);
                }
                let out = sa.show_rows(ui, card_h, rows, |ui, range| {
                    for r in range {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(10.0, 6.0);
                            for c in 0..cols {
                                let vi = r * cols + c;
                                if vi >= self.visible.len() {
                                    break;
                                }
                                let e = self.entries[self.visible[vi]].clone();
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());
                                self.item_rects.push((rect, e.path.clone()));
                                if resp.hovered() {
                                    over_row = true;
                                }
                                let editing = self.rename_target.as_ref() == Some(&e.path);
                                self.paint_card(ui, rect, &e, self.selected.contains(&e.path));
                                if self.scroll_to_index == Some(vi) {
                                    ui.scroll_to_rect(rect, Some(egui::Align::Center));
                                    self.scroll_to_index = None;
                                }
                                if let Some(a) = self.row_interact(&resp, vi, &e, mods) {
                                    action = Some(a);
                                }
                                if editing {
                                    if let Some(done) = self.rename_edit(ui, rect, true, layout) {
                                        rename_done = Some(done);
                                    }
                                }
                            }
                        });
                    }
                });
                self.scroll_off = out.state.clamped_offset().y;
                self.list_rect = Some(out.inner_rect);
            }

            if let Some(done) = rename_done {
                if done {
                    self.apply_rename();
                } else {
                    self.rename_target = None;
                    self.rename_pick_stem = false;
                }
            }
            if let Some(a) = action {
                self.apply_row_action(a);
            }
            self.drag_logic(ui.ctx(), header_bottom);
            if let Some(start) = self.tab_fade {
                let t = (start.elapsed().as_secs_f32() / 0.18).clamp(0.0, 1.0);
                if t < 1.0 {
                    let c = self.palette().center;
                    let a = ((1.0 - t) * 255.0) as u8;
                    ui.painter().rect_filled(
                        ui.max_rect(),
                        CornerRadius::same(0),
                        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a),
                    );
                }
            }
        });

        // Empty-area context menu. Gated on the pointer not being over a row
        // (or the list header) when the menu is first opened, so row menus
        // keep winning on right-click; once open it stays attached.
        let over_header = ui
            .ctx()
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|pos| pos.y < header_bottom);
        let already_open = panel_out.response.context_menu_opened();
        if already_open || (!over_row && !over_header) {
            panel_out.response.container_context_menu(|ui| {
                if self.recycle_mode {
                    if ui.button("刷新").clicked() {
                        empty_action = Some(EmptyAction::Refresh);
                    }
                    return;
                }
                let paste_enabled = self.paste_ready();
                if ui.add_enabled(paste_enabled, egui::Button::new("粘贴")).clicked() {
                    empty_action = Some(EmptyAction::Paste);
                }
                if ui.button("新建文件夹").clicked() {
                    empty_action = Some(EmptyAction::NewFolder);
                }
                if ui.button("新建文件").clicked() {
                    empty_action = Some(EmptyAction::NewFile);
                }
                ui.separator();
                if ui.button("刷新").clicked() {
                    empty_action = Some(EmptyAction::Refresh);
                }
            });
        }
        if let Some(a) = empty_action {
            match a {
                EmptyAction::Paste => self.do_paste(),
                EmptyAction::NewFolder => self.new_folder(),
                EmptyAction::NewFile => self.new_file(),
                EmptyAction::Refresh => self.refresh(),
            }
        }
    }

    fn list_header(&mut self, ui: &mut egui::Ui, layout: [f32; 4], layout_basis: f32) {
        let pal = self.palette();
        let cells: [(&str, SortKey, f32); 4] = [
            ("名称", SortKey::Name, layout[0] + COL_GAP),
            ("日期", SortKey::Date, layout[1] + COL_GAP),
            ("类型", SortKey::Type, layout[2] + COL_GAP),
            ("大小", SortKey::Size, layout[3]),
        ];
        let (cur_key, cur_desc) = (self.sort_key, self.sort_desc);
        let (header_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), Sense::hover());
        let mut cell_rects: Vec<Rect> = Vec::with_capacity(4);
        {
            let mut x = header_rect.min.x + 44.0;
            for (_, _, cell_w) in cells {
                cell_rects.push(Rect::from_min_size(Pos2::new(x, header_rect.min.y), Vec2::new(cell_w.max(1.0), 24.0)));
                x += cell_w;
            }
        }
        // Header cells FIRST (click = sort). Drag strips are created AFTER
        // them below: egui hands the pointer to the last widget under it, so
        // strips created before these full-width cell rects were completely
        // unreachable (the old "columns won't resize" bug).
        for ((label, key, _), rect) in cells.iter().zip(&cell_rects) {
            let resp = ui.interact(*rect, ui.scope_id().with(("colcell", *label)), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(*rect, CornerRadius::same(4), pal.hover);
            }
            let arrow = if cur_key == *key { if cur_desc { " ▼" } else { " ▲" } } else { "" };
            ui.painter().text(
                Pos2::new(rect.min.x, rect.center().y),
                Align2::LEFT_CENTER,
                format!("{label}{arrow}"),
                FontId::proportional(13.0),
                pal.text,
            );
            if resp.clicked() {
                self.toggle_sort(*key);
            }
        }
        // Drag strips on each column's right divider (12px, on top): dragging
        // changes ONLY that column's stored width (clamped [min, COL_MAX]);
        // display normalization in effective_cols absorbs the difference.
        let mut bounds = [0.0f32; 4];
        {
            let mut x = header_rect.min.x + COL_GUTTER;
            for i in 0..3 {
                x += layout[i];
                bounds[i] = x + COL_GAP / 2.0;
                x += COL_GAP;
            }
            bounds[3] = x + layout[3];
        }
        let mut save = false;
        for (i, bx) in bounds.iter().enumerate() {
            let hit = Rect::from_min_size(Pos2::new(bx - 6.0, header_rect.min.y), Vec2::new(12.0, 24.0));
            let id = ui.scope_id().with(("coldrag", i));
            let resp = ui.interact(hit, id, Sense::drag());
            resp.clone().on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if resp.drag_started() {
                // Remember the displayed width at grab time: cumulative drag
                // distance from press origin then maps 1:1 onto stored width
                // (correct even when 名称 is in absorb mode).
                ui.data_mut(|d| d.insert_temp(id, layout[i]));
            }
            let mut dragging_w: Option<f32> = None;
            if resp.dragged() {
                let (ox, cx) = ui.ctx().input(|inp| {
                    (inp.pointer.press_origin().map(|p| p.x), inp.pointer.latest_pos().map(|p| p.x))
                });
                if let (Some(ox), Some(cx)) = (ox, cx) {
                    if let Some(base) = ui.data(|d| d.get_temp::<f32>(id)) {
                        let wdt = (base + (cx - ox)).clamp(COL_MINS[i], COL_MAX);
                        self.cols[i] = wdt;
                        if i == 0 {
                            self.col_name_set = true;
                        }
                        dragging_w = Some(wdt);
                    }
                }
            }
            if resp.hovered() || resp.dragged() {
                let (colr, lw) = if resp.dragged() { (ACCENT, 1.5) } else { (pal.dim, 1.0) };
                ui.painter().vline(*bx, header_rect.min.y..=header_rect.max.y, egui::Stroke::new(lw, colr));
            }
            if let Some(wdt) = dragging_w {
                if let Some(pos) = ui.ctx().input(|inp| inp.pointer.latest_pos()) {
                    let txt = format!("{} {}", cells[i].0, wdt as i32);
                    let font = FontId::proportional(12.0);
                    let tw = ui.painter().layout_no_wrap(txt.clone(), font.clone(), pal.text).size();
                    let r = Rect::from_min_size(pos + Vec2::new(14.0, -34.0), Vec2::new(tw.x + 14.0, tw.y + 8.0));
                    let pp = ui.painter();
                    pp.rect_filled(r, CornerRadius::same(5), pal.top);
                    pp.rect_stroke(r, CornerRadius::same(5), egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
                    pp.text(r.center(), Align2::CENTER_CENTER, txt, font, pal.text);
                }
            }
            if resp.drag_stopped() {
                save = true;
            }
            if resp.double_clicked() {
                if i == 0 {
                    self.col_name_set = false;
                    self.cols[0] = 0.0;
                } else {
                    self.cols[i] = col_default(i, layout_basis);
                }
                save = true;
            }
        }
        if save {
            self.save_settings();
        }
        ui.separator();
    }

    fn toggle_sort(&mut self, key: SortKey) {
        if self.sort_key == key {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort_key = key;
            self.sort_desc = false;
        }
        self.visible_dirty = true;
    }

    fn paint_icon(painter: &egui::Painter, center: Pos2, e: &Entry, size: f32) {
        let rect = Rect::from_center_size(center, Vec2::new(size, size * 0.82));
        if e.is_dir {
            let tab = Rect::from_min_size(rect.min, Vec2::new(size * 0.42, size * 0.2));
            let tab_rect = Rect::from_min_size(rect.min - Vec2::new(0.0, size * 0.14), Vec2::new(size * 0.42, size * 0.22));
            let _ = tab;
            painter.rect_filled(tab_rect, CornerRadius::same(3), Color32::from_rgb(214, 158, 52));
            painter.rect_filled(rect, CornerRadius::same(4), ext_color("", true));
            painter.rect_filled(
                Rect::from_min_size(rect.min + Vec2::new(3.0, size * 0.2), Vec2::new(size - 6.0, size * 0.16)),
                CornerRadius::same(2),
                Color32::from_rgb(255, 210, 110),
            );
        } else {
            let col = ext_color(&e.ext, false);
            painter.rect_filled(rect, CornerRadius::same(4), col);
            // folded corner
            let fold = Rect::from_min_max(
                Pos2::new(rect.max.x - size * 0.28, rect.min.y),
                Pos2::new(rect.max.x, rect.min.y + size * 0.28),
            );
            painter.rect_filled(fold, CornerRadius::same(2), Color32::from_rgba_unmultiplied(255, 255, 255, 70));
            let label = if e.ext.is_empty() {
                "FILE".to_string()
            } else {
                e.ext.chars().take(4).collect::<String>().to_uppercase()
            };
            painter.text(
                center + Vec2::new(0.0, size * 0.08),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(10.0),
                Color32::WHITE,
            );
        }
    }

    fn paint_row(&self, ui: &egui::Ui, rect: Rect, e: &Entry, selected: bool, layout: [f32; 4]) {
        let p = ui.painter();
        let pal = self.palette();
        if selected {
            p.rect_filled(rect.shrink(1.0), CornerRadius::same(6), pal.selected_fill);
        } else if ui.ctx().input(|i| i.pointer.hover_pos()).is_some_and(|pos| rect.contains(pos)) {
            p.rect_filled(rect.shrink(1.0), CornerRadius::same(6), pal.hover);
        } else {
            p.hline(
                (rect.min.x + 44.0)..=rect.max.x,
                rect.max.y - 0.5,
                egui::Stroke::new(1.0, pal.line),
            );
        }
        let cy = rect.center().y;
        let icon_c = Pos2::new(rect.min.x + 22.0, cy);
        // Real shell icon when loaded; painted badge is the fallback.
        if let Some(tex) = self.shell_tex(e, shell::ShellKind::Icon) {
            let srect = Rect::from_center_size(icon_c, Vec2::new(26.0, 26.0));
            p.image(tex.id(), srect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        } else {
            Self::paint_icon(p, icon_c, e, 26.0);
        }
        let name_x = rect.min.x + COL_GUTTER;
        let (name_w, date_w, type_w, size_w) = (layout[0], layout[1], layout[2], layout[3]);
        let col_date = name_x + name_w + COL_GAP;
        let col_type = col_date + date_w + COL_GAP;
        let col_size = col_type + type_w + COL_GAP;
        let font = FontId::proportional(13.5);
        let on_dark_sel = selected && self.dark;
        let col = if on_dark_sel { Color32::WHITE } else { pal.text };
        let dim = if on_dark_sel { Color32::WHITE } else { pal.dim };
        let editing = self.rename_target.as_ref() == Some(&e.path);
        if !editing {
            let name = ellipsize(p, &e.name, &font, col, (name_w - 8.0).max(16.0));
            p.text(Pos2::new(name_x, cy), Align2::LEFT_CENTER, name, font.clone(), col);
        }
        let date = ellipsize(p, &e.modified_str, &font, dim, (date_w - 4.0).max(16.0));
        p.text(Pos2::new(col_date, cy), Align2::LEFT_CENTER, date, font.clone(), dim);
        let kind = ellipsize(p, &kind_label(e), &font, dim, (type_w - 4.0).max(16.0));
        p.text(Pos2::new(col_type, cy), Align2::LEFT_CENTER, kind, font.clone(), dim);
        let size_s = if e.is_dir { "—".to_string() } else { fmt_size(e.size) };
        let size_s = ellipsize(p, &size_s, &font, dim, (size_w - 4.0).max(16.0));
        p.text(Pos2::new(col_size, cy), Align2::LEFT_CENTER, size_s, font, dim);
    }

    fn paint_card(&mut self, ui: &egui::Ui, rect: Rect, e: &Entry, selected: bool) {
        let p = ui.painter();
        let pal = self.palette();
        let bg = if selected {
            pal.selected_fill
        } else if ui.ctx().input(|i| i.pointer.hover_pos()).is_some_and(|pos| rect.contains(pos)) {
            pal.hover
        } else {
            pal.card
        };
        p.rect_filled(rect.shrink(0.5), CornerRadius::same(12), bg);
        if selected {
            p.rect_stroke(rect.shrink(0.5), CornerRadius::same(12), egui::Stroke::new(1.5, ACCENT), egui::StrokeKind::Inside);
        } else {
            p.rect_stroke(rect.shrink(0.5), CornerRadius::same(12), egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
        }
        let center = Pos2::new(rect.center().x, rect.min.y + rect.height() * 0.35);
        let icon_sz = (rect.width() * 0.43).clamp(36.0, 110.0);
        let is_img = IMAGE_EXTS.contains(&e.ext.as_str());
        if is_img && !e.is_dir {
            if let Some(tex) = self.thumbs.get(&e.path) {
                let tex_size = tex.resolution_vec2();
                let fit = rect.width() * 0.65;
                let scale = (fit / tex_size.x).min(fit / tex_size.y).min(1.0);
                let size = tex_size * scale;
                let trect = Rect::from_center_size(center, size);
                p.image(tex.id(), trect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            } else {
                self.maybe_request_shell(e, shell::ShellKind::Icon, [48, 64, 96, 128, 160, 192][self.grid_zoom]);
                if let Some(tex) = self.shell_tex(e, shell::ShellKind::Icon) {
                    let srect = Rect::from_center_size(center, Vec2::new(icon_sz, icon_sz));
                    p.image(tex.id(), srect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                } else {
                    Self::paint_icon(p, center, e, icon_sz);
                }
                self.request_thumb(&e.path);
            }
        } else {
            // Non-image (or folder): real shell thumbnail preferred, then
            // shell icon, then the painted badge.
            let icon_px = [48, 64, 96, 128, 160, 192][self.grid_zoom];
            self.maybe_request_shell(e, shell::ShellKind::Thumb, (icon_px * 2).min(320));
            self.maybe_request_shell(e, shell::ShellKind::Icon, icon_px);
            let tex = self
                .shell_tex(e, shell::ShellKind::Thumb)
                .or_else(|| self.shell_tex(e, shell::ShellKind::Icon));
            if let Some(tex) = tex {
                let tex_size = tex.resolution_vec2();
                let fit_w = rect.width() * 0.8;
                let fit_h = rect.height() * 0.55;
                let scale = (fit_w / tex_size.x).min(fit_h / tex_size.y);
                let size = tex_size * scale;
                let trect = Rect::from_center_size(center, size);
                p.image(tex.id(), trect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            } else {
                Self::paint_icon(p, center, e, icon_sz);
            }
        }
        let editing = self.rename_target.as_ref() == Some(&e.path);
        if !editing {
            let name_col = if selected && self.dark { Color32::WHITE } else { pal.text };
            let name = ellipsize(p, &e.name, &FontId::proportional(12.5), name_col, (rect.width() - 14.0).max(20.0));
            p.text(
                Pos2::new(rect.center().x, rect.min.y + rect.height() * 0.73),
                Align2::CENTER_TOP,
                name,
                FontId::proportional(12.5),
                name_col,
            );
        }
        p.text(
            Pos2::new(rect.center().x, rect.min.y + rect.height() * 0.86),
            Align2::CENTER_TOP,
            if e.is_dir { "文件夹".into() } else { fmt_size(e.size) },
            FontId::proportional(11.0),
            pal.dim,
        );
    }

    fn row_interact(
        &mut self,
        resp: &egui::Response,
        vi: usize,
        e: &Entry,
        mods: Modifiers,
    ) -> Option<RowAction> {
        let mut action = None;
        let ctrl = mods.ctrl || mods.command;
        if resp.clicked() && !self.drag_active() {
            if mods.shift {
                if let Some(a) = self.anchor_index() {
                    let (lo, hi) = (a.min(vi), a.max(vi));
                    if !ctrl {
                        self.selected.clear();
                    }
                    for k in lo..=hi {
                        if k < self.visible.len() {
                            let p = self.entries[self.visible[k]].path.clone();
                            self.selected.insert(p);
                        }
                    }
                } else {
                    self.selected.insert(e.path.clone());
                    self.anchor = Some(e.path.clone());
                }
            } else if ctrl {
                if !self.selected.remove(&e.path) {
                    self.selected.insert(e.path.clone());
                }
                self.anchor = Some(e.path.clone());
            } else {
                self.selected.clear();
                self.selected.insert(e.path.clone());
                self.anchor = Some(e.path.clone());
            }
            if e.is_dir {
                resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
            }
        }
        if resp.double_clicked() && !self.drag_active() {
            action = Some(RowAction::Activate(e.path.clone()));
        }
        // right-click menu (if-clicked already selected single-ish)
        let path = e.path.clone();
        let is_dir = e.is_dir;
        let name = e.name.clone();
        let recycle_mode = self.recycle_mode;
        resp.context_menu(|ui| {
            if recycle_mode {
                if ui.button("还原").clicked() {
                    action = Some(RowAction::Restore(path.clone()));
                }
                if ui.button("彻底删除").clicked() {
                    action = Some(RowAction::DeletePermanent(path.clone()));
                }
                if ui.button("属性").clicked() {
                    action = Some(RowAction::Props(path.clone()));
                }
                let _ = (is_dir, &name);
                return;
            }
            if ui.button("打开").clicked() {
                action = Some(RowAction::Activate(path.clone()));
            }
            if ui.button("剪切").clicked() {
                action = Some(RowAction::Cut(path.clone()));
            }
            if ui.button("复制").clicked() {
                action = Some(RowAction::Copy(path.clone()));
            }
            if ui.button("重命名").clicked() {
                action = Some(RowAction::Rename(path.clone()));
            }
            if ui.button("删除").clicked() {
                action = Some(RowAction::Delete(path.clone()));
            }
            ui.separator();
            if ui.button("属性").clicked() {
                action = Some(RowAction::Props(path.clone()));
            }
            let _ = name;
        });
        action
    }

    fn apply_row_action(&mut self, a: RowAction) {
        match a {
            RowAction::Activate(p) => self.activate(&p),
            RowAction::Cut(p) => {
                if !self.selected.contains(&p) {
                    self.selected.clear();
                    self.selected.insert(p.clone());
                }
                self.clipboard = vec![p];
                self.cut = true;
                self.publish_clipboard(true);
            }
            RowAction::Copy(p) => {
                if !self.selected.contains(&p) {
                    self.selected.clear();
                    self.selected.insert(p.clone());
                }
                self.clipboard = vec![p];
                self.cut = false;
                self.publish_clipboard(false);
            }
            RowAction::Rename(p) => self.start_rename(p),
            RowAction::Delete(p) => {
                if !self.selected.contains(&p) {
                    self.selected.clear();
                    self.selected.insert(p.clone());
                }
                self.do_delete(false);
            }
            RowAction::Props(p) => self.open_props(p),
            RowAction::Restore(p) => {
                if !self.selected.contains(&p) {
                    self.selected.clear();
                    self.selected.insert(p);
                }
                self.restore_selected();
            }
            RowAction::DeletePermanent(p) => {
                if !self.selected.contains(&p) {
                    self.selected.clear();
                    self.selected.insert(p);
                }
                self.confirm_perm_delete = true;
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        // progress
        if self.op_running {
            let frac = if self.op_total > 0 {
                self.op_done as f32 / self.op_total as f32
            } else {
                0.0
            };
            let mut cancel = false;
            egui::Window::new("正在处理")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(&self.op_label);
                    ui.add(egui::ProgressBar::new(frac).show_percentage());
                    ui.label(format!("{} / {}", fmt_size(self.op_done), fmt_size(self.op_total)));
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            if cancel {
                self.op_cancel.store(true, Ordering::Relaxed);
            }
        }

        // permanent delete confirm
        if self.confirm_perm_delete {
            let mut yes = false;
            let mut no = false;
            egui::Window::new("彻底删除?")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("将永久删除 {} 个项目,不可恢复。", self.selected.len()));
                    ui.horizontal(|ui| {
                        if ui.button("彻底删除").clicked() {
                            yes = true;
                        }
                        if ui.button("取消").clicked() {
                            no = true;
                        }
                    });
                });
            if yes {
                self.confirm_perm_delete = false;
                self.do_delete(true);
            } else if no {
                self.confirm_perm_delete = false;
            }
        }

        // empty recycle bin confirm
        if self.confirm_empty_bin {
            let mut yes = false;
            let mut no = false;
            egui::Window::new("清空回收站?")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("将永久删除回收站中的全部 {} 个项目,不可恢复。", self.entries.len()));
                    ui.horizontal(|ui| {
                        if ui.button("清空").clicked() {
                            yes = true;
                        }
                        if ui.button("取消").clicked() {
                            no = true;
                        }
                    });
                });
            if yes {
                self.confirm_empty_bin = false;
                self.empty_recycle();
            } else if no {
                self.confirm_empty_bin = false;
            }
        }

        // properties
        if let Some(path) = self.props_target.clone() {
            let mut open = true;
            egui::Window::new("属性")
                .open(&mut open)
                .resizable(false)
                .show(ctx, |ui| {
                    let md = std::fs::metadata(&path).ok();
                    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
                    ui.label(format!("名称: {name}"));
                    ui.label(format!("路径: {}", path.display()));
                    match &md {
                        Some(md) => {
                            let kind = if md.is_dir() {
                                "文件夹".to_string()
                            } else {
                                let ext = path.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
                                if ext.is_empty() { "文件".into() } else { format!("{} 文件", ext.to_uppercase()) }
                            };
                            ui.label(format!("类型: {kind}"));
                            if md.is_dir() {
                                match self.props_dir_info {
                                    Some((bytes, count)) => {
                                        ui.label(format!("大小: {}", fmt_size(bytes)));
                                        ui.label(format!("包含文件: {count} 个"));
                                    }
                                    None => {
                                        ui.label("大小: 计算中…");
                                    }
                                }
                            } else {
                                ui.label(format!("大小: {}", fmt_size(md.len())));
                            }
                            if let Ok(m) = md.modified() {
                                if let Ok(d) = m.duration_since(UNIX_EPOCH) {
                                    ui.label(format!("修改时间: {}", fmt_time(d.as_secs() as i64)));
                                }
                            }
                            if let Ok(c) = md.created() {
                                if let Ok(d) = c.duration_since(UNIX_EPOCH) {
                                    ui.label(format!("创建时间: {}", fmt_time(d.as_secs() as i64)));
                                }
                            }
                        }
                        None => {
                            ui.label("无法读取信息(可能已删除)");
                        }
                    }
                });
            if !open {
                self.props_target = None;
            }
        }
    }
}

enum EmptyAction {
    Paste,
    NewFolder,
    NewFile,
    Refresh,
}

enum RowAction {
    Activate(PathBuf),
    Cut(PathBuf),
    Copy(PathBuf),
    Rename(PathBuf),
    Delete(PathBuf),
    Props(PathBuf),
    Restore(PathBuf),
    DeletePermanent(PathBuf),
}


/// Truncate `s` with an ellipsis so its *measured* width fits `max_px`.
/// Binary-searches the longest fitting prefix (CJK chars are ~2x ASCII width,
/// so a char-count heuristic overflows into the next column).
fn ellipsize(p: &egui::Painter, s: &str, font: &FontId, color: Color32, max_px: f32) -> String {
    if max_px <= 0.0 {
        return String::new();
    }
    if p.layout_no_wrap(s.to_string(), font.clone(), color).size().x <= max_px {
        return s.to_string();
    }
    let ell_w = p.layout_no_wrap("…".to_string(), font.clone(), color).size().x;
    if ell_w > max_px {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let prefix: String = chars[..mid].iter().collect();
        if p.layout_no_wrap(prefix, font.clone(), color).size().x + ell_w <= max_px {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let kept: String = chars[..lo].iter().collect();
    format!("{kept}…")
}

fn load_app_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png")).ok()?;
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result {
    // shortcut: GetSystemMetrics is physical px; winit treats position as physical too.
    #[cfg(windows)]
    let pos = unsafe {
        unsafe extern "system" {
            fn GetSystemMetrics(nIndex: i32) -> i32;
        }
        let cx = GetSystemMetrics(0);
        let cy = GetSystemMetrics(1);
        [
            ((cx - 1020) / 2).max(0) as f32,
            ((cy - 660) / 2).max(0) as f32,
        ]
    };
    #[cfg(not(windows))]
    let pos = [0.0, 0.0];
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1020.0, 660.0])
        .with_min_inner_size([720.0, 480.0])
        .with_title("Ruler 文件管理器")
        .with_drag_and_drop(true)
        .with_decorations(true)
        .with_position(pos);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "Ruler",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
