# Raspberry Dashboard

A dashboard for my Raspberry Pi 3B+ connected to a screen.

Widgets:
- Clock (screensaver-style, repositions every 5s)
- Snapcast now-playing (auto-switches when a stream is playing)
- Home Assistant sensors (displays sensor readings with plain cards and gauges)
- Daily Verse (Bible verse of the day from BibleGateway, fetched once per day)
- Quotes (random user-configured quotes, picked fresh each time the widget is shown)
- Weather (current conditions and forecast from a Home Assistant weather entity)
- YouTube (plays videos shared from a phone)

TAB cycles through enabled widgets, q quits. Widgets that require configuration (Snapcast, Home Assistant, Daily Verse, Quotes, Weather) are excluded from the cycle when not configured. An optional auto-cycle timer advances to the next widget every N seconds.

## Build

```bash
cargo build          # Local dev build
cargo run            # Run locally
cargo fmt            # Format
cargo clippy --all-targets --all-features -- -D warnings  # Lint
cargo test           # Run tests
```

Cross-compile for Pi:
```bash
cross build --target aarch64-unknown-linux-gnu --no-default-features --features backend-linuxkms-noseat --release
```

## Configuration

- `DASHBOARD_CONFIG` — Path to config file (default: `config.toml`)
- `HOMEASSISTANT_TOKEN` — Home Assistant long-lived access token (required for the Home Assistant and Weather widgets)
- `DASHBOARD_REMOTE_TOKEN` — Shared bearer token required to enable the `[remote_control]` HTTP server; every request must include `Authorization: Bearer <token>`

### Config file

Optional TOML config file. See [config.toml.example](config.toml.example) for all options.

Key sections:
- `widget_cycle_secs` — auto-cycle interval in seconds (optional; TAB resets the timer)
- `[snapcast]` — Snapcast server `host` address (e.g. `"127.0.0.1:1705"`); enables the now-playing widget
- `[homeassistant]` — Home Assistant URL, poll interval, and sensor list (supports plain cards and gauges); requires `HOMEASSISTANT_TOKEN`
- `[daily_verse]` — enables the Daily Verse widget; optionally set `versions` to an ordered list of BibleGateway translations (e.g. `["NGU-DE", "SCH2000"]`); the widget uses the first one that returns a verse (default: `["NGU-DE", "SCH2000"]`)
- `[[quotes.items]]` — list of quotes for the Quotes widget; each entry has a `text` and an optional `source`
- `[youtube]` — enables the YouTube widget: `max_height` (default: 720), `audio_device` (default: `"auto"`) and `hwdec` (default: `"no"`); see [YouTube](#youtube)
- `[weather]` — Home Assistant weather entity URL, entity ID, poll interval, forecast days (default: 5), and forecast type (`"daily"`, `"hourly"`, or `"twice_daily"`); requires `HOMEASSISTANT_TOKEN`
- `[remote_control]` — enables an HTTP server (`listen` address) so Home Assistant (or anything else) can switch widgets and blank/unblank the screen. Endpoints: `POST /widget/<name>`, `POST /blank/{on,off,toggle}`, plus `GET /blank` and `POST /blank` with body `{"blanked": bool}` for use with HA's `switch.rest` platform (surfaces the blank state as a real switch entity). Requires `DASHBOARD_REMOTE_TOKEN` to be set (the section is ignored otherwise). See [config.toml.example](config.toml.example) for matching HA YAML

## YouTube

Build with the `youtube` feature, and add `[youtube]` and `[remote_control]` to the config file.

On the Pi:
- Install `mpv` and `nodejs` (version 20 or newer). Without a JavaScript runtime, YouTube may only offer 480p or stop working.
- Use a current [yt-dlp](https://github.com/yt-dlp/yt-dlp/releases); the Arch Linux ARM package can be too old. Install the official `yt-dlp_linux_aarch64` as `/usr/local/bin/yt-dlp` and update it regularly with `sudo yt-dlp -U`.
- Put `--js-runtimes node` in `/etc/yt-dlp.conf`.

Send `POST /youtube/play` with `Authorization: Bearer <token>`, `Content-Type: application/json` and body `{"url": "<shared text>"}`. Any app that can send this from the share menu works. The token is sent unencrypted, so do not expose the port to the internet.

Escape, TAB or blanking the screen stops the video. Auto-cycle and Snapcast do not interrupt it.

## Deployment

Copy the binary to `/home/alarm/raspberry-dashboard` and install the systemd unit:
```bash
sudo cp raspberry-dashboard.service /etc/systemd/system/
sudo systemctl enable --now raspberry-dashboard
```

Configure the Snapcast host and other settings in the config file pointed to by `DASHBOARD_CONFIG`.

## Screenshots

![Clock widget](./images/clock-widget.png)

![Snapcast widget](./images/snapcast-widget.png)

![Home Assistant widget](./images/homeassistant-widget.png)

![Weather widget](./images/weather-widget.png)
