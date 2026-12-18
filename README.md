# frigga-m

Configure Frigga M1/M2 USB temperature loggers without the vendor's
Windows/macOS app.

- `frigga`: Rust CLI and full-screen TUI.
- Web page (Chrome/Edge, WebHID): https://charlieh0tel.github.io/frigga-m/
- [PROTOCOL.md](PROTOCOL.md): the USB protocol, for writing your own.
- `old/frigga.py`: earlier Python CLI, standard library only.

Tested on one M2D (`M2D#V1#1`).  Other M1/M2 models share the protocol
but have different settings; see PROTOCOL.md.  Unofficial; not
affiliated with Frigga.

## Install

Binaries for Linux, macOS and Windows are attached to each
[release](https://github.com/charlieh0tel/frigga-m/releases).  Or build:

```
cargo build --release
```

Needs libudev headers on Linux (`libudev-dev` on Debian/Ubuntu).

## Linux permissions

The logger's HID node is root-only by default.  Install the udev rule:

```
sudo cp udev/70-frigga.rules /etc/udev/rules.d/
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=hidraw
```

Then replug the logger.  The web page needs this too.

## Use

```
frigga                       # show every setting
frigga settings              # list setting names and accepted values
frigga get interval alarm
frigga set interval=10m start-delay=1h alarm=2..8
frigga set alarm=35.6F..46.4F shipment-id='Lot 42'
frigga -F set alarm=35.6..46.4   # bare temperatures in Fahrenheit
frigga set alarm2=off
frigga sync-time --tz -08:00 # set clock and zone from this computer
frigga tui
frigga status --json
frigga raw 'AT+GETSN:'
```

`set` checks values, writes them, reads them back, and fails if the
logger disagrees.

Temperatures are shown in Celsius, and a bare typed number is Celsius;
`-F` (`--fahrenheit`) switches both to Fahrenheit.  A `C` or `F`
suffix always wins.

Each alarm (`alarm`, `alarm2`, `alarm3`, and `humidity-alarm` on
humidity models) is `off` or a range `LOW..HIGH`, low below high.  The
logger has no on/off switch: off is both limits 0, as the vendor's
report treats it.

With several loggers attached, pick one with `--device` (or
`$FRIGGA_DEVICE`): its serial number, e.g. `M5010282`, or its HID path.

TUI keys: Up/Down move, Enter edit (choices cycle), `u` undo, `t` sync
clock, `w` write, `r` reload, `q` quit.

![frigga tui showing an M2D's settings](docs/img/tui.png)

`frigga action restore|reset|format|reboot|bootmode --yes` sends the
vendor's device actions.  Untested; see PROTOCOL.md.

## Web page

Served from `docs/` by GitHub Pages.  Plain HTML/JS, no build step.

![Web page connected to a logger, alarm 2 off](docs/img/web.png)

To run locally:

```
python3 -m http.server --directory docs 8000
```

and open http://localhost:8000/ in Chrome.

Only one program should talk to the logger at a time: replies are not
tagged, so two at once get each other's.  On Linux `frigga` locks the
device, so a second copy fails with "in use"; the web page cannot take
that lock, so disconnect it before using `frigga`.

## Development

```
cargo +nightly fmt
cargo clippy --all-targets
cargo test
node --test tests/web/*.test.mjs
```

The Rust tests run against a fake logger (`src/transport/fake.rs`), and
the web tests against a mock (`tests/web/mock-hid.js`); neither needs
hardware.  `tests/web/mock.html` runs the real page against the mock in
a browser: serve the repo root with `python3 -m http.server 8000` and
open http://localhost:8000/tests/web/mock.html.

Keep `old/frigga.py` and `docs/` in step with the Rust settings table.
See [RELEASING.md](RELEASING.md) for cutting a release.

`cal/` holds a calibration certificate as the logger ships it.

## License

MIT OR Apache-2.0, at your option.
