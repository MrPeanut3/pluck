//! The popup: connects the Slint window to the Spotify API on worker threads.

use crate::lyrics::{self, Lyrics};
use crate::settings::Settings;
use crate::spotify::{Action, Api, Item, Playback, SearchResults, fmt_time};
use crate::{LyricLine, MenuRow, Popup, Pos, Row};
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
    /// Lyrics of the playing song: (title + artist it's for, the lyrics if any).
    static LYRICS: RefCell<(String, Option<Lyrics>)> = const { RefCell::new((String::new(), None)) };
    /// Lyrics window: the line shown as being sung (-2: nothing shown yet), and the first
    /// line shown for lyrics without times.
    static LYRIC_AT: Cell<i64> = const { Cell::new(-2) };
    static LYRIC_SCROLL: Cell<usize> = const { Cell::new(0) };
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
    /// The cells each window sits in (column, row of its top-left).
    static CELLS: RefCell<HashMap<&'static str, (i32, i32)>> = RefCell::new(HashMap::new());
    /// Window sizes in cells changed in edit mode (the rest use `default_span`).
    static SPANS: RefCell<HashMap<&'static str, (i32, i32)>> = RefCell::new(HashMap::new());
    /// Where the grid starts on screen (px): set so the windows sit in the middle, and kept
    /// still while windows are dragged in edit mode.
    static OFFSET: Cell<(f32, f32)> = const { Cell::new((0.0, 0.0)) };
    /// Edit mode: the cells when the dragged window was grabbed. Pushes are worked out from
    /// these each time, so pushed windows go back when the dragged one moves on.
    static GRAB_SNAPSHOT: RefCell<HashMap<&'static str, (i32, i32)>> = RefCell::new(HashMap::new());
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

    // Edit mode: move a dragged window cell by cell, and keep, drop or reset the new places.
    {
        let weak = ui.as_weak();
        ui.on_snap(move |name, x, y| {
            let Some(ui) = weak.upgrade() else {
                return Pos { x, y };
            };
            LAYOUT_MOVED.set(true);
            let (x, y) = drag_to(&ui, &name, x, y);
            Pos { x, y }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_lyrics_scroll(move |n| {
            let Some(ui) = weak.upgrade() else { return };
            LYRIC_SCROLL.set((LYRIC_SCROLL.get() as i64 + i64::from(n)).max(0) as usize);
            show_lyrics_view(&ui, true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_focus_direction(move |dir| {
            let Some(ui) = weak.upgrade() else {
                return "".into();
            };
            let from = match ui.get_active_window().as_str() {
                "" => "main".to_string(),
                n => n.to_string(),
            };
            let sides = sides(&ui);
            let all: Vec<(&'static str, Cells)> = CELLS.with(|c| {
                let c = c.borrow();
                shown_windows(&ui)
                    .into_iter()
                    .filter(|n| *n != "bar")
                    .filter_map(|n| {
                        let (col, row) = *c.get(n)?;
                        let (w, h) = span(sides, n);
                        Some((n, (col, row, w, h)))
                    })
                    .collect()
            });
            let to = all
                .iter()
                .find(|(n, _)| *n == from)
                .and_then(|(_, me)| neighbour(*me, &dir, &all))
                .unwrap_or(from.as_str());
            if to == "main" { "".into() } else { to.into() }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_resize_by(move |name, dx, dy| {
            let Some(ui) = weak.upgrade() else { return };
            resize_by(&ui, &name, dx, dy);
        });
    }
    {
        ui.on_drag_grab(move |_name| {
            GRAB_SNAPSHOT.with(|g| *g.borrow_mut() = CELLS.with(|c| c.borrow().clone()));
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_drag_drop(move |name| {
            let Some(ui) = weak.upgrade() else { return };
            GRAB_SNAPSHOT.with(|g| g.borrow_mut().clear());
            let mut places = CELLS.with(|c| c.borrow().clone());
            settle(
                &mut places,
                &shown_windows(&ui),
                sides(&ui),
                Some(&name),
                DIMS,
            );
            CELLS.with(|c| *c.borrow_mut() = places);
            apply_cells(&ui);
            mark_blocked(&ui);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_layout_done(move || {
            let Some(ui) = weak.upgrade() else { return };
            if LAYOUT_MOVED.get() {
                let cells = CELLS.with(|c| {
                    c.borrow()
                        .iter()
                        .map(|(n, (col, row))| (n.to_string(), [*col, *row]))
                        .collect()
                });
                save_layout(&ui, Some(cells));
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
            SPANS.with(|s| s.borrow_mut().clear());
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

    // Shuffle and repeat (the tab under the bar): shown at once, put back if Spotify says no.
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_toggle_shuffle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let on = !ui.get_np_shuffle();
            ui.set_np_shuffle(on);
            let weak = weak.clone();
            let api = api.clone();
            std::thread::spawn(move || {
                if let Err(e) = api.set_shuffle(on) {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_np_shuffle(!on);
                        ui.set_status(e.into());
                    });
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_cycle_repeat(move || {
            let Some(ui) = weak.upgrade() else { return };
            let before = ui.get_np_repeat();
            let next = (before + 1) % 3;
            ui.set_np_repeat(next);
            let weak = weak.clone();
            let api = api.clone();
            std::thread::spawn(move || {
                let mode = ["off", "context", "track"][next as usize];
                if let Err(e) = api.set_repeat(mode) {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_np_repeat(before);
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
                show_lyrics_view(&ui, false);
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
/// Fetches the playing song's lyrics (once per song) and shows them.
fn load_lyrics(ui: &Popup) {
    if !ui.get_show_lyrics() {
        return;
    }
    let Some(now) = NOW.with(|n| n.borrow().clone()) else {
        ui.set_lyrics_lines(ModelRc::default());
        ui.set_lyrics_status("Nothing is playing.".into());
        return;
    };
    let key = format!("{}\u{1f}{}", now.title, now.artist);
    if LYRICS.with(|l| l.borrow().0 == key) {
        show_lyrics_view(ui, true);
        return;
    }
    LYRICS.with(|l| *l.borrow_mut() = (key.clone(), None));
    LYRIC_SCROLL.set(0);
    ui.set_lyrics_lines(ModelRc::default());
    ui.set_lyrics_meta("".into());
    ui.set_lyrics_status("Loading…".into());
    let artist = now.artist_link.map(|a| a.1).unwrap_or(now.artist);
    let album = now.album.map(|a| a.1).unwrap_or_default();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = lyrics::fetch(&now.title, &artist, &album, now.duration_ms);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if LYRICS.with(|l| l.borrow().0 != key) {
                return; // the song changed meanwhile
            }
            match result {
                Ok(found) => {
                    LYRICS.with(|l| l.borrow_mut().1 = found);
                    show_lyrics_view(&ui, true);
                }
                Err(e) => ui.set_lyrics_status(e.into()),
            }
        });
    });
}

/// Fills the Lyrics window: synced lyrics around the line being sung, plain ones from the
/// scroll position. Only redraws when the line changes, unless `force`.
fn show_lyrics_view(ui: &Popup, force: bool) {
    if !ui.get_show_lyrics() {
        return;
    }
    LYRICS.with(|l| {
        let l = l.borrow();
        let Some(ly) = &l.1 else {
            if !l.0.is_empty() && force {
                ui.set_lyrics_lines(ModelRc::default());
                ui.set_lyrics_status("No lyrics for this song.".into());
            }
            return;
        };
        let (lines, at): (Vec<LyricLine>, i64) = if ly.synced.is_empty() {
            let from = LYRIC_SCROLL.get().min(ly.plain.len().saturating_sub(1));
            let lines = ly.plain[from..]
                .iter()
                .take(40)
                .map(|t| LyricLine {
                    text: t.as_str().into(),
                    state: 2,
                })
                .collect();
            (lines, -1 - from as i64)
        } else {
            let cur = lyrics::current_line(&ly.synced, PROGRESS.get().0);
            let start = cur.map(|c| c.saturating_sub(2)).unwrap_or(0);
            let lines = ly.synced[start..]
                .iter()
                .take(14)
                .enumerate()
                .map(|(i, (_, t))| LyricLine {
                    text: t.as_str().into(),
                    state: match cur.map(|c| (start + i).cmp(&c)) {
                        Some(std::cmp::Ordering::Less) => 0,
                        Some(std::cmp::Ordering::Equal) => 1,
                        _ => 2,
                    },
                })
                .collect();
            (lines, cur.map(|c| c as i64).unwrap_or(-1))
        };
        if !force && LYRIC_AT.get() == at {
            return;
        }
        LYRIC_AT.set(at);
        ui.set_lyrics_meta(
            if ly.synced.is_empty() {
                "not synced"
            } else {
                ""
            }
            .into(),
        );
        ui.set_lyrics_status("".into());
        ui.set_lyrics_lines(ModelRc::new(VecModel::from(lines)));
    });
}

fn load_panes(ui: &Popup, api: &Arc<Api>) {
    load_lyrics(ui);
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
            row("Lyrics window", on_off(p.lyrics_window), "lyrics_window"),
            row("Close after picking", on_off(p.close_after_pick), "close"),
            row("Open on", p.open_on_label().into(), "open_on"),
            row("Volume step", format!("{}%", p.volume_step), "volume_step"),
            (
                MenuRow {
                    kind: 2,
                    title: "Window positions".into(),
                    value: if p.cells.is_some() {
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
    let (song, queue, volume, lyrics) = PREFS.with(|p| {
        let p = p.borrow();
        (
            p.song_window,
            p.queue_window,
            p.volume_window,
            p.lyrics_window,
        )
    });
    ui.set_show_song(song);
    ui.set_show_queue(queue);
    ui.set_show_volume(volume);
    ui.set_show_lyrics(lyrics);
    apply_layout(ui);
    let focus = ui.get_active_window();
    if (focus == "song" && !song)
        || (focus == "queue" && !queue)
        || (focus == "volume" && !volume)
        || (focus == "lyrics" && !lyrics)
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
            if key == "lyrics_window" {
                load_lyrics(ui);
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
        load_lyrics(ui);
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
    ui.set_np_shuffle(pb.shuffle);
    ui.set_np_repeat(match pb.repeat.as_str() {
        "context" => 1,
        "track" => 2,
        _ => 0,
    });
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

// ---- Window layout: a grid of cells ----

const GAP: f32 = 12.0;
/// The grid windows snap to: columns and rows across the screen.
const COLS: i32 = 12;
const ROWS: i32 = 8;
const WINDOWS: [&str; 7] = [
    "bar", "song", "queue", "volume", "main", "lyrics", "settings",
];

/// Which side windows are on: Song, Queue, Volume, Lyrics.
type Sides = (bool, bool, bool, bool);

/// A window's place in the grid: column, row, columns wide, rows tall.
type Cells = (i32, i32, i32, i32);
/// The grid's size: columns and rows.
type Dims = (i32, i32);
const DIMS: Dims = (COLS, ROWS);

/// Where the grid starts on screen (px) so the windows' bounding box sits in the middle.
fn centre_offset(boxes: &[Cells], (cw, ch): (f32, f32), (sw, sh): (f32, f32)) -> (f32, f32) {
    let c0 = boxes.iter().map(|b| b.0).min().unwrap_or(0);
    let c1 = boxes.iter().map(|b| b.0 + b.2).max().unwrap_or(COLS);
    let r0 = boxes.iter().map(|b| b.1).min().unwrap_or(0);
    let r1 = boxes.iter().map(|b| b.1 + b.3).max().unwrap_or(ROWS);
    (
        ((sw - (c1 - c0) as f32 * cw) / 2.0 - c0 as f32 * cw).round(),
        ((sh - (r1 - r0) as f32 * ch) / 2.0 - r0 as f32 * ch).round(),
    )
}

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

/// How many cells a window covers. The bar is as wide as the default row above it.
fn span(sides: Sides, name: &str) -> (i32, i32) {
    SPANS
        .with(|s| s.borrow().get(name).copied())
        .unwrap_or_else(|| default_span(sides, name))
}

fn default_span(sides: Sides, name: &str) -> (i32, i32) {
    match name {
        "main" => (4, 4),
        "volume" => (1, 4),
        "bar" => (bar_cols(sides), 1),
        _ => (2, 4),
    }
}

/// The smallest and biggest a window can be resized to, in cells.
fn span_limits(name: &str) -> ((i32, i32), (i32, i32)) {
    match name {
        "main" => ((3, 3), (8, 6)),
        "volume" => ((1, 2), (2, 6)),
        "lyrics" => ((2, 2), (6, 6)),
        "bar" => ((4, 1), (COLS, 1)),
        "queue" => ((2, 2), (4, 6)),
        _ => ((2, 3), (4, 6)),
    }
}

fn bar_cols((song, queue, volume, lyrics): Sides) -> i32 {
    (4 + 2 * i32::from(song) + 2 * i32::from(queue) + i32::from(volume) + 2 * i32::from(lyrics))
        .clamp(4, COLS)
}

fn sides(ui: &Popup) -> Sides {
    (
        ui.get_show_song(),
        ui.get_show_queue(),
        ui.get_show_volume(),
        ui.get_show_lyrics(),
    )
}

/// The windows on screen right now (all of them that are on, in edit mode).
fn shown_windows(ui: &Popup) -> Vec<&'static str> {
    WINDOWS
        .into_iter()
        .filter(|n| match *n {
            "song" => ui.get_show_song(),
            "queue" => ui.get_show_queue(),
            "volume" => ui.get_show_volume(),
            "lyrics" => ui.get_show_lyrics(),
            "settings" => ui.get_settings_open() || ui.get_editing(),
            _ => true,
        })
        .collect()
}

/// The default layout: the side windows and the main one in a row with the bar under it,
/// centred in the grid (Settings right of the main window, or left of the row if no room).
fn default_cells(
    sides: Sides,
    settings: bool,
    (cols, rows): Dims,
) -> Vec<(&'static str, (i32, i32))> {
    let (song, queue, volume, lyrics) = sides;
    let row = bar_cols(sides) + if settings { 2 } else { 0 };
    let c0 = ((cols - row) / 2).max(0);
    let r0 = ((rows - 5) / 2).max(0);
    let song_c = c0;
    let queue_c = song_c + 2 * i32::from(song);
    let volume_c = queue_c + 2 * i32::from(queue);
    let main_c = volume_c + i32::from(volume);
    let lyrics_c = main_c + 4;
    let after = lyrics_c + 2 * i32::from(lyrics);
    // Settings goes at the end of the row; with no room it sits over the row's right end
    // (it opens on top, and only for a moment).
    let settings_c = if after + 2 <= cols { after } else { cols - 2 };
    vec![
        ("bar", (c0, r0 + 4)),
        ("song", (song_c, r0)),
        ("queue", (queue_c, r0)),
        ("volume", (volume_c, r0)),
        ("main", (main_c, r0)),
        ("lyrics", (lyrics_c, r0)),
        ("settings", (settings_c, r0)),
    ]
}

fn overlaps(a: Cells, b: Cells) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

/// The free place for a window of `span` closest to `want`, avoiding `taken`.
fn nearest_free(
    want: (i32, i32),
    span: (i32, i32),
    taken: &[Cells],
    (cols, rows): Dims,
) -> Option<(i32, i32)> {
    let mut best: Option<((i32, i32), i32)> = None;
    for c in 0..=(cols - span.0) {
        for r in 0..=(rows - span.1) {
            if taken.iter().any(|t| overlaps((c, r, span.0, span.1), *t)) {
                continue;
            }
            let d = (c - want.0).pow(2) + (r - want.1).pow(2);
            if best.is_none_or(|(_, bd)| d < bd) {
                best = Some(((c, r), d));
            }
        }
    }
    best.map(|(p, _)| p)
}

fn clamp_cell((c, r): (i32, i32), span: (i32, i32), (cols, rows): Dims) -> (i32, i32) {
    (
        c.clamp(0, (cols - span.0).max(0)),
        r.clamp(0, (rows - span.1).max(0)),
    )
}

/// `moved` keeps its place; every window that overlaps one already placed moves to the
/// nearest free cells (or stays, overlapping, if there's none).
fn settle(
    places: &mut HashMap<&'static str, (i32, i32)>,
    names: &[&'static str],
    sides: Sides,
    moved: Option<&str>,
    dims: Dims,
) {
    let mut order: Vec<&'static str> = Vec::new();
    if let Some(m) = moved.and_then(|m| names.iter().find(|n| **n == m)) {
        order.push(m);
    }
    for n in [
        "main", "bar", "song", "queue", "volume", "lyrics", "settings",
    ] {
        if names.contains(&n) && !order.contains(&n) {
            order.push(n);
        }
    }
    let cells = |places: &HashMap<&str, (i32, i32)>, n: &str| {
        let (c, r) = places[n];
        let (w, h) = span(sides, n);
        (c, r, w, h)
    };
    // Windows that don't overlap anything placed before them stay; the rest move.
    let mut placed: Vec<Cells> = Vec::new();
    let mut crowded = Vec::new();
    for n in &order {
        let me = cells(places, n);
        if placed.iter().any(|p| overlaps(me, *p)) {
            crowded.push(*n);
        } else {
            placed.push(me);
        }
    }
    for n in crowded {
        let me = cells(places, n);
        if let Some(spot) = nearest_free((me.0, me.1), (me.2, me.3), &placed, dims) {
            places.insert(n, spot);
        }
        placed.push(cells(places, n));
    }
}

/// Window positions and sizes on screen, from the cells.
/// Cell size and where the grid starts on screen (px).
fn geometry(ui: &Popup) -> (f32, f32, f32, f32) {
    let (cw, ch) = (
        ui.get_screen_w() / COLS as f32,
        ui.get_screen_h() / ROWS as f32,
    );
    let (ox, oy) = OFFSET.get();
    (cw, ch, ox, oy)
}

/// Puts the windows' bounding box in the middle of the screen (not while dragging).
fn centre(ui: &Popup) {
    let sides = sides(ui);
    let boxes: Vec<Cells> = CELLS.with(|c| {
        let c = c.borrow();
        shown_windows(ui)
            .into_iter()
            .filter_map(|n| {
                let (col, row) = *c.get(n)?;
                let (w, h) = span(sides, n);
                Some((col, row, w, h))
            })
            .collect()
    });
    let cell = (
        ui.get_screen_w() / COLS as f32,
        ui.get_screen_h() / ROWS as f32,
    );
    OFFSET.set(centre_offset(
        &boxes,
        cell,
        (ui.get_screen_w(), ui.get_screen_h()),
    ));
}

fn apply_cells(ui: &Popup) {
    let (cw, ch, ox, oy) = geometry(ui);
    let sides = sides(ui);
    let size = |n: &str| {
        let (w, h) = span(sides, n);
        (w as f32 * cw - GAP, h as f32 * ch - GAP)
    };
    let (w, h) = size("main");
    ui.set_main_w(w);
    ui.set_main_h(h);
    let (w, h) = size("song");
    ui.set_song_w(w);
    ui.set_song_h(h);
    let (w, h) = size("queue");
    ui.set_queue_w(w);
    ui.set_queue_h(h);
    let (w, h) = size("settings");
    ui.set_settings_w(w);
    ui.set_settings_h(h);
    let (w, h) = size("lyrics");
    ui.set_lyrics_w(w);
    ui.set_lyrics_h(h);
    let (w, h) = size("volume");
    ui.set_volume_w(w);
    ui.set_volume_h(h);
    ui.set_bar_w(size("bar").0);
    ui.set_grid_cols(COLS);
    ui.set_grid_rows(ROWS);
    ui.set_grid_x(ox);
    ui.set_grid_y(oy);
    ui.set_cell_w(cw);
    ui.set_cell_h(ch);
    CELLS.with(|c| {
        for (name, (col, row)) in c.borrow().iter() {
            set_pos(
                ui,
                name,
                (
                    ox + *col as f32 * cw + GAP / 2.0,
                    oy + *row as f32 * ch + GAP / 2.0,
                ),
            );
        }
    });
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
        "lyrics" => {
            ui.set_lyrics_x(x);
            ui.set_lyrics_y(y);
        }
        _ => {
            ui.set_settings_x(x);
            ui.set_settings_y(y);
        }
    }
}

/// Puts every window in the cells the saved layout gives it (or the default ones), moves
/// any that overlap, and centres the lot on screen.
fn place_windows(ui: &Popup, saved: Option<&BTreeMap<String, [i32; 2]>>) {
    let sides = sides(ui);
    let settings = ui.get_settings_open() || ui.get_editing();
    let dims = DIMS;
    let mut places: HashMap<&'static str, (i32, i32)> = HashMap::new();
    for (name, default) in default_cells(sides, settings, dims) {
        let want = saved
            .and_then(|l| l.get(name))
            .map(|p| (p[0], p[1]))
            .unwrap_or(default);
        places.insert(name, clamp_cell(want, span(sides, name), dims));
    }
    settle(&mut places, &shown_windows(ui), sides, None, dims);
    CELLS.with(|c| *c.borrow_mut() = places);
    centre(ui);
    apply_cells(ui);
    mark_blocked(ui);
}

fn apply_layout(ui: &Popup) {
    let (saved, spans) = PREFS.with(|p| {
        let p = p.borrow();
        (p.cells.clone(), p.spans.clone())
    });
    load_spans(spans.as_ref());
    place_windows(ui, saved.as_ref());
}

/// Saved sizes into SPANS, kept inside each window's limits.
fn load_spans(spans: Option<&BTreeMap<String, [i32; 2]>>) {
    let map = WINDOWS
        .iter()
        .filter_map(|n| {
            let [w, h] = *spans?.get(*n)?;
            let ((w0, h0), (w1, h1)) = span_limits(n);
            Some((*n, (w.clamp(w0, w1), h.clamp(h0, h1))))
        })
        .collect();
    SPANS.with(|s| *s.borrow_mut() = map);
}

/// Saves a layout (None: back to the default), with any sizes changed in edit mode.
fn save_layout(ui: &Popup, cells: Option<BTreeMap<String, [i32; 2]>>) {
    let spans = cells.as_ref().and_then(|_| {
        let s: BTreeMap<String, [i32; 2]> = SPANS.with(|s| {
            s.borrow()
                .iter()
                .map(|(n, (w, h))| (n.to_string(), [*w, *h]))
                .collect()
        });
        (!s.is_empty()).then_some(s)
    });
    PREFS.with(|p| {
        let mut p = p.borrow_mut();
        p.cells = cells;
        p.spans = spans;
        if let Err(e) = p.save() {
            ui.set_status(e.into());
        }
    });
}

/// Edit mode: a window dragged so its top-left is at (x, y) px goes to the nearest cell;
/// the windows it lands on move to the nearest free cells (worked out from where they were
/// at the grab, so they go back when it moves on). Returns its new top-left.
fn drag_to(ui: &Popup, name: &str, x: f32, y: f32) -> (f32, f32) {
    let (cw, ch, ox, oy) = geometry(ui);
    let dims = DIMS;
    let sides = sides(ui);
    let want = (
        ((x - ox - GAP / 2.0) / cw).round() as i32,
        ((y - oy - GAP / 2.0) / ch).round() as i32,
    );
    let cell = clamp_cell(want, span(sides, name), dims);
    let mut places: HashMap<&'static str, (i32, i32)> = GRAB_SNAPSHOT.with(|g| g.borrow().clone());
    if places.is_empty() {
        places = CELLS.with(|c| c.borrow().clone());
    }
    if let Some(key) = WINDOWS.iter().find(|n| **n == name) {
        places.insert(key, cell);
    }
    settle(&mut places, &shown_windows(ui), sides, Some(name), dims);
    CELLS.with(|c| *c.borrow_mut() = places);
    apply_cells(ui);
    mark_blocked(ui);
    (
        ox + cell.0 as f32 * cw + GAP / 2.0,
        oy + cell.1 as f32 * ch + GAP / 2.0,
    )
}

/// Edit mode: a window's corner handle moved (dx, dy) px since it was grabbed. Every half
/// cell of movement grows or shrinks it by a cell (within its limits and the grid); windows
/// it now covers move to the nearest free cells.
fn resize_by(ui: &Popup, name: &str, dx: f32, dy: f32) {
    let (cw, ch, _, _) = geometry(ui);
    let (steps_w, steps_h) = ((dx / cw).round() as i32, (dy / ch).round() as i32);
    if steps_w == 0 && steps_h == 0 {
        return;
    }
    let sides = sides(ui);
    let Some(key) = WINDOWS.iter().copied().find(|n| *n == name) else {
        return;
    };
    let (col, row) = CELLS.with(|c| c.borrow().get(key).copied().unwrap_or((0, 0)));
    let (w, h) = span(sides, key);
    let ((w0, h0), (w1, h1)) = span_limits(key);
    let new = (
        (w + steps_w).clamp(w0, w1.min(COLS - col)),
        (h + steps_h).clamp(h0, h1.min(ROWS - row)),
    );
    if new == (w, h) {
        return;
    }
    LAYOUT_MOVED.set(true);
    SPANS.with(|s| s.borrow_mut().insert(key, new));
    let mut places: HashMap<&'static str, (i32, i32)> = GRAB_SNAPSHOT.with(|g| g.borrow().clone());
    if places.is_empty() {
        places = CELLS.with(|c| c.borrow().clone());
    }
    places.insert(key, (col, row));
    settle(&mut places, &shown_windows(ui), sides, Some(key), DIMS);
    CELLS.with(|c| *c.borrow_mut() = places);
    apply_cells(ui);
    mark_blocked(ui);
}

/// The window nearest to `from` on its `dir` side ("left", "right", "up", "down"): the one
/// whose centre is that way, closest along that axis and then across it.
fn neighbour<'a>(from: Cells, dir: &str, all: &[(&'a str, Cells)]) -> Option<&'a str> {
    // Centres in half cells, to stay in whole numbers.
    let centre = |c: Cells| (2 * c.0 + c.2, 2 * c.1 + c.3);
    let (fx, fy) = centre(from);
    all.iter()
        .filter(|(_, c)| *c != from)
        .filter_map(|(n, c)| {
            let (x, y) = centre(*c);
            let (along, across) = match dir {
                "left" => (fx - x, y - fy),
                "right" => (x - fx, y - fy),
                "up" => (fy - y, x - fx),
                _ => (y - fy, x - fx),
            };
            (along > 0).then_some((along + 2 * across.abs(), *n))
        })
        .min_by_key(|(score, _)| *score)
        .map(|(_, n)| n)
}

/// Edit mode: outline the windows that still overlap another one.
fn mark_blocked(ui: &Popup) {
    let sides = sides(ui);
    let shown = shown_windows(ui);
    let all: Vec<(&str, Cells)> = CELLS.with(|c| {
        let c = c.borrow();
        shown
            .iter()
            .filter_map(|n| {
                let (col, row) = *c.get(n)?;
                let (w, h) = span(sides, n);
                Some((*n, (col, row, w, h)))
            })
            .collect()
    });
    let blocked = |name: &str| {
        all.iter()
            .any(|(n, a)| *n == name && all.iter().any(|(m, b)| m != n && overlaps(*a, *b)))
    };
    ui.set_bar_blocked(blocked("bar"));
    ui.set_song_blocked(blocked("song"));
    ui.set_queue_blocked(blocked("queue"));
    ui.set_volume_blocked(blocked("volume"));
    ui.set_main_blocked(blocked("main"));
    ui.set_lyrics_blocked(blocked("lyrics"));
    ui.set_settings_blocked(blocked("settings"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Sides = (true, true, true, true);

    fn cells_of(places: &HashMap<&'static str, (i32, i32)>, n: &str) -> Cells {
        let (c, r) = places[n];
        let (w, h) = span(ALL, n);
        (c, r, w, h)
    }

    fn no_overlaps(places: &HashMap<&'static str, (i32, i32)>, names: &[&'static str]) {
        for a in names {
            for b in names {
                if a != b {
                    assert!(
                        !overlaps(cells_of(places, a), cells_of(places, b)),
                        "{a} overlaps {b}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_windows_are_centred_on_screen() {
        // A 9 x 5 block starting at column 1, row 1 on a 1920 x 1040 screen (160 x 130 cells).
        let boxes = [(1, 1, 4, 4), (5, 1, 5, 4), (1, 5, 9, 1)];
        let (ox, oy) = centre_offset(&boxes, (160.0, 130.0), (1920.0, 1040.0));
        let left = ox + 160.0;
        let right = 1920.0 - (ox + 10.0 * 160.0);
        assert_eq!(left, right, "same room left and right");
        let top = oy + 130.0;
        let bottom = 1040.0 - (oy + 6.0 * 130.0);
        assert_eq!(top, bottom, "same room above and below");
    }

    #[test]
    fn the_default_layout_fits_with_settings_open() {
        // Every window on: the row is 11 wide, Settings sits over its right end.
        let d: HashMap<_, _> = default_cells(ALL, true, DIMS).into_iter().collect();
        assert!(d["settings"].0 + 2 <= COLS);
        no_overlaps(&d, &["bar", "song", "queue", "volume", "main", "lyrics"]);
        // Without lyrics there's room for Settings at the end of the row.
        let no_lyrics = (true, true, true, false);
        let d: HashMap<_, _> = default_cells(no_lyrics, true, DIMS).into_iter().collect();
        for a in ["bar", "song", "queue", "volume", "main", "settings"] {
            for b in ["bar", "song", "queue", "volume", "main", "settings"] {
                if a != b {
                    let ca = (
                        d[a].0,
                        d[a].1,
                        default_span(no_lyrics, a).0,
                        default_span(no_lyrics, a).1,
                    );
                    let cb = (
                        d[b].0,
                        d[b].1,
                        default_span(no_lyrics, b).0,
                        default_span(no_lyrics, b).1,
                    );
                    assert!(!overlaps(ca, cb), "{a} overlaps {b}");
                }
            }
        }
    }

    #[test]
    fn a_window_dropped_on_another_pushes_it_to_free_cells() {
        let dims = (COLS, ROWS);
        let mut places: HashMap<&'static str, (i32, i32)> =
            default_cells(ALL, false, dims).into_iter().collect();
        // Drop Song onto Main's cells.
        places.insert("song", (6, 1));
        let names = ["bar", "song", "queue", "volume", "main"];
        settle(&mut places, &names, ALL, Some("song"), dims);
        assert_eq!(places["song"], (6, 1), "the dropped window stays");
        no_overlaps(&places, &names);
    }

    #[test]
    fn alt_arrows_find_the_window_on_that_side() {
        let all = [
            ("song", (1, 1, 2, 4)),
            ("queue", (3, 1, 2, 4)),
            ("main", (6, 1, 4, 4)),
            ("settings", (6, 5, 2, 3)),
        ];
        let main = all[2].1;
        assert_eq!(neighbour(main, "left", &all), Some("queue"));
        assert_eq!(neighbour(all[1].1, "left", &all), Some("song"));
        assert_eq!(neighbour(main, "down", &all), Some("settings"));
        assert_eq!(neighbour(main, "right", &all), None);
    }

    #[test]
    fn sizes_stay_inside_their_limits() {
        let mut saved = BTreeMap::new();
        saved.insert("main".to_string(), [20, 1]);
        saved.insert("volume".to_string(), [2, 5]);
        load_spans(Some(&saved));
        assert_eq!(span(ALL, "main"), (8, 3));
        assert_eq!(span(ALL, "volume"), (2, 5));
        assert_eq!(
            span(ALL, "song"),
            (2, 4),
            "unchanged windows keep the default"
        );
        load_spans(None);
        assert_eq!(span(ALL, "main"), (4, 4));
    }

    #[test]
    fn nearest_free_finds_the_closest_gap() {
        let taken = [(0, 0, 4, 4)];
        assert_eq!(
            nearest_free((2, 0), (2, 4), &taken, (COLS, ROWS)),
            Some((4, 0))
        );
        assert_eq!(nearest_free((0, 0), (12, 8), &taken, (COLS, ROWS)), None);
    }
}
