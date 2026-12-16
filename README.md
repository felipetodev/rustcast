# RustCast

A desktop app, written in Rust, to watch web video on your TV. Open a site in the
built-in browser (Twitch, Kick, any page with a video player), let RustCast spot
the stream, pick a TV on your network and send it there.

- **Finds TVs on the local network**: Google Cast devices (Chromecast, Google TV,
  Android TV) through mDNS, and DLNA/UPnP renderers (Samsung, LG, Sony…) through SSDP.
- **Detects the video a page is playing**: HLS, DASH and plain video files, in any
  frame of the page.
- **Plays it on the TV in a format that TV understands**: HLS as-is for Chromecast;
  a continuous MPEG-TS stream for DLNA TVs, which rarely support HLS.
- **Favorites** for the sites you visit most.

## Requirements

- macOS with the Xcode command line tools
- [Rust](https://www.rust-lang.org/) 1.92 or newer (`brew install rust` or rustup)
- The Tauri CLI: `cargo install tauri-cli --locked`

## Running

```sh
cargo tauri dev          # run in development
cargo tauri build        # build RustCast.app and a .dmg into src-tauri/target/release/bundle
```

`rustcast <address>` opens a page (or a direct `.m3u8`/`.mp4` link) at startup.

The first time you cast, the TV may ask whether to allow the connection: accept it
on the TV. macOS will also ask to let RustCast find devices on your local network.

The bundle is ad-hoc signed (`signingIdentity: "-"`). macOS only grants local
network access to a properly signed app, so an unsigned build finds no TVs. If the
list stays empty, check System Settings → Privacy & Security → Local Network, and
run with `RUSTCAST_DEBUG=1` to log why a search failed.

## How it works

```
 site ──► embedded browser ──► injected script reports stream URLs
                                        │
 TV ◄── Cast / DLNA commands ◄── RustCast ──► relay (HTTP server on your LAN)
  └───────────── fetches the stream from the relay ──────────────┘
```

TVs download the video themselves, but sites usually only serve it to their own
page. So the TV is pointed at a small relay inside RustCast, which requests the
stream with the headers the site expects (Referer, Origin, cookies, User-Agent).
The computer therefore has to stay awake, with RustCast open, while you watch.

| Path | What it does |
| --- | --- |
| `src-tauri/src/discovery.rs` | mDNS and SSDP discovery |
| `src-tauri/src/cast.rs` | Google Cast v2 sender (TLS + protobuf) |
| `src-tauri/src/dlna.rs` | DLNA control point (SOAP) |
| `src-tauri/src/proxy.rs`, `hls.rs` | The relay: header injection, HLS rewriting, HLS → continuous stream |
| `src-tauri/src/browser.rs`, `inject.js` | Embedded browser and stream detection |
| `src-tauri/src/media.rs`, `favorites.rs`, `commands.rs` | Detected videos, favorites, app commands |
| `ui/` | The interface (plain HTML/CSS/JS, no build step) |

Pages opened in the embedded browser are treated as untrusted: the only thing
they can tell the app is "this page loaded this stream URL".

## Testing

```sh
cd src-tauri
cargo test                                             # unit and integration tests
cargo test scan_network -- --ignored --nocapture       # list the TVs on your network
cargo test play_on_tv -- --ignored --nocapture         # play a test stream on a real TV
```

Set `RUSTCAST_DEBUG=1` to log what the TV requests from the relay.

## Limitations

- DRM-protected video (Netflix, Disney+, etc.) cannot be cast.
- On DLNA TVs, HLS streams play as a continuous stream: no seeking, and streams
  with AES-encrypted segments or separate audio tracks are not supported yet.
- DASH streams are only supported on Chromecast.
- AirPlay and Roku are not supported.
