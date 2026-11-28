# Pluck's patch to softbuffer 0.4.8

Copied unchanged from crates.io except one thing: `src/backends/wayland/buffer.rs` creates its
`wl_shm` buffers as `Argb8888` instead of `Xrgb8888` (2 lines).

Slint's software renderer already writes premultiplied alpha into the top byte of each pixel;
with `Xrgb8888` the compositor ignores it, so a window with a transparent background shows black.
Pluck needs transparency for the floating dock next to its main panel.

Opaque pixels have alpha 255, so nothing changes for fully opaque windows.
When Slint moves to a softbuffer with alpha support, drop this folder and the `[patch.crates-io]`
entry in `Cargo.toml`.
