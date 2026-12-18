// GB2312 encoder.  Browsers can decode GBK but not encode it, so the
// reverse table is built once from TextDecoder over the GB2312 area.

const LEAD_FIRST = 0xa1;
const LEAD_LAST = 0xf7;
const TRAIL_FIRST = 0xa1;
const TRAIL_LAST = 0xfe;
const ASCII_LIMIT = 0x80;
const PRIVATE_USE_FIRST = 0xe000;
const PRIVATE_USE_LAST = 0xf8ff;
// The GBK encoder writes the euro sign as the single byte 0x80, outside
// GB2312, though some decoders read A2E3 as it.
const EURO_SIGN = "\u20ac";

// Map from a character to its two GB2312 bytes packed as lead << 8 | trail.
let table = null;

function buildTable() {
  const decoder = new TextDecoder("gbk");
  const map = new Map();
  for (let lead = LEAD_FIRST; lead <= LEAD_LAST; lead++) {
    for (let trail = TRAIL_FIRST; trail <= TRAIL_LAST; trail++) {
      const ch = decoder.decode(Uint8Array.of(lead, trail));
      const code = ch.codePointAt(0);
      // Unassigned GB2312 slots decode to U+FFFD or private-use characters.
      if (ch.length !== 1 || ch === "\ufffd" || ch === EURO_SIGN) continue;
      if (code >= PRIVATE_USE_FIRST && code <= PRIVATE_USE_LAST) continue;
      if (!map.has(ch)) map.set(ch, (lead << 8) | trail);
    }
  }
  return map;
}

export class Gb2312Error extends Error {
  constructor(ch) {
    super(`character "${ch}" is not in GB2312, which is all the logger stores`);
    this.character = ch;
  }
}

export function encodeGb2312(text) {
  table ??= buildTable();
  const out = [];
  for (const ch of text) {
    const code = ch.codePointAt(0);
    if (code < ASCII_LIMIT) {
      out.push(code);
      continue;
    }
    const pair = table.get(ch);
    if (pair === undefined) throw new Gb2312Error(ch);
    out.push(pair >> 8, pair & 0xff);
  }
  return Uint8Array.from(out);
}

export function decodeGb2312(bytes) {
  return new TextDecoder("gbk").decode(bytes);
}
