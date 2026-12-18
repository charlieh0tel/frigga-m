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
frigga get interval high-temp
frigga set interval=10m start-delay=1h high-temp=8 low-temp=2
frigga set high-temp=46.4F shipment-id='Lot 42'
frigga sync-time --tz -08:00 # set clock and zone from this computer
frigga tui
frigga status --json
frigga raw 'AT+GETSN:'
```

`set` checks values, writes them, reads them back, and fails if the
logger disagrees.  Temperatures without a suffix are Celsius.

With several loggers attached, pick one with `--device` (or
`$FRIGGA_DEVICE`): its serial number, e.g. `M5010282`, or its HID path.

TUI keys: Up/Down move, Enter edit (choices cycle), `u` undo, `t` sync
clock, `w` write, `r` reload, `q` quit.

`frigga action restore|reset|format|reboot|bootmode --yes` sends the
vendor's device actions.  Untested; see PROTOCOL.md.

## Web page

Served from `docs/` by GitHub Pages.  Plain HTML/JS, no build step.  To
run locally:

```
python3 -m http.server --directory docs 8000
```

and open http://localhost:8000/ in Chrome.  Only one program can talk to
the logger at a time.

## Development

```
cargo +nightly fmt
cargo clippy --all-targets
cargo test
```

Keep `old/frigga.py` and `docs/` in step with the Rust settings table.

`cal/` holds a calibration certificate as the logger ships it.

## License

MIT OR Apache-2.0, at your option.
