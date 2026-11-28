//! The popup: connects the Slint window to the Spotify API on worker threads.

use crate::settings::Settings;
use crate::spotify::{Action, Api, Item, Playback, SearchResults, fmt_time};
use crate::{MenuRow, Popup, Pos, Row};
use image::RgbaImage;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

type Pixels = SharedPixelBuffer<Rgba8Pixel>;

const LIKED: &str = "spotify:collection";
/// Rows we fetch covers for right after a list appears (about one screen).
const FIRST_SCREEN: usize = 14;

/// Bumped every time the list changes, so late results for an old list are dropped.
static LIST_GEN: AtomicU64 = AtomicU64::new(0);
/// Bumped on every volume key, so only the last one is sent.
static VOL_GEN: AtomicU64 = AtomicU64::new(0);
/// Bumped every time a side window's rows change, so late results for old rows are dropped.
static SONG_GEN: AtomicU64 = AtomicU64::new(0);
static QUEUE_GEN: AtomicU64 = AtomicU64::new(0);
static SETTINGS_GEN: AtomicU64 = AtomicU64::new(0);
static ART_CACHE: OnceLock<Mutex<HashMap<String, Pixels>>> = OnceLock::new();
/// The Spotify client, for code that runs without one at hand (a new song refreshes the windows).
static API: OnceLock<Arc<Api>> = OnceLock::new();

/// What a row in a side window (Song, Queue, Settings) does.
#[derive(Clone)]
enum MenuAction {
    /// Song menu: like the playing song, or take it out of Liked Songs.
    Like,
    /// Song menu: show your playlists in place of the actions.
    PickPlaylist,
    /// Song menu: open the playing song's album or artist in the panel (URI, name).
    Open(String, String),
    /// Playlist picker: add the playing song to this playlist (URI, name).
    AddTo(String, String),
    /// Queue: skip forward this many songs.
    Skip(usize),
    /// Settings: step this setting to its next value.
    Setting(&'static str),
    /// Settings: edit mode for the window positions.
    EditLayout,
}

/// An opened playlist, album or artist. Views stack (artist → album).
struct View {
    uri: String,
    title: String,
    meta: String,
    /// All its rows (the list may show a filtered part of them).
    items: Vec<Item>,
    /// What was on screen before opening it, to restore on Back.
    prev_items: Vec<Item>,
    prev_selected: i32,
    prev_query: String,
}

thread_local! {
    /// What the list shows right now, row for row.
    static SHOWN: RefCell<Vec<Item>> = const { RefCell::new(Vec::new()) };
    static VIEWS: RefCell<Vec<View>> = const { RefCell::new(Vec::new()) };
    /// The last search's results, so Tab can switch between songs, artists and albums.
    static SEARCH: RefCell<Option<SearchResults>> = const { RefCell::new(None) };
    /// Rows whose cover was already asked for in the current list.
    static ART_ASKED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
    static PROGRESS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    static PREFS: RefCell<Settings> = RefCell::new(Settings::load());
    /// What each side window's rows do, row for row (indexed by Pane).
    static ACTIONS: RefCell<[Vec<MenuAction>; 3]> = const { RefCell::new([Vec::new(), Vec::new(), Vec::new()]) };
    /// The playing song, for the Song menu.
    static NOW: RefCell<Option<Playback>> = const { RefCell::new(None) };
    /// Whether the playing song is liked (None: not known yet).
    static NOW_LIKED: Cell<Option<bool>> = const { Cell::new(None) };
    /// Edit mode: a window was dragged / Reset was pressed since edit mode began.
    static LAYOUT_MOVED: Cell<bool> = const { Cell::new(false) };
    static LAYOUT_RESET: Cell<bool> = const { Cell::new(false) };
    /// Edit mode: where every window was when the one being dragged was grabbed. Pushes are
    /// worked out from these each time, so pushed windows go back when the pointer moves off.
    static GRAB_SNAPSHOT: RefCell<Vec<(&'static str, (f32, f32))>> = const { RefCell::new(Vec::new()) };
}

pub fn run(api: Result<Arc<Api>, String>) -> Result<(), slint::PlatformError> {
    let ui = Popup::new()?;
    // Needs the backend to exist, and must happen before the window is shown.
    let _ = slint::set_xdg_app_id("pluck");
    ui.on_dismiss(|| {
        let _ = slint::quit_event_loop();
    });
    let api = match api {
        Ok(api) => api,
        Err(msg) => {
            ui.set_status(msg.into());
            return ui.run();
        }
    };
    let _ = API.set(api.clone());

    // Typing: filters an open playlist locally, otherwise searches Spotify (debounced).
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_query_edited(move |text| {
            let generation = LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            let text = text.trim().to_string();
            let Some(ui) = weak.upgrade() else { return };
            let filtered = VIEWS.with(|v| v.borrow().last().map(|v| filter(&v.items, &text)));
            if let Some(items) = filtered {
                show_items_now(&ui, generation, items);
                return;
            }
            if text.is_empty() {
                SEARCH.with(|s| s.borrow_mut().take());
                ui.set_search_tab(0);
                load_tab(&ui, &api, ui.get_tab());
                return;
            }
            let weak = weak.clone();
            let api = api.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(180));
                if LIST_GEN.load(Ordering::SeqCst) != generation {
                    return;
                }
                set_loading(&weak, true);
                let result = api.search(&text);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if LIST_GEN.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    match result {
                        Ok(results) => {
                            SEARCH.with(|s| *s.borrow_mut() = Some(results));
                            show_search_tab(&ui, generation);
                        }
                        Err(e) => {
                            ui.set_loading(false);
                            ui.set_status(e.into());
                        }
                    }
                });
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_switch_search_tab(move |tab| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_search_tab() == tab {
                return;
            }
            ui.set_search_tab(tab);
            if SEARCH.with(|s| s.borrow().is_some()) {
                show_search_tab(&ui, LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_switch_tab(move |tab| {
            let Some(ui) = weak.upgrade() else { return };
            // Picking a source from the dock leaves any open list or search.
            let elsewhere = top_uri().is_some() || !ui.get_query().is_empty();
            while top_uri().is_some() {
                ui.invoke_back();
            }
            if !ui.get_query().is_empty() {
                ui.set_query("".into());
                SEARCH.with(|s| s.borrow_mut().take());
                ui.set_search_tab(0);
            }
            if !elsewhere && ui.get_tab() == tab && ui.get_rows().row_count() > 0 {
                return;
            }
            ui.set_tab(tab);
            PREFS.with(|p| {
                let mut p = p.borrow_mut();
                if p.last_source != tab {
                    p.last_source = tab;
                    let _ = p.save();
                }
            });
            load_tab(&ui, &api, tab);
        });
    }

    // Enter / click: play a song, open a playlist. Shift: queue a song.
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_activate(move |index, queue| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(item) = shown(index) else { return };
            match (&item.action, queue) {
                (Action::Context(uri), false) => {
                    open_view(&ui, &api, uri.clone(), item.title.clone())
                }
                (Action::Context(_), true) => ui.set_status("Only songs can be queued.".into()),
                (Action::QueueSkip(_), _) => {}
                (Action::Track { uri, .. }, true) => {
                    let uri = uri.clone();
                    run_action(&weak, &api, false, move |api| {
                        api.queue(&uri).map(|_| "Added to queue")
                    });
                }
                (Action::Track { .. }, false) => {
                    if in_liked(&ui) {
                        // Liked Songs can't be a play context: play from this song onwards.
                        let uris = SHOWN.with(|s| track_uris(&s.borrow()[index as usize..]));
                        run_action(&weak, &api, true, move |api| {
                            api.play_uris(&uris).map(|_| "")
                        });
                    } else {
                        let action = item.action.clone();
                        run_action(&weak, &api, true, move |api| api.play(&action).map(|_| ""));
                    }
                }
            }
        });
    }

    // Ctrl+Enter / play buttons: play a whole playlist (-1 = the open one).
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_play_context(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if top_uri().is_none() && in_liked(&ui) {
                // The Liked source: play all of it, in order.
                let uris = SHOWN.with(|s| track_uris(&s.borrow()));
                return run_action(&weak, &api, true, move |api| {
                    api.play_uris(&uris).map(|_| "")
                });
            }
            let open = VIEWS.with(|v| {
                v.borrow()
                    .last()
                    .map(|v| (v.uri.clone(), track_uris(&v.items)))
            });
            let action = match (open, shown(index)) {
                (Some((uri, uris)), _) if uri == LIKED => {
                    return run_action(&weak, &api, true, move |api| {
                        api.play_uris(&uris).map(|_| "")
                    });
                }
                (Some((uri, _)), _) => Action::Context(uri),
                (
                    None,
                    Some(
                        item @ Item {
                            action: Action::Context(_),
                            ..
                        },
                    ),
                ) => item.action,
                (None, _) => return,
            };
            run_action(&weak, &api, true, move |api| api.play(&action).map(|_| ""));
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_back(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(view) = VIEWS.with(|v| v.borrow_mut().pop()) else {
                return;
            };
            let generation = LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            let (title, meta) = VIEWS.with(|v| {
                v.borrow()
                    .last()
                    .map(|v| (v.title.clone(), v.meta.clone()))
                    .unwrap_or_default()
            });
            ui.set_view_title(title.into());
            ui.set_view_meta(meta.into());
            ui.set_query(view.prev_query.into());
            show_items_now(&ui, generation, view.prev_items);
            ui.invoke_select_index(view.prev_selected);
        });
    }

    // The windows above the bar just opened (hover, Enter, or a window key).
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_opened(move || {
            let Some(ui) = weak.upgrade() else { return };
            load_panes(&ui, &api);
        });
    }

    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_menu_activate(move |pane, index| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(pane) = Pane::from_name(&pane) else {
                return;
            };
            let Some(action) =
                ACTIONS.with(|a| a.borrow()[pane.idx()].get(index as usize).cloned())
            else {
                return;
            };
            menu_activate(&ui, &api, pane, index, action);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_song_back(move || {
            let Some(ui) = weak.upgrade() else { return };
            SONG_GEN.fetch_add(1, Ordering::SeqCst);
            ui.set_song_sub(false);
            ui.set_song_status("".into());
            show_song_menu(&ui);
            ui.invoke_reset_menu("song".into());
            ui.set_song_selected(1);
        });
    }

    // Edit mode: snap a dragged window, and keep, drop or reset the new places.
    {
        let weak = ui.as_weak();
        ui.on_snap(move |name, x, y| {
            let Some(ui) = weak.upgrade() else {
                return Pos { x, y };
            };
            LAYOUT_MOVED.set(true);
            // The others start from where they were at the grab, then get pushed again.
            GRAB_SNAPSHOT.with(|g| {
                for (n, p) in g.borrow().iter() {
                    if *n != name.as_str() {
                        set_pos(&ui, n, *p);
                    }
                }
            });
            let (x, y) = snap(&ui, &name, x, y);
            set_pos(&ui, &name, (x, y));
            let names = shown_windows(&ui);
            let mut rects: Vec<Rect> = names.iter().map(|n| rect(&ui, n)).collect();
            if let Some(i) = names.iter().position(|n| *n == name.as_str()) {
                push_apart(&mut rects, i, (ui.get_screen_w(), ui.get_screen_h()));
                for (n, r) in names.iter().zip(&rects) {
                    if *n != name.as_str() {
                        set_pos(&ui, n, (r.0, r.1));
                    }
                }
            }
            mark_blocked(&ui);
            Pos { x, y }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_drag_grab(move |_name| {
            let Some(ui) = weak.upgrade() else { return };
            GRAB_SNAPSHOT.with(|g| {
                *g.borrow_mut() = WINDOWS.iter().map(|n| (*n, get_pos(&ui, n))).collect()
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_drag_drop(move |name| {
            let Some(ui) = weak.upgrade() else { return };
            // Pushes that ran out of room (a screen edge) can leave windows crowded: the
            // dropped window keeps its place and the rest find free spots.
            GRAB_SNAPSHOT.with(|g| g.borrow_mut().clear());
            untangle(&ui, Some(&name));
            mark_blocked(&ui);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_layout_done(move || {
            let Some(ui) = weak.upgrade() else { return };
            if LAYOUT_MOVED.get() {
                untangle(&ui, None);
                let layout = WINDOWS
                    .iter()
                    .map(|n| {
                        let (x, y) = get_pos(&ui, n);
                        (n.to_string(), [x.round(), y.round()])
                    })
                    .collect();
                save_layout(&ui, Some(layout));
            } else if LAYOUT_RESET.get() {
                save_layout(&ui, None);
            }
            ui.set_editing(false);
            apply_layout(&ui);
            show_settings_menu(&ui);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_layout_cancel(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_editing(false);
            apply_layout(&ui);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_layout_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            LAYOUT_MOVED.set(false);
            LAYOUT_RESET.set(true);
            place_windows(&ui, None);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_toggled(move || {
            let Some(ui) = weak.upgrade() else { return };
            apply_layout(&ui);
        });
    }

    // Ctrl+Up/Down or scrolling (card or volume bar): step by the volume step setting.
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_change_volume(move |delta| {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_np_has_volume() {
                return;
            }
            let step = PREFS.with(|p| p.borrow().volume_step);
            let volume = (ui.get_np_volume() + delta * step).clamp(0, 100);
            ui.set_np_volume(volume);
            send_volume(&weak, &api, volume);
        });
    }

    // Clicking or dragging on the volume bar (the bar already shows the new level).
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_set_volume(move |volume| send_volume(&weak, &api, volume.clamp(0, 100)));
    }

    {
        let weak = ui.as_weak();
        ui.on_visible_range(move |first, count| {
            let Some(ui) = weak.upgrade() else { return };
            request_art(
                &ui,
                LIST_GEN.load(Ordering::SeqCst),
                first.max(0) as usize,
                count.max(0) as usize,
            );
        });
    }

    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_toggle_play(move || {
            let Some(ui) = weak.upgrade() else { return };
            let play = !ui.get_np_playing();
            ui.set_np_playing(play);
            let weak = weak.clone();
            let api = api.clone();
            std::thread::spawn(move || {
                if let Err(e) = api.set_playing(play) {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_np_playing(!play);
                        ui.set_status(e.into());
                    });
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_skip(move |forward| {
            let weak = weak.clone();
            let api = api.clone();
            std::thread::spawn(move || match api.skip(forward) {
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(450));
                    refresh_playback(&weak, &api);
                }
                Err(e) => {
                    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_status(e.into()));
                }
            });
        });
    }

    // Tick the progress bar locally instead of polling Spotify.
    let timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                if !ui.get_np_playing() {
                    return;
                }
                let (pos, dur) = PROGRESS.get();
                let pos = (pos + 1000).min(dur);
                PROGRESS.set((pos, dur));
                ui.set_np_jump(false);
                show_progress(&ui, pos, dur);
            },
        );
    }

    let (sw, sh) = screen_size();
    ui.set_screen_w(sw);
    ui.set_screen_h(sh);
    apply_window_prefs(&ui);
    ui.set_expanded(PREFS.with(|p| p.borrow().open_expanded));
    show_settings_menu(&ui);
    if ui.get_expanded() {
        load_panes(&ui, &api);
    }
    // niri places the window inside the working area (below a top bar, say), so once it's
    // up, shrink it by that offset to keep every window on screen.
    let fit_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        fit_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(60),
            move || {
                let weak = weak.clone();
                std::thread::spawn(move || {
                    let Some((ox, oy)) = own_offset() else { return };
                    if ox <= 0.0 && oy <= 0.0 {
                        return;
                    }
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        let (sw, sh) = screen_size();
                        ui.set_screen_w(sw - ox.max(0.0));
                        ui.set_screen_h(sh - oy.max(0.0));
                        apply_layout(&ui);
                    });
                });
            },
        );
    }
    let start = PREFS.with(|p| p.borrow().start_source());
    ui.set_tab(start);
    load_tab(&ui, &api, start);
    {
        let weak = ui.as_weak();
        let api = api.clone();
        std::thread::spawn(move || refresh_playback(&weak, &api));
    }

    ui.run()
}

/// Sends a volume once it stops changing (keys repeat and drags move fast), so Spotify gets
/// the last value instead of a burst of requests.
fn send_volume(weak: &slint::Weak<Popup>, api: &Arc<Api>, volume: i32) {
    let generation = VOL_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let weak = weak.clone();
    let api = api.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        if VOL_GEN.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Err(e) = api.set_volume(volume as u8) {
            let _ = weak.upgrade_in_event_loop(move |ui| ui.set_status(e.into()));
        }
    });
}

fn top_uri() -> Option<String> {
    VIEWS.with(|v| v.borrow().last().map(|v| v.uri.clone()))
}

/// Songs listed here come from Liked Songs, which can't be a play context.
fn in_liked(ui: &Popup) -> bool {
    match top_uri() {
        Some(uri) => uri == LIKED,
        None => ui.get_tab() == 2 && ui.get_query().is_empty(),
    }
}

/// The three side windows that list rows (the Volume window has none).
#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Song,
    Queue,
    Settings,
}

impl Pane {
    fn from_name(name: &str) -> Option<Pane> {
        match name {
            "song" => Some(Pane::Song),
            "queue" => Some(Pane::Queue),
            "settings" => Some(Pane::Settings),
            _ => None,
        }
    }

    fn idx(self) -> usize {
        self as usize
    }

    fn generation(self) -> &'static AtomicU64 {
        match self {
            Pane::Song => &SONG_GEN,
            Pane::Queue => &QUEUE_GEN,
            Pane::Settings => &SETTINGS_GEN,
        }
    }

    fn rows(self, ui: &Popup) -> ModelRc<MenuRow> {
        match self {
            Pane::Song => ui.get_song_rows(),
            Pane::Queue => ui.get_queue_rows(),
            Pane::Settings => ui.get_settings_rows(),
        }
    }

    fn set_status(self, ui: &Popup, text: &str) {
        match self {
            Pane::Song => ui.set_song_status(text.into()),
            Pane::Queue => ui.set_queue_status(text.into()),
            Pane::Settings => {}
        }
    }
}

/// Fills the side windows that are on, once the windows above the bar open.
fn load_panes(ui: &Popup, api: &Arc<Api>) {
    if ui.get_show_song() && !ui.get_song_sub() {
        show_song_menu(ui);
        check_liked(ui, api);
    }
    if ui.get_show_queue() {
        load_queue(ui, api);
    }
}

/// Asks Spotify what plays next and shows it in the Queue window.
fn load_queue(ui: &Popup, api: &Arc<Api>) {
    let generation = QUEUE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    if ui.get_queue_rows().row_count() == 0 {
        ui.set_queue_status("Loading…".into());
    }
    let weak = ui.as_weak();
    let api = api.clone();
    std::thread::spawn(move || {
        let result = api.queue_list();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if QUEUE_GEN.load(Ordering::SeqCst) != generation {
                return;
            }
            match result {
                Ok(items) => {
                    ui.set_queue_meta(if items.is_empty() {
                        "".into()
                    } else {
                        count(items.len(), "song").into()
                    });
                    let rows = items
                        .iter()
                        .map(|i| {
                            let n = match i.action {
                                Action::QueueSkip(n) => n,
                                _ => 1,
                            };
                            (song_row(i), MenuAction::Skip(n))
                        })
                        .collect();
                    show_song_rows(&ui, Pane::Queue, generation, rows, &items);
                    if items.is_empty() {
                        ui.set_queue_status(
                            "Nothing queued. Shift+Enter on a song adds it.".into(),
                        );
                    }
                }
                Err(e) => ui.set_queue_status(e.into()),
            }
        });
    });
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

fn action_row(icon: &str, title: &str, on: bool, chevron: bool) -> MenuRow {
    MenuRow {
        kind: 0,
        icon: icon.into(),
        title: title.into(),
        on,
        chevron,
        ..Default::default()
    }
}

fn song_row(i: &Item) -> MenuRow {
    let art = cached_art(i.art_url.as_deref());
    MenuRow {
        kind: 1,
        title: i.title.as_str().into(),
        subtitle: i.subtitle.as_str().into(),
        value: i.meta.as_str().into(),
        has_art: art.is_some(),
        art: art.map(Image::from_rgba8).unwrap_or_default(),
        ..Default::default()
    }
}

/// Puts rows in a side window, keeping the selected row where it was if it still exists.
fn set_pane_rows(ui: &Popup, pane: Pane, rows: Vec<(MenuRow, MenuAction)>) {
    let (rows, actions): (Vec<MenuRow>, Vec<MenuAction>) = rows.into_iter().unzip();
    let len = rows.len() as i32;
    ACTIONS.with(|a| a.borrow_mut()[pane.idx()] = actions);
    let model = ModelRc::new(VecModel::from(rows));
    match pane {
        Pane::Song => {
            ui.set_song_rows(model);
            if ui.get_song_selected() >= len {
                ui.set_song_selected(0);
            }
        }
        Pane::Queue => {
            ui.set_queue_rows(model);
            if ui.get_queue_selected() >= len {
                ui.set_queue_selected(0);
            }
        }
        Pane::Settings => {
            ui.set_settings_rows(model);
            if ui.get_settings_selected() >= len {
                ui.set_settings_selected(0);
            }
        }
    }
}

/// Song rows (the queue, the playlist picker), then their covers.
fn show_song_rows(
    ui: &Popup,
    pane: Pane,
    generation: u64,
    rows: Vec<(MenuRow, MenuAction)>,
    items: &[Item],
) {
    let empty = rows.is_empty();
    set_pane_rows(ui, pane, rows);
    pane.set_status(ui, if empty { "Nothing here." } else { "" });
    let wanted: Vec<(usize, String)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, it)| Some((i, it.art_url.clone()?)))
        .filter(|(_, url)| cached_art(Some(url)).is_none())
        .collect();
    if !wanted.is_empty() {
        load_menu_art(ui.as_weak(), pane, generation, wanted);
    }
}

/// The Song window's actions for the playing song.
fn show_song_menu(ui: &Popup) {
    let now = NOW.with(|n| n.borrow().clone()).filter(|p| p.uri.is_some());
    let Some(now) = now else {
        set_pane_rows(ui, Pane::Song, Vec::new());
        return;
    };
    let liked = NOW_LIKED.get() == Some(true);
    let mut rows = vec![
        (
            action_row("heart", if liked { "Liked" } else { "Like" }, liked, false),
            MenuAction::Like,
        ),
        (
            action_row("list-music", "Add to playlist", false, true),
            MenuAction::PickPlaylist,
        ),
    ];
    if let Some((uri, name)) = now.album {
        rows.push((
            action_row("disc", "Go to album", false, false),
            MenuAction::Open(uri, name),
        ));
    }
    if let Some((uri, name)) = now.artist_link {
        rows.push((
            action_row("user", "Go to artist", false, false),
            MenuAction::Open(uri, name),
        ));
    }
    set_pane_rows(ui, Pane::Song, rows);
}

/// Asks Spotify whether the playing song is liked, then updates the Like row.
fn check_liked(ui: &Popup, api: &Arc<Api>) {
    let Some(uri) = NOW.with(|n| n.borrow().as_ref().and_then(|p| p.uri.clone())) else {
        return;
    };
    let weak = ui.as_weak();
    let api = api.clone();
    std::thread::spawn(move || {
        let Ok(liked) = api.is_liked(&uri) else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let same = NOW.with(|n| n.borrow().as_ref().and_then(|p| p.uri.clone())) == Some(uri);
            if same {
                NOW_LIKED.set(Some(liked));
                if !ui.get_song_sub() {
                    show_song_menu(&ui);
                }
            }
        });
    });
}

fn on_off(on: bool) -> String {
    if on { "On" } else { "Off" }.into()
}

fn show_settings_menu(ui: &Popup) {
    let rows = PREFS.with(|p| {
        let p = p.borrow();
        let row = |title: &str, value: String, key: &'static str| {
            (
                MenuRow {
                    kind: 2,
                    title: title.into(),
                    value: value.into(),
                    ..Default::default()
                },
                MenuAction::Setting(key),
            )
        };
        vec![
            row(
                "Keybind opens",
                if p.open_expanded { "Everything" } else { "Bar" }.into(),
                "open_expanded",
            ),
            row("Song window", on_off(p.song_window), "song_window"),
            row("Queue window", on_off(p.queue_window), "queue_window"),
            row("Volume window", on_off(p.volume_window), "volume_window"),
            row("Close after picking", on_off(p.close_after_pick), "close"),
            row("Open on", p.open_on_label().into(), "open_on"),
            row("Volume step", format!("{}%", p.volume_step), "volume_step"),
            (
                MenuRow {
                    kind: 2,
                    title: "Window positions".into(),
                    value: if p.layout.is_some() {
                        "Custom"
                    } else {
                        "Default"
                    }
                    .into(),
                    chevron: true,
                    ..Default::default()
                },
                MenuAction::EditLayout,
            ),
        ]
    });
    set_pane_rows(ui, Pane::Settings, rows);
}

/// Shows or hides the side windows as the settings say.
fn apply_window_prefs(ui: &Popup) {
    let (song, queue, volume) = PREFS.with(|p| {
        let p = p.borrow();
        (p.song_window, p.queue_window, p.volume_window)
    });
    ui.set_show_song(song);
    ui.set_show_queue(queue);
    ui.set_show_volume(volume);
    apply_layout(ui);
    let focus = ui.get_active_window();
    if (focus == "song" && !song) || (focus == "queue" && !queue) || (focus == "volume" && !volume)
    {
        ui.set_active_window("".into());
    }
}

fn menu_activate(ui: &Popup, api: &Arc<Api>, pane: Pane, index: i32, action: MenuAction) {
    let now_uri = NOW.with(|n| n.borrow().as_ref().and_then(|p| p.uri.clone()));
    match action {
        MenuAction::Like => {
            let Some(uri) = now_uri else { return };
            let like = NOW_LIKED.get() != Some(true);
            NOW_LIKED.set(Some(like));
            show_song_menu(ui);
            let weak = ui.as_weak();
            let api = api.clone();
            std::thread::spawn(move || {
                let result = api.set_liked(&uri, like);
                let _ = weak.upgrade_in_event_loop(move |ui| match result {
                    Ok(()) => ui.set_status(
                        if like {
                            "Added to Liked Songs"
                        } else {
                            "Removed from Liked Songs"
                        }
                        .into(),
                    ),
                    Err(e) => {
                        NOW_LIKED.set(Some(!like));
                        if !ui.get_song_sub() {
                            show_song_menu(&ui);
                        }
                        ui.set_status(e.into());
                    }
                });
            });
        }
        MenuAction::PickPlaylist => {
            if now_uri.is_none() {
                return;
            }
            let generation = SONG_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            ui.set_song_sub(true);
            ui.set_song_selected(0);
            set_pane_rows(ui, Pane::Song, Vec::new());
            ui.invoke_reset_menu("song".into());
            ui.set_song_status("Loading…".into());
            let weak = ui.as_weak();
            let api = api.clone();
            std::thread::spawn(move || {
                let result = api.own_playlists();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if SONG_GEN.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    match result {
                        Ok(items) => {
                            let rows = items
                                .iter()
                                .filter_map(|i| match &i.action {
                                    Action::Context(uri) => Some((
                                        song_row(i),
                                        MenuAction::AddTo(uri.clone(), i.title.clone()),
                                    )),
                                    _ => None,
                                })
                                .collect();
                            show_song_rows(&ui, Pane::Song, generation, rows, &items);
                            if items.is_empty() {
                                ui.set_song_status("You have no playlists of your own yet.".into());
                            }
                        }
                        Err(e) => ui.set_song_status(e.into()),
                    }
                });
            });
        }
        MenuAction::AddTo(playlist, name) => {
            let Some(uri) = now_uri else { return };
            ui.invoke_song_back();
            ui.set_status(format!("Adding to {name}…").into());
            let weak = ui.as_weak();
            let api = api.clone();
            std::thread::spawn(move || {
                let result = api.add_to_playlist(&playlist, &uri);
                let _ = weak.upgrade_in_event_loop(move |ui| match result {
                    Ok(()) => ui.set_status(format!("Added to {name}").into()),
                    Err(e) => ui.set_status(e.into()),
                });
            });
        }
        MenuAction::Open(uri, name) => {
            ui.set_active_window("".into());
            open_view(ui, api, uri, name);
        }
        MenuAction::Skip(n) => {
            let weak = ui.as_weak();
            run_action(&weak, api, true, move |api| api.skip_n(n).map(|_| ""));
        }
        MenuAction::EditLayout => {
            LAYOUT_MOVED.set(false);
            LAYOUT_RESET.set(false);
            ui.set_active_window("".into());
            ui.set_editing(true);
            apply_layout(ui);
        }
        MenuAction::Setting(key) => {
            PREFS.with(|p| {
                let mut p = p.borrow_mut();
                p.step(key);
                if let Err(e) = p.save() {
                    ui.set_status(e.into());
                }
            });
            show_settings_menu(ui);
            ui.set_settings_selected(index);
            let was_queue = ui.get_show_queue();
            apply_window_prefs(ui);
            if !was_queue && ui.get_show_queue() {
                load_queue(ui, api);
            }
            if key == "song_window" && ui.get_show_song() {
                show_song_menu(ui);
                check_liked(ui, api);
            }
        }
    }
    let _ = pane;
}

/// Fetch covers for side-window rows with a few worker threads, filling rows in as they arrive.
fn load_menu_art(
    weak: slint::Weak<Popup>,
    pane: Pane,
    generation: u64,
    wanted: Vec<(usize, String)>,
) {
    let wanted = Arc::new(wanted);
    let next = Arc::new(AtomicUsize::new(0));
    for _ in 0..wanted.len().min(4) {
        let (weak, wanted, next) = (weak.clone(), wanted.clone(), next.clone());
        std::thread::spawn(move || {
            let agent = crate::spotify::agent();
            loop {
                let n = next.fetch_add(1, Ordering::SeqCst);
                if n >= wanted.len() || pane.generation().load(Ordering::SeqCst) != generation {
                    return;
                }
                let (i, url) = &wanted[n];
                let i = *i;
                let Some(pixels) = row_art(&agent, url) else {
                    continue;
                };
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if pane.generation().load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let rows = pane.rows(&ui);
                    if let Some(mut row) = rows.row_data(i) {
                        row.art = Image::from_rgba8(pixels);
                        row.has_art = true;
                        rows.set_row_data(i, row);
                    }
                });
            }
        });
    }
}

/// A row-sized cover, from the cache or fetched (and then cached).
fn row_art(agent: &ureq::Agent, url: &str) -> Option<Pixels> {
    if let Some(p) = cached_art(Some(url)) {
        return Some(p);
    }
    let img = fetch_image(agent, url)?;
    let p = to_pixels(&image::imageops::resize(
        &img,
        80,
        80,
        image::imageops::FilterType::Triangle,
    ));
    if let Ok(mut c) = ART_CACHE.get_or_init(Default::default).lock() {
        c.insert(url.to_string(), p.clone());
    }
    Some(p)
}

fn show_search_tab(ui: &Popup, generation: u64) {
    let tab = ui.get_search_tab();
    let items = SEARCH.with(|s| {
        s.borrow().as_ref().map(|r| match tab {
            1 => r.artists.clone(),
            2 => r.albums.clone(),
            _ => r.songs.clone(),
        })
    });
    show_items_now(ui, generation, items.unwrap_or_default());
}

fn row_kind(action: &Action) -> i32 {
    match action {
        Action::Track { .. } => 0,
        Action::Context(c) if c == LIKED => 2,
        Action::Context(c) if c.starts_with("spotify:album:") => 3,
        Action::Context(c) if c.starts_with("spotify:artist:") => 4,
        Action::Context(_) => 1,
        Action::QueueSkip(_) => 0,
    }
}

fn shown(index: i32) -> Option<Item> {
    SHOWN.with(|s| s.borrow().get(usize::try_from(index).ok()?).cloned())
}

fn track_uris(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .filter_map(|i| match &i.action {
            Action::Track { uri, .. } => Some(uri.clone()),
            _ => None,
        })
        .take(100)
        .collect()
}

fn filter(items: &[Item], text: &str) -> Vec<Item> {
    if text.is_empty() {
        return items.to_vec();
    }
    let words: Vec<String> = text
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    items
        .iter()
        .filter(|i| {
            let hay = format!("{} {}", i.title, i.subtitle).to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .cloned()
        .collect()
}

/// Runs a Spotify call off the UI thread. `picked`: a song was picked, so when it works the
/// popup closes (or, with "Close after picking" off, the now-playing card updates);
/// otherwise a non-empty message is shown.
fn run_action(
    weak: &slint::Weak<Popup>,
    api: &Arc<Api>,
    picked: bool,
    f: impl FnOnce(&Api) -> Result<&'static str, String> + Send + 'static,
) {
    let weak = weak.clone();
    let api = api.clone();
    let close = picked && PREFS.with(|p| p.borrow().close_after_pick);
    set_loading(&weak, true);
    std::thread::spawn(move || {
        let result = f(&api);
        let ok = result.is_ok();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_loading(false);
            match result {
                Ok(_) if close => {
                    let _ = slint::quit_event_loop();
                }
                Ok(_) if picked => ui.set_status("Playing".into()),
                Ok(msg) => ui.set_status(msg.into()),
                Err(e) => ui.set_status(e.into()),
            }
        });
        if ok && picked && !close {
            std::thread::sleep(Duration::from_millis(500));
            refresh_playback(&weak, &api);
        }
    });
}

fn open_view(ui: &Popup, api: &Arc<Api>, uri: String, title: String) {
    let generation = LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let prev_items = SHOWN.with(|s| s.borrow().clone());
    VIEWS.with(|v| {
        v.borrow_mut().push(View {
            uri: uri.clone(),
            title: title.clone(),
            meta: String::new(),
            items: Vec::new(),
            prev_items,
            prev_selected: ui.get_selected(),
            prev_query: ui.get_query().into(),
        })
    });
    ui.set_view_title(title.into());
    ui.set_view_meta("".into());
    ui.set_query("".into());
    ui.set_status("".into());
    ui.set_rows(ModelRc::new(VecModel::<Row>::default()));
    SHOWN.with(|s| s.borrow_mut().clear());
    ui.set_loading(true);

    let weak = ui.as_weak();
    let api = api.clone();
    std::thread::spawn(move || {
        let (result, noun) = if uri.starts_with("spotify:album:") {
            (api.album_tracks(&uri), "songs")
        } else if uri.starts_with("spotify:artist:") {
            (api.artist_albums(&uri), "releases")
        } else {
            (api.playlist_tracks(&uri), "songs")
        };
        let _ = weak.upgrade_in_event_loop(move |ui| finish_view(&ui, generation, result, noun));
    });
}

/// Shows an opened view's rows (or why it has none), unless the list moved on meanwhile.
fn finish_view(ui: &Popup, generation: u64, result: Result<Vec<Item>, String>, noun: &str) {
    if LIST_GEN.load(Ordering::SeqCst) != generation {
        return; // went back or typed meanwhile
    }
    ui.set_loading(false);
    match result {
        Ok(items) => {
            let meta = match (items.len(), noun) {
                (_, "") => String::new(),
                (1, _) => format!("1 {}", noun.trim_end_matches('s')),
                (n, _) => format!("{n} {noun}"),
            };
            ui.set_view_meta(meta.as_str().into());
            VIEWS.with(|v| {
                if let Some(v) = v.borrow_mut().last_mut() {
                    v.items = items.clone();
                    v.meta = meta;
                }
            });
            show_items_now(ui, generation, items);
        }
        Err(e) => ui.set_status(e.into()),
    }
}

fn load_tab(ui: &Popup, api: &Arc<Api>, tab: i32) {
    let generation = LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    ui.set_loading(true);
    let weak = ui.as_weak();
    let api = api.clone();
    std::thread::spawn(move || {
        let result = match tab {
            1 => api.playlists(),
            2 => api.playlist_tracks(LIKED),
            _ => api.recent(),
        };
        show_items(&weak, generation, result);
    });
}

fn set_loading(weak: &slint::Weak<Popup>, on: bool) {
    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_loading(on));
}

/// From a worker thread: show results (or the error) if the list hasn't moved on.
fn show_items(weak: &slint::Weak<Popup>, generation: u64, result: Result<Vec<Item>, String>) {
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if LIST_GEN.load(Ordering::SeqCst) != generation {
            return;
        }
        match result {
            Ok(items) => show_items_now(&ui, generation, items),
            Err(e) => {
                ui.set_loading(false);
                ui.set_status(e.into());
            }
        }
    });
}

fn show_items_now(ui: &Popup, generation: u64, items: Vec<Item>) {
    let rows: Vec<Row> = items
        .iter()
        .map(|i| {
            let art = cached_art(i.art_url.as_deref());
            Row {
                title: i.title.as_str().into(),
                subtitle: i.subtitle.as_str().into(),
                meta: i.meta.as_str().into(),
                has_art: art.is_some(),
                art: art.map(Image::from_rgba8).unwrap_or_default(),
                kind: row_kind(&i.action),
            }
        })
        .collect();
    let empty = rows.is_empty();
    SHOWN.with(|s| *s.borrow_mut() = items);
    ART_ASKED.with(|a| a.borrow_mut().clear());
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    ui.invoke_reset_scroll();
    ui.set_loading(false);
    ui.set_status(if empty {
        "Nothing here.".into()
    } else {
        "".into()
    });
    request_art(ui, generation, 0, FIRST_SCREEN);
}

fn cached_art(url: Option<&str>) -> Option<Pixels> {
    let cache = ART_CACHE.get_or_init(Default::default).lock().ok()?;
    cache.get(url?).cloned()
}

/// Ask for covers of rows `first..first+count` that aren't loaded or asked for yet.
fn request_art(ui: &Popup, generation: u64, first: usize, count: usize) {
    let wanted: Vec<(usize, String)> = SHOWN.with(|s| {
        let s = s.borrow();
        ART_ASKED.with(|asked| {
            let mut asked = asked.borrow_mut();
            (first..(first + count).min(s.len()))
                .filter(|i| asked.insert(*i))
                .filter_map(|i| Some((i, s[i].art_url.clone()?)))
                .filter(|(_, url)| cached_art(Some(url)).is_none())
                .collect()
        })
    });
    if !wanted.is_empty() {
        load_row_art(ui.as_weak(), generation, wanted);
    }
}

/// Fetch row covers with a few worker threads, filling rows in as they arrive.
fn load_row_art(weak: slint::Weak<Popup>, generation: u64, wanted: Vec<(usize, String)>) {
    let wanted = Arc::new(wanted);
    let next = Arc::new(AtomicUsize::new(0));
    for _ in 0..wanted.len().min(4) {
        let (weak, wanted, next) = (weak.clone(), wanted.clone(), next.clone());
        std::thread::spawn(move || {
            let agent = crate::spotify::agent();
            loop {
                let n = next.fetch_add(1, Ordering::SeqCst);
                if n >= wanted.len() || LIST_GEN.load(Ordering::SeqCst) != generation {
                    return;
                }
                let (i, url) = &wanted[n];
                let i = *i;
                let Some(pixels) = row_art(&agent, url) else {
                    continue;
                };
                let url = url.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if LIST_GEN.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    // Playlists repeat albums: fill every row with this cover.
                    let rows = ui.get_rows();
                    let same: Vec<usize> = SHOWN.with(|s| {
                        s.borrow()
                            .iter()
                            .enumerate()
                            .filter(|(_, it)| it.art_url.as_deref() == Some(url.as_str()))
                            .map(|(j, _)| j)
                            .collect()
                    });
                    for j in same.into_iter().chain(std::iter::once(i)) {
                        if let Some(mut row) = rows.row_data(j)
                            && !row.has_art
                        {
                            row.art = Image::from_rgba8(pixels.clone());
                            row.has_art = true;
                            rows.set_row_data(j, row);
                        }
                    }
                });
            }
        });
    }
}

fn refresh_playback(weak: &slint::Weak<Popup>, api: &Api) {
    let pb = match api.playback() {
        Ok(pb) => pb,
        Err(e) => {
            let _ = weak.upgrade_in_event_loop(move |ui| ui.set_status(e.into()));
            return;
        }
    };
    let Some(pb) = pb else {
        let _ = weak.upgrade_in_event_loop(|ui| {
            NOW.with(|n| n.borrow_mut().take());
            ui.set_np_visible(false);
        });
        return;
    };
    let cover = pb
        .art_url
        .as_deref()
        .and_then(|u| fetch_image(&crate::spotify::agent(), u));
    let art = cover.as_ref().map(|c| {
        to_pixels(&image::imageops::resize(
            c,
            240,
            240,
            image::imageops::FilterType::Triangle,
        ))
    });
    let glow = cover.as_ref().map(make_glow);
    let accent = cover.as_ref().and_then(accent_color);
    let _ = weak.upgrade_in_event_loop(move |ui| show_playback(&ui, pb, art, glow, accent));
}

fn show_playback(
    ui: &Popup,
    pb: Playback,
    art: Option<Pixels>,
    glow: Option<Pixels>,
    accent: Option<(u8, u8, u8)>,
) {
    // A new song: the windows show it, and whether it's liked is asked again. The progress
    // bar jumps back instead of sliding.
    let new_song = NOW.with(|n| n.borrow().as_ref().map(|p| p.uri.clone())) != Some(pb.uri.clone());
    NOW.with(|n| *n.borrow_mut() = Some(pb.clone()));
    ui.set_np_jump(new_song);
    if new_song {
        NOW_LIKED.set(None);
        if !ui.get_song_sub() {
            show_song_menu(ui);
        }
        if ui.get_expanded()
            && let Some(api) = API.get()
        {
            check_liked(ui, api);
            if ui.get_show_queue() {
                load_queue(ui, api);
            }
        }
    }
    ui.set_np_visible(true);
    ui.set_np_title(pb.title.into());
    ui.set_np_artist(pb.artist.into());
    ui.set_np_playing(pb.is_playing);
    ui.set_np_has_volume(pb.volume.is_some());
    ui.set_np_volume(pb.volume.map(i32::from).unwrap_or(0));
    ui.set_has_np_art(art.is_some());
    if let Some(art) = art {
        ui.set_np_art(Image::from_rgba8(art));
    }
    ui.set_has_glow(glow.is_some());
    if let Some(glow) = glow {
        ui.set_glow(Image::from_rgba8(glow));
    }
    if let Some((r, g, b)) = accent {
        ui.set_cover_accent(slint::Color::from_rgb_u8(r, g, b));
    }
    PROGRESS.set((pb.progress_ms, pb.duration_ms));
    show_progress(ui, pb.progress_ms, pb.duration_ms);
}

fn show_progress(ui: &Popup, pos: u64, dur: u64) {
    ui.set_np_progress(if dur > 0 {
        pos as f32 / dur as f32
    } else {
        0.0
    });
    ui.set_np_elapsed(fmt_time(pos).into());
    ui.set_np_length(fmt_time(dur).into());
}

fn fetch_image(agent: &ureq::Agent, url: &str) -> Option<RgbaImage> {
    let resp = agent.get(url).call().ok()?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(5_000_000)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(image::load_from_memory(&bytes).ok()?.to_rgba8())
}

fn to_pixels(img: &RgbaImage) -> Pixels {
    SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height())
}

/// A tiny, heavily blurred copy of the cover: looks like soft coloured light when stretched.
fn make_glow(cover: &RgbaImage) -> Pixels {
    use image::imageops::{FilterType, blur, resize};
    let small = resize(cover, 12, 12, FilterType::Triangle);
    let big = resize(&small, 96, 76, FilterType::CatmullRom);
    to_pixels(&blur(&big, 9.0))
}

/// The most colourful average of the cover, brightened enough to read on dark.
fn accent_color(cover: &RgbaImage) -> Option<(u8, u8, u8)> {
    let small = image::imageops::resize(cover, 24, 24, image::imageops::FilterType::Triangle);
    let (mut r, mut g, mut b, mut wsum) = (0.0f32, 0.0, 0.0, 0.0);
    for p in small.pixels() {
        let (pr, pg, pb) = (
            p[0] as f32 / 255.0,
            p[1] as f32 / 255.0,
            p[2] as f32 / 255.0,
        );
        let max = pr.max(pg).max(pb);
        let min = pr.min(pg).min(pb);
        let sat = if max > 0.0 { (max - min) / max } else { 0.0 };
        let w = sat * sat * max + 0.001;
        r += pr * w;
        g += pg * w;
        b += pb * w;
        wsum += w;
    }
    let (h, s, _) = rgb_to_hsv(r / wsum, g / wsum, b / wsum);
    if s < 0.12 {
        return None; // greyscale cover: keep the default accent
    }
    let (r, g, b) = hsv_to_rgb(h, s.clamp(0.45, 0.75), 0.95);
    Some(((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8))
}

fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max == 0.0 { 0.0 } else { d / max }, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

// ---- Window layout ----

const GAP: f32 = 12.0;
const MENU_W: f32 = 293.0;
const VOLUME_W: f32 = 83.0;
const MAIN_W: f32 = 680.0;
const MAIN_H: f32 = 540.0;
const BAR_H: f32 = 64.0;
/// The tab with previous / next under the bar's middle, counted as part of the bar.
const TAB_H: f32 = 42.0;
/// Snap when this close (px) to another window's edge.
const SNAP: f32 = 8.0;
const WINDOWS: [&str; 6] = ["bar", "song", "queue", "volume", "main", "settings"];

/// The focused output's size, so the see-through window can cover it (niri; else 1920x1080).
fn screen_size() -> (f32, f32) {
    std::process::Command::new("niri")
        .args(["msg", "-j", "focused-output"])
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .and_then(|v| {
            Some((
                v["logical"]["width"].as_f64()? as f32,
                v["logical"]["height"].as_f64()? as f32,
            ))
        })
        .unwrap_or((1920.0, 1080.0))
}

/// Where niri put this window on its output (its top-left), if niri can tell.
fn own_offset() -> Option<(f32, f32)> {
    let out = std::process::Command::new("niri")
        .args(["msg", "-j", "windows"])
        .output()
        .ok()?;
    let windows: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let me = windows
        .as_array()?
        .iter()
        .find(|w| w["pid"].as_u64() == Some(u64::from(std::process::id())))?;
    let pos = &me["layout"]["tile_pos_in_workspace_view"];
    Some((pos[0].as_f64()? as f32, pos[1].as_f64()? as f32))
}

fn window_size(ui: &Popup, name: &str) -> (f32, f32) {
    match name {
        "bar" => (ui.get_bar_w(), BAR_H + TAB_H),
        "volume" => (VOLUME_W, MAIN_H),
        "main" => (MAIN_W, MAIN_H),
        _ => (MENU_W, MAIN_H),
    }
}

fn get_pos(ui: &Popup, name: &str) -> (f32, f32) {
    match name {
        "bar" => (ui.get_bar_x(), ui.get_bar_y()),
        "song" => (ui.get_song_x(), ui.get_song_y()),
        "queue" => (ui.get_queue_x(), ui.get_queue_y()),
        "volume" => (ui.get_volume_x(), ui.get_volume_y()),
        "main" => (ui.get_main_x(), ui.get_main_y()),
        _ => (ui.get_settings_x(), ui.get_settings_y()),
    }
}

fn set_pos(ui: &Popup, name: &str, (x, y): (f32, f32)) {
    match name {
        "bar" => {
            ui.set_bar_x(x);
            ui.set_bar_y(y);
        }
        "song" => {
            ui.set_song_x(x);
            ui.set_song_y(y);
        }
        "queue" => {
            ui.set_queue_x(x);
            ui.set_queue_y(y);
        }
        "volume" => {
            ui.set_volume_x(x);
            ui.set_volume_y(y);
        }
        "main" => {
            ui.set_main_x(x);
            ui.set_main_y(y);
        }
        _ => {
            ui.set_settings_x(x);
            ui.set_settings_y(y);
        }
    }
}

/// The windows on screen right now (all of them that are on, in edit mode).
fn shown_windows(ui: &Popup) -> Vec<&'static str> {
    WINDOWS
        .into_iter()
        .filter(|n| match *n {
            "song" => ui.get_show_song(),
            "queue" => ui.get_show_queue(),
            "volume" => ui.get_show_volume(),
            "settings" => ui.get_settings_open() || ui.get_editing(),
            _ => true,
        })
        .collect()
}

/// The default layout: the side windows and the main one in a row with the bar under them,
/// centred on the screen (Settings, when shown, right of the main window).
fn default_layout(
    (sw, sh): (f32, f32),
    (song, queue, volume): (bool, bool, bool),
    settings: bool,
) -> Vec<(&'static str, (f32, f32))> {
    let span = |on: bool, w: f32| if on { w + GAP } else { 0.0 };
    let row_w = span(song, MENU_W) + span(queue, MENU_W) + span(volume, VOLUME_W) + MAIN_W;
    let group_w = row_w + if settings { GAP + MENU_W } else { 0.0 };
    let gx = ((sw - group_w) / 2.0).max(0.0).round();
    let gy = ((sh - (MAIN_H + GAP + BAR_H + TAB_H)) / 2.0)
        .max(0.0)
        .round();
    let song_x = gx;
    let queue_x = song_x + span(song, MENU_W);
    let volume_x = queue_x + span(queue, MENU_W);
    let main_x = volume_x + span(volume, VOLUME_W);
    vec![
        ("bar", (gx, gy + MAIN_H + GAP)),
        ("song", (song_x, gy)),
        ("queue", (queue_x, gy)),
        ("volume", (volume_x, gy)),
        ("main", (main_x, gy)),
        ("settings", (main_x + MAIN_W + GAP, gy)),
    ]
}

/// Puts every window where the saved layout says (or the default layout, for windows it
/// doesn't place), kept on screen.
fn place_windows(ui: &Popup, saved: Option<&BTreeMap<String, [f32; 2]>>) {
    let screen = (ui.get_screen_w(), ui.get_screen_h());
    let sides = (
        ui.get_show_song(),
        ui.get_show_queue(),
        ui.get_show_volume(),
    );
    let span = |on: bool, w: f32| if on { w + GAP } else { 0.0 };
    ui.set_bar_w(span(sides.0, MENU_W) + span(sides.1, MENU_W) + span(sides.2, VOLUME_W) + MAIN_W);
    let settings = ui.get_settings_open() || ui.get_editing();
    for (name, default) in default_layout(screen, sides, settings) {
        let (x, y) = saved
            .and_then(|l| l.get(name))
            .map(|p| (p[0], p[1]))
            .unwrap_or(default);
        let (w, h) = window_size(ui, name);
        set_pos(
            ui,
            name,
            (
                x.clamp(0.0, (screen.0 - w).max(0.0)),
                y.clamp(0.0, (screen.1 - h).max(0.0)),
            ),
        );
    }
    untangle(ui, None);
    mark_blocked(ui);
}

type Rect = (f32, f32, f32, f32);

fn rect(ui: &Popup, name: &str) -> Rect {
    let (x, y) = get_pos(ui, name);
    let (w, h) = window_size(ui, name);
    (x, y, w, h)
}

/// The other windows on screen, as rectangles.
fn other_rects(ui: &Popup, name: &str) -> Vec<Rect> {
    shown_windows(ui)
        .into_iter()
        .filter(|n| *n != name)
        .map(|n| rect(ui, n))
        .collect()
}

/// Two windows overlap, or sit closer than one gap.
fn too_close(a: Rect, b: Rect) -> bool {
    let g = GAP - 0.5;
    a.0 < b.0 + b.2 + g && b.0 < a.0 + a.2 + g && a.1 < b.1 + b.3 + g && b.1 < a.1 + a.3 + g
}

/// Where a window of `size` near `at` can go without crowding `others`: `at` itself if it's
/// free, else the closest spot one gap beside, above or below one of them, on screen.
fn free_spot(
    at: (f32, f32),
    size: (f32, f32),
    others: &[Rect],
    screen: (f32, f32),
) -> Option<(f32, f32)> {
    let (w, h) = size;
    let fits = |(x, y): (f32, f32)| {
        x >= 0.0
            && y >= 0.0
            && x + w <= screen.0
            && y + h <= screen.1
            && others.iter().all(|o| !too_close((x, y, w, h), *o))
    };
    if fits(at) {
        return Some(at);
    }
    let (x, y) = at;
    others
        .iter()
        .flat_map(|&(ox, oy, ow, oh)| {
            let right = ox + ow + GAP;
            let left = ox - GAP - w;
            let below = oy + oh + GAP;
            let above = oy - GAP - h;
            [
                (right, y),
                (left, y),
                (x, below),
                (x, above),
                (right, oy),
                (left, oy),
                (ox, below),
                (ox, above),
            ]
        })
        .filter(|p| fits(*p))
        .min_by(|a, b| {
            let d = |p: &(f32, f32)| (p.0 - x).powi(2) + (p.1 - y).powi(2);
            d(a).total_cmp(&d(b))
        })
}

/// Moves crowded windows to free spots: `first` (else the main window), then the bar, stay;
/// the others move.
fn untangle(ui: &Popup, first: Option<&str>) {
    let shown = shown_windows(ui);
    let mut order = vec!["main", "bar", "song", "queue", "volume", "settings"];
    if let Some(i) = first.and_then(|f| order.iter().position(|n| *n == f)) {
        let f = order.remove(i);
        order.insert(0, f);
    }
    let screen = (ui.get_screen_w(), ui.get_screen_h());
    let mut placed: Vec<Rect> = Vec::new();
    for name in order.into_iter().filter(|n| shown.contains(n)) {
        let r = rect(ui, name);
        if let Some(spot) = free_spot((r.0, r.1), (r.2, r.3), &placed, screen) {
            set_pos(ui, name, spot);
        }
        placed.push(rect(ui, name));
    }
}

/// Pushes windows out of the way of `rects[first]` (which stays put), and the ones those hit
/// in turn: each moves the shortest way (right, left, down or up) to one gap from the window
/// that hit it, staying on screen when it can.
fn push_apart(rects: &mut [Rect], first: usize, screen: (f32, f32)) {
    let mut settled = vec![false; rects.len()];
    settled[first] = true;
    let mut queue = std::collections::VecDeque::from([first]);
    while let Some(a) = queue.pop_front() {
        let ra = rects[a];
        for b in 0..rects.len() {
            if settled[b] || !too_close(ra, rects[b]) {
                continue;
            }
            let rb = rects[b];
            let options = [
                (ra.0 + ra.2 + GAP, rb.1),
                (ra.0 - GAP - rb.2, rb.1),
                (rb.0, ra.1 + ra.3 + GAP),
                (rb.0, ra.1 - GAP - rb.3),
            ];
            let on_screen = |p: &&(f32, f32)| {
                p.0 >= 0.0 && p.1 >= 0.0 && p.0 + rb.2 <= screen.0 && p.1 + rb.3 <= screen.1
            };
            let dist = |p: &&(f32, f32)| (p.0 - rb.0).abs() + (p.1 - rb.1).abs();
            let best = options
                .iter()
                .filter(on_screen)
                .min_by(|x, y| dist(x).total_cmp(&dist(y)))
                .or_else(|| options.iter().min_by(|x, y| dist(x).total_cmp(&dist(y))))
                .copied()
                .unwrap_or((rb.0, rb.1));
            rects[b] = (
                best.0.clamp(0.0, (screen.0 - rb.2).max(0.0)),
                best.1.clamp(0.0, (screen.1 - rb.3).max(0.0)),
                rb.2,
                rb.3,
            );
            settled[b] = true;
            queue.push_back(b);
        }
    }
}

/// Edit mode: outline the windows that sit too close to another one.
fn mark_blocked(ui: &Popup) {
    let shown = shown_windows(ui);
    let blocked = |name: &str| {
        shown.contains(&name) && {
            let r = rect(ui, name);
            other_rects(ui, name).into_iter().any(|o| too_close(r, o))
        }
    };
    ui.set_bar_blocked(blocked("bar"));
    ui.set_song_blocked(blocked("song"));
    ui.set_queue_blocked(blocked("queue"));
    ui.set_volume_blocked(blocked("volume"));
    ui.set_main_blocked(blocked("main"));
    ui.set_settings_blocked(blocked("settings"));
}

fn apply_layout(ui: &Popup) {
    let saved = PREFS.with(|p| p.borrow().layout.clone());
    place_windows(ui, saved.as_ref());
}

fn save_layout(ui: &Popup, layout: Option<BTreeMap<String, [f32; 2]>>) {
    PREFS.with(|p| {
        let mut p = p.borrow_mut();
        p.layout = layout;
        if let Err(e) = p.save() {
            ui.set_status(e.into());
        }
    });
}

/// Where a window dragged to (x, y) lands: on another window's edge (lined up with it, or
/// one gap away) or the screen's centre line when close, otherwise on the 4px grid; kept
/// on screen.
fn snap(ui: &Popup, name: &str, x: f32, y: f32) -> (f32, f32) {
    let (sw, sh) = (ui.get_screen_w(), ui.get_screen_h());
    let (w, h) = window_size(ui, name);
    let others: Vec<(f32, f32, f32, f32)> = shown_windows(ui)
        .into_iter()
        .filter(|n| *n != name)
        .map(|n| {
            let (ox, oy) = get_pos(ui, n);
            let (ow, oh) = window_size(ui, n);
            (ox, oy, ow, oh)
        })
        .collect();
    let xs = others
        .iter()
        .flat_map(|&(ox, _, ow, _)| [ox, ox + ow - w, ox + ow + GAP, ox - GAP - w])
        .chain([(sw - w) / 2.0]);
    let ys = others
        .iter()
        .flat_map(|&(_, oy, _, oh)| [oy, oy + oh - h, oy + oh + GAP, oy - GAP - h])
        .chain([(sh - h) / 2.0]);
    (
        snap_to(x, xs).clamp(0.0, (sw - w).max(0.0)),
        snap_to(y, ys).clamp(0.0, (sh - h).max(0.0)),
    )
}

fn snap_to(v: f32, candidates: impl Iterator<Item = f32>) -> f32 {
    candidates
        .map(|c| ((c - v).abs(), c))
        .filter(|(d, _)| *d <= SNAP)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, c)| c.round())
        .unwrap_or((v / 4.0).round() * 4.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snaps_to_a_close_edge_else_the_grid() {
        assert_eq!(snap_to(103.0, [100.0, 300.0].into_iter()), 100.0);
        assert_eq!(snap_to(150.0, [100.0, 300.0].into_iter()), 152.0);
        assert_eq!(snap_to(309.0, [100.0, 300.0].into_iter()), 308.0);
    }

    #[test]
    fn a_crowded_window_moves_one_gap_away() {
        let main = (100.0, 100.0, MAIN_W, MAIN_H);
        let screen = (1920.0, 1080.0);
        // Free: stays.
        assert_eq!(
            free_spot((900.0, 100.0), (MENU_W, MAIN_H), &[main], screen),
            Some((900.0, 100.0))
        );
        // On top of main: goes to its right, one gap away.
        assert_eq!(
            free_spot((700.0, 100.0), (MENU_W, MAIN_H), &[main], screen),
            Some((100.0 + MAIN_W + GAP, 100.0))
        );
        assert!(!too_close(
            (0.0, 0.0, 10.0, 10.0),
            (10.0 + GAP, 0.0, 10.0, 10.0)
        ));
        assert!(too_close(
            (0.0, 0.0, 10.0, 10.0),
            (10.0 + GAP - 2.0, 0.0, 10.0, 10.0)
        ));
    }

    #[test]
    fn dragging_into_a_window_pushes_it_and_the_next_one() {
        let screen = (1920.0, 1080.0);
        // Dragged window (0) moved onto A (1); A sits left of B (2).
        let mut r = vec![
            (300.0, 100.0, 100.0, 100.0),
            (350.0, 100.0, 100.0, 100.0),
            (462.0, 100.0, 100.0, 100.0),
        ];
        push_apart(&mut r, 0, screen);
        assert_eq!(r[0], (300.0, 100.0, 100.0, 100.0), "the dragged one stays");
        assert_eq!(
            r[1].0,
            300.0 + 100.0 + GAP,
            "A is pushed right, one gap away"
        );
        assert_eq!(r[2].0, r[1].0 + 100.0 + GAP, "B is pushed on by A");
        assert!(!too_close(r[1], r[2]));
    }

    #[test]
    fn a_push_stays_on_screen() {
        // A sits at the right edge; pushing it right would leave the screen, so it goes another way.
        let mut r = vec![(1700.0, 100.0, 100.0, 100.0), (1800.0, 100.0, 100.0, 100.0)];
        push_apart(&mut r, 0, (1920.0, 1080.0));
        assert!(r[1].0 + r[1].2 <= 1920.0);
        assert!(!too_close(r[0], r[1]));
    }

    #[test]
    fn default_layout_is_centred_and_tiled() {
        let l: HashMap<_, _> = default_layout((1920.0, 1080.0), (true, true, true), false)
            .into_iter()
            .collect();
        let row_w = MENU_W * 2.0 + VOLUME_W + MAIN_W + GAP * 3.0;
        assert_eq!(l["song"].0, ((1920.0 - row_w) / 2.0f32).round());
        assert_eq!(l["queue"].0, l["song"].0 + MENU_W + GAP);
        assert_eq!(l["main"].0 + MAIN_W, l["song"].0 + row_w);
        assert_eq!(l["bar"], (l["song"].0, l["song"].1 + MAIN_H + GAP));
        // Without side windows the main window sits over the bar's start.
        let l: HashMap<_, _> = default_layout((1920.0, 1080.0), (false, false, false), false)
            .into_iter()
            .collect();
        assert_eq!(l["main"].0, l["bar"].0);
    }
}
