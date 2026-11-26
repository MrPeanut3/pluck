//! The popup: connects the Slint window to the Spotify API on worker threads.

use crate::spotify::{Action, Api, Item, Playback, fmt_time};
use crate::{Popup, Row};
use image::RgbaImage;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

type Pixels = SharedPixelBuffer<Rgba8Pixel>;

/// Bumped every time the list changes, so late results for an old list are dropped.
static LIST_GEN: AtomicU64 = AtomicU64::new(0);
static ART_CACHE: OnceLock<Mutex<HashMap<String, Pixels>>> = OnceLock::new();

thread_local! {
    static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
    static PROGRESS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

pub fn run(api: Result<Arc<Api>, String>) -> Result<(), slint::PlatformError> {
    let ui = Popup::new()?;
    // Needs the backend to exist, and must happen before the window is shown.
    let _ = slint::set_xdg_app_id("pluck");
    let api = match api {
        Ok(api) => api,
        Err(msg) => {
            ui.set_status(msg.into());
            ui.on_dismiss(|| {
                let _ = slint::quit_event_loop();
            });
            return ui.run();
        }
    };

    ui.on_dismiss(|| {
        let _ = slint::quit_event_loop();
    });

    // Search as you type (debounced); empty query shows the current tab.
    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_query_edited(move |text| {
            let generation = LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            let text = text.trim().to_string();
            let Some(ui) = weak.upgrade() else { return };
            if text.is_empty() {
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
                show_items(&weak, generation, result);
            });
        });
    }

    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_switch_tab(move |tab| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_tab() == tab && ui.get_rows().row_count() > 0 {
                return;
            }
            ui.set_tab(tab);
            load_tab(&ui, &api, tab);
        });
    }

    {
        let weak = ui.as_weak();
        let api = api.clone();
        ui.on_activate(move |index, queue| {
            let Some(action) =
                ACTIONS.with(|a| a.borrow().get(index.max(0) as usize).cloned())
            else {
                return;
            };
            let weak = weak.clone();
            let api = api.clone();
            set_loading(&weak, true);
            std::thread::spawn(move || {
                let result = match (&action, queue) {
                    (Action::Track { uri, .. }, true) => api.queue(uri).map(|_| "Added to queue"),
                    (Action::Context(_), true) => Err("Only songs can be queued.".into()),
                    _ => api.play(&action).map(|_| ""),
                };
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_loading(false);
                    match result {
                        // Picked a song: done, get out of the way.
                        Ok("") => {
                            let _ = slint::quit_event_loop();
                        }
                        Ok(msg) => ui.set_status(msg.into()),
                        Err(e) => ui.set_status(e.into()),
                    }
                });
            });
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
        timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_np_playing() {
                return;
            }
            let (pos, dur) = PROGRESS.get();
            let pos = (pos + 1000).min(dur);
            PROGRESS.set((pos, dur));
            show_progress(&ui, pos, dur);
        });
    }

    load_tab(&ui, &api, 0);
    {
        let weak = ui.as_weak();
        let api = api.clone();
        std::thread::spawn(move || refresh_playback(&weak, &api));
    }

    ui.run()
}

fn load_tab(ui: &Popup, api: &Arc<Api>, tab: i32) {
    let generation = LIST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    ui.set_loading(true);
    let weak = ui.as_weak();
    let api = api.clone();
    std::thread::spawn(move || {
        let result = if tab == 1 { api.playlists() } else { api.recent() };
        show_items(&weak, generation, result);
    });
}

fn set_loading(weak: &slint::Weak<Popup>, on: bool) {
    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_loading(on));
}

fn show_items(weak: &slint::Weak<Popup>, generation: u64, result: Result<Vec<Item>, String>) {
    let items = match result {
        Ok(items) => items,
        Err(e) => {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_loading(false);
                ui.set_status(e.into());
            });
            return;
        }
    };
    let urls: Vec<Option<String>> = items.iter().map(|i| i.art_url.clone()).collect();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if LIST_GEN.load(Ordering::SeqCst) != generation {
            return;
        }
        let rows: Vec<Row> = items
            .iter()
            .map(|i| Row {
                title: i.title.as_str().into(),
                subtitle: i.subtitle.as_str().into(),
                meta: i.meta.as_str().into(),
                art: cached_art(i.art_url.as_deref()).map(|p| Image::from_rgba8(p)).unwrap_or_default(),
                has_art: cached_art(i.art_url.as_deref()).is_some(),
                kind: match &i.action {
                    Action::Track { .. } => 0,
                    Action::Context(c) if c == "spotify:collection" => 2,
                    Action::Context(_) => 1,
                },
            })
            .collect();
        let empty = rows.is_empty();
        ACTIONS.with(|a| *a.borrow_mut() = items.into_iter().map(|i| i.action).collect());
        ui.set_rows(ModelRc::new(VecModel::from(rows)));
        ui.invoke_reset_scroll();
        ui.set_loading(false);
        ui.set_status(if empty { "Nothing here.".into() } else { "".into() });
    });
    load_row_art(weak.clone(), generation, urls);
}

fn cached_art(url: Option<&str>) -> Option<Pixels> {
    let cache = ART_CACHE.get_or_init(Default::default).lock().ok()?;
    cache.get(url?).cloned()
}

/// Fetch row covers with a few worker threads, filling rows in as they arrive.
fn load_row_art(weak: slint::Weak<Popup>, generation: u64, urls: Vec<Option<String>>) {
    let urls = Arc::new(urls);
    let next = Arc::new(AtomicUsize::new(0));
    for _ in 0..4 {
        let (weak, urls, next) = (weak.clone(), urls.clone(), next.clone());
        std::thread::spawn(move || {
            let agent = crate::spotify::agent();
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= urls.len() || LIST_GEN.load(Ordering::SeqCst) != generation {
                    return;
                }
                let Some(url) = urls[i].as_deref() else { continue };
                if cached_art(Some(url)).is_some() {
                    continue;
                }
                let Some(img) = fetch_image(&agent, url) else { continue };
                let pixels = to_pixels(&image::imageops::resize(
                    &img,
                    80,
                    80,
                    image::imageops::FilterType::Triangle,
                ));
                if let Ok(mut c) = ART_CACHE.get_or_init(Default::default).lock() {
                    c.insert(url.to_string(), pixels.clone());
                }
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if LIST_GEN.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let rows = ui.get_rows();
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

fn refresh_playback(weak: &slint::Weak<Popup>, api: &Api) {
    let pb = match api.playback() {
        Ok(pb) => pb,
        Err(e) => {
            let _ = weak.upgrade_in_event_loop(move |ui| ui.set_status(e.into()));
            return;
        }
    };
    let Some(pb) = pb else {
        let _ = weak.upgrade_in_event_loop(|ui| ui.set_np_visible(false));
        return;
    };
    let cover = pb.art_url.as_deref().and_then(|u| fetch_image(&crate::spotify::agent(), u));
    let art = cover.as_ref().map(|c| {
        to_pixels(&image::imageops::resize(c, 112, 112, image::imageops::FilterType::Triangle))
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
    ui.set_np_visible(true);
    ui.set_np_title(pb.title.into());
    ui.set_np_artist(pb.artist.into());
    ui.set_np_device(pb.device.into());
    ui.set_np_playing(pb.is_playing);
    ui.set_has_np_art(art.is_some());
    if let Some(art) = art {
        ui.set_np_art(Image::from_rgba8(art));
    }
    ui.set_has_glow(glow.is_some());
    if let Some(glow) = glow {
        ui.set_glow(Image::from_rgba8(glow));
    }
    if let Some((r, g, b)) = accent {
        ui.set_accent(slint::Color::from_rgb_u8(r, g, b));
    }
    PROGRESS.set((pb.progress_ms, pb.duration_ms));
    show_progress(ui, pb.progress_ms, pb.duration_ms);
}

fn show_progress(ui: &Popup, pos: u64, dur: u64) {
    ui.set_np_progress(if dur > 0 { pos as f32 / dur as f32 } else { 0.0 });
    ui.set_np_time(format!("{} / {}", fmt_time(pos), fmt_time(dur)).into());
}

fn fetch_image(agent: &ureq::Agent, url: &str) -> Option<RgbaImage> {
    let resp = agent.get(url).call().ok()?;
    let mut bytes = Vec::new();
    resp.into_reader().take(5_000_000).read_to_end(&mut bytes).ok()?;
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
        let (pr, pg, pb) = (p[0] as f32 / 255.0, p[1] as f32 / 255.0, p[2] as f32 / 255.0);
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
