# Pluck

A popup-only music manager for Linux. Press a keybind, pick a song, the popup closes and the music keeps playing in the background. Press the keybind again to close it without picking.

First source: Spotify (needs **Spotify Premium**, the API only lets Premium accounts control playback).

## How it works

- `pluck` is a short-lived popup (Rust + Slint, software renderer, ~37 MB while open, 0 MB when closed).
- Audio comes from **librespot**, a small Spotify Connect player running as a user service (`pluck-player`). Pluck tells Spotify to play on it, or on whatever device is already active (phone, desktop app).
- Spotify login uses PKCE (no client secret). The token is stored in `~/.config/pluck/token.json` (mode 0600).

## Keys

| Key | Does |
|---|---|
| (bar only) Enter / Up / Down | open the windows above the bar (hovering the bar does too) |
| (bar only) Space | play / pause |
| type | search songs, artists and albums |
| Tab / Shift+Tab | Songs / Artists / Albums (while searching), the song source: Recent / Playlists / Liked (search empty) |
| Up / Down, PgUp / PgDn | move |
| Enter | play a song (keeps going through the album / playlist), open a playlist, album or artist |
| Right | open the selected playlist, album or artist (search empty) |
| Ctrl+Enter | play the whole playlist, album or artist (selected or open) |
| Shift+Enter | add a song to the queue |
| type (in a list you opened) | filter it |
| Esc / Left / Backspace | back out (Esc closes at the top level) |
| Ctrl+L | Song window: like, add to a playlist, go to album / artist |
| Ctrl+Q | Queue window: Enter skips ahead to that song |
| Ctrl+, | Settings window (the gear in the bar): Enter changes the selected one |
| (in a side window) Up / Down, Enter, Esc | move, pick, back to the main window (typing also goes back and searches) |
| Ctrl+Up / Ctrl+Down | volume ±5 % or ±10 % (Settings; also Up / Down in the Volume window, or scroll over it) |
| Ctrl+Space | play / pause |
| Ctrl+Left / Ctrl+Right | previous / next |
| Esc | close |

## The bar and the windows

The keybind opens only a bar: play/pause, the song, its time, and a gear for Settings, with a small tab under its middle for previous / next (it grows out of the bar, no gap). Hovering the bar (or Enter) opens a row of windows above it, all on one 12px gap like tiled windows:

- **Song**: the playing song's cover. Like it, add it to one of your playlists, or open its album or artist in the main window.
- **Queue**: what plays next. Enter skips ahead to that song.
- **Volume**: a slim bar that fills from the bottom in the cover's colour. Click or drag to set it, scroll over it (or Up / Down) to step it.
- **Main**: search, the Recent / Playlists / Liked tabs, and the list.
- **Settings** (right of the main window, from the gear or Ctrl+,).

The window with the keyboard has a lighter border; click a window to give it the keyboard. Clicking the empty area around the windows closes Pluck.

Settings (saved in `~/.config/pluck/settings.json`): what the keybind opens (the bar, or everything), which side windows to show (Song, Queue, Volume), close after picking a song, which source to open on (Recent, Playlists, Liked or the last one used), the volume step, and window positions.

**Window positions** opens edit mode: drag any window (the bar too) anywhere on the screen. A dragged window snaps to the other windows' edges (lined up, or one 12px gap away) and to the screen's centre lines when close, otherwise to a 4px grid. Windows can't overlap: dragging one into others pushes them out of its way (the shortest way, one 12px gap off, and they push the ones they hit in turn); they slide back when you drag away again. If a push runs into the screen edge and windows still crowd, they get a red outline, and on drop the others move to free spots. A saved layout that overlaps is untangled when Pluck opens. Done (or Enter) keeps the layout, Cancel (or Esc) puts the windows back, Reset goes back to the default centred row. Pluck's window covers the screen (it asks niri for the output's size and where it was placed, and shrinks to stay below a top bar), and the empty part is see-through.

The look follows a shadcn-style dark theme (DM Sans, Geist Mono for times, neutral greys, 16px radius); the accent comes from the playing song's cover.

The window is see-through around the bar and windows, which needs a patched softbuffer (`vendor/softbuffer`, see `PLUCK-PATCH.md` there) and a niri rule without niri's own corners, shadow and blur (below).

An artist opens into their albums and singles (Spotify removed the artist top-tracks endpoint); Ctrl+Enter on an artist plays Spotify's artist mix.

## Setup

1. `sudo pacman -S librespot`
2. Make a Spotify app at https://developer.spotify.com/dashboard
   - Redirect URI: `http://127.0.0.1:8898/callback`
   - API: Web API
3. Put its Client ID in `~/.config/pluck/config.toml`:
   ```toml
   client_id = "..."
   # port = 8898          # must match the redirect URI
   # device_name = "pluck" # librespot name to use when nothing is playing
   ```
4. `cargo build --release && install -Dm755 target/release/pluck ~/.local/bin/pluck`
5. `pluck login`
6. Log librespot in once, then run it as a service:
   ```sh
   librespot --name pluck --cache ~/.cache/pluck/librespot --enable-oauth --backend pulseaudio
   # log in in the browser, wait for "Authenticated", then Ctrl+C
   install -Dm644 systemd/pluck-player.service ~/.config/systemd/user/pluck-player.service
   systemctl --user enable --now pluck-player
   ```
7. niri: bind a key to `pluck` and make it float:
   ```kdl
   binds { Mod+U repeat=false { spawn "pluck"; } }
   window-rule {
       match app-id="^pluck$"
       open-floating true
       open-focused true
       // the window covers the output; Pluck places its own windows inside it
       default-floating-position x=0 y=0 relative-to="top-left"
       geometry-corner-radius 0
       clip-to-geometry false
       focus-ring { off; }
       border { off; }
       shadow { off; }
       opacity 1.0   // some setups dim unfocused windows
       // no blur, noise or saturation behind the see-through area, or it shows as a box
       background-effect { xray false; blur false; noise 0; saturation 1; }
   }
   ```

`pluck status` shows whether you're logged in and which players Spotify can see.

For development, `pluck api GET /me/player [key=value ...] [body=JSON]` sends any Web API call with your login and prints the JSON.

## Spotify API limits (dev-mode apps, since Feb 2026)

Owner needs Premium, max 5 users per app, search returns at most 10 results per type, an artist's albums at most 10 per page.

## License

MIT, see `LICENSE`. Bundled parts keep their own licenses:

- `vendor/softbuffer`: softbuffer 0.4.8 (MIT or Apache-2.0) with a 2-line patch, see `vendor/softbuffer/PLUCK-PATCH.md`.
- `ui/fonts`: DM Sans and Geist Mono, static instances made from the Google Fonts variable fonts (SIL Open Font License, `ui/fonts/OFL-DMSans.txt`, `ui/fonts/OFL-GeistMono.txt`).
- Icons: paths from [Lucide](https://lucide.dev) (ISC).

Pluck isn't affiliated with Spotify. It uses Spotify's Web API with your own developer app, and plays through [librespot](https://github.com/librespot-org/librespot).

