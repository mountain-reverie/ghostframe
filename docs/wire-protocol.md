# Wire protocol

This is the reference for every byte that crosses the network between a
ghostframe server and a client: the WebTransport session, the datagrams in
both directions, the streams, and the rules for changing any of it. It
describes the format the code speaks (`WIRE_EPOCH` 3, the cut-over of issue
#521); where code and this document disagree, one of them is a bug. Each table
names the module and the const or function it comes from, so that you can check
a layout against it. All of the layouts live in `ghostframe-protocol` unless a
row says otherwise. The FEC
frame header is specified in
[specs/fec-v2/fec-v2-rev7.md](specs/fec-v2/fec-v2-rev7.md); this document
summarises it.

Contents:

1. [Conventions](#1-conventions)
2. [The session and `WIRE_EPOCH`](#2-the-session-and-wire_epoch)
3. [Server to client: FEC frames](#3-server-to-client-fec-frames)
4. [Records](#4-records)
5. [Client to server: datagrams](#5-client-to-server-datagrams)
6. [The feedback stream](#6-the-feedback-stream)
7. [The repair-status stream](#7-the-repair-status-stream)
8. [The stats stream](#8-the-stats-stream)
9. [Input-to-display latency echo](#9-input-to-display-latency-echo)
10. [Changing the wire](#10-changing-the-wire)

## 1. Conventions

**Byte order.** Every multi-byte integer on the wire is little-endian,
including the framing inside tile payloads (CDF 5/3 `present_passes` and
per-channel lengths; see [codecs.md](codecs.md)).

| Family | Byte order |
| --- | --- |
| Everything: FEC frames, records, client datagrams, every stream, tile payload framing, the stats stream | little-endian |

Single-byte fields have no byte order. Colour payloads (Solid's BGRA) are byte
sequences. `ci/check-wire-endian.sh` fails the build on `to_be_bytes`,
`from_be_bytes`, `BigEndian`, `read_u16::<BE`, `be_u16` / `be_u32` in
`ghostframe-protocol`, `ghostframe-lib/src/transport`, `ghostframe-client-core`,
`ghostframe-client-wasm`, `ghostframe-client-native` and `ghostframe-client-net`.
Its allowlist (`ci/wire-endian-allowlist.txt`, one reason per entry) holds the
process-local framing between Rust and the in-process Go ghostbridge
(`io_bridge.rs`, `net_thread.rs`), which is not the client wire, and one test
helper's hash input. The QUIC varint code (`webtransport.rs`) is in the scanned
files but uses none of the forbidden helpers, so it needs no entry.

**Namespaces.** There are five independent type namespaces, one for each
channel that carries typed messages, in the direction it carries them. Each has its own registry table in `ghostframe-protocol` and its own
distinct-and-registered test (every routed value is registered, no two collide):

| Namespace | Registry | Section |
| --- | --- | --- |
| Server-to-client datagram record kinds | `RECORD_KINDS` | 4 |
| Client-to-server datagram types | `INBOUND_DATAGRAM_TYPES` | 5 |
| Client-to-server feedback-stream message types | `CLIENT_STREAM_TYPES` | 6 |
| Client-to-server repair-status stream message types | `REPAIR_STATUS_TYPES` | 7 |
| Server-to-client stream message types | `SERVER_STREAM_TYPES` | 8 |

Values are dense from 0x01 within each; nothing skips a value to dodge another
namespace. 0x00 is invalid in every namespace, so an all-zero buffer is never a
message. A byte is never routed through another namespace's dispatcher: each
dispatcher sees only its own channel.

**Framing.** One rule per channel kind:

- **Records inside a frame:** `[len u16][kind u8][kind-specific fields][payload]`.
  `len` counts from `kind` to the end of the record. A receiver skips a record
  of an unknown kind (counted) and the walk continues, so adding a kind never
  breaks an older reader.
- **Streams:** one byte, the **stream kind**, opens a client-opened stream
  (0x01 feedback, 0x02 repair status; `STREAM_KIND_FEEDBACK`,
  `STREAM_KIND_REPAIR_STATUS`). After it comes a sequence of
  `[type u8][len u16][body]`. An unknown type is skipped by its length
  (counted), never a stream failure. A malformed body of a known type is
  skipped by its length too. Only a framing violation, a `len` over the
  stream's cap, fails the stream. Caps: 1020 bytes on client-to-server streams,
  16 KiB (`SERVER_FRAME_MAX_LEN`) on the server's stats stream.
- **Datagrams from the client** have no `len`: the first byte is the type and
  each type has its own length rule (section 5).

**Identities.**

| Identity | Width | On the wire | Purpose |
| --- | --- | --- | --- |
| `bundle_seq` | u32 | FEC frame header | Transmission identity: ACK, LOSS_REPORT, repair status, the client's pre-FEC loss count. |
| `frame_seq` | u32, full width | tile, H.264 fragment, FRAME_INFO, FRAME_DIMENSIONS, TILE_NACK, FRAME_ACK, RESET_REQUEST | The content label of one capture. Serial arithmetic over 32 bits (`ghostframe-protocol/src/seq.rs`: `forward`, `is_newer`, `cmp`). Every value is a valid frame number; there is no flag bit and no sentinel. |
| `generation` | u16 | tile (and the reserved delta and copy records) | Per-tile content version. Serial arithmetic over 16 bits. Wide enough that a record can name a base generation the client must hold without wrap aliasing. |

A receiver must not start counting from 0: the server's `frame_seq` counter is
process-wide, so the first number of a session can be anywhere. There is no
per-record transmission id on the wire. The server maps `(bundle_seq,
record_idx)` to its own record identity.

**Clocks.** One unit on the wire: **u32 microseconds**, wrapping (about 71.6
minutes), compared with serial arithmetic. Two clocks, never mixed in one field:

| Field | Clock | Purpose |
| --- | --- | --- |
| ACK entry `arrival_us` | client monotonic | delay-gradient estimation; suspension detection (section 5.7) |
| INPUT `client_time_us` | client monotonic | latency echo (section 9) |
| FRAME_INFO `input_echo` | client monotonic, echoed verbatim | latency echo |
| FRAME_INFO `capture_us` | server monotonic | the capture time of the frame |
| FRAME_INFO `stages` | durations, microseconds | latency layers |
| Stats sample `timestamp_us` | server, u64 microseconds | stream-only, not a hot path |

Tile and H.264 records carry no timestamp.

**Tile geometry.** A tile is 32x32 pixels (`ghostframe_protocol::tile::TILE_SIZE`),
4 bytes per pixel. A tile's column and row are u16 in the record, so the wire
puts no limit of its own on the grid. The client accepts a picture of
`1..=MAX_FRAME_DIMENSION` (8192, `ghostframe-client-core`) pixels per axis. The
server captures and serves at most `MAX_SERVED_DIMENSION` (8128 px), a
capture, display-mode and C API limit that is not a wire limit.

**Channels.**

| Channel | Direction | Carries |
| --- | --- | --- |
| WebTransport datagrams | server to client | FEC frames (section 3) holding records (section 4) |
| WebTransport datagrams | client to server | ACK, LOSS_REPORT, REPAIR_REQUEST, TILE_NACK, FRAME_ACK (section 5) |
| Feedback stream(s) (client-opened bidirectional streams, stream kind 0x01) | client to server | HELLO, DECODE_ERROR, INPUT, DISPLAY_INFO, DISPLAY_MODE, RESET_REQUEST, STATS_SUBSCRIBE, TRACE_SUBSCRIBE (section 6) |
| A feedback stream's return half | server to client | stats messages, trace records and trace events (section 8) on the feedback stream pinned by the latest STATS_SUBSCRIBE/TRACE_SUBSCRIBE; no stream-kind byte |
| Repair-status stream (a second client-opened bidirectional stream, stream kind 0x02) | client to server | RECOVERED, CONTENT_REJECTED, DECLINED (section 7) |

The server opens no streams of its own except the HTTP/3 control stream.

## 2. The session and `WIRE_EPOCH`

**Transport.** QUIC with HTTP/3 and WebTransport (RFC 9297 datagrams, and the
`draft-ietf-webtrans-http3` stream framing), over a tailnet. The server's
WebTransport certificate is self-signed; a client pins the SHA-256 hash it reads
from `GET /config.json` (`{"certHash": "...", "certHashes": ["...", ...]}`, the
current hash first), which ghostbridge serves with `Cache-Control: no-store`.
Datagrams on the wire are prefixed with a quarter-stream-id varint
(`session_stream_id / 4`) as RFC 9297 says; every layout below starts after
that prefix. Streams opened by the client start with the WebTransport bidi
stream header (the varint `0x41` and the session id), which the server strips.

**The CONNECT URL.** A client opens the session with an extended CONNECT whose
URL carries the wire epoch as a query parameter:

| Part | Value | Source |
| --- | --- | --- |
| Query key | `gf_epoch` | `WIRE_EPOCH_QUERY_KEY` |
| Query value | the client's `WIRE_EPOCH`, a decimal `u16` | `ghostframe_protocol::WIRE_EPOCH` |
| Query as a string | `gf_epoch=<N>` | `ghostframe_protocol::epoch_query()` |
| Browser URL | `https://<host>/?gf_epoch=<N>` | `ghostframe-client-wasm/src/app/bootstrap.rs` |
| Native URL | `https://<host>/.well-known/webtransport?gf_epoch=<N>` | `ghostframe-client-net/src/handshake.rs` |

The server does not read the path. It reads `gf_epoch` among any other query
pairs. The epoch is in the URL rather than in HELLO because HELLO arrives after
QUIC, HTTP/3 and stream setup, when the server can only drop the session, not
say why; and because the browser's WebTransport API cannot set headers but can
set the URL.

**Answers to a CONNECT** (`WebTransportServer::connect_refusal`; the origin is
checked first):

| Status | Cause |
| --- | --- |
| 200 | Accepted. |
| 403 | The `Origin` header is not one the server serves its client from (`transport/origin.rs`). No `Origin` at all is allowed, for the native client. |
| 400 | `gf_epoch` is missing, not a `u16`, or not the server's `WIRE_EPOCH`. |

A refused session ends with a log line on the server, not with a NACK storm.

**`WIRE_EPOCH` rules.**

- It identifies the revision of the wire a build speaks. Both clients and the
  server compile it from `ghostframe-protocol`; there is no negotiation. The
  match must be exact.
- It changes on a **breaking** change to the wire: a field moved, resized or
  reinterpreted, a type or kind value reused, framing changed, or a protocol
  constant that both sides read changed. Growth that older readers skip (a new
  record kind, stream message type, FRAME_INFO field or capability bit, or a
  field appended to a fixed-layout body, section 10) does not touch it. A
  change to server-only behaviour does not touch it either.
- The web bundle is embedded in the server binary, so a stale cached bundle
  in a browser is the case it exists for: the user hard-reloads the tab.

**Close codes.** The server closes a connection with these QUIC application
codes (`io_bridge/session.rs`):

| Code | Meaning |
| --- | --- |
| `0x6701` | Evicted: another client became the live session. |
| `0x6702` | No HELLO within the deadline (20 s from accept). |
| `0x6703` | A HELLO would displace the live session again within 1 s. |
| `0x6704` | The peer no longer passes the access policy. |
| `0x6705` | Sessions are starting faster than the server allows (a burst of 4, refilling one per 2 s). |

**Close capsule.** A browser's `closed` promise reads the code only from a
WebTransport capsule, not from the QUIC close. Before it closes, the server
writes a CLOSE_WEBTRANSPORT_SESSION capsule (type 0x2843, a 32-bit code, then a
UTF-8 reason of at most 1024 bytes) in an HTTP/3 DATA frame on the CONNECT
stream (`WebTransportServer::close_session`; the reasons come from
`close_reason` in `io_bridge/session.rs`). It then waits `CLOSE_CAPSULE_GRACE`
(50 ms) and closes QUIC. A bare QUIC close reads "Connection lost." in the
browser.

**HELLO gate.** Until a connection has sent HELLO and become the live session,
the server drops every datagram from it and every feedback-stream message but
HELLO. At the first message that is not HELLO from such a sender, everything
buffered from that stream is discarded.


## 3. Server to client: FEC frames

Every server-to-client datagram is exactly one **frame**
(`ghostframe-protocol/src/fec/frame.rs`). There is no unframed path. A frame
is a SOURCE, REPAIR or PLAIN frame, told apart by bits 7-6 of its first byte.
The header is revision 7. All integers are little-endian.

### 3.1 Byte 0

| Frame | Bits 7-6 | Bit 5 | Bits 4-2 | Bits 1-0 |
| --- | --- | --- | --- | --- |
| SOURCE | `01` (`FEC_FRAME_SOURCE`, 0x40) | LAST (`FEC_FLAG_LAST`, 0x20): the last source of its block | `T_adv` code, 0 to 7 | scheme |
| REPAIR | `10` (`FEC_FRAME_REPAIR`, 0x80) | RTT hint code, 0 to 15: one 4-bit field in bits 5-2 | (same field) | scheme |
| PLAIN | `11` (`FEC_FRAME_PLAIN`, 0xC0) | reserved, 0 | reserved, 0 | reserved, 0 |

Kind `00` is reserved and rejected (`UnknownKind`); it is the escape for any
later frame format. Scheme 0 is Reed-Solomon over GF(2^8) with a Cauchy matrix
(`FEC_SCHEME_RS_CAUCHY`); any other scheme is `UnknownScheme`. A PLAIN frame
with any of bits 5-0 set is `PlainReservedBits`.

### 3.2 Layouts

**SOURCE**, 8-byte header (`FEC_SOURCE_HEADER_LEN`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | byte 0 as above |
| 1 | 4 | `bundle_seq` u32 |
| 5 | 2 | `block_id` u16 |
| 7 | 1 | `idx`: this source's index in its block |
| 8 | ... | records |

**REPAIR**, 9-byte header (`FEC_REPAIR_HEADER_LEN`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | byte 0 as above |
| 1 | 4 | `bundle_seq` u32: the repair symbol's own identity, from the same counter as SOURCE |
| 5 | 2 | `block_id` u16 |
| 7 | 1 | `k`: the block's source count |
| 8 | 1 | `repair_idx`: the repair row |
| 9 | ... | repair payload: the length of the block's longest coded symbol |

A REPAIR frame is valid when `k >= 1` and `k + repair_idx <= 255`
(`BadBlockShape` otherwise).

**PLAIN**, 5-byte header (`FEC_PLAIN_HEADER_LEN`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0xC0` |
| 1 | 4 | `bundle_seq` u32 |
| 5 | ... | records |

`block_id` is a `u16` that wraps. A datagram shorter than its header is
`Truncated`; an empty one is `Empty`.

### 3.3 Records

The bytes after a SOURCE or PLAIN header are a sequence of records, each
`[len u16][kind u8]...` where `len` counts from `kind` to the end of the record
(`push_record`, `records`, `FEC_RECORD_LEN_PREFIX` 2). A record that runs past
the end of the frame is `RecordOverrun` and ends the walk. The receiver
dispatches on the `kind` byte (section 4), not on any bit of a sequence number.
A record shorter than its kind's fixed header is malformed and dropped
(counted); a record of an unknown kind is skipped (counted).

`bundle_seq` is the identity of a frame in the transmission ledger and in the
client's ACK. A *bundle* is the set of records in one SOURCE or PLAIN frame.
A bundle's records must fit `max_datagram - FEC_RECORDS_HEADROOM`
(`FEC_REPAIR_HEADER_LEN + FEC_SYMBOL_OVERHEAD`, 15 bytes), so that the repair
frame for a block of full bundles still fits one datagram.

### 3.4 Coded symbols and repair

The coded symbol of a source is `len u16 | bundle_seq u32 | records`
(`SourceFrame::coded_symbol`; `FEC_SYMBOL_OVERHEAD` is 6), where `len` is 4 plus
the records' length (it counts `bundle_seq` and the records, not itself), padded
with zeros to the length of the block's longest symbol. `block_id` and `idx`
are left out because the receiver knows them from the block it is rebuilding.
`source_from_symbol` reads a rebuilt symbol back; it rejects a symbol shorter
than 6 bytes, a declared length under 4, or a declared length past the symbol.

Repair row `i` is a combination of the block's sources with the coefficient
`coef(i, j)` for source `j`
(`ghostframe-protocol/src/fec/coef.rs`): a 256-point Cauchy matrix over
GF(2^8) with the polynomial 0x11d, `x_i = 255 - i`, `y_j = j`, columns
normalised so that row 0 is all ones (a single loss is a XOR). The coefficient
depends on `(i, j)` only, never on `k`, so rows sent later on request belong to
the same code. A block is valid while `k + rows <= 256`. The block model, when a
block closes, how many rows it gets and how the client recovers are in
[repair.md](repair.md).

### 3.5 Timing codes

Two small codes in byte 0 let the client derive its deadlines without a message
(`fec/timing.rs`).

| `T_adv` code | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Span | 33 ms (nothing advertised) | 10 ms | 15 ms | 20 ms | 25 ms | 40 ms | 50 ms | 66 ms |

The client waits `T_adv` plus 10 ms after a block's first arrival before it asks
for a row. The RTT hint code in REPAIR is 0 for unknown, then 4 ms times the
square root of 2 per step, rounded up (4, 5.657, 8, 11.314, 16, 22.627, 32,
45.255, 64, 90.51, 128, 181.019, 256, 362.039 ms) and 512 ms for code 15
(saturated). The client waits the hint plus 30 ms for a requested row; with no hint it
waits 43 ms (the 33 ms span plus the 10 ms allowance, `request_round_us`). An H.264
block is declined without a request when the hint exceeds 66 ms.


## 4. Records

Every record is `[len u16][kind u8]...`, little-endian. The offsets below are
from the start of the record **after `len`**, so the kind byte is offset 0, and
sizes include it. A record is not split across datagrams, and a tile or
fragment is always one record.

| Kind | Name | Status |
| --- | --- | --- |
| 0x01 | TILE | defined (4.1) |
| 0x02 | H264_FRAGMENT | defined (4.2) |
| 0x03 | FRAME_INFO | defined (4.3) |
| 0x04 | FRAME_DIMENSIONS | defined (4.4) |
| 0x05 | EVICTION | defined (4.5) |
| 0x06 | TILE_DELTA | reserved, not implemented (4.6) |
| 0x07 | COPY | reserved, not implemented (4.7) |
| 0x08 | H264_TILE_MASK | reserved, not implemented (4.8) |

The registry is `RECORD_KINDS` (`ghostframe-protocol/src/record.rs`). A
**reserved** kind is registered, decodes as `Reserved(kind)` and is skipped
(counted) like an unknown one; a server does not send it. Each has a fuzz case
so that implementing it later only fills in a body.

### 4.1 TILE, kind 0x01, 14-byte header

One pass of one tile. Always exactly one record.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | kind `0x01` |
| 1 | 1 | `codec`: a `Codec` value; 0 is invalid |
| 2 | 1 | `flags`: bit 0 `repaint`; bits 1-7 reserved, 0 (a reader ignores them) |
| 3 | 1 | `pass`, 0 to 15 |
| 4 | 4 | `frame_seq` |
| 8 | 2 | `tile_x` |
| 10 | 2 | `tile_y` |
| 12 | 2 | `generation` |
| 14 | ... | payload, to the end of the record |

There is no payload length (the record `len` gives it), no fragment index or
count, no `lz4` bit and no per-record timestamp or transmission id.

**Codec values** (`Codec`, `Codec::from_u8`):

| Value | Codec | Tile payload |
| --- | --- | --- |
| 0 | invalid | an all-zero buffer is never a tile; decodes as `UnknownCodec` |
| 1 | `H264` | defined, not sent as a tile; H.264 travels as fragments (4.2) |
| 2 | `PalRle` | `[flags u8][palette_id u8]`, then, if flags bit 0 (bundled) is set, a palette block, then nibble-packed run-length data. Flags bit 1 selects the `indices_raw` form; every client decodes it. At most `MAX_PAL_RLE_PAYLOAD` (1091) bytes. |
| 3 | `Solid` | exactly 4 bytes, the BGRA colour of the whole tile (`SolidDecodeError::WrongSize` otherwise) |
| 4 | none | unassigned; decodes as `UnknownCodec` |
| 5 | `Cdf53` | one progressive pass of the wavelet codec. At most `MAX_PASS_PAYLOAD` (776) bytes; pass 0 starts with a `present_passes` u16 LE. |

Any other value is `UnknownCodec`. The largest tile payload is
`MAX_TILE_PAYLOAD`, the larger of the two limits above. The payload layouts and
the palette protocol are in [codecs.md](codecs.md).

**Generation and pass.**

- `generation` is a u16 counter per tile, incremented (wrapping) each time the
  server starts new content for that tile. New work supersedes unfinished work
  of an older generation. A client drops a pass whose generation is older than
  the one it holds (serial order), so a late pass cannot corrupt a newer image.
- `pass` is the index of a progressive pass, 0 to 15 (`MAX_TILE_PASS`). A
  record naming 16 to 255 is `BadPass`: the client drops it, counts it as
  malformed and reports CONTENT_REJECTED for it, so the server re-encodes the
  tile; no pass is applied. Solid and PalRle send a single pass 0. CDF 5/3 has `CDF53_PASS_COUNT` (14) passes: a sign plane and
  13 magnitude planes; all 14 together are lossless.
- `repaint` (flags bit 0, #478) marks a tile re-sent to restore content the
  client already had (the repaint after leaving H.264), not a change of it. The
  client holds a repainted CDF 5/3 generation until it is complete before it
  shows it.

**Loss and NACK identity.** A client names a tile pass by `(frame_seq, tile_x,
tile_y, pass)` in a TILE_NACK (section 5.4). The unit the transport
acknowledges is the bundle (`bundle_seq`), not the record.

### 4.2 H264_FRAGMENT, kind 0x02, 16-byte header

An H.264 access unit is cut into fragments, each one record.

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 1 | kind `0x02` | |
| 1 | 1 | `flags` | Below. |
| 2 | 1 | `slots` | Bits 0-1 `mark_lt_idx`, bits 2-3 `target_lt_idx`; the long-term reference slot. Only slots 0 and 1 exist (`LT_SLOTS`); a client refuses a larger index (`RefuseCause::BadSlot`). |
| 3 | 1 | reserved, 0 | |
| 4 | 4 | `frame_seq` | |
| 8 | 2 | `frag_idx` | `frag_idx >= frag_total` is malformed; the client drops it. |
| 10 | 2 | `frag_total` | At most `MAX_FRAME_FRAGMENTS` (16384); the client refuses more. |
| 12 | 4 | `ref_frame_seq` | The frame this one predicts from. Ignored, and 0, when `NO_REF` is set. |
| 16 | ... | payload | A slice of the access unit. |

The access unit is at most `MAX_H264_ACCESS_UNIT_BYTES` (16 MiB). The last
fragment may carry 0 or 1 payload bytes, so the shortest valid record is the
16-byte header. A fragment carries no timestamp: the capture time is in
FRAME_INFO (4.3), and a client that needs a presentation timestamp for its
decoder uses `frame_seq` (ordering is all it is used for there).

**Frame flags:**

| Bit | Const | Meaning |
| --- | --- | --- |
| 0x01 | `FRAME_FLAG_IDR` | The frame is an IDR, self-contained. |
| 0x02 | `FRAME_FLAG_NON_REF` | Nothing may reference this frame. |
| 0x04 | `FRAME_FLAG_MARK_LT` | This frame becomes the long-term picture in slot `slots & 3`. |
| 0x08 | `FRAME_FLAG_TARGET_IS_LT` | This frame predicts from a long-term reference; `slots` bits 2-3 name the slot. |
| 0x10 | `FRAME_FLAG_PAD` | Probe padding: a copy of a fragment the client already acknowledged, sent to fill a bandwidth probe. The client acknowledges it and discards it without touching frame assembly. |
| 0x20 | `FRAME_FLAG_MARK_TARGET` | The long-term mark in `slots` bits 0-1 applies to the picture this frame predicts from (`ref_frame_seq`), not to this frame. Set instead of `MARK_LT`, never with it; a client refuses a frame that has both. |
| 0x40 | (reserved, #523) | "Masked": the frame's changed-tile mask travels in H264_TILE_MASK records (4.8); the frame must not be presented until the mask is complete. Not implemented: a sender leaves it clear. This build's client does not read the bit (its reference gate looks only at the flags above), so a frame that carries it is assembled and presented as if it were clear; it is not refused. |
| 0x80 | `FRAME_FLAG_NO_REF` | "No reference / unknown reference": the frame is an IDR or its reference is not known. `ref_frame_seq` is 0 and ignored. With a full 32-bit `frame_seq` no value of it can serve as a sentinel, so this bit replaces `REF_FRAME_NONE`. |

The reference model and the recovery protocol are in `design/h264-transport.md`.

### 4.3 FRAME_INFO, kind 0x03

`[kind 0x03][frame_seq u32][fields...]`: from offset 5, a TLV list
`[field u8][len u8][value]`, to the end of the record.

Sent once per frame that has content to send, in the first bundle with room
for it (usually the frame's first; see Server placement); it never makes a
bundle of its own, so an idle screen sends nothing. Best effort:
never retransmitted, never acknowledged as content, and a client that never
receives it loses only metadata. An unknown field is skipped by its `len`. A
field's value may grow only by appending (section 10): a receiver reads the
field's known prefix and skips the rest of its `len`.

| Field | Name | Value | Sent when |
| --- | --- | --- | --- |
| 0x01 | `capture_us` | u32, server clock | every FRAME_INFO |
| 0x02 | `input_echo` | u32: the `client_time_us` of the newest INPUT injected before this capture | the latency echo (section 9) |
| 0x03 | `stages` | u32 x 2, microseconds: input injected to capture start; capture start to this FRAME_INFO record being built (encode and packing) | with `input_echo` |
| 0x04 | `echo_source` | u8: 0 the library's heuristic, 1 the embedder named the frame (9.5) | with `input_echo` |

The bundle carrying FRAME_INFO is sealed (and may be part of a block's repair
rows) before it departs, so time spent after that in the server's queues and
pacer cannot be written into it. It counts on the "network + client" side of the
split (section 9).

The registry is `FRAME_INFO_FIELDS` (same distinct-and-registered test); the
typed record is `FrameInfo` (`ghostframe-protocol/src/frame_info.rs`:
`encode`, and `parse(frame_seq, body)` over the TLV list of a
`Record::FrameInfo`). A known field shorter than its registered width makes the
whole record unreadable (the client drops it and counts it as malformed,
without rejecting anything); a longer one is read for its known prefix; a repeated field keeps its last value.

**Server placement.** The server holds the encoded record in its packer and
puts it into the next bundle that carries a record of any frame, ahead of that
record, when it fits beside it. It never seals a bundle for it and never
shortens a record for it: a FRAME_INFO that does not fit (a full H.264 fragment)
waits for a later bundle, and at most 4 wait (the oldest is dropped; counted by
`frame_info_dropped`, and those that rode after a record had gone out without
them by `frame_info_rode_late`, both on the `fec v2 blocks` line). It is 13
bytes on the wire with `capture_us` alone (2 for the record's `len`, 5 of
header, 6 for the field). Because it can ride a later bundle than the frame's
first, a client holds the capture times it has read, by `frame_seq`, until the
frame completes, and uses `frame_seq` for a frame whose FRAME_INFO has not
arrived.

The placement is biased. A probe-tagged record goes out alone, and a full H.264
fragment leaves no room, so the FRAME_INFOs of frames sent that way wait or are
dropped more often than the others; the input echo is taken from the client's
INPUT when the FRAME_INFO is queued, so an echo on a dropped FRAME_INFO is
spent and never reaches the client. Latency echoes therefore under-sample
frames that are large or probe-tagged.

**Presentation timestamps.** `NeedsH264.timestamp_us` is `capture_us` when the
frame's FRAME_INFO has arrived, else `frame_seq`. It is not the decoder's chunk
timestamp: WebCodecs (`ghostframe-client-wasm/src/app/decoder.rs`) and the
native decoder (`ghostframe-client-gpu`, `h264_pending.rs`) tag each chunk with
`frame_seq` and match the decoder's output to its input by that tag, which has
to be unique and is why `capture_us` (u32 microseconds, wrapping every 71.6
minutes, absent for a lost FRAME_INFO) cannot be it.

### 4.4 FRAME_DIMENSIONS, kind 0x04

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | kind `0x04` |
| 1 | 4 | `frame_seq` |
| 5 | 4 | `width` u32 |
| 9 | 4 | `height` u32 |

13 bytes. The server sends it on a change, repeats it for the next 10 frames,
and sends it at the start of a session. `ClientCore` accepts a size only within
`1..=MAX_FRAME_DIMENSION` (8192).

### 4.5 EVICTION, kind 0x05

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | kind `0x05` |
| 1 | 1 | `reason`: 1 is `DisplacedByNewSession`; any other value is carried as unknown |

2 bytes. Best effort: the server sends it three times and then closes the
connection with code 0x6701; a client that never sees it still sees the close.

### 4.6 TILE_DELTA, kind 0x06 (reserved, not implemented)

Intent: a small change to a tile the client already holds exactly. The header
is TILE's plus `base_generation u16`. The fixed rule: the client applies it
only if the tile is at `base_generation` and complete (every pass held), and
the result is `generation`; otherwise it refuses with CONTENT_REJECTED and the
server re-encodes the tile fresh (the existing recovery). The payload format
(for example a sparse rectangle patch or a PalRle of changed pixels) is the
follow-up's to design. Fixed here: the kind, the base-generation rule and
`CAP_TILE_DELTA`. Nothing sends or applies it today.

### 4.7 COPY, kind 0x07 (reserved, not implemented)

Intent: the conditional copy of #518 (scroll). Sketch, which #518 owns:
`[copy_id u32][frame_seq u32][src rect x, y, w, h u16 x 4][dx i16][dy i16][source
generations...]`. The fixed rule: applied once per `copy_id`, only if every
source tile is at the named generation and complete; otherwise CONTENT_REJECTED.
Fixed here: the kind, `CAP_COPY` and that rule, which the u16 generation makes
safe. Nothing sends or applies it today.

### 4.8 H264_TILE_MASK, kind 0x08 (reserved, not implemented)

Intent: #523. A bitmap of the tiles an H.264 frame changed, for a `frame_seq`,
possibly split across records (`[frame_seq u32][first_tile u32][bitmap...]`). An
H.264 frame whose fragments carry flag 0x40 ("masked") must not be presented
until its mask is complete; mask records travel in the ledger like fragments.
It is a record of its own, not a FRAME_INFO field, because losing it must hold
the picture, not silently overwrite refined tiles. Fixed here: the kind, flag
0x40, `CAP_H264_TILE_MASK`. Nothing sends or applies it today.

## 5. Client to server: datagrams

The first byte of a client-to-server datagram is its type, from
`INBOUND_DATAGRAM_TYPES` (`ghostframe-protocol/src/protocol.rs`).
`classify_inbound` routes on it; the server calls it after the HELLO gate.

| Type | `InboundKind` | Message | Section |
| --- | --- | --- | --- |
| 0x01 | `Ack` | ACK | 5.1 |
| 0x02 | `LossReport` | LOSS_REPORT | 5.2 |
| 0x03 | `RepairRequest` | REPAIR_REQUEST | 5.3 |
| 0x04 | `TileNack` | TILE_NACK | 5.4 |
| 0x05 | `FrameAck` | FRAME_ACK | 5.5 |
| anything else, and empty | `Unknown`, `Empty` | counted as unroutable | |

Datagrams have no `len`. Messages that are fixed-layout (LOSS_REPORT,
FRAME_ACK) may grow by appending fields: a decoder reads the fields it knows
and ignores trailing bytes. List messages (ACK, REPAIR_REQUEST, TILE_NACK) are
exact-length (`TrailingBytes` otherwise); a change to an entry layout is a new
type value, not an append. A new type is registered in
`INBOUND_DATAGRAM_TYPES`, and two tests fail if a type is routed without being
registered or collides with another.

### 5.1 ACK, type 0x01 (`fec/feedback.rs`)

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x01` |
| 1 | 1 | `count`, 1 to `FEC_MAX_ACK_ENTRIES` (72) |
| 2 | 8 x count | entries |

Entry (`BundleAck`, 8 bytes): `bundle_seq u32`, `arrival_us u32` (the client's
monotonic arrival time of the bundle, microseconds, wrapping; used by the
server's delay-gradient estimator and by suspension detection, 5.7). One entry
per bundle. The datagram is exactly `2 + 8 * count` bytes (at most 578). A
client repeats recent entries (`ACK_OVERLAP_COUNT` 8 in `ack.rs`; at most
`MAX_FRESH_ENTRIES_PER_BATCH` 64 fresh ones) so that one lost ACK costs
nothing. An ACK acknowledges only bundles that came off the wire, never rebuilt
ones.

### 5.2 LOSS_REPORT, type 0x02

63 bytes (`FEC_LOSS_REPORT_LEN`). A decoder accepts any datagram of at least 63
bytes and ignores trailing bytes. There is no version byte.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x02` |
| 1 | 2 | `interval_ms` |
| 3 | 4 | `first_bundle_seq` |
| 7 | 4 | `last_bundle_seq` |
| 11 | 2 | `received` |
| 13 | 2 | `lost_pre_fec` |
| 15 | 2 | `recovered` |
| 17 | 2 | `residual_lost` |
| 19 | 2 | `repair_rx` |
| 21 | 2 | `repair_used` |
| 23 | 2 | `repair_wasted` |
| 25 | 16 | `loss_run_hist`: 8 x u16 |
| 41 | 2 | `reorder_max` |
| 43 | 2 | `recovery_p95_ms` |
| 45 | 2 | `rx_buffer_drops` |
| 47 | 2 | `recovery_allowance_ms` |
| 49 | 2 | `inter_arrival_us` |
| 51 | 2 | `blocks_unrecoverable` |
| 53 | 2 | `repair_requests_sent` |
| 55 | 2 | `repair_late` |
| 57 | 2 | `repair_skipped_deadline` |
| 59 | 2 | `src_lost_pre_fec` |
| 61 | 2 | `h264_frames_lost` |

All fields after byte 0 are u16 except the two sequence numbers. The server uses
the report to tell loss from congestion and to size repair
([repair.md](repair.md), [congestion-control.md](congestion-control.md)). (If
server-side suspension detection, 5.7, proves too weak, a `suspension` flag byte
is appended at offset 63; until then there is none.)

### 5.3 REPAIR_REQUEST, type 0x03

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x03` |
| 1 | 1 | `count`, 1 to `FEC_MAX_REPAIR_REQUEST_ENTRIES` (16) |
| 2 | 5 x count | entries |

Entry (`RepairAsk`): `block_id u16`, `have u8` (symbols the client holds),
`missing u8` (rows it asks for), `first_new_idx u8` (the first repair row it has
not seen). The datagram is exactly `2 + 5 * count` bytes.

### 5.4 TILE_NACK, type 0x04

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x04` |
| 1 | 1 | `count`, at most `TILE_NACK_MAX_ENTRIES` (64) |
| 2 | 9 x count | entries (`TILE_NACK_ENTRY_SIZE` 9) |

Entry: `frame_seq u32`, `tile_x u16`, `tile_y u16`, `pass u8`. A tile pass is one
record, so an entry names a pass and no fragment. The datagram is exactly `2 + 9
* count` bytes. H.264 frames are never NACKed: they recover through FEC,
retransmission and the reference protocol.

### 5.5 FRAME_ACK, type 0x05

21 bytes (`FRAME_ACK_SIZE`); trailing bytes are ignored (fixed layout).

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x05` |
| 1 | 4 | `newest_seq` u32: the newest frame the client handled, decoded or refused |
| 5 | 8 | `decoded_mask` u64: bit `i` is frame `newest_seq - i` decoded |
| 13 | 8 | `refused_mask` u64: bit `i` is frame `newest_seq - i` refused |

Cumulative over the last 64 frames (in 32-bit serial order), so a lost
acknowledgement costs nothing. A client sends it only if it set `CAP_H264`.

### 5.6 Messages that are gone

A first byte that is not in the table above is `Unknown`, counted and dropped:
there are no superseded ACK revisions, no `Hello` kind on this channel and no
fragment kinds. There is no per-datagram transmission id for a client to
echo: ACK names bundles, and CONTENT_REJECTED (section 7) names `(bundle_seq,
record_idx)`.

### 5.7 Suspension is computed on the server

There is no suspension flag from the client. The server detects it from what it
has: the real departure time of each bundle (the departure tracker, not the
ledger's seal time, so a bundle held in `pending_bundles` is not read as a
network stall) and each acknowledged bundle's `arrival_us`. Between two
consecutive acknowledged bundles, an arrival gap that exceeds the send gap by
more than `SUSPENSION_GAP_US` is a suspension. Every acknowledged bundle counts
(tile, H.264 or padding). The flag stays raised for 200 ms after the last
detection. An idle screen (a long quiet sender) does not flag, because the send
gap grows with the arrival gap.

## 6. The feedback stream

A client opens one or more feedback streams. Each stream's first byte is the
stream kind `STREAM_KIND_FEEDBACK` (0x01); the server consumes it. What follows
on that stream is a sequence of `[type u8][len u16][body]` (section 1,
Framing), the types from `CLIENT_STREAM_TYPES`
(`ghostframe-protocol/src/feedback_stream.rs`). A stream read can split a
write, so each stream keeps its own unread tail until the rest of a message
arrives; a replacement stream starts at a message boundary and its reader is
dropped when the old stream ends. The native client keeps input and ordinary
feedback on its primary feedback stream and sends `STATS_SUBSCRIBE` /
`TRACE_SUBSCRIBE` (with the stats/trace return half) on a dedicated feedback
stream, so resetting a trace-bearing return half cannot interrupt input. A
`len` over 1020 fails the stream
(`feedback_stream_failed`). An unknown type is skipped by `len` and counted
(`unknown_feedback_types`); so is a body that does not decode
(`feedback_malformed`). A stream whose first byte is not a known stream kind is
closed and counted (`unknown_stream_kinds`). The three feedback counters
(`unknown_feedback_types`, `feedback_malformed`, `feedback_stream_failed`) and
`unknown_stream_kinds`, which belongs to stream-kind dispatch, are on the
`fec v2 inbound` log line.

| Type | Const | Body | Message |
| --- | --- | --- | --- |
| 0x01 | `HELLO_MSG_TYPE` | `caps u8` (len 1) | HELLO |
| 0x02 | `DECODE_ERROR_MSG_TYPE` | `codec u8, tile_x u16, tile_y u16, error_code u8` (len 6) | DECODE_ERROR |
| 0x03 | `INPUT_MSG_TYPE` | `sub_kind u8, client_time_us u32, event body` (len 9 to 11) | INPUT |
| 0x04 | `DISPLAY_INFO_MSG_TYPE` | see 6.5 (len 10) | DISPLAY_INFO |
| 0x05 | `DISPLAY_MODE_MSG_TYPE` | `w u16, h u16` (len 4) | DISPLAY_MODE |
| 0x06 | `RESET_REQUEST_MSG_TYPE` | `reason u8, frame_seq u32` (len 5) | RESET_REQUEST |
| 0x07 | `STATS_SUBSCRIBE_MSG_TYPE` | `on u8` (len 1) | STATS_SUBSCRIBE |
| 0x08 | `TRACE_SUBSCRIBE_MSG_TYPE` | `on u8` (len 1) | TRACE_SUBSCRIBE |

A message with a bad value but a known `len` (a RESET_REQUEST with an undefined
reason, a STATS_SUBSCRIBE or TRACE_SUBSCRIBE whose `on` is neither 0 nor 1) is
skipped and the stream stays in step. There is no FEEDBACK message.

### 6.1 HELLO, type 0x01

`[0x01][len 1][caps u8]`. One bit per behaviour:

| Bit | Const | Meaning |
| --- | --- | --- |
| 0x01 | `CAP_H264` | The client decodes H.264 and sends FRAME_ACK and RESET_REQUEST. Neither alone selects anything. Firefox WebGPU cannot decode and sends it clear. |
| 0x02 | `CAP_COPY` | Reserved for #518 (4.7). |
| 0x04 | `CAP_TILE_DELTA` | Reserved for delta tiles (4.6). |
| 0x08 | `CAP_H264_TILE_MASK` | Reserved for #523 (4.8). |
| 0x10 | `CAP_INPUT_ECHO` | The client wants FRAME_INFO `input_echo`, `stages` and `echo_source` (section 9). |
| 0xE0 | `HELLO_CAPS_RESERVED_MASK` | Reserved. A sender sets them to 0; the server ignores them. |

The server serves H.264 only to a client that set `CAP_H264`; without it the
client is served tiles. There is no capability bit for PalRle `indices_raw`:
the decoder is shared (`ghostframe-client-core`) and accepts both forms, so the
server may always emit it. (If the native client turns out not to decode the raw
form, the bit returns as 0x20, `HELLO_CAP_INDICES_RAW`.) HELLO is one-shot and
is what makes a connection the live session (section 2).

### 6.2 DECODE_ERROR, type 0x02

`codec` is a `Codec` value; `error_code` stays a raw byte so that the server
logs a code a newer client invented. `DecodeErrorCode`:

| Code | Name | Meaning |
| --- | --- | --- |
| 1 | `PayloadTooShort` | Payload shorter than its header says. |
| 2 | `CountOutOfRange` | Palette count outside 1 to 16. |
| 3 | `ThinUncachedPalette` | A payload refers to a `palette_id` the client has not cached. |
| 4 | `BundledTruncated` | A bundled payload ends inside its palette. |
| 5 | `IndexOob` | A palette index is at least the palette's count. |
| 6 | `RleOvershoot` | RLE expansion passed the tile's 1024 pixels (GPU shader). |
| 7 | `RleUndershoot` | RLE expansion fell short of 1024 pixels (GPU shader). |
| 8 | `Cdf53BadPass` | A CDF 5/3 pass header names a pass the client cannot apply. |
| 9 | `Cdf53Truncated` | A CDF 5/3 pass payload is truncated. |
| 10 | `Cdf53RleLength` | A CDF 5/3 run-length block disagrees with its declared length. |

### 6.3 INPUT, type 0x03

`[0x03][len u16][sub_kind u8][client_time_us u32][event body]`. The size comes
from `len`, not from the sub-kind. `client_time_us` is the client's monotonic
clock (section 1, Clocks). Key events carry X11 keysyms, not scan codes. An
unknown `sub_kind` is skipped by `len` and does not poison the stream.

| Sub-kind | Event | Event body | `len` |
| --- | --- | --- | --- |
| 0x01 | pointer move | `x i16`, `y i16` | 9 |
| 0x02 | pointer button | `x i16`, `y i16`, `button u8`, `down u8` (non-zero is down) | 11 |
| 0x03 | wheel | `dx i16`, `dy i16`, in notches (one detent is 1; positive `dy` scrolls down, positive `dx` right) | 9 |
| 0x04 | key down | `keysym u32` | 9 |
| 0x05 | key up | `keysym u32` | 9 |

The longest INPUT body is 11 bytes. Pointer coordinates are in the framebuffer's pixels. The
server clamps a wheel value before it injects it.

### 6.4 RESET_REQUEST, type 0x06

`[0x06][len 5][reason u8][frame_seq u32]`. `frame_seq` is the frame the client
was handling when it gave up. `ResetReason`:

| Value | Name | Sent when |
| --- | --- | --- |
| 1 | `DecoderFailure` | The decoder returned an error. |
| 2 | `Resolution` | Defined; the client's display resolution changed. |
| 3 | `NoDecoder` | No decoder could be opened. The server stops offering H.264 for the session. |
| 4 | `GateReset` | The reference gate found no decodable reference. |

### 6.5 DISPLAY_INFO 0x04, DISPLAY_MODE 0x05, STATS_SUBSCRIBE 0x07, TRACE_SUBSCRIBE 0x08

| Message | Body | `len` |
| --- | --- | --- |
| DISPLAY_INFO | `max_w u16, max_h u16, scale_milli u16, mm_w u16, mm_h u16` | 10 |
| DISPLAY_MODE | `w u16, h u16` | 4 |
| STATS_SUBSCRIBE | `on u8`, 1 or 0 | 1 |
| TRACE_SUBSCRIBE | `on u8`, 1 or 0 | 1 |

`scale_milli` is the scale in thousandths (1000 is 1.0) and is authoritative;
the millimetre fields are advisory and no decision reads them. The server
answers a DISPLAY_MODE with no reply message: it clamps and applies it, and
reports the size it set in a FRAME_DIMENSIONS record (4.4). Only the live
session may switch the stats or trace stream on. TRACE_SUBSCRIBE is honoured
only for a peer whose live access decision is `AllowReason::Owner` (section 8);
listed users/tags remain connected but receive no trace records. The trace
payload additions (record field `0x0B input_us` and server message `0x04
TRACE_EVENT`, section 8) are append-only; they change no TRACE_SUBSCRIBE or
existing record field and do not bump `WIRE_EPOCH` (section 10).

## 7. The repair-status stream

A client opens a second bidirectional stream for the receive-side repair
outcomes that must arrive reliably. Its first byte is the stream kind
`STREAM_KIND_REPAIR_STATUS` (0x02). It stays a separate stream so that a burst
of input never queues repair outcomes behind it. A client may open more than
one; the server reads at most 8 per connection. After the stream kind comes a
sequence of `[type u8][len u16][body]`, `len <= FEC_STATUS_MAX_RECORD_BODY`
(1020), the types from `REPAIR_STATUS_TYPES`
(`fec/repair_status.rs`):

| Type | Const | Body |
| --- | --- | --- |
| 0x01 | `FEC_STATUS_RECOVERED` | `len` is a non-zero multiple of 4: a list of `bundle_seq u32` the client rebuilt from repair symbols. |
| 0x02 | `FEC_STATUS_CONTENT_REJECTED` | `len` is a non-zero multiple of 5: a list of `(bundle_seq u32, record_idx u8)`: the client received the bundle and refused that record's content. |
| 0x03 | `FEC_STATUS_DECLINED` | `[block_id u16][reason u8][k u8][missing bitmap]`, the bitmap `ceil(k/8)` bytes, one bit per source (bit `i` of byte `i/8`), no bit set at or past `k`; `len` is 5 to 36, `k` is non-zero. |

`DeclineReason`: 1 `Pruned`, 2 `Evicted`, 3 `InvalidSymbol`, 4 `LengthBound`,
5 `HeaderMismatch`. A DECLINED record means the client gave up on the block.

A RECOVERED record releases content on the server but acknowledges nothing: it
yields no RTT or bandwidth sample, which only an ACK does. A CONTENT_REJECTED
record makes the server re-encode the tile fresh instead of resending cached
bytes that would fail the same check (for an H.264 fragment it makes the frame
suspect, as a loss verdict does).

An unknown type, and a body that does not decode (a bad length, a malformed
DECLINED), are skipped by `len` and counted (`repair_status_skipped`, which
must read zero). Only a `len` over the cap fails the reader (`StatusReader`);
the server then counts the stream in `repair_status_malformed` and ignores its
later bytes, and a client that sees a stream fail must open a new one.

## 8. The stats and trace stream

The numbers for the stats panel travel on the **return half of the feedback
stream most recently pinned by STATS_SUBSCRIBE or TRACE_SUBSCRIBE**. A client
sends STATS_SUBSCRIBE with `on` 1 (`ghostframe-protocol/src/stats.rs`) and the
server pins that message's source stream; a later STATS_SUBSCRIBE or
TRACE_SUBSCRIBE on a different feedback stream moves both services to the new
stream and clears any held suffix on the previous one, so clients should send
both subscriptions on the stream they will read. The return half has no
stream-kind byte. The same return half carries server trace records after a
TRACE_SUBSCRIBE with
`on` 1, only for the live owner-admitted connection and only while the
process-local diagnostics gate is capturing. If the server aborts a deferred
trace suffix (owner demotion or the local capture gate stopping), it resets
that return half; a consumer subscribed to stats and traces must discard its
partial frame, open a fresh feedback stream and re-subscribe both services.
A client that never sends TRACE_SUBSCRIBE never receives a trace record; in
Phase 1 the embedded browser
client does not subscribe (its TLV receipt is deferred to Phase 2 under the
wasm size gate), and the stats messages have no capability handshake because
the web client is embedded in the server and both always ship together.
The messages are `[type u8][len u16 LE][payload]`, `len <= SERVER_FRAME_MAX_LEN`
(16 KiB), with the types from `SERVER_STREAM_TYPES`; a client skips an unknown
type by its `len`.

| Type | Const | Payload |
| --- | --- | --- |
| 0x01 | `SERVER_MSG_STATS_SCHEMA` | the metric list |
| 0x02 | `SERVER_MSG_STATS_SAMPLE` | one value per descriptor |
| 0x03 | `SERVER_MSG_TRACE_RECORD` | one trace record TLV (`ghostframe-protocol/src/trace.rs`) |
| 0x04 | `SERVER_MSG_TRACE_EVENT` | one trace event TLV (`ghostframe-protocol/src/trace.rs`) |

```
STATS_SCHEMA   schema_id u16 | server_version (u16 len + utf8) | host_name (u16 len + utf8)
               | count u16 (<= 512)
               | count x [ id u16 | name (u8 len + utf8) | unit (u8 len + utf8)
                           | kind u8 | group u8 | label (u8 len + utf8) ]
STATS_SAMPLE   schema_id u16 | timestamp_us u64 | count u16 | count x value
               value: f64 LE for a gauge or counter; u8 len + utf8 for text
```

The kind comes from the schema, not from the sample. `kind`: 0 gauge, 1 counter
(a running total; the reader derives a rate), 2 text. `group`: 0 connection,
1 bandwidth, 2 video, 3 loss; any other byte reads as "other" and shows in a
trailing section. A sample whose `schema_id` or count differs from the schema it
is read against is rejected. Every string and count is bounded and checked on
decode; decoding never panics.

```
TRACE_RECORD   frame_seq u32 | field count x [ field u8 | len u8 | value ]
               fields: 0x01 input_echo u32, 0x02 echo_source u8,
                       0x03 capture_us u32, 0x04 stages u32 x 2,
                       0x05 capture_done_us u32, 0x06 analyze_us u32,
                       0x07 encode_us u32, 0x08 pack_us u32,
                       0x09 send_us u32, 0x0A bundle_seq u32,
                       0x0B input_us u32
TRACE_EVENT    frame_seq u32 | field count x [ field u8 | len u8 | value ]
               fields: 0x01 kind u8, 0x02 offset_us u32,
                       0x03 bundle_seq u32, 0x04 reason u8,
                       0x05 block_id u16, 0x06 block_k u8,
                       0x07 block_r u8, 0x08 flags u8
```

Phase 1 populates the echo fields (`frame_seq`, `input_echo`, `echo_source`,
`capture_us`, `stages`); Phase 2 adds `input_us` and populates the finer stage
durations and `bundle_seq` where they are measured, leaving an unmeasured
stage `None`/omitted. An unknown field is skipped by its `len`; a known field
longer than its defined width is read for its prefix; a short known field is
malformed. Records are bounded to 128 payload bytes and a server sends at most
one per echoed input (the input with a visible frame).

`TRACE_EVENT` carries later transport facts for the same `frame_seq`; the
server writes the frame's `TRACE_RECORD` before any of its events. `kind`: 1
`ACK`, 2 `LOSS`, 3 `RETRANSMIT`, 4 `FEC_REPAIR`, 5 `FEC_RECOVERED`, 6
`FEC_DECLINED`, 7 `CONTENT_REJECTED`; `kind` is mandatory (an event payload
without it yields no event) and an unknown kind byte is malformed. `offset_us` is microseconds since the traced
frame's server capture-start mark (wrapping u32). `reason` is kind-specific:
`LOSS` `Packet=0|Time=1|Pto=2`; `RETRANSMIT` `Loss=0|Probe=1|Handoff=2`
(its `bundle_seq` is the triggering/source bundle when known; a deferred
resend leaves it omitted rather than exporting a record sequence);
`FEC_REPAIR` close kind `KMax=0|Time=1|Empty=2|Mtu=3|Declined=4`; `FEC_DECLINED`
`reason` is optional (absent when no close reason applies); `ACK` flags.
`flags` bit 0 is a late ACK, bit 1 is an ACK that completes the frame; a
completion is emitted when the frame's outstanding content set empties, and
new content submitted after a completion re-arms completion for its final
acknowledgement (all ACK events share the per-frame event cap). `block_id`/
`block_k`/`block_r` are the FEC block's sequence ID, sources and repair rows.
Event payloads are bounded to 64 bytes; a server stores/emits at most 16
events per traced frame (coalescing exact duplicates first and counting
further drops). An unknown event field is skipped by its `len`; a known field
longer than its defined width is read for its prefix; a short known field is
malformed. The field and message are append-only additions and do not bump
`WIRE_EPOCH`.

## 9. Input-to-display latency echo

Purpose: let the client split input latency into layers.

1. The client stamps every INPUT with `client_time_us`, its monotonic clock.
2. The server keeps the newest stamp it has injected, with the injection time.
   With `CAP_INPUT_ECHO`, the **first captured frame with non-empty damage that
   is actually sent** after an injection carries `input_echo` (that stamp),
   `stages` and `echo_source` in its FRAME_INFO, once; the pending echo is then
   cleared. A frame dropped before encoding (for example `frames_skipped_hold`)
   passes the echo on to the next one. A pending echo with no damaged frame
   within 1 s is dropped: the input had no visible effect. This is "first
   changed frame after", not proven causality.
3. The client, when it first presents any content of that `frame_seq` (the first
   tile drawn, or the H.264 picture shown), computes `total = now - input_echo`
   on its own clock. No clock synchronisation is needed.
4. Layers: `server = sum(stages)` (server queueing and pacing are excluded,
   4.3), and `network + client = total - server`. The client exposes them on its
   stats line and to the e2e harness.
5. **Precise echo through the server C API.** An embedder (a compositor, a
   toolkit) knows which frame shows an input's effect; the heuristic only
   guesses. The embedder receives each input event's `input_stamp` (u32, the
   client's `client_time_us`, opaque to it), through a new appended, optional
   field of `GfServerOptions` (null keeps the unstamped callbacks).
   `GfFrame` gains appended fields `input_echo` (u32) and `has_input_echo`
   (bool; zero keeps the heuristic). When set, the library echoes that stamp on
   that frame verbatim with `echo_source` 1 and the heuristic is off for that
   input; `stages[0]` then runs from injection to the frame's submission. The
   X11 daemon path keeps the heuristic (`echo_source` 0).
6. **Exposed through the client C API.** `gf_frame` (`ghostframe-client-capi`)
   gains appended fields `has_input_echo`, `input_latency_us` (total, client
   clock), `server_latency_us` (`sum(stages)`) and `echo_source`, valid on the
   first frame that presents content of the echoing `frame_seq`. The wasm
   client shows the same on its stats line and to the e2e harness.

## 10. Changing the wire

**Versioning.** `WIRE_EPOCH` for breaking changes, append-only growth for
everything else.

- A fixed-layout body (a datagram LOSS_REPORT or FRAME_ACK, a stream message
  body) may grow only by appending fields; a receiver reads the fields it knows
  and ignores trailing bytes inside `len` (or, for a datagram, the datagram). A
  record's fixed header cannot grow where its payload runs to the end of the
  record (TILE, H264_FRAGMENT): there a new field is a new record kind or a
  `WIRE_EPOCH` bump. A record with a TLV body (FRAME_INFO) grows by new fields,
  and by appending to a field's value.
- A new record kind, stream message type, FRAME_INFO field, inbound datagram
  type or capability bit needs no epoch change. The same applies to an
  appended TLV field (`TRACE_RECORD` `0x0B input_us`) or a new server-stream
  message (`SERVER_MSG_TRACE_EVENT` `0x04`): additive, no `WIRE_EPOCH` bump.
- Anything else (a field moved, resized or reinterpreted, a value reused, a
  protocol constant both sides read) bumps `WIRE_EPOCH`
  (`ghostframe-protocol/src/lib.rs`). A new frame format goes under FEC kind
  `00`, which receivers reject today.
- There are no version bytes inside messages.

**Steps.**

1. **Edit `ghostframe-protocol`.** A layout, a type byte or a protocol constant
   lives here, with one encoder and one decoder for both sides; no wire
   encoding or parsing happens outside it. Everything is little-endian
   (`ci/check-wire-endian.sh`, in `just ci-local` and CI). Listing variants
   instead of `_ =>` arms is a lint (`clippy::wildcard_enum_match_arm`) so that
   a new variant is a compile error at every site that must decide about it.
2. **Register the value** in its namespace: `RECORD_KINDS`,
   `INBOUND_DATAGRAM_TYPES`, `CLIENT_STREAM_TYPES`, `REPAIR_STATUS_TYPES`,
   `SERVER_STREAM_TYPES`, or
   `FRAME_INFO_FIELDS`. The distinct-and-registered tests fail on a routed
   value that is not registered or that collides, and a test checks that an
   unknown kind, type, INPUT sub-kind and FRAME_INFO field are each skipped and
   the next message still decodes.
3. **Bump `WIRE_EPOCH` if the change is breaking** (above). The web bundle
   carries the epoch and is embedded in the daemon, so `just build-release` is
   required, not `cargo build -p ghostframe-server`; then
   `just containers-build` for the e2e image.
4. **Update the crates that consume the wire:** `ghostframe-protocol`,
   `ghostframe-lib` (server), `ghostframe-client-core` (client) and
   `ghostframe-client-wasm` (the JS boundary), and the native client crates. The
   wasm one is the easy one to miss, because a per-crate test run never touches
   it.
5. **Regenerate generated headers if the C API changed.** The protocol crate's
   constants do not reach a C header. `ghostframe-server-capi/include/ghostframe.h`
   and `ghostframe-client-capi/include/ghostframe_client.h` are checked in and
   diffed by `just ci-local`; fields are appended under the `struct_size` rules.
6. **Pin the bytes.** A golden byte test per message and record kind (including
   each reserved kind's "skipped, counted" behaviour); add one for a new layout.
7. **Extend the fuzz targets.** `fuzz/fuzz_targets/` holds cargo-fuzz targets
   outside the workspace, none of which links the AGPL library:

   | Target | Covers |
   | --- | --- |
   | `fec_frame` | `fec::frame` parse, the record walk (FRAME_INFO and the reserved kinds included), `source_from_symbol`; encode/parse round trip |
   | `server_inbound_datagram` | every client-to-server datagram: `classify_inbound` and the decoder it names |
   | `feedback_stream` | the stream-kind byte (`StreamKind::from_u8`) and the feedback stream's TLV framing |
   | `repair_status_stream` | the stream-kind byte and `StatusReader`'s TLV framing |
   | `stats_wire` | the stats codecs |
   | `decode_tile_payload` | the tile payload decoders |
   | `handle_udp` | an unconnected `ClientNet` fed UDP packets (it stops in QUIC header parsing, so it covers little) |
   | `client_core_stateful` | a whole `ClientCore` driven through a sequence of operations |

   `just fuzz <target> <secs>` runs one, `just fuzz-corpus` seeds the corpus from
   the real encoders and `just fuzz-check` compiles every target on stable. A
   new parser needs a target, or a case in an existing one, in the same change.
