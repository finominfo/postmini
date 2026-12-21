#![allow(deprecated)]
//! postmini GUI (egui). Immediate-mode, reactive: repaints only on input or background events,
//! so the idle CPU cost is ~0 and memory stays small.

mod dialogs;
mod files;
mod request;
mod response;
mod sidebar;
mod tabs;
mod widgets;

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Color32, RichText};
use serde::{Deserialize, Serialize};

use crate::http::CookieJar;
use crate::mock::MockServer;
use crate::model::{Collection, Environment, Item, Request};
use crate::runner::{ConsoleEntry, Execution};
use crate::settings::Settings;
use crate::storage::{HistoryEntry, Saved, Saver, State, Store};
use crate::vars::{Scope, VarContext};

pub use tabs::{CollTab, EnvTab, RunnerTab, WsTab};

// ------------------------------------------------------------------ tabs

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize, Default)]
pub enum ReqSection {
    #[default]
    Params,
    Auth,
    Headers,
    Body,
    PreRequest,
    Tests,
    Settings,
    Docs,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum RespSection {
    #[default]
    Body,
    Cookies,
    Headers,
    Tests,
    Timeline,
    Visualize,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum BodyView {
    #[default]
    Pretty,
    Raw,
    Preview,
}

pub struct SendResult {
    pub exec: Execution,
    pub vars_before: VarContext,
    pub vars_after: VarContext,
    pub coll_id: Option<String>,
    pub env_id: Option<String>,
    /// unique per response, so cached renderings of an older response are never shown for a newer one
    pub seq: u64,
}

/// Image bytes handed to egui for the Preview view. egui caches them (and the decoded texture)
/// by URI until told otherwise, so they are released when replaced or when the tab is closed.
pub struct PreviewImage {
    pub uri: String,
    pub ctx: egui::Context,
}

impl Drop for PreviewImage {
    fn drop(&mut self) {
        self.ctx.forget_image(&self.uri);
    }
}

/// Stops the background work of a request when it is cancelled or its tab is closed.
pub struct CancelOnDrop(std::sync::Arc<crate::http::Cancel>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct ReqTab {
    pub item: Item,
    pub origin: Option<(String, String)>,
    pub dirty: bool,
    pub section: ReqSection,
    pub resp_section: RespSection,
    pub bulk: bool,
    pub bulk_text: String,
    pub show_auto_headers: bool,
    pub inflight: Option<(Receiver<SendResult>, Instant)>,
    pub cancel: Option<CancelOnDrop>,
    pub result: Option<SendResult>,
    pub body_view: BodyView,
    pub resp_index: Option<widgets::TextIndex>,
    pub preview: Option<PreviewImage>,
    pub resp_filter: String,
    pub wrap: bool,
    pub oauth_busy: Option<Receiver<Result<crate::auth::TokenResult, String>>>,
    pub oauth_msg: String,
    pub split: f32,
}

impl ReqTab {
    /// The sections share the bulk edit state, so its text must not be carried over to another table.
    pub fn set_section(&mut self, s: ReqSection) {
        if self.section != s {
            self.section = s;
            self.bulk = false;
        }
    }
    pub fn new(item: Item, origin: Option<(String, String)>) -> Self {
        ReqTab {
            item,
            origin,
            dirty: false,
            section: ReqSection::Params,
            resp_section: RespSection::Body,
            bulk: false,
            bulk_text: String::new(),
            show_auto_headers: false,
            inflight: None,
            cancel: None,
            result: None,
            body_view: BodyView::Pretty,
            resp_index: None,
            preview: None,
            resp_filter: String::new(),
            wrap: false,
            oauth_busy: None,
            oauth_msg: String::new(),
            split: 0.5,
        }
    }
}

pub enum TabKind {
    Request(Box<ReqTab>),
    Env(EnvTab),
    Coll(Box<CollTab>),
    Ws(Box<WsTab>),
    Runner(Box<RunnerTab>),
}

pub struct Tab {
    pub id: u64,
    pub kind: TabKind,
}

#[derive(Serialize, Deserialize, Default)]
struct SavedTab {
    item: Item,
    origin: Option<(String, String)>,
    dirty: bool,
    #[serde(default)]
    ws: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct SavedTabs {
    tabs: Vec<SavedTab>,
    active: usize,
}

// ------------------------------------------------------------------ actions

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Collection(String),
    Item(String, String),
}

#[derive(Clone, Debug)]
pub enum DropPos {
    Into,
    Before,
}

pub enum Action {
    OpenItem(String, String),
    OpenCollSettings(String, Option<String>),
    NewRequest,
    NewWs,
    NewCollection,
    NewEnvironment,
    AddRequest(String, Option<String>),
    AddFolder(String, Option<String>),
    Rename(Target),
    Delete(Target),
    Duplicate(Target),
    Move(Target, i32),
    DragMove { from: Target, to: Target, pos: DropPos },
    Export(Target),
    Run(String, Option<String>),
    StartMock(String),
    StopMock(usize),
    OpenEnv(String),
    SetActiveEnv(Option<String>),
    DuplicateEnv(String),
    DeleteEnv(String),
    ExportEnv(String),
    OpenHistory(usize),
    DeleteHistory(usize),
    ClearHistory,
    SaveHistoryTo(usize),
    Send(u64),
    Cancel(u64),
    Save(u64),
    SaveAs(u64),
    CloseTab(u64),
    CloseTabs(Vec<u64>),
    SaveAndClose(u64, Vec<u64>),
    DiscardAndClose(u64, Vec<u64>),
    CloseOthers(u64),
    DuplicateTab(u64),
    SaveExample(u64),
    DeleteExample(u64, usize),
    Toast(String),
    Error(String),
    Dialog(dialogs::Dialog),
    Console(ConsoleEntry),
    CollChanged(String),
    EnvChanged(String),
    GlobalsChanged,
    ImportText(String),
    ImportFiles(Vec<String>),
    OpenCode(u64),
    FocusTab(u64),
    GetOAuthToken(u64, Option<String>),
    Toggle(String),
}

#[derive(PartialEq, Clone, Copy)]
pub enum SidebarMode {
    Collections,
    Environments,
    History,
    Mocks,
}

pub struct App {
    pub store: Store,
    pub saver: Saver,
    /// (collection, tab) saved by the user, until the file is written
    pub saving: Vec<(String, u64)>,
    /// held while the program runs
    pub lock: Option<std::fs::File>,
    pub collections: Vec<Collection>,
    pub envs: Vec<Environment>,
    pub globals: Environment,
    pub active_env: Option<String>,
    pub history: Vec<Arc<HistoryEntry>>,
    pub settings: Settings,
    pub jar: CookieJar,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub next_id: u64,
    pub sidebar: SidebarMode,
    pub show_sidebar: bool,
    pub filter: String,
    pub expanded: HashSet<String>,
    pub dialog: Option<dialogs::Dialog>,
    pub console: Vec<ConsoleEntry>,
    pub show_console: bool,
    pub console_filter: String,
    pub mocks: Vec<(String, String, MockServer)>,
    pub toasts: Vec<(String, Instant, bool)>,
    pub dirty_colls: HashSet<String>,
    pub dirty_envs: HashSet<String>,
    pub dirty_globals: bool,
    pub dirty_history: bool,
    pub last_save: Instant,
    pub last_history_save: Option<Instant>,
    pub last_state_save: Instant,
    pub state_changed: bool,
    pub quicklook: bool,
    pub applied_style: Option<(bool, f32, f32)>,
}

pub fn run() -> Result<(), String> {
    let dir = crate::storage::data_dir();
    let lock = crate::storage::lock(&dir).inspect_err(|e| files::message(e))?;
    let mut store = Store::new(dir);
    let settings = store.load_settings();
    store.set_protect(settings.protect_secrets);
    // warm up in the background what the first request would otherwise wait for:
    // the TLS trust store and the OS proxy lookup
    crate::http::prewarm();
    let warm = settings.clone();
    let _ = std::thread::Builder::new().name("prewarm".into()).spawn(move || {
        let _ = warm.effective_proxy();
    });
    let mut opts = eframe::NativeOptions::default();
    opts.viewport = egui::ViewportBuilder::default().with_title("postmini").with_inner_size([1280.0, 800.0]).with_min_inner_size([700.0, 450.0]).with_drag_and_drop(true).with_icon(icon());
    opts.persist_window = true;
    // Lower memory: no multisampling, no depth/stencil buffers
    opts.multisampling = 0;
    opts.depth_buffer = 0;
    opts.stencil_buffer = 0;
    opts.glow_options.vsync = true;
    eframe::run_native(
        "postmini",
        opts,
        Box::new(move |cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut fonts = egui::FontDefinitions::default();
            // Hack covers ● ↑ ↓ ← ⇅ etc. which Ubuntu-Light lacks
            if let Some(p) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                p.insert(1, "Hack".to_owned());
            }
            cc.egui_ctx.set_fonts(fonts);
            let mut app = App::new(store, settings, &cc.egui_ctx);
            app.lock = lock;
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

fn icon() -> egui::IconData {
    // simple generated 32x32 icon: orange circle with white "P"-ish bar
    let n = 32usize;
    let mut rgba = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let d = (dx * dx + dy * dy).sqrt();
            let i = (y * n + x) * 4;
            if d < 15.5 {
                let white = (x >= 10 && x <= 13 && y >= 7 && y <= 24) || ((y == 7 || y == 8 || y == 15 || y == 16) && x >= 10 && x <= 19) || (x >= 19 && x <= 21 && y >= 8 && y <= 16);
                let c = if white { [255, 255, 255] } else { [255, 108, 55] };
                rgba[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
    }
    egui::IconData { rgba, width: n as u32, height: n as u32 }
}

/// Longest text kept per console entry, and for all of them together
const CONSOLE_ENTRY: usize = 100_000;
const CONSOLE_BYTES: usize = 8_000_000;
const STATE_SAVE_INTERVAL: Duration = Duration::from_secs(60);
const HISTORY_NO_BODY: &str = "The body of this request was too large for the history and was not kept";
/// Every send changes the history, and the whole file is written
const HISTORY_SAVE_INTERVAL: Duration = Duration::from_secs(10);
/// Pause after a failed save before it is tried again
const SAVE_RETRY: Duration = Duration::from_secs(10);

impl App {
    fn new(store: Store, settings: Settings, ctx: &egui::Context) -> Self {
        let collections = store.load_collections();
        let envs = store.load_environments();
        let globals = store.load_globals();
        let history = store.load::<Vec<HistoryEntry>>("history.json").into_iter().map(Arc::new).collect();
        let state: State = store.load("state.json");
        let jar = store.jar();
        let mut app = App {
            collections,
            envs,
            globals,
            active_env: state.active_env.clone(),
            history,
            settings,
            jar,
            tabs: vec![],
            active: 0,
            next_id: 1,
            sidebar: SidebarMode::Collections,
            show_sidebar: true,
            filter: String::new(),
            expanded: state.expanded.into_iter().collect(),
            dialog: None,
            console: vec![],
            show_console: false,
            console_filter: String::new(),
            mocks: vec![],
            toasts: vec![],
            dirty_colls: HashSet::new(),
            dirty_envs: HashSet::new(),
            dirty_globals: false,
            dirty_history: false,
            last_save: Instant::now(),
            last_history_save: None,
            last_state_save: Instant::now(),
            state_changed: false,
            quicklook: false,
            applied_style: None,
            saver: {
                let ctx = ctx.clone();
                Saver::new(move || ctx.request_repaint())
            },
            saving: vec![],
            lock: None,
            store,
        };
        if app.active_env.as_ref().map(|id| !app.envs.iter().any(|e| &e.id == id)).unwrap_or(false) {
            app.active_env = None;
        }
        let saved: SavedTabs = app.store.load("tabs.json");
        for t in saved.tabs {
            if let Some(url) = t.ws {
                let mut w = WsTab::new();
                w.url = url;
                w.name = t.item.name.clone();
                app.push_tab(TabKind::Ws(Box::new(w)));
            } else {
                let mut rt = ReqTab::new(t.item, t.origin);
                rt.dirty = t.dirty;
                app.push_tab(TabKind::Request(Box::new(rt)));
            }
        }
        app.active = saved.active.min(app.tabs.len().saturating_sub(1));
        if app.tabs.is_empty() {
            app.new_request_tab(Item::new_request("Untitled Request", Request::default()), None);
        }
        let problems = app.store.take_problems();
        if !problems.is_empty() {
            problems.iter().for_each(|p| app.log(ConsoleEntry::new("error", p.clone())));
            app.dialog = Some(dialogs::Dialog::Text { title: "Some data could not be loaded".into(), text: problems.join("\n\n") });
        }
        app.apply_style(ctx);
        // first-run welcome collection
        if app.collections.is_empty() && !app.store.dir.join(".welcomed").exists() {
            let _ = std::fs::write(app.store.dir.join(".welcomed"), "1");
        }
        app
    }

    pub fn apply_style(&mut self, ctx: &egui::Context) {
        let key = (self.settings.dark, self.settings.zoom, self.settings.font_size);
        if self.applied_style == Some(key) {
            return;
        }
        self.applied_style = Some(key);
        ctx.set_theme(if self.settings.dark { egui::Theme::Dark } else { egui::Theme::Light });
        ctx.set_zoom_factor(self.settings.zoom.clamp(0.5, 3.0));
        let fs = self.settings.font_size.clamp(9.0, 24.0);
        ctx.all_styles_mut(|s| {
            use egui::{FontFamily, FontId, TextStyle};
            s.text_styles = [
                (TextStyle::Heading, FontId::new(fs + 5.0, FontFamily::Proportional)),
                (TextStyle::Body, FontId::new(fs, FontFamily::Proportional)),
                (TextStyle::Monospace, FontId::new(fs - 0.5, FontFamily::Monospace)),
                (TextStyle::Button, FontId::new(fs, FontFamily::Proportional)),
                (TextStyle::Small, FontId::new(fs - 2.5, FontFamily::Proportional)),
            ]
            .into();
            s.spacing.item_spacing = egui::vec2(6.0, 4.0);
            s.spacing.button_padding = egui::vec2(6.0, 3.0);
            s.visuals.selection.bg_fill = Color32::from_rgb(0xff, 0x6c, 0x37).gamma_multiply(0.6);
            s.visuals.hyperlink_color = Color32::from_rgb(0xff, 0x8a, 0x5c);
        });
    }

    pub fn push_tab(&mut self, kind: TabKind) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab { id, kind });
        self.active = self.tabs.len() - 1;
        id
    }

    pub fn new_request_tab(&mut self, item: Item, origin: Option<(String, String)>) -> u64 {
        self.push_tab(TabKind::Request(Box::new(ReqTab::new(item, origin))))
    }

    pub fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn coll(&self, id: &str) -> Option<&Collection> {
        self.collections.iter().find(|c| c.id() == id)
    }
    pub fn coll_mut(&mut self, id: &str) -> Option<&mut Collection> {
        self.collections.iter_mut().find(|c| c.id() == id)
    }
    pub fn active_env(&self) -> Option<&Environment> {
        self.active_env.as_ref().and_then(|id| self.envs.iter().find(|e| &e.id == id))
    }

    pub fn var_ctx(&self, coll_id: Option<&str>) -> VarContext {
        let mut v = VarContext { globals: Scope::from_env(&self.globals), ..Default::default() };
        if let Some(e) = self.active_env() {
            v.environment = Scope::from_env(e);
            v.env_name = e.name.clone();
        }
        if let Some(c) = coll_id.and_then(|id| self.coll(id)) {
            v.collection = Scope::from_vars(&c.variable);
        }
        v
    }

    pub fn toast(&mut self, s: impl Into<String>) {
        self.toasts.push((s.into(), Instant::now(), false));
    }
    pub fn error(&mut self, s: impl Into<String>) {
        let s = s.into();
        self.log(ConsoleEntry::new("error", s.clone()));
        self.toasts.push((s, Instant::now(), true));
    }

    pub fn log(&mut self, mut e: ConsoleEntry) {
        // console.log of a whole response is common: keep the entries, but not megabytes of each
        if e.text.len() > CONSOLE_ENTRY {
            e.text = crate::runner::truncate(&e.text, CONSOLE_ENTRY);
        }
        self.console.push(e);
        let bytes: usize = self.console.iter().map(|c| c.text.len()).sum();
        if self.console.len() > 3000 || bytes > CONSOLE_BYTES {
            let n = (self.console.len() / 6).max(1);
            self.console.drain(0..n);
        }
    }

    // ------------------------------------------------------------ persistence
    /// Hands everything that has changed to the background thread.
    fn save_all(&mut self, force: bool) {
        if !force && self.last_save.elapsed() < Duration::from_millis(800) {
            return;
        }
        self.last_save = Instant::now();
        for id in std::mem::take(&mut self.dirty_colls) {
            if let Some(c) = self.coll(&id).cloned() {
                self.saver.add(&self.store, Saved::Collection(id), move |s| s.save_collection(&c));
            }
        }
        for id in std::mem::take(&mut self.dirty_envs) {
            if let Some(e) = self.envs.iter().find(|e| e.id == id).cloned() {
                self.saver.add(&self.store, Saved::Environment(id), move |s| s.save_environment(&e));
            }
        }
        if std::mem::take(&mut self.dirty_globals) {
            let g = self.globals.clone();
            self.saver.add(&self.store, Saved::Globals, move |s| s.save_globals(&g));
        }
        if self.dirty_history && (force || self.last_history_save.is_none_or(|t| t.elapsed() >= HISTORY_SAVE_INTERVAL)) {
            self.dirty_history = false;
            self.last_history_save = Some(Instant::now());
            // shares the entries, so this costs no copy of the requests
            let h = self.history.clone();
            self.saver.add(&self.store, Saved::History, move |s| s.save("history.json", &h.iter().map(|e| &**e).collect::<Vec<_>>()));
        }
    }

    fn save_state(&mut self) {
        self.last_state_save = Instant::now();
        self.state_changed = false;
        self.save_all(true);
        self.save_active_state();
        let mut saved = SavedTabs { tabs: vec![], active: 0 };
        for (i, t) in self.tabs.iter().enumerate() {
            match &t.kind {
                TabKind::Request(r) => {
                    if i == self.active {
                        saved.active = saved.tabs.len();
                    }
                    saved.tabs.push(SavedTab { item: r.item.clone(), origin: r.origin.clone(), dirty: r.dirty, ws: None })
                }
                TabKind::Ws(w) => saved.tabs.push(SavedTab { item: Item { name: w.name.clone(), ..Default::default() }, origin: None, dirty: false, ws: Some(w.url.clone()) }),
                _ => {}
            }
        }
        self.saver.add(&self.store, Saved::Tabs, move |s| s.save("tabs.json", &saved));
        self.save_cookies();
        self.save_settings();
    }

    pub fn save_cookies(&self) {
        let jar = self.jar.clone();
        self.saver.add(&self.store, Saved::Cookies, move |s| s.save_jar(&jar));
    }
    pub fn save_settings(&self) {
        let settings = self.settings.clone();
        self.saver.add(&self.store, Saved::Settings, move |s| s.save_settings(&settings));
    }
    fn save_active_state(&self) {
        let st = State { active_env: self.active_env.clone(), open_tabs: vec![], expanded: self.expanded.iter().cloned().collect() };
        self.saver.add(&self.store, Saved::State, move |s| s.save("state.json", &st));
    }

    /// Process what the background thread has written.
    fn poll_saver(&mut self) {
        for (what, r) in self.saver.finished() {
            let tabs: Vec<u64> = match &what {
                Saved::Collection(id) => self.saving.extract_if(.., |s| s.0 == *id).map(|s| s.1).collect(),
                _ => vec![],
            };
            let Err(e) = r else {
                if !tabs.is_empty() {
                    self.toast("Saved");
                }
                continue;
            };
            // what could not be written is marked as changed again and tried again later
            let name = match what {
                Saved::Collection(id) => {
                    if self.coll(&id).is_some() {
                        self.dirty_colls.insert(id);
                    }
                    for t in &mut self.tabs {
                        if let TabKind::Request(r) = &mut t.kind {
                            r.dirty |= tabs.contains(&t.id);
                        }
                    }
                    "collection"
                }
                Saved::Environment(id) => {
                    if self.envs.iter().any(|e| e.id == id) {
                        self.dirty_envs.insert(id);
                    }
                    "environment"
                }
                Saved::Globals => {
                    self.dirty_globals = true;
                    "globals"
                }
                Saved::History => {
                    self.dirty_history = true;
                    "history"
                }
                Saved::Tabs => "open tabs",
                Saved::Settings => "settings",
                // written together with the tabs: one message is enough
                Saved::State | Saved::Cookies => continue,
            };
            self.last_save = Instant::now() + SAVE_RETRY;
            self.error(format!("Saving {name} failed: {e}"));
        }
    }

    /// Requests may read this file from now on.
    pub fn allow_file(&mut self, path: String) {
        if !self.settings.allowed_files.contains(&path) {
            self.settings.allowed_files.push(path);
            self.state_changed = true;
        }
    }

    // ------------------------------------------------------------ send
    pub fn send(&mut self, tab_id: u64, ctx: &egui::Context) {
        let Some(i) = self.tab_index(tab_id) else { return };
        let (item, origin) = match &self.tabs[i].kind {
            TabKind::Request(r) => {
                if r.inflight.is_some() {
                    return;
                }
                (r.item.clone(), r.origin.clone())
            }
            _ => return,
        };
        let coll_id = origin.as_ref().map(|o| o.0.clone());
        let coll: Option<Collection> = coll_id.as_ref().and_then(|id| self.coll(id).cloned());
        let path = match (&coll, &origin) {
            (Some(c), Some((_, iid))) => c.find_path_by_id(iid).unwrap_or_default(),
            _ => vec![],
        };
        let mut item = item;
        if let Some(r) = item.request.as_mut() {
            widgets::clean_rows(&mut r.header);
            widgets::clean_rows(&mut r.url.query);
            if let Some(b) = r.body.as_mut() {
                widgets::clean_rows(&mut b.urlencoded);
                widgets::clean_rows(&mut b.formdata);
            }
        }
        let vars = self.var_ctx(coll_id.as_deref());
        let settings = self.settings.clone();
        let jar = self.jar.clone();
        let env_id = self.active_env.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx2 = ctx.clone();
        let cancel = std::sync::Arc::new(crate::http::Cancel::default());
        let flag = cancel.clone();
        std::thread::Builder::new()
            .name("send".into())
            .spawn(move || {
                crate::http::set_cancel(Some(flag));
                let mut v = vars.clone();
                let loc = crate::runner::Location { collection: coll.as_ref(), path };
                let exec = crate::runner::execute_item(&item, &loc, &mut v, &settings, Some(jar), &crate::runner::IterInfo { iteration: 0, count: 1 });
                static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = tx.send(SendResult { exec, vars_before: vars, vars_after: v, coll_id, env_id, seq });
                ctx2.request_repaint();
            })
            .ok();
        if let TabKind::Request(r) = &mut self.tabs[i].kind {
            r.inflight = Some((rx, Instant::now()));
            r.cancel = Some(CancelOnDrop(cancel));
        }
    }

    fn poll(&mut self) {
        let mut finished: Vec<(usize, SendResult)> = vec![];
        let mut died = false;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if let TabKind::Ws(w) = &mut t.kind {
                w.poll();
            }
            if let TabKind::Request(r) = &mut t.kind {
                if let Some((rx, _)) = &r.inflight {
                    match rx.try_recv() {
                        Ok(res) => {
                            r.inflight = None;
                            finished.push((i, res));
                        }
                        // the thread ended without a result
                        Err(TryRecvError::Disconnected) => {
                            r.inflight = None;
                            died = true;
                        }
                        Err(TryRecvError::Empty) => {}
                    }
                }
                if let Some(rx) = &r.oauth_busy {
                    let res = match rx.try_recv() {
                        Err(TryRecvError::Disconnected) => Some(Err("internal error, please report it".into())),
                        r => r.ok(),
                    };
                    if let Some(res) = res {
                        r.oauth_busy = None;
                        match res {
                            Ok(tok) => {
                                let req = r.item.request.get_or_insert_with(Request::default);
                                let a = req.auth.get_or_insert_with(|| crate::model::Auth::new("oauth2"));
                                a.set_str("accessToken", &tok.access_token);
                                if !tok.refresh_token.is_empty() {
                                    a.set_str("refreshToken", &tok.refresh_token);
                                }
                                if !tok.token_type.is_empty() && !tok.token_type.eq_ignore_ascii_case("bearer") {
                                    a.set_str("tokenType", &tok.token_type);
                                }
                                r.oauth_msg = format!("Token received{}", tok.expires_in.map(|e| format!(", expires in {e}s")).unwrap_or_default());
                                r.dirty = true;
                            }
                            Err(e) => r.oauth_msg = format!("Error: {e}"),
                        }
                    }
                }
            }
        }
        if died {
            self.error("Internal error while sending the request");
        }
        for (i, res) in finished {
            self.finish_send(i, res);
        }
    }

    /// Save the variable changes made by scripts.
    pub fn store_variables(&mut self, before: &VarContext, after: &VarContext, env_id: Option<&str>, coll_id: Option<&str>) {
        if after.environment.to_json() != before.environment.to_json() {
            if let Some(e) = self.envs.iter_mut().find(|e| Some(e.id.as_str()) == env_id) {
                let mut cur = Scope::from_env(e);
                after.environment.merge_changes(&before.environment, &mut cur);
                cur.write_env(e);
                self.dirty_envs.insert(e.id.clone());
            }
        }
        if after.globals.to_json() != before.globals.to_json() {
            let mut cur = Scope::from_env(&self.globals);
            after.globals.merge_changes(&before.globals, &mut cur);
            cur.write_env(&mut self.globals);
            self.dirty_globals = true;
        }
        if after.collection.to_json() != before.collection.to_json() {
            if let Some(c) = self.collections.iter_mut().find(|c| Some(c.id()) == coll_id) {
                let mut cur = Scope::from_vars(&c.variable);
                after.collection.merge_changes(&before.collection, &mut cur);
                cur.write_vars(&mut c.variable);
                self.dirty_colls.insert(c.id().to_string());
            }
        }
    }

    fn finish_send(&mut self, i: usize, res: SendResult) {
        for c in &res.exec.console {
            self.log(c.clone());
        }
        if let (Some(path), TabKind::Request(_), None) = (&res.exec.denied_file, &self.tabs[i].kind, &self.dialog) {
            self.dialog = Some(dialogs::Dialog::AllowFile { tab: self.tabs[i].id, path: path.clone() });
        } else if let Some(e) = &res.exec.error {
            self.toasts.push((crate::runner::truncate(e, 200), Instant::now(), true));
        }
        // write variable changes back
        if self.settings.auto_persist_vars {
            self.store_variables(&res.vars_before, &res.vars_after, res.env_id.as_deref(), res.coll_id.as_deref());
        }
        // history
        if let TabKind::Request(r) = &self.tabs[i].kind {
            if !res.exec.skipped {
                let mut entry = HistoryEntry {
                    id: crate::model::new_id(),
                    time: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                    name: r.item.name.clone(),
                    method: r.item.request.as_ref().map(|q| q.method.clone()).unwrap_or_default(),
                    url: r.item.request.as_ref().map(|q| q.url.raw.clone()).unwrap_or_default(),
                    status: res.exec.response.as_ref().map(|r| r.status).unwrap_or(0),
                    time_ms: res.exec.response.as_ref().map(|r| r.timings.total_ms).unwrap_or(0.0),
                    request: r.item.request.clone().unwrap_or_default(),
                    body_omitted: false,
                };
                entry.drop_large_body();
                self.history.insert(0, Arc::new(entry));
                let lim = self.settings.history_limit.max(10);
                self.history.truncate(lim);
                self.dirty_history = true;
            }
        }
        if let TabKind::Request(r) = &mut self.tabs[i].kind {
            r.resp_index = None;
            r.preview = None;
            if res.exec.response.is_none() && !res.exec.tests.is_empty() {
                r.resp_section = RespSection::Tests;
            }
            r.result = Some(res);
        }
    }

    // ------------------------------------------------------------ save
    pub fn save_tab(&mut self, tab_id: u64) {
        let Some(i) = self.tab_index(tab_id) else { return };
        let (item, origin) = match &mut self.tabs[i].kind {
            TabKind::Request(r) => {
                if let Some(req) = r.item.request.as_mut() {
                    widgets::clean_rows(&mut req.header);
                    widgets::clean_rows(&mut req.url.query);
                    widgets::clean_rows(&mut req.url.variable);
                    if let Some(b) = req.body.as_mut() {
                        widgets::clean_rows(&mut b.urlencoded);
                        widgets::clean_rows(&mut b.formdata);
                    }
                }
                (r.item.clone(), r.origin.clone())
            }
            _ => return,
        };
        match origin {
            Some((cid, iid)) => {
                let mut ok = false;
                if let Some(c) = self.coll_mut(&cid) {
                    if let Some(p) = c.find_path_by_id(&iid) {
                        if let Some(it) = c.get_mut(&p) {
                            let responses = std::mem::take(&mut it.response);
                            *it = item;
                            it.response = responses;
                            ok = true;
                        }
                    }
                }
                if ok {
                    self.dirty_colls.insert(cid.clone());
                    self.save_all(true);
                    // "Saved" is shown when the file is written; an error marks the tab as changed again
                    self.saving.push((cid, tab_id));
                    if let TabKind::Request(r) = &mut self.tabs[i].kind {
                        r.dirty = false;
                    }
                } else {
                    self.dialog = Some(dialogs::Dialog::save_as(tab_id, &self.tabs[i]));
                }
            }
            None => self.dialog = Some(dialogs::Dialog::save_as(tab_id, &self.tabs[i])),
        }
    }

    pub fn open_item(&mut self, cid: &str, iid: &str) {
        // existing tab?
        for (i, t) in self.tabs.iter().enumerate() {
            if let TabKind::Request(r) = &t.kind {
                if r.origin.as_ref().map(|o| o.0 == cid && o.1 == iid).unwrap_or(false) {
                    self.active = i;
                    return;
                }
            }
        }
        let item = self.coll(cid).and_then(|c| c.find_path_by_id(iid).and_then(|p| c.get(&p).cloned()));
        if let Some(item) = item {
            if item.is_folder() {
                self.open_coll_settings(cid, Some(iid.to_string()));
                return;
            }
            // replace the current tab if it is an untouched empty request (Postman "preview" behaviour)
            if let Some(TabKind::Request(r)) = self.tabs.get(self.active).map(|t| &t.kind) {
                if r.origin.is_none() && !r.dirty && r.result.is_none() && r.item.request.as_ref().map(|q| q.url.raw.is_empty()).unwrap_or(true) {
                    let id = self.tabs[self.active].id;
                    self.tabs[self.active] = Tab { id, kind: TabKind::Request(Box::new(ReqTab::new(item, Some((cid.into(), iid.into()))))) };
                    return;
                }
            }
            self.new_request_tab(item, Some((cid.into(), iid.into())));
        }
    }

    pub fn open_coll_settings(&mut self, cid: &str, folder: Option<String>) {
        for (i, t) in self.tabs.iter().enumerate() {
            if let TabKind::Coll(c) = &t.kind {
                if c.coll_id == cid && c.item_id == folder {
                    self.active = i;
                    return;
                }
            }
        }
        self.push_tab(TabKind::Coll(Box::new(CollTab::new(cid, folder))));
    }

    // ------------------------------------------------------------ action dispatch
    fn handle(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::OpenItem(c, i) => self.open_item(&c, &i),
            Action::Toggle(id) => {
                if !self.expanded.remove(&id) {
                    self.expanded.insert(id);
                }
            }
            Action::OpenCollSettings(c, f) => self.open_coll_settings(&c, f),
            Action::NewRequest => {
                self.new_request_tab(Item::new_request("Untitled Request", Request::default()), None);
            }
            Action::NewWs => {
                self.push_tab(TabKind::Ws(Box::new(WsTab::new())));
            }
            Action::NewCollection => {
                let c = Collection::new("New Collection");
                let id = c.id().to_string();
                self.collections.push(c);
                self.expanded.insert(id.clone());
                self.dirty_colls.insert(id.clone());
                self.sidebar = SidebarMode::Collections;
                self.dialog = Some(dialogs::Dialog::rename(Target::Collection(id), "New Collection"));
            }
            Action::NewEnvironment => {
                let e = Environment::new("New Environment");
                let id = e.id.clone();
                self.envs.push(e);
                self.dirty_envs.insert(id.clone());
                self.sidebar = SidebarMode::Environments;
                self.push_tab(TabKind::Env(EnvTab::new(&id)));
            }
            Action::AddRequest(cid, folder) => {
                let it = Item::new_request("New Request", Request::default());
                let iid = it.id().to_string();
                if let Some(c) = self.coll_mut(&cid) {
                    let path = folder.as_ref().and_then(|f| c.find_path_by_id(f)).unwrap_or_default();
                    if let Some(list) = c.children_mut(&path) {
                        list.push(it);
                    }
                }
                self.expanded.insert(cid.clone());
                if let Some(f) = folder {
                    self.expanded.insert(f);
                }
                self.dirty_colls.insert(cid.clone());
                self.open_item(&cid, &iid);
            }
            Action::AddFolder(cid, folder) => {
                let it = Item::new_folder("New Folder");
                let iid = it.id().to_string();
                if let Some(c) = self.coll_mut(&cid) {
                    let path = folder.as_ref().and_then(|f| c.find_path_by_id(f)).unwrap_or_default();
                    if let Some(list) = c.children_mut(&path) {
                        list.push(it);
                    }
                }
                self.expanded.insert(cid.clone());
                self.dirty_colls.insert(cid.clone());
                self.dialog = Some(dialogs::Dialog::rename(Target::Item(cid, iid), "New Folder"));
            }
            Action::Rename(t) => {
                let name = match &t {
                    Target::Collection(c) => self.coll(c).map(|c| c.info.name.clone()),
                    Target::Item(c, i) => self.coll(c).and_then(|c| c.find_path_by_id(i).and_then(|p| c.get(&p).map(|x| x.name.clone()))),
                }
                .unwrap_or_default();
                self.dialog = Some(dialogs::Dialog::rename(t, &name));
            }
            Action::Delete(t) => {
                let label = match &t {
                    Target::Collection(c) => format!("collection \"{}\"", self.coll(c).map(|c| c.info.name.clone()).unwrap_or_default()),
                    Target::Item(c, i) => format!("\"{}\"", self.coll(c).and_then(|c| c.find_path_by_id(i).and_then(|p| c.get(&p).map(|x| x.name.clone()))).unwrap_or_default()),
                };
                self.dialog = Some(dialogs::Dialog::ConfirmDelete { target: t, label });
            }
            Action::Duplicate(t) => self.duplicate(t),
            Action::Move(t, d) => {
                if let Target::Item(cid, iid) = t {
                    if let Some(c) = self.coll_mut(&cid) {
                        if let Some(p) = c.find_path_by_id(&iid) {
                            let (last, parent) = p.split_last().unwrap();
                            if let Some(list) = c.children_mut(parent) {
                                let ni = *last as i32 + d;
                                if ni >= 0 && (ni as usize) < list.len() {
                                    list.swap(*last, ni as usize);
                                }
                            }
                        }
                    }
                    self.dirty_colls.insert(cid);
                }
            }
            Action::DragMove { from, to, pos } => self.drag_move(from, to, pos),
            Action::Export(Target::Collection(cid)) => {
                if let Some(c) = self.coll(&cid) {
                    let json = serde_json::to_string_pretty(c).unwrap_or_default();
                    let name = format!("{}.postman_collection.json", crate::storage::safe_name(&c.info.name));
                    self.dialog = Some(dialogs::Dialog::export(name, json));
                }
            }
            Action::Export(_) => {}
            Action::Run(cid, folder) => {
                let mut rt = RunnerTab::new(&cid, folder.clone());
                if let Some(c) = self.coll(&cid) {
                    rt.init_selection(c);
                }
                self.push_tab(TabKind::Runner(Box::new(rt)));
            }
            Action::StartMock(cid) => self.dialog = Some(dialogs::Dialog::Mock { coll_id: cid, port: "3000".into(), delay: "0".into() }),
            Action::StopMock(i) => {
                if i < self.mocks.len() {
                    let m = self.mocks.remove(i);
                    m.2.stop();
                    self.toast(format!("Mock server for \"{}\" stopped", m.1));
                }
            }
            Action::OpenEnv(id) => {
                for (i, t) in self.tabs.iter().enumerate() {
                    if let TabKind::Env(e) = &t.kind {
                        if e.env_id == id {
                            self.active = i;
                            return;
                        }
                    }
                }
                self.push_tab(TabKind::Env(EnvTab::new(&id)));
            }
            Action::SetActiveEnv(id) => {
                self.active_env = id;
                self.save_active_state();
            }
            Action::DuplicateEnv(id) => {
                if let Some(e) = self.envs.iter().find(|e| e.id == id).cloned() {
                    let mut n = e;
                    n.id = crate::model::new_id();
                    n.name = format!("{} Copy", n.name);
                    self.dirty_envs.insert(n.id.clone());
                    self.envs.push(n);
                }
            }
            Action::DeleteEnv(id) => {
                self.envs.retain(|e| e.id != id);
                self.dirty_envs.remove(&id);
                // after a write that is still waiting, which would bring the file back
                let i2 = id.clone();
                self.saver.add(&self.store, Saved::Environment(id.clone()), move |s| {
                    s.delete_environment(&i2);
                    Ok(())
                });
                if self.active_env.as_deref() == Some(&id) {
                    self.active_env = None;
                }
                self.tabs.retain(|t| !matches!(&t.kind, TabKind::Env(e) if e.env_id == id));
                self.active = self.active.min(self.tabs.len().saturating_sub(1));
            }
            Action::ExportEnv(id) => {
                let e = if id == tabs::GLOBALS_ID { Some(self.globals.clone()) } else { self.envs.iter().find(|e| e.id == id).cloned() };
                if let Some(mut e) = e {
                    e.values.retain(|v| !v.key.is_empty());
                    let name = format!("{}.postman_{}.json", crate::storage::safe_name(&e.name), if id == tabs::GLOBALS_ID { "globals" } else { "environment" });
                    self.dialog = Some(dialogs::Dialog::export(name, serde_json::to_string_pretty(&e).unwrap_or_default()));
                }
            }
            Action::OpenHistory(i) => {
                if let Some(h) = self.history.get(i) {
                    let name = if h.name.is_empty() || h.name == "Untitled Request" { h.url.clone() } else { h.name.clone() };
                    let item = Item::new_request(&name, h.request.clone());
                    let body_omitted = h.body_omitted;
                    self.new_request_tab(item, None);
                    if body_omitted {
                        self.toast(HISTORY_NO_BODY);
                    }
                }
            }
            Action::DeleteHistory(i) => {
                if i < self.history.len() {
                    self.history.remove(i);
                    self.dirty_history = true;
                }
            }
            Action::ClearHistory => {
                self.history.clear();
                self.dirty_history = true;
            }
            Action::SaveHistoryTo(i) => {
                if let Some(h) = self.history.get(i) {
                    let name = if h.name.is_empty() || h.name == "Untitled Request" { h.url.clone() } else { h.name.clone() };
                    let body_omitted = h.body_omitted;
                    let id = self.new_request_tab(Item::new_request(&name, h.request.clone()), None);
                    if body_omitted {
                        self.toast(HISTORY_NO_BODY);
                    }
                    let ti = self.tab_index(id).unwrap();
                    self.dialog = Some(dialogs::Dialog::save_as(id, &self.tabs[ti]));
                }
            }
            Action::Send(id) => self.send(id, ctx),
            Action::Cancel(id) => {
                if let Some(i) = self.tab_index(id) {
                    if let TabKind::Request(r) = &mut self.tabs[i].kind {
                        r.inflight = None;
                        r.cancel = None;
                    }
                }
            }
            Action::Save(id) => self.save_tab(id),
            Action::SaveAs(id) => {
                if let Some(i) = self.tab_index(id) {
                    self.dialog = Some(dialogs::Dialog::save_as(id, &self.tabs[i]));
                }
            }
            Action::CloseTab(id) => self.close_tabs(vec![id]),
            Action::CloseTabs(ids) => self.close_tabs(ids),
            Action::SaveAndClose(id, rest) => self.save_and_close(id, rest),
            Action::DiscardAndClose(id, rest) => {
                // at once: a Cancel at the next question must not leave it open without its unsaved mark
                self.close_tab(id);
                self.close_tabs(rest);
            }
            Action::CloseOthers(id) => {
                self.close_tabs(self.tabs.iter().map(|t| t.id).filter(|t| *t != id).collect());
            }
            Action::DuplicateTab(id) => {
                if let Some(i) = self.tab_index(id) {
                    if let TabKind::Request(r) = &self.tabs[i].kind {
                        let mut it = r.item.clone();
                        it.id = Some(crate::model::new_id());
                        it.name = format!("{} Copy", it.name);
                        self.new_request_tab(it, None);
                    }
                }
            }
            Action::SaveExample(id) => self.save_example(id),
            Action::DeleteExample(id, i) => {
                let Some(t) = self.tab_index(id) else { return };
                let TabKind::Request(r) = &mut self.tabs[t].kind else { return };
                if i >= r.item.response.len() {
                    return;
                }
                let ex = r.item.response.remove(i);
                // like saving an example, this applies to the collection at once
                if let Some((cid, iid)) = r.origin.clone() {
                    if let Some(it) = self.coll_mut(&cid).and_then(|c| c.find_path_by_id(&iid).and_then(|p| c.get_mut(&p))) {
                        if let Some(p) = it.response.iter().position(|e| *e == ex) {
                            it.response.remove(p);
                        }
                        self.dirty_colls.insert(cid);
                    }
                }
            }
            Action::Toast(s) => self.toast(s),
            Action::Error(s) => self.error(s),
            Action::Dialog(d) => self.dialog = Some(d),
            Action::Console(e) => self.log(e),
            Action::CollChanged(id) => {
                self.dirty_colls.insert(id);
            }
            Action::EnvChanged(id) => {
                if id == tabs::GLOBALS_ID {
                    self.dirty_globals = true;
                } else {
                    self.dirty_envs.insert(id);
                }
            }
            Action::GlobalsChanged => self.dirty_globals = true,
            Action::ImportText(t) => self.import_text(&t),
            Action::ImportFiles(fs) => {
                for f in fs {
                    match std::fs::read_to_string(&f) {
                        Ok(t) => self.import_text(&t),
                        Err(e) => self.error(format!("Cannot read {f}: {e}")),
                    }
                }
            }
            Action::OpenCode(id) => self.dialog = Some(dialogs::Dialog::Code { tab: id, lang: 0 }),
            Action::FocusTab(id) => {
                if let Some(i) = self.tab_index(id) {
                    self.active = i;
                }
            }
            Action::GetOAuthToken(id, refresh) => {
                let Some(i) = self.tab_index(id) else { return };
                let coll_id = match &self.tabs[i].kind {
                    TabKind::Request(r) => r.origin.as_ref().map(|o| o.0.clone()),
                    _ => None,
                };
                let vars = self.var_ctx(coll_id.as_deref());
                let settings = self.settings.clone();
                let jar = self.jar.clone();
                if let TabKind::Request(r) = &mut self.tabs[i].kind {
                    let Some(a) = r.item.request.as_ref().and_then(|q| q.auth.clone()) else { return };
                    let mut a = crate::prepare::resolve_auth(&a, &vars);
                    if let Some(rt) = refresh {
                        a.set_str("grant_type", "refresh_token");
                        a.set_str("refreshToken", &rt);
                    }
                    let (tx, rx) = std::sync::mpsc::channel();
                    let c2 = ctx.clone();
                    std::thread::spawn(move || {
                        let opts = crate::prepare::http_options(&settings, &serde_json::Map::new(), Some(jar));
                        let _ = tx.send(crate::auth::oauth2_get_token(&a, &opts));
                        c2.request_repaint();
                    });
                    r.oauth_busy = Some(rx);
                    r.oauth_msg = "Waiting for token…".into();
                }
            }
        }
    }

    fn is_dirty(&self, id: u64) -> bool {
        self.tabs.iter().any(|t| t.id == id && matches!(&t.kind, TabKind::Request(r) if r.dirty))
    }

    /// Asks about the tabs with unsaved work one by one, before closing any other: Cancel keeps all that is left.
    fn close_tabs(&mut self, mut ids: Vec<u64>) {
        if let Some(p) = ids.iter().position(|id| self.is_dirty(*id)) {
            let tab = ids.remove(p);
            if let Some(i) = self.tab_index(tab) {
                self.active = i;
                if let TabKind::Request(r) = &self.tabs[i].kind {
                    self.dialog = Some(dialogs::Dialog::ConfirmClose { tab, name: r.item.name.clone(), rest: ids });
                }
            }
            return;
        }
        for id in ids {
            self.close_tab(id);
        }
    }

    fn save_and_close(&mut self, id: u64, mut rest: Vec<u64>) {
        self.save_tab(id);
        if !self.is_dirty(id) {
            rest.insert(0, id);
            self.close_tabs(rest);
        } else if let Some(dialogs::Dialog::SaveAs { then_close, .. }) = &mut self.dialog {
            // not in a collection yet: the user chooses the place first
            *then_close = Some(rest);
        }
    }

    fn close_tab(&mut self, id: u64) {
        let Some(i) = self.tab_index(id) else { return };
        if let TabKind::Ws(w) = &self.tabs[i].kind {
            if let Some(c) = &w.conn {
                let _ = c.tx.send(crate::ws::WsCmd::Close);
            }
        }
        if let TabKind::Runner(r) = &self.tabs[i].kind {
            r.cancel.cancel();
        }
        self.tabs.remove(i);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        } else if i < self.active {
            self.active -= 1;
        }
    }

    fn duplicate(&mut self, t: Target) {
        match t {
            Target::Collection(cid) => {
                if let Some(c) = self.coll(&cid).cloned() {
                    let mut n = c;
                    n.info.postman_id = crate::model::new_id();
                    n.info.name = format!("{} Copy", n.info.name);
                    fn reid(items: &mut [Item]) {
                        for i in items {
                            i.id = Some(crate::model::new_id());
                            if let Some(ch) = &mut i.item {
                                reid(ch);
                            }
                        }
                    }
                    reid(&mut n.item);
                    self.dirty_colls.insert(n.id().to_string());
                    self.collections.push(n);
                }
            }
            Target::Item(cid, iid) => {
                if let Some(c) = self.coll_mut(&cid) {
                    if let Some(p) = c.find_path_by_id(&iid) {
                        if let Some(it) = c.get(&p).cloned() {
                            let mut n = it;
                            n.name = format!("{} Copy", n.name);
                            n.id = None;
                            n.ensure_ids();
                            fn reid(i: &mut Item) {
                                i.id = Some(crate::model::new_id());
                                if let Some(ch) = &mut i.item {
                                    for c in ch {
                                        reid(c);
                                    }
                                }
                            }
                            reid(&mut n);
                            let (last, parent) = p.split_last().unwrap();
                            if let Some(list) = c.children_mut(parent) {
                                list.insert(last + 1, n);
                            }
                        }
                    }
                }
                self.dirty_colls.insert(cid);
            }
        }
    }

    fn drag_move(&mut self, from: Target, to: Target, pos: DropPos) {
        let Target::Item(fc, fi) = from else { return };
        if from_is_ancestor(self, &fc, &fi, &to) {
            return;
        }
        let item = match self.coll_mut(&fc).and_then(|c| c.find_path_by_id(&fi).and_then(|p| c.remove(&p))) {
            Some(i) => i,
            None => return,
        };
        // the item and everything in it
        let mut moved = HashSet::new();
        fn ids(i: &Item, out: &mut HashSet<String>) {
            out.insert(i.id().to_string());
            i.item.iter().flatten().for_each(|c| ids(c, out));
        }
        ids(&item, &mut moved);
        let (tc, inserted) = match &to {
            Target::Collection(tc) => {
                let ok = self.coll_mut(tc).map(|c| c.item.push(item.clone())).is_some();
                (tc.clone(), ok)
            }
            Target::Item(tc, ti) => {
                let mut ok = false;
                if let Some(c) = self.coll_mut(tc) {
                    if let Some(p) = c.find_path_by_id(ti) {
                        let target_is_folder = c.get(&p).map(|x| x.is_folder()).unwrap_or(false);
                        match pos {
                            DropPos::Into if target_is_folder => {
                                if let Some(l) = c.children_mut(&p) {
                                    l.push(item.clone());
                                    ok = true;
                                }
                            }
                            _ => {
                                let (last, parent) = p.split_last().unwrap();
                                if let Some(l) = c.children_mut(parent) {
                                    l.insert(*last, item.clone());
                                    ok = true;
                                }
                            }
                        }
                    }
                }
                (tc.clone(), ok)
            }
        };
        if !inserted {
            // put it back at the end of source collection
            if let Some(c) = self.coll_mut(&fc) {
                c.item.push(item);
            }
        }
        // update origin of open tabs if moved across collections
        if tc != fc && inserted {
            for t in &mut self.tabs {
                match &mut t.kind {
                    TabKind::Request(r) => {
                        if let Some(o) = r.origin.as_mut().filter(|o| o.0 == fc && moved.contains(&o.1)) {
                            o.0 = tc.clone();
                        }
                    }
                    TabKind::Coll(c) if c.coll_id == fc && c.item_id.as_ref().is_some_and(|i| moved.contains(i)) => c.coll_id = tc.clone(),
                    _ => {}
                }
            }
        }
        self.dirty_colls.insert(fc);
        self.dirty_colls.insert(tc);
    }

    fn save_example(&mut self, id: u64) {
        let Some(i) = self.tab_index(id) else { return };
        let (origin, ex) = match &self.tabs[i].kind {
            TabKind::Request(r) => {
                let Some(res) = r.result.as_ref().and_then(|x| x.exec.response.as_ref()) else { return };
                let lang = {
                    let ct = res.content_type();
                    if ct.contains("json") {
                        "json"
                    } else if ct.contains("xml") {
                        "xml"
                    } else if ct.contains("html") {
                        "html"
                    } else {
                        "text"
                    }
                };
                let ex = serde_json::json!({
                    "name": format!("{} {}", res.status, res.reason),
                    "originalRequest": r.item.request,
                    "status": res.reason,
                    "code": res.status,
                    "_postman_previewlanguage": lang,
                    "header": res.headers.iter().map(|(k, v)| serde_json::json!({"key": k, "value": v})).collect::<Vec<_>>(),
                    "cookie": [],
                    "body": res.text()
                });
                (r.origin.clone(), ex)
            }
            _ => return,
        };
        match origin {
            Some((cid, iid)) => {
                if let Some(c) = self.coll_mut(&cid) {
                    if let Some(p) = c.find_path_by_id(&iid) {
                        if let Some(it) = c.get_mut(&p) {
                            it.response.push(ex.clone());
                        }
                    }
                }
                if let TabKind::Request(r) = &mut self.tabs[i].kind {
                    r.item.response.push(ex);
                }
                self.dirty_colls.insert(cid);
                self.toast("Response saved as example");
            }
            None => self.error("Save the request to a collection first"),
        }
    }

    fn import_text(&mut self, t: &str) {
        match crate::importer::import_text(t) {
            Ok(crate::importer::Imported::Collection(mut c)) => {
                if self.collections.iter().any(|x| x.id() == c.id()) {
                    // same id already exists: import as copy
                    c.info.postman_id = crate::model::new_id();
                }
                let name = c.info.name.clone();
                let id = c.id().to_string();
                self.collections.push(c);
                self.expanded.insert(id.clone());
                self.dirty_colls.insert(id);
                self.sidebar = SidebarMode::Collections;
                self.toast(format!("Imported collection \"{name}\""));
            }
            Ok(crate::importer::Imported::Environment(mut e)) => {
                if self.envs.iter().any(|x| x.id == e.id) {
                    e.id = crate::model::new_id();
                }
                if e.scope == "globals" {
                    for v in e.values {
                        self.globals.values.retain(|g| g.key != v.key);
                        self.globals.values.push(v);
                    }
                    self.dirty_globals = true;
                    self.toast("Imported globals");
                } else {
                    let name = e.name.clone();
                    self.dirty_envs.insert(e.id.clone());
                    self.envs.push(e);
                    self.sidebar = SidebarMode::Environments;
                    self.toast(format!("Imported environment \"{name}\""));
                }
            }
            Ok(crate::importer::Imported::Request(r)) => {
                let name = r.url.raw.clone();
                let mut rt = ReqTab::new(Item::new_request(&name, r), None);
                rt.dirty = true;
                self.push_tab(TabKind::Request(Box::new(rt)));
                self.toast("Imported request");
            }
            Err(e) => self.error(format!("Import failed: {e}")),
        }
    }

    // ------------------------------------------------------------ UI
    fn top_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("postmini").strong().color(Color32::from_rgb(0xff, 0x6c, 0x37)).size(16.0));
            ui.separator();
            if ui.button("☰").on_hover_text("Toggle sidebar (Ctrl+B)").clicked() {
                self.show_sidebar = !self.show_sidebar;
            }
            ui.menu_button("New", |ui| {
                if ui.button("HTTP Request   Ctrl+T").clicked() {
                    actions.push(Action::NewRequest);
                    ui.close();
                }
                if ui.button("WebSocket Request").clicked() {
                    actions.push(Action::NewWs);
                    ui.close();
                }
                if ui.button("Collection").clicked() {
                    actions.push(Action::NewCollection);
                    ui.close();
                }
                if ui.button("Environment").clicked() {
                    actions.push(Action::NewEnvironment);
                    ui.close();
                }
            });
            if ui.button("Import").on_hover_text("Import collections, environments, OpenAPI, cURL (Ctrl+O)").clicked() {
                actions.push(Action::Dialog(dialogs::Dialog::import()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⚙").on_hover_text("Settings (Ctrl+,)").clicked() {
                    actions.push(Action::Dialog(dialogs::Dialog::Settings { draft: Box::new(self.settings.clone()), section: 0 }));
                }
                if ui.button("🍪").on_hover_text("Cookies").clicked() {
                    actions.push(Action::Dialog(dialogs::Dialog::cookies()));
                }
                let ql = ui.button("👁").on_hover_text("Environment quick look");
                if ql.clicked() {
                    self.quicklook = !self.quicklook;
                }
                let names: Vec<(String, String)> = self.envs.iter().map(|e| (e.id.clone(), e.name.clone())).collect();
                let cur = self.active_env().map(|e| e.name.clone()).unwrap_or_else(|| "No Environment".into());
                let mut sel = self.active_env.clone();
                egui::ComboBox::from_id_salt("envsel").width(180.0).selected_text(cur).show_ui(ui, |ui| {
                    ui.selectable_value(&mut sel, None, "No Environment");
                    for (id, n) in &names {
                        ui.selectable_value(&mut sel, Some(id.clone()), n);
                    }
                });
                if sel != self.active_env {
                    actions.push(Action::SetActiveEnv(sel));
                }
            });
        });
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        egui::ScrollArea::horizontal().id_salt("tabbar").max_height(30.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, t) in self.tabs.iter().enumerate() {
                    let (badge, title, dirty, color) = match &t.kind {
                        TabKind::Request(r) => {
                            let m = r.item.request.as_ref().map(|q| q.method.clone()).unwrap_or_else(|| "GET".into());
                            (widgets::short_method(&m), r.item.name.clone(), r.dirty, widgets::method_color(&m))
                        }
                        TabKind::Env(e) => {
                            let n = if e.env_id == tabs::GLOBALS_ID { "Globals".to_string() } else { self.envs.iter().find(|x| x.id == e.env_id).map(|x| x.name.clone()).unwrap_or_default() };
                            ("ENV".into(), n, false, Color32::from_rgb(0x9a, 0x9a, 0xff))
                        }
                        TabKind::Coll(c) => {
                            let n = self.coll(&c.coll_id).map(|col| match &c.item_id {
                                Some(f) => col.find_path_by_id(f).and_then(|p| col.get(&p).map(|x| x.name.clone())).unwrap_or_default(),
                                None => col.info.name.clone(),
                            });
                            (if c.item_id.is_some() { "DIR".into() } else { "COLL".into() }, n.unwrap_or_default(), false, Color32::from_rgb(0xc0, 0xa0, 0x60))
                        }
                        TabKind::Ws(w) => ("WS".into(), if w.name.is_empty() { w.url.clone() } else { w.name.clone() }, false, widgets::method_color("WS")),
                        TabKind::Runner(r) => ("RUN".into(), format!("Runner — {}", self.coll(&r.coll_id).map(|c| c.info.name.clone()).unwrap_or_default()), false, Color32::from_rgb(0xff, 0x6c, 0x37)),
                    };
                    let sel = i == self.active;
                    let frame = egui::Frame::NONE
                        .fill(if sel { ui.visuals().extreme_bg_color } else { ui.visuals().faint_bg_color })
                        .stroke(if sel { egui::Stroke::new(1.0, Color32::from_rgb(0xff, 0x6c, 0x37)) } else { egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color) })
                        .corner_radius(4.0)
                        .inner_margin(egui::Margin::symmetric(6, 2));
                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(badge).small().strong().color(color));
                            let short: String = if title.chars().count() > 28 { format!("{}…", title.chars().take(27).collect::<String>()) } else { title.clone() };
                            let r = ui.add(egui::Label::new(if dirty { RichText::new(format!("{short} ●")) } else { RichText::new(short) }).sense(egui::Sense::click())).on_hover_text(&title);
                            if r.clicked() {
                                actions.push(Action::FocusTab(t.id));
                            }
                            if r.middle_clicked() {
                                actions.push(Action::CloseTab(t.id));
                            }
                            r.context_menu(|ui| {
                                if ui.button("Close").clicked() {
                                    actions.push(Action::CloseTab(t.id));
                                    ui.close();
                                }
                                if ui.button("Close other tabs").clicked() {
                                    actions.push(Action::CloseOthers(t.id));
                                    ui.close();
                                }
                                if matches!(t.kind, TabKind::Request(_)) && ui.button("Duplicate tab").clicked() {
                                    actions.push(Action::DuplicateTab(t.id));
                                    ui.close();
                                }
                            });
                            if ui.add(egui::Button::new(RichText::new("×").small()).frame(false)).on_hover_text("Close (Ctrl+W)").clicked() {
                                actions.push(Action::CloseTab(t.id));
                            }
                        });
                    });
                }
                if ui.button("+").on_hover_text("New request (Ctrl+T)").clicked() {
                    actions.push(Action::NewRequest);
                }
            });
        });
    }

    fn console_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Console").strong());
            ui.add_sized([200.0, ui.spacing().interact_size.y], egui::TextEdit::singleline(&mut self.console_filter).hint_text("Filter"));
            if ui.button("Clear").clicked() {
                self.console.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("×").clicked() {
                    self.show_console = false;
                }
                ui.label(RichText::new(format!("{} entries", self.console.len())).small().weak());
            });
        });
        ui.separator();
        let f = self.console_filter.to_lowercase();
        egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            for (i, e) in self.console.iter().enumerate() {
                if !f.is_empty() && !e.text.to_lowercase().contains(&f) {
                    continue;
                }
                let color = match e.level.as_str() {
                    "error" => Color32::from_rgb(0xec, 0x5b, 0x56),
                    "warn" => Color32::from_rgb(0xf0, 0xb0, 0x3e),
                    "info" => Color32::from_rgb(0x5a, 0xa9, 0xf5),
                    "net" => ui.visuals().strong_text_color(),
                    _ => ui.visuals().text_color(),
                };
                if e.level == "net" {
                    let first = e.text.lines().next().unwrap_or("").to_string();
                    egui::CollapsingHeader::new(RichText::new(format!("{}  {}", e.time, first)).monospace().color(color)).id_salt(("con", i)).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(e.text.lines().skip(1).collect::<Vec<_>>().join("\n")).monospace().small()).selectable(true));
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&e.time).monospace().small().weak());
                        ui.add(egui::Label::new(RichText::new(&e.text).monospace().color(color)).selectable(true));
                    });
                }
            }
        });
    }

    fn quicklook_window(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let mut open = self.quicklook;
        egui::Window::new("Environment quick look").open(&mut open).default_width(460.0).collapsible(false).show(ctx, |ui| {
            let env_id = self.active_env.clone();
            ui.horizontal(|ui| {
                ui.label(RichText::new(self.active_env().map(|e| e.name.clone()).unwrap_or_else(|| "No environment selected".into())).strong());
                if let Some(id) = &env_id {
                    if ui.small_button("Edit").clicked() {
                        actions.push(Action::OpenEnv(id.clone()));
                    }
                }
            });
            if let Some(id) = &env_id {
                if let Some(e) = self.envs.iter_mut().find(|e| &e.id == id) {
                    if tabs::quick_vars(ui, &mut e.values, "qle") {
                        actions.push(Action::EnvChanged(id.clone()));
                    }
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new("Globals").strong());
                if ui.small_button("Edit").clicked() {
                    actions.push(Action::OpenEnv(tabs::GLOBALS_ID.into()));
                }
            });
            if tabs::quick_vars(ui, &mut self.globals.values, "qlg") {
                actions.push(Action::GlobalsChanged);
            }
        });
        self.quicklook = open;
    }

    fn shortcuts(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        use egui::{Key, KeyboardShortcut, Modifiers};
        let cur = self.tabs.get(self.active).map(|t| t.id);
        let sc = |k, m| KeyboardShortcut::new(m, k);
        ctx.input_mut(|i| {
            if i.consume_shortcut(&sc(Key::Enter, Modifiers::COMMAND)) {
                if let Some(id) = cur {
                    actions.push(Action::Send(id));
                }
            }
            if i.consume_shortcut(&sc(Key::S, Modifiers::COMMAND | Modifiers::SHIFT)) {
                if let Some(id) = cur {
                    actions.push(Action::SaveAs(id));
                }
            }
            if i.consume_shortcut(&sc(Key::S, Modifiers::COMMAND)) {
                if let Some(id) = cur {
                    actions.push(Action::Save(id));
                }
            }
            if i.consume_shortcut(&sc(Key::T, Modifiers::COMMAND)) || i.consume_shortcut(&sc(Key::N, Modifiers::COMMAND)) {
                actions.push(Action::NewRequest);
            }
            if i.consume_shortcut(&sc(Key::W, Modifiers::COMMAND)) {
                if let Some(id) = cur {
                    actions.push(Action::CloseTab(id));
                }
            }
            if i.consume_shortcut(&sc(Key::O, Modifiers::COMMAND)) {
                actions.push(Action::Dialog(dialogs::Dialog::import()));
            }
            if i.consume_shortcut(&sc(Key::Comma, Modifiers::COMMAND)) {
                actions.push(Action::Dialog(dialogs::Dialog::Settings { draft: Box::new(self.settings.clone()), section: 0 }));
            }
            if i.consume_shortcut(&sc(Key::B, Modifiers::COMMAND)) {
                self.show_sidebar = !self.show_sidebar;
            }
            if i.consume_shortcut(&sc(Key::C, Modifiers::COMMAND | Modifiers::ALT)) {
                self.show_console = !self.show_console;
            }
            // the more specific one first: Ctrl+Tab also matches with Shift pressed
            if i.consume_shortcut(&sc(Key::Tab, Modifiers::COMMAND | Modifiers::SHIFT)) && !self.tabs.is_empty() {
                self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
            }
            if i.consume_shortcut(&sc(Key::Tab, Modifiers::COMMAND)) && !self.tabs.is_empty() {
                self.active = (self.active + 1) % self.tabs.len();
            }
            if i.consume_shortcut(&sc(Key::Plus, Modifiers::COMMAND)) || i.consume_shortcut(&sc(Key::Equals, Modifiers::COMMAND)) {
                self.settings.zoom = (self.settings.zoom + 0.1).min(3.0);
            }
            if i.consume_shortcut(&sc(Key::Minus, Modifiers::COMMAND)) {
                self.settings.zoom = (self.settings.zoom - 0.1).max(0.5);
            }
            if i.consume_shortcut(&sc(Key::Num0, Modifiers::COMMAND)) {
                self.settings.zoom = 1.0;
            }
        });
        // dropped files => import (except when they are dropped onto a file field)
        let dropped: Vec<String> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_string_lossy().into_owned()).filter(|p| !p.is_empty()).collect());
        if !dropped.is_empty() {
            actions.push(Action::ImportFiles(dropped));
        }
    }
}

fn from_is_ancestor(app: &App, fc: &str, fi: &str, to: &Target) -> bool {
    // prevent dropping a folder into itself/descendant
    let Target::Item(tc, ti) = to else { return false };
    if tc != fc {
        return false;
    }
    if ti == fi {
        return true;
    }
    if let Some(c) = app.coll(fc) {
        if let (Some(fp), Some(tp)) = (c.find_path_by_id(fi), c.find_path_by_id(ti)) {
            return tp.starts_with(&fp);
        }
    }
    false
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        self.ui_inner(ui);
        if std::env::var_os("POSTMINI_FRAME_STATS").is_some() {
            eprintln!("frame {:.3} ms", frame_start.elapsed().as_secs_f64() * 1000.0);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for (_, _, m) in &self.mocks {
            m.stop();
        }
        self.save_state();
        self.saver.flush();
    }
}

impl App {
    fn ui_inner(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.apply_style(&ctx);
        self.poll();
        self.poll_saver();
        for i in 0..self.tabs.len() {
            tabs::poll_runner(self, i);
        }
        let mut actions: Vec<Action> = Vec::new();
        if ctx.input(|i| i.events.iter().any(|e| !matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerGone | egui::Event::MouseMoved(_)))) {
            self.state_changed = true;
        }
        self.shortcuts(&ctx, &mut actions);

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(3.0);
            self.top_bar(ui, &mut actions);
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").exact_size(22.0).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                if ui.selectable_label(self.show_console, "▤ Console").on_hover_text("Ctrl+Alt+C").clicked() {
                    self.show_console = !self.show_console;
                }
                let errs = self.console.iter().filter(|c| c.level == "error").count();
                if errs > 0 {
                    ui.colored_label(Color32::from_rgb(0xec, 0x5b, 0x56), format!("{errs} errors"));
                }
                if !self.mocks.is_empty() {
                    ui.label(RichText::new(format!("● {} mock server(s) running", self.mocks.len())).color(Color32::from_rgb(0x3c, 0xc4, 0x7c)).small());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("v{}  ·  {}", env!("CARGO_PKG_VERSION"), self.store.dir.display())).small().weak());
                });
            });
        });
        if self.show_console {
            egui::Panel::bottom("console").resizable(true).default_size(220.0).show(ui, |ui| self.console_panel(ui));
        }
        if self.show_sidebar {
            egui::Panel::left("sidebar").resizable(true).default_size(290.0).show(ui, |ui| {
                sidebar::show(self, ui, &mut actions);
            });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            self.tab_bar(ui, &mut actions);
            ui.separator();
            if self.tabs.is_empty() {
                ui.centered_and_justified(|ui| {
                    if ui.button("Create a new request (Ctrl+T)").clicked() {
                        actions.push(Action::NewRequest);
                    }
                });
            } else {
                let i = self.active.min(self.tabs.len() - 1);
                tabs::show_tab(self, i, ui, &mut actions);
            }
        });

        if self.quicklook {
            self.quicklook_window(&ctx, &mut actions);
        }
        dialogs::show(self, &ctx, &mut actions);

        // toasts
        self.toasts.retain(|t| t.1.elapsed() < Duration::from_secs(if t.2 { 6 } else { 3 }));
        if !self.toasts.is_empty() {
            egui::Area::new(egui::Id::new("toasts")).anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -30.0]).show(&ctx, |ui| {
                for (t, _, err) in &self.toasts {
                    egui::Frame::popup(ui.style()).fill(if *err { Color32::from_rgb(0x5a, 0x1d, 0x1d) } else { ui.visuals().window_fill }).show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.label(RichText::new(t).color(if *err { Color32::WHITE } else { ui.visuals().text_color() }));
                    });
                }
            });
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        files::take_chosen().into_iter().for_each(|f| self.allow_file(f));
        for a in actions {
            self.handle(a, &ctx);
        }
        // in-flight requests: animate spinner at a low frame rate only while waiting
        let busy = self.tabs.iter().any(|t| match &t.kind {
            TabKind::Request(r) => r.inflight.is_some() || r.oauth_busy.is_some(),
            TabKind::Runner(r) => r.rx.is_some(),
            _ => false,
        });
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if !self.dirty_colls.is_empty() || !self.dirty_envs.is_empty() || self.dirty_globals || self.dirty_history {
            self.save_all(false);
            ctx.request_repaint_after(Duration::from_millis(900));
        }
        // open tabs, cookies and settings: also while running, not only on a clean exit
        if self.state_changed {
            match STATE_SAVE_INTERVAL.checked_sub(self.last_state_save.elapsed()) {
                Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
                _ => self.save_state(),
            }
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    /// App on a temporary data directory, driven without a window.
    fn test_app() -> (App, egui::Context) {
        let dir = std::env::temp_dir().join(format!("postmini-test-{}", crate::model::new_id()));
        let ctx = egui::Context::default();
        (App::new(Store::new(dir), Settings::default(), &ctx), ctx)
    }
    fn frame(app: &mut App, ctx: &egui::Context, w: f32, h: f32) {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))), ..Default::default() };
        ctx.run_ui(input, |ui| app.ui_inner(ui)).textures_delta.clear();
    }
    fn add_collection(app: &mut App, items: Vec<Item>) -> String {
        let mut c = Collection::new("c");
        c.item = items;
        let id = c.id().to_string();
        app.collections.push(c);
        id
    }

    #[test]
    fn settings_tab_of_a_removed_folder_does_not_panic() {
        let (mut app, ctx) = test_app();
        let folder = Item::new_folder("f");
        let fid = folder.id().to_string();
        let cid = add_collection(&mut app, vec![folder]);
        app.open_coll_settings(&cid, Some(fid));
        frame(&mut app, &ctx, 1280.0, 800.0);
        app.collections[0].item.clear();
        frame(&mut app, &ctx, 1280.0, 800.0);
    }

    #[test]
    fn small_window_with_console_does_not_panic() {
        let (mut app, ctx) = test_app();
        app.show_console = true;
        for h in [800.0, 420.0, 250.0, 120.0, 20.0] {
            for _ in 0..3 {
                frame(&mut app, &ctx, 700.0, h);
            }
        }
    }

    #[test]
    fn websocket_messages_are_bounded_and_read_in_the_background() {
        let (mut app, ctx) = test_app();
        let (tx, rx) = std::sync::mpsc::sync_channel(10_000);
        let mut w = WsTab::new();
        w.conn = Some(crate::ws::WsConn { tx: std::sync::mpsc::channel().0, rx });
        w.connected = true;
        app.push_tab(TabKind::Ws(Box::new(w)));
        app.active = 0;
        for i in 0..5000 {
            tx.send(crate::ws::WsEvent::Message { text: format!("{{\"i\":{i}}}"), incoming: true, time: String::new() }).unwrap();
        }
        for _ in 0..5 {
            frame(&mut app, &ctx, 1280.0, 800.0);
        }
        let TabKind::Ws(w) = &app.tabs[1].kind else { panic!() };
        assert!(w.messages.len() > 1000 && w.messages.len() <= 2000, "{}", w.messages.len());
        assert!(w.messages.last().unwrap().text.contains("4999"));
    }

    fn result_of(app: &App, coll: &str, set: &[(&str, &str)]) -> SendResult {
        let before = app.var_ctx(Some(coll));
        let mut after = before.clone();
        for (k, v) in set {
            after.globals.set(k, serde_json::Value::String(v.to_string()));
            after.environment.set(k, serde_json::Value::String(v.to_string()));
            after.collection.set(k, serde_json::Value::String(v.to_string()));
        }
        SendResult { exec: Execution::default(), vars_before: before, vars_after: after, coll_id: Some(coll.into()), env_id: app.active_env.clone(), seq: 1 }
    }
    /// Two requests in flight at the same time must not undo each other's variables.
    #[test]
    fn concurrent_requests_keep_each_others_variables() {
        let (mut app, _ctx) = test_app();
        let cid = add_collection(&mut app, vec![]);
        let e = Environment::new("e");
        app.active_env = Some(e.id.clone());
        app.envs.push(e);
        let a = result_of(&app, &cid, &[("a", "1")]);
        let b = result_of(&app, &cid, &[("b", "2")]);
        app.finish_send(0, a);
        app.finish_send(0, b);
        let v = app.var_ctx(Some(&cid));
        for s in [&v.globals, &v.environment, &v.collection] {
            assert!(s.get("a").is_some() && s.get("b").is_some());
        }
    }

    #[test]
    fn failed_save_is_reported_and_retried() {
        let (mut app, _ctx) = test_app();
        let it = Item::new_request("r", Request::default());
        let iid = it.id().to_string();
        let cid = add_collection(&mut app, vec![it]);
        app.open_item(&cid, &iid);
        let id = app.tabs[app.active].id;
        if let TabKind::Request(r) = &mut app.tabs[app.active].kind {
            r.dirty = true;
        }
        // a file in place of the directory makes every write fail
        std::fs::remove_dir_all(&app.store.dir).unwrap();
        std::fs::write(&app.store.dir, "").unwrap();
        app.dirty_globals = true;
        app.save_tab(id);
        app.saver.flush();
        app.poll_saver();
        assert!(app.toasts.iter().any(|t| t.0.contains("failed")));
        assert!(matches!(&app.tabs[app.active].kind, TabKind::Request(r) if r.dirty));
        assert!(app.dirty_colls.contains(&cid) && app.dirty_globals);
        assert!(!app.toasts.iter().any(|t| t.0 == "Saved"));
        std::fs::remove_file(&app.store.dir).unwrap();
        app.save_tab(id);
        app.saver.flush();
        app.poll_saver();
        assert!(app.dirty_colls.is_empty() && !app.dirty_globals && app.saving.is_empty());
        assert!(app.toasts.iter().any(|t| t.0 == "Saved"));
        assert!(matches!(&app.tabs[app.active].kind, TabKind::Request(r) if !r.dirty));
        assert_eq!(app.store.load_collections().len(), 1);
    }

    #[test]
    fn console_memory_is_bounded() {
        let (mut app, _ctx) = test_app();
        let cid = add_collection(&mut app, vec![]);
        for _ in 0..20 {
            let mut r = result_of(&app, &cid, &[]);
            r.exec.console.push(ConsoleEntry::new("log", "x".repeat(5_000_000)));
            app.finish_send(0, r);
        }
        assert!(app.console.iter().map(|c| c.text.len()).sum::<usize>() < 10_000_000);
    }

    #[test]
    fn cancel_stops_an_endless_response() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = l.accept().unwrap().0;
            let _ = s.read(&mut [0u8; 4096]);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            while s.write_all(&[b'a'; 1024]).is_ok() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = tx.send(());
        });
        let (mut app, ctx) = test_app();
        app.settings.proxy_mode = "none".into();
        let id = app.new_request_tab(Item::new_request("r", Request { url: crate::model::Url::from_raw(&format!("http://127.0.0.1:{port}/")), ..Default::default() }), None);
        app.send(id, &ctx);
        std::thread::sleep(Duration::from_millis(300));
        app.handle(Action::Cancel(id), &ctx);
        rx.recv_timeout(Duration::from_secs(5)).expect("the request is still running in the background");
    }

    /// Every send changes the history: the file must not be written every time.
    #[test]
    fn history_is_saved_at_intervals_and_on_exit() {
        let (mut app, _ctx) = test_app();
        let cid = add_collection(&mut app, vec![]);
        let stored = |app: &App| {
            app.saver.flush();
            app.store.load::<Vec<HistoryEntry>>("history.json").len()
        };
        for want in [1, 1] {
            let r = result_of(&app, &cid, &[]);
            app.finish_send(0, r);
            app.last_save = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
            app.save_all(false);
            assert_eq!(stored(&app), want);
        }
        assert!(app.dirty_history);
        eframe::App::on_exit(&mut app, None);
        assert_eq!(stored(&app), 2);
    }

    #[test]
    fn a_foreign_file_is_sent_only_after_consent() {
        let (mut app, ctx) = test_app();
        app.settings.proxy_mode = "none".into();
        let f = app.store.dir.join("private.txt").to_string_lossy().into_owned();
        std::fs::write(&f, "x").unwrap();
        let body = serde_json::from_value(serde_json::json!({ "mode": "file", "file": { "src": f } })).unwrap();
        let id = app.new_request_tab(Item::new_request("r", Request { method: "POST".into(), url: crate::model::Url::from_raw("http://127.0.0.1:1/"), body: Some(body), ..Default::default() }), None);
        let run = |app: &mut App| {
            app.send(id, &ctx);
            let t = Instant::now();
            while app.tabs.iter().any(|t| matches!(&t.kind, TabKind::Request(r) if r.inflight.is_some())) {
                assert!(t.elapsed().as_secs() < 10);
                std::thread::sleep(Duration::from_millis(5));
                frame(app, &ctx, 1280.0, 800.0);
            }
        };
        run(&mut app);
        assert!(matches!(&app.dialog, Some(dialogs::Dialog::AllowFile { tab, path }) if *tab == id && *path == f));
        app.dialog = None;
        app.allow_file(f);
        run(&mut app);
        let TabKind::Request(r) = &app.tabs.iter().find(|t| t.id == id).unwrap().kind else { panic!() };
        let e = r.result.as_ref().unwrap().exec.error.clone().unwrap();
        assert!(app.dialog.is_none() && !e.contains("not allowed"), "{e}");
    }

    #[test]
    fn unreadable_files_are_shown_at_the_start() {
        let dir = std::env::temp_dir().join(format!("postmini-test-{}", crate::model::new_id()));
        let store = Store::new(dir);
        std::fs::write(store.dir.join("collections/mine.json"), "{").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new(store, Settings::default(), &ctx);
        assert!(matches!(&app.dialog, Some(dialogs::Dialog::Text { text, .. }) if text.contains("mine.json")));
        frame(&mut app, &ctx, 1280.0, 800.0);
    }

    #[test]
    fn vanished_worker_does_not_leave_a_spinner() {
        let (mut app, ctx) = test_app();
        if let TabKind::Request(r) = &mut app.tabs[0].kind {
            r.inflight = Some((std::sync::mpsc::channel().1, Instant::now()));
            r.oauth_busy = Some(std::sync::mpsc::channel().1);
        }
        frame(&mut app, &ctx, 1280.0, 800.0);
        assert!(matches!(&app.tabs[0].kind, TabKind::Request(r) if r.inflight.is_none() && r.oauth_busy.is_none()));
    }

    /// eframe calls `App::save` only with its `persistence` feature, which is not enabled.
    #[test]
    fn state_is_saved_while_running() {
        let (mut app, ctx) = test_app();
        app.new_request_tab(Item::new_request("unsaved work", Request::default()), None);
        app.last_state_save = Instant::now().checked_sub(STATE_SAVE_INTERVAL).unwrap();
        let saved = |app: &App| {
            app.saver.flush();
            app.store.load::<SavedTabs>("tabs.json").tabs.iter().any(|t| t.item.name == "unsaved work")
        };
        // nothing happens without input: an idle window does not write
        frame(&mut app, &ctx, 1280.0, 800.0);
        assert!(!saved(&app));
        let input = egui::RawInput { events: vec![egui::Event::Text("a".into())], ..Default::default() };
        ctx.run_ui(input, |ui| app.ui_inner(ui)).textures_delta.clear();
        assert!(saved(&app));
    }

    #[test]
    fn tabs_follow_a_folder_to_another_collection() {
        let (mut app, _ctx) = test_app();
        let it = Item::new_request("r", Request::default());
        let iid = it.id().to_string();
        let mut f = Item::new_folder("f");
        let fid = f.id().to_string();
        f.item = Some(vec![it]);
        let a = add_collection(&mut app, vec![f]);
        let b = add_collection(&mut app, vec![]);
        app.open_item(&a, &iid);
        app.drag_move(Target::Item(a, fid), Target::Collection(b.clone()), DropPos::Into);
        assert!(matches!(&app.tabs[app.active].kind, TabKind::Request(r) if r.origin == Some((b, iid))));
    }

    /// Collection variables set by a script while the Variables table is open must survive an edit there.
    #[test]
    fn variable_table_follows_script_changes() {
        let (mut app, ctx) = test_app();
        let cid = add_collection(&mut app, vec![]);
        app.open_coll_settings(&cid, None);
        if let TabKind::Coll(t) = &mut app.tabs[app.active].kind {
            t.section = tabs::CollSection::Variables;
        }
        frame(&mut app, &ctx, 1280.0, 800.0);
        app.collections[0].variable.push(crate::model::Variable { key: "token".into(), value: "x".into(), ..Default::default() });
        frame(&mut app, &ctx, 1280.0, 800.0);
        let TabKind::Coll(t) = &app.tabs[app.active].kind else { panic!() };
        assert!(t.vars_kv.as_ref().unwrap().iter().any(|k| k.key == "token"));
    }

    #[test]
    fn bulk_edit_does_not_leak_into_another_section() {
        let (mut app, ctx) = test_app();
        if let TabKind::Request(r) = &mut app.tabs[0].kind {
            r.set_section(ReqSection::Params);
            r.bulk = true;
            r.bulk_text = "a:1".into();
            r.set_section(ReqSection::Headers);
            assert!(!r.bulk);
            r.bulk = true;
            r.set_section(ReqSection::Headers);
            assert!(r.bulk);
        }
        frame(&mut app, &ctx, 1280.0, 800.0);
    }

    #[test]
    fn examples_are_added_and_deleted_in_both_places() {
        let (mut app, ctx) = test_app();
        let it = Item::new_request("r", Request::default());
        let iid = it.id().to_string();
        let cid = add_collection(&mut app, vec![it]);
        app.open_item(&cid, &iid);
        let i = app.active;
        let id = app.tabs[i].id;
        let mut res = result_of(&app, &cid, &[]);
        res.exec.response = Some(crate::http::HttpResponse { status: 200, ..Default::default() });
        if let TabKind::Request(r) = &mut app.tabs[i].kind {
            r.result = Some(res);
        }
        app.handle(Action::SaveExample(id), &ctx);
        let count = |app: &App| (matches!(&app.tabs[i].kind, TabKind::Request(r) if r.item.response.len() == 1), app.collections[0].item[0].response.len());
        assert_eq!(count(&app), (true, 1));
        app.handle(Action::DeleteExample(id, 0), &ctx);
        app.save_tab(id);
        assert_eq!(count(&app), (false, 0));
    }

    #[test]
    fn ctrl_shift_tab_goes_back() {
        let (mut app, ctx) = test_app();
        for _ in 0..2 {
            app.new_request_tab(Item::new_request("x", Request::default()), None);
        }
        app.active = 0;
        let modifiers = egui::Modifiers { ctrl: true, command: true, shift: true, ..Default::default() };
        let input = egui::RawInput { events: vec![egui::Event::Key { key: egui::Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers }], ..Default::default() };
        ctx.run_ui(input, |ui| app.ui_inner(ui)).textures_delta.clear();
        assert_eq!(app.active, 2);
    }

    /// The result of a run must be processed even if another tab is shown.
    #[test]
    fn runner_finishes_in_the_background() {
        let (mut app, ctx) = test_app();
        let cid = add_collection(&mut app, vec![]);
        let mut t = RunnerTab::new(&cid, None);
        let (tx, rx) = std::sync::mpsc::channel();
        let before = app.var_ctx(Some(&cid));
        let mut after = before.clone();
        after.globals.set("g", "1".into());
        tx.send(tabs::RunMsg::Item(Default::default(), vec![])).unwrap();
        tx.send(tabs::RunMsg::Done(Default::default(), Box::new(after))).unwrap();
        t.rx = Some(rx);
        t.vars_before = Some(before);
        app.push_tab(TabKind::Runner(Box::new(t)));
        app.active = 0;
        frame(&mut app, &ctx, 1280.0, 800.0);
        let TabKind::Runner(t) = &app.tabs[1].kind else { panic!() };
        assert!(t.rx.is_none() && t.summary.is_some() && t.results.len() == 1);
        assert!(app.globals.values.iter().any(|v| v.key == "g"));
    }
    #[test]
    fn runner_whose_thread_died_does_not_run_forever() {
        let (mut app, ctx) = test_app();
        let cid = add_collection(&mut app, vec![]);
        let mut t = RunnerTab::new(&cid, None);
        t.rx = Some(std::sync::mpsc::channel().1);
        app.push_tab(TabKind::Runner(Box::new(t)));
        frame(&mut app, &ctx, 1280.0, 800.0);
        assert!(matches!(&app.tabs[1].kind, TabKind::Runner(t) if t.rx.is_none()));
    }

    #[test]
    fn closing_tabs_asks_about_unsaved_work() {
        let (mut app, ctx) = test_app();
        app.tabs.clear();
        let item = Item::new_request("saved", Request::default());
        let iid = item.id().to_string();
        let cid = add_collection(&mut app, vec![item]);
        app.open_item(&cid, &iid);
        let stored = app.tabs[app.active].id;
        let keep = app.new_request_tab(Item::new_request("keep", Request::default()), None);
        let clean = app.new_request_tab(Item::new_request("clean", Request::default()), None);
        let untitled = app.new_request_tab(Item::new_request("Untitled Request", Request::default()), None);
        for t in &mut app.tabs {
            if let TabKind::Request(r) = &mut t.kind {
                r.dirty = t.id == untitled || t.id == stored;
            }
        }
        // never saved request: asks, nothing is closed yet
        app.close_tabs(vec![untitled]);
        assert!(matches!(&app.dialog, Some(dialogs::Dialog::ConfirmClose { tab, .. }) if *tab == untitled));
        assert_eq!(app.tabs.len(), 4);
        // close others: one question after the other, the clean tab is not closed before the answers
        app.dialog = None;
        app.close_tabs(vec![clean, untitled, stored]);
        let Some(dialogs::Dialog::ConfirmClose { tab, rest, .. }) = app.dialog.take() else { panic!() };
        assert_eq!((tab, app.tabs.len()), (untitled, 4));
        // "Save" of a request without a collection asks for the place and remembers the rest
        app.save_and_close(tab, rest);
        let Some(dialogs::Dialog::SaveAs { then_close: Some(rest), .. }) = app.dialog.take() else { panic!() };
        assert_eq!(app.tabs.len(), 4);
        // "Don't save"
        app.handle(Action::DiscardAndClose(untitled, rest), &ctx);
        assert_eq!(app.tabs.len(), 3);
        let Some(dialogs::Dialog::ConfirmClose { tab, rest, .. }) = app.dialog.take() else { panic!() };
        assert_eq!(tab, stored);
        app.save_and_close(tab, rest);
        assert!(app.dialog.is_none());
        assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), [keep]);
    }
}
