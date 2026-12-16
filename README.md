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

## Install

With [Homebrew](https://brew.sh):

```sh
brew install --cask felipetodev/tap/rustcast
```

Or by hand:

1. Download the latest `RustCast_…_aarch64.dmg` from [Releases](https://github.com/felipetodev/rustcast/releases/latest).
2. Open it and drag **RustCast** to Applications.
3. RustCast is not notarized by Apple, so clear the download flag once (Homebrew does this for you):
   `xattr -dr com.apple.quarantine /Applications/RustCast.app`
4. Open it, allow access to the local network, open a site, play the video and press **Transmitir**.

Requires macOS 11 or later on Apple Silicon.

## Build from source

Needs the Xcode command line tools and [Rust](https://www.rust-lang.org/) 1.92 or
newer (`brew install rust` or rustup).

```sh
git clone https://github.com/felipetodev/rustcast && cd rustcast
cargo install tauri-cli --locked
cargo tauri build        # RustCast.app and a .dmg in src-tauri/target/release/bundle
cargo tauri dev          # or run it in development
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

## Limitations

- DRM-protected video (Netflix, Disney+, etc.) cannot be cast.
- On DLNA TVs, HLS streams play as a continuous stream: no seeking, and streams
  with AES-encrypted segments or separate audio tracks are not supported yet.
- DASH streams are only supported on Chromecast.
- AirPlay and Roku are not supported.
