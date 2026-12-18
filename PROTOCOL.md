# Frigga M2 USB logger: protocol

Configuration protocol of the Frigga M1/M2 USB temperature loggers.

Derived from Frigga Data Center 1.4.4 (Windows) and checked against one
logger: `M2D#V1#1`, serial `M5010282`.  "Verified" means observed on
that logger; everything else is from vendor code.  Unofficial; not
affiliated with Frigga.

## Device

- USB `28e9:0277`, GigaDevice "GD32 Composite HID MSC", full speed.
- Vendor app also accepts VID `464d`, PID `0402`.
- Interface 0: mass storage, 3.2 MB FAT.  Holds generated PDF/CSV
  reports; in silent state only `<serial>_Calibration.pdf`.
- Interface 1: HID class, usage page 0x01, usage 0x00.  Carries all
  configuration.
  - Output report ID 1, 61 data bytes (EP 0x02, interrupt).
  - Input report ID 2, 23 data bytes (EP 0x82, interrupt).

## Framing (verified)

- Host sends: byte `0x01`, then command text, zero-padded to the report
  length.
- Logger replies: byte `0x02`, then reply text, zero-padded.  Replies
  longer than 23 bytes span several reports; concatenate until a short
  gap (vendor uses 150 ms).
- Text is ASCII, except shipment fields, which are GB2312.
- One command at a time; wait for the reply.
- Replies carry no request ID.  Only the echo, where the reply has one
  (see below), ties a reply to its command.  Two host programs sending
  at once get replies mixed together (seen: `AT+GETSN:` answered
  `AT+GETSN:M5010282;AT+GETHIGHT2:0`).
- Unsupported or unknown command: no reply.  Vendor times out after
  1.5 s and retries up to 3 times.
- Successful set: reply `OK`, except the silent sets below.

Example, reading the serial number:

```
out (62 bytes): 01 41 54 2b 47 45 54 53 4e 3a 00 00 ... 00
                   A  T  +  G  E  T  S  N  :
in  (24 bytes): 02 41 54 2b 47 45 54 53 4e 3a 4d 35 30 31 30 32 38 32 3b 00 ...
                   A  T  +  G  E  T  S  N  :  M  5  0  1  0  2  8  2  ;
```

Exchange:

1. Write report ID 1 + command + zero padding.
2. Read input reports until none arrives for ~200 ms; no report within
   ~1.5 s means unsupported.
3. Drop each report's leading `0x02`, join, strip zero bytes, decode.

## Reply shapes (verified)

Every get on M2D#V1#1, as the logger answers it:

| Command | Reply |
| --- | --- |
| `AT+GETDEVTYPE:` | `M2D#V1#1` |
| `AT+GETSN:` | `AT+GETSN:M5010282;` |
| `AT+GETMODE:` | `AT+GETMODE:5;` |
| `AT+GETBATVOL:` | `AT+GETBATVOL:3` |
| `AT+GETMULTID:EXPTIME:` | `EXPTIME:1798732800` |
| `AT+GETMULTID:BootMode:` | `BootMode:0` |
| `AT+GETMULTID:BootTime:` | `BootTime:0` |
| `AT+GETTIME:` | `20261217211022TZ:-800` |
| `AT+GETTEMPPERIOD:` | `AT+GETTEMPPERIOD:60;` |
| `AT+GETDSTARTTIME:` | `AT+GETDSTARTTIME:300;` |
| `AT+GETMULTID:UNIT:` | `UNIT:1` |
| `AT+GETHIGHTEMP:` | `AT+GETHIGHTEMP:50;` |
| `AT+GETLOWTEMP:` | `AT+GETLOWTEMP:6;` |
| `AT+GETHIGHT2:` (and `LOWT2`, `HIGHT3`, `LOWT3`) | `AT+GETHIGHT2:0;` |
| `AT+KEYSTOPENABLEGET:` | `AT+KEYSTOPENABLEGET:0;` |
| `AT+GETMULTID:MULTON:` | `AT+GETMULTID:MULTON:1;` |
| `AT+GETMULTID:SLEEPTIME:` | `SLEEPTIME:5` |
| `AT+GETPDFLAN:` | `AT+GETPDFLAN:1;` |
| `AT+GETMULTID:SID:` | `AT+GETMULTID:SID:fridge` |
| `AT+GETMULTID:SD1:` (to `SD7`) | `AT+GETMULTID:SD1:  ;` |
| `AT+SETTEMPPERIOD:600` | `OK` |

Four shapes: full echo with `;`, full echo without `;`, partial echo
(the command after `AT+GETMULTID:`), and no echo.  Value: strip the
echoed command if present, else strip through the first `:`; drop one
trailing `;`.  `GETTIME` and `GETDEVTYPE` replies are taken whole.

## Commands for M2D#V1#1

Get / set pairs.  All gets verified.  "Set verified" means written,
read back, and restored.

| Setting | Get | Set | Value | Set verified |
| --- | --- | --- | --- | --- |
| Log interval | `AT+GETTEMPPERIOD:` | `AT+SETTEMPPERIOD:<n>` | seconds | yes |
| Start delay | `AT+GETDSTARTTIME:` | `AT+SETDSTARTTIME:<n>` | seconds | yes, silent |
| Clock + zone | `AT+GETTIME:` | `AT+SETTIMEZONE:<time>TZ:<zone>` | see below | |
| Display unit | `AT+GETMULTID:UNIT:` | `AT+SETMULTID:UNIT:<n>` | 0 C, 1 F | |
| High alarm | `AT+GETHIGHTEMP:` | `AT+SETHIGHTEMP:<n>` | 0.1 deg C | yes, silent |
| Low alarm | `AT+GETLOWTEMP:` | `AT+SETLOWTEMP:<n>` | 0.1 deg C | yes |
| Alarm 2 high/low | `AT+GETHIGHT2:` `AT+GETLOWT2:` | `AT+SETHIGHT2:` `AT+SETLOWT2:` | 0.1 deg C | |
| Alarm 3 high/low | `AT+GETHIGHT3:` `AT+GETLOWT3:` | `AT+SETHIGHT3:` `AT+SETLOWT3:` | 0.1 deg C | |
| Stop by button | `AT+KEYSTOPENABLEGET:` | `AT+KEYSTOPENABLESET:<n>` | 0/1 | yes |
| Repeat start | `AT+GETMULTID:MULTON:` | `AT+SETMULTID:MULTON:<n>` | 0/1 | |
| Display on time | `AT+GETMULTID:SLEEPTIME:` | `AT+SETMULTID:SLEEPTIME:<n>` | seconds | yes |
| PDF language | `AT+GETPDFLAN:` | `AT+SETPDFLAN:<n>` | 0 Chinese, 1 English | |
| Shipment ID | `AT+GETMULTID:SID:` | `AT+SETMULTID:SID:<text>` | GB2312, max 40 bytes | yes |
| Shipment note | `AT+GETMULTID:SD1:`..`SD7:` | `AT+SETMULTID:SD1:`..`SD7:` | GB2312, 7 slots | yes |
| Start mode | `AT+GETMULTID:BootMode:` | `AT+SETMULTID:BootMode:<n>` | unknown | |
| Timed start | `AT+GETMULTID:BootTime:` | `AT+SETMULTID:BootTime:<n>` | unknown | |
| Expiry | `AT+GETMULTID:EXPTIME:` | `AT+SETMULTID:EXPTIME:<n>` | Unix seconds | |

Silent sets: `AT+SETDSTARTTIME:` and `AT+SETHIGHTEMP:` take effect but
send no reply (verified).  The vendor app accepts an empty reply for
these and for `AT+SETMULTIALARM:`.

Read-only:

| Item | Command | Value |
| --- | --- | --- |
| Model | `AT+GETDEVTYPE:` | `model#hw#fw`, e.g. `M2D#V1#1` |
| Serial | `AT+GETSN:` | |
| State | `AT+GETMODE:` | 0 initial, 1 factory, 2 silent, 3 delay, 4 recording, 5 stopped, 6 paused |
| Battery | `AT+GETBATVOL:` | integer level, scale unknown |

Actions (not tested):

| Command | Vendor description |
| --- | --- |
| `AT+BOOTMODE=2` | sent before a batch of writes; expects `OK` |
| `AT+FORMATFS:` | format disk; sent 3 s after a successful save |
| `AT+DEVRESTORE:` | reset logger to silent |
| `AT+DEVRESET:` | restart logger |
| `AT+REBOOTMCU` | reboot |

## Value formats

- Temperatures: tenths of a degree C regardless of display unit.
  Vendor converts F input with `round((F - 32) / 1.8 * 10)`.
  Vendor UI range -30..70 C (-40..80 C on M1E/M2E); requires
  high > low.
- Alarm off: the vendor's report treats high = low = 0 as no alarm.
  The vendor setup screen has no off switch.  The logger accepts
  high = low = 0 (verified); alarms 2 and 3 read 0 / 0 as shipped.
- The logger does not check high > low: `AT+SETLOWT2:20` while the
  high limit is 0 replies `OK` (verified).
- Clock: `YYYYMMDDHHMMSS` is wall time in the given zone, not UTC.
  Zone on set: `TZ:0800`, `TZ:-0930`, `TZ:0000`.  On get, leading
  zeros are dropped: `TZ:0`, `TZ:800`, `TZ:-930`.  Clock and zone are
  written together; vendor fills the clock from the PC.
- Interval: vendor UI offers 1, 2, 5, 10, 30, 60 min and clamps readings
  below 60 s to 60.  Logger accepts other values (45 s verified).
- Start delay: vendor UI range 0..864000 s (10 days).
- Display on time: vendor UI range 5..60 s.
- Shipment ID: vendor never sends an empty or 1-character value; pads to
  two spaces.  The logger returns the stored text as sent, padding
  included (`AT+GETMULTID:SID:  ;` after a clear, verified); vendor trims
  trailing spaces.  Same for SD1..SD7.
- Shipment note: up to 273 bytes across SD1..SD7.  Vendor split not
  found; 39 bytes per slot works (80-byte note verified).  Unused slots
  get two spaces.
- Shipment text cleanup by vendor before sending: remove newlines,
  replace ASCII `(` `)` with U+FF08 U+FF09, remove the substrings
  `AT+GET` and `AT+SET`.  The logger stores what it is sent.

## Other models

Same framing; command set depends on the `AT+GETDEVTYPE:` string.  From
vendor tables:

- M1D#V1#1, M1E#V1#1: same commands as M2D#V1#1 without repeat start
  (`AT+GETMULTID:MULTON:`).  M1H#V1#1: the M2H#V1#1 set, likewise.
  Not tested on an M1.
- Humidity models: `AT+GETHIGHHUMI:` `AT+GETLOWHUMI:` (+ `SET`).
- Older models (no `#` in type): `AT+GETPDFPWD:` `AT+SETPDFPWD:`.
- V1#2 / V2 models: `AT+GETPDFSOURDATA:`, `AT+GETRAWDATA:`,
  `AT+GETPDFLOG:`, `AT+GETMKTTHRES:`, `AT+GETMULTIALARMDELAY:`,
  `AT+GETCALIDATA:`, `AT+GETMULTIALARM:<sensor>,<behavior>,<order>`,
  `AT+SETMULTIALARM:<sensor>,<behavior>,<order>,<type>,<threshold>,<delay>`,
  `AT+RESETMULTIALARM:<sensor>,<behavior>,<order>`.
- U1F/U2F: `AT+GETMODELNAME:`, `AT+ADJUSTTIME:`, `AT+SETTIME:`.

M2D#V1#1 does not reply to these (verified for humidity, PDF password,
PDF detail, raw data, MKT, alarm delay, model name, calibration data).

## Vendor save sequence

1. `AT+BOOTMODE=2`, expect `OK`, wait 1 s.
2. Each changed setting, 100 ms apart; abort on an empty reply except
   for silent sets.
3. 3 s later: `AT+FORMATFS:` (or `AT+DEVRESET:` on models without it).

Verified: step 2 alone, in silent state, changes values as read back.

## Sources

- Frigga Data Center 1.4.4 for Windows:
  `https://cloud.friggatech.com/toolDownLoad/Frigga_Data_Center.exe`

## Unknown

- Effect of `AT+BOOTMODE=2` and `AT+FORMATFS:`.
- Whether settings persist across unplug without them.
- Whether settings can be written while recording.
- `BootMode` / `BootTime` values.
- Alarm 2 / 3 semantics.
- Whether the logger skips alarming when high = low = 0.
- Battery level scale.
- Expiry reads 2026-12-31 16:00 UTC; certificate says 09/2028.
- Vendor shipment note split.
