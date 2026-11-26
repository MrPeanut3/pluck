# Pluck

A popup-only music manager for Linux. Press a keybind, pick a song, the popup closes and the music keeps playing in the background. Press the keybind again to close it without picking.

First source: Spotify (needs **Spotify Premium**, the API only lets Premium accounts control playback).

## How it works

- `pluck` is a short-lived popup (Rust + Slint, software renderer, ~26 MB while open, 0 MB when closed).
- Audio comes from **librespot**, a small Spotify Connect player running as a user service (`pluck-player`). Pluck tells Spotify to play on it, or on whatever device is already active (phone, desktop app).
- Spotify login uses PKCE (no client secret). The token is stored in `~/.config/pluck/token.json` (mode 0600).

## Keys

| Key | Does |
|---|---|
| type | search songs |
| Up / Down, PgUp / PgDn | move |
| Enter | play a song (keeps going through the album / playlist), open a playlist |
| Right | open the selected playlist |
| Ctrl+Enter | play the whole playlist (selected or open) |
| Shift+Enter | add a song to the queue |
| type (in a playlist) | filter its songs |
| Esc / Left / Backspace | back out of a playlist (Esc closes at the top level) |
| Tab | Recent / Playlists (when the search is empty) |
| Ctrl+Space | play / pause |
| Ctrl+Left / Ctrl+Right | previous / next |
| Esc | close |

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
       geometry-corner-radius 18
       clip-to-geometry true
   }
   ```

`pluck status` shows whether you're logged in and which players Spotify can see.

## Spotify API limits (dev-mode apps, since Feb 2026)

Owner needs Premium, max 5 users per app, search returns at most 10 results.
