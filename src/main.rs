mod auth;
mod config;
mod lyrics;
mod settings;
mod spotify;
mod ui;

slint::include_modules!();

use config::Config;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;

const HELP: &str = "pluck — popup music picker

usage:
  pluck           open the popup (run it again to close it)
  pluck login     log in to Spotify in your browser
  pluck logout    forget the Spotify login
  pluck status    show login and available players";

fn main() {
    let arg = std::env::args().nth(1);
    let code = match arg.as_deref() {
        None => popup(),
        Some("login") => cli(|| {
            let cfg = Config::load()?;
            auth::login(&cfg)?;
            println!("Logged in. Press your keybind (or run `pluck`) to open the popup.");
            Ok(())
        }),
        Some("logout") => cli(|| {
            auth::logout()?;
            println!("Logged out.");
            Ok(())
        }),
        Some("status") => cli(status),
        // Developer helper: pluck api GET /me/player [key=value ...] [body=JSON]
        Some("api") => cli(raw_api),
        Some("-h" | "--help" | "help") => {
            println!("{HELP}");
            0
        }
        Some(other) => {
            eprintln!("unknown command: {other}\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}

fn cli(f: impl FnOnce() -> Result<(), String>) -> i32 {
    match f() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("pluck: {e}");
            1
        }
    }
}

fn status() -> Result<(), String> {
    let cfg = Config::load()?;
    let api = spotify::Api::new(cfg)?;
    let devices = api.devices_summary()?;
    println!("Logged in.");
    if devices.is_empty() {
        println!("No players online. Start one: systemctl --user start pluck-player");
    } else {
        println!("Players: {}", devices.join(", "));
    }
    Ok(())
}

fn raw_api() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let [method, path, rest @ ..] = args.as_slice() else {
        return Err("usage: pluck api METHOD /path [key=value ...]".into());
    };
    let mut query: Vec<(&str, &str)> = rest.iter().filter_map(|kv| kv.split_once('=')).collect();
    // body={"json":...} is sent as the request body instead of a query parameter.
    let body = match query.iter().position(|(k, _)| *k == "body") {
        Some(i) => Some(serde_json::from_str(query.remove(i).1).map_err(|e| format!("body: {e}"))?),
        None => None,
    };
    let api = spotify::Api::new(Config::load()?)?;
    let v = api.raw(method, path, &query, body)?;
    println!(
        "{}",
        v.map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
            .unwrap_or_default()
    );
    Ok(())
}

fn popup() -> i32 {
    // A second launch closes the open popup instead of stacking another one,
    // so one keybind both opens and closes it.
    let sock = config::socket_path();
    if let Ok(mut s) = UnixStream::connect(&sock) {
        let _ = s.write_all(b"close");
        return 0;
    }
    let _ = std::fs::remove_file(&sock);
    if let Ok(listener) = UnixListener::bind(&sock) {
        std::thread::spawn(move || {
            if listener.incoming().next().is_some() {
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            }
        });
    }

    // The software renderer uses ~25 MB; the GPU renderer pulls in the GL driver (~330 MB).
    // SLINT_BACKEND still overrides this for testing.
    if std::env::var_os("SLINT_BACKEND").is_none() {
        let _ = slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            // See-through window so the dock can float beside the panel (needs the patched
            // softbuffer in vendor/, which sends alpha to Wayland).
            .with_winit_window_attributes_hook(|attrs| attrs.with_transparent(true))
            .select();
    }
    let api = Config::load().and_then(spotify::Api::new).map(Arc::new);
    let result = ui::run(api);
    let _ = std::fs::remove_file(&sock);
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("pluck: {e}");
            1
        }
    }
}
