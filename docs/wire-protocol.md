# Wire protocol

This is the reference for every byte that crosses the network between a
ghostframe server and a client: the WebTransport session, the datagrams in
both directions, the three kinds of stream, and the rules for changing any of
it. The code is the authority; each table names the file and the const or
function it comes from, so that you can check a layout against it. All of the
layouts live in `ghostframe-protocol` unless a row says otherwise. The FEC
frame header is specified normatively in
[specs/fec-v2/fec-v2-rev7.md](specs/fec-v2/fec-v2-rev7.md); this document
summarises it.

Contents:

1. [Conventions](#1-conventions)
2. [The session and `WIRE_EPOCH`](#2-the-session-and-wire_epoch)
3. [Server to client: FEC frames](#3-server-to-client-fec-frames)
4. [Records: tile datagrams](#4-records-tile-datagrams)
5. [Records: H.264 frame fragments](#5-records-h264-frame-fragments)
6. [Client to server: datagrams](#6-client-to-server-datagrams)
7. [The feedback stream](#7-the-feedback-stream)
8. [The repair-status stream](#8-the-repair-status-stream)
9. [The stats stream](#9-the-stats-stream)
10. [Changing the wire](#10-changing-the-wire)

## 1. Conventions

**Byte order.** The wire mixes big-endian and little-endian by when each
message family was written. The rule for anything new is little-endian. The
table is from the crate docs in `ghostframe-protocol/src/lib.rs`.

| Family | Byte order |
| --- | --- |
| Tile datagram and tile headers (`DatagramHeader`, `TileHeader`), frame-dimensions payload | big-endian |
| H.264 frame header (`FrameHeader`, including `ref_frame_seq`) | big-endian |
| Feedback stream: FEEDBACK, DISPLAY_INFO, DISPLAY_MODE, INPUT | big-endian |
| Feedback stream: RESET_REQUEST | little-endian |
| Datagram feedback: TILE_NACK, FRAME_ACK | little-endian |
| FEC frames, ACK v4, LOSS_REPORT, REPAIR_REQUEST, repair-status stream | little-endian |
| Stats stream | little-endian |

Messages of single-byte fields only (HELLO, DECODE_ERROR, STATS_SUBSCRIBE)
have no byte order. The tile payloads (Solid, PalRle, CDF 5/3) have layouts of
their own, described in [codecs.md](codecs.md).

**Tile geometry.** A tile is 32x32 pixels (`ghostframe_protocol::tile::TILE_SIZE`),
4 bytes per pixel. A tile's column and row are one byte each. `0xFE` and `0xFF`
are reserved for control messages (section 4.4), so a grid has at most 254
tiles per axis: `MAX_GRID_TILES_PER_AXIS`, which gives
`MAX_SERVED_DIMENSION`, 8128 px.

**Sequence numbers.** `frame_seq` is a 31-bit number that wraps from
`0x7FFF_FFFF` to 0 and is compared with serial arithmetic
(`ghostframe-protocol/src/seq.rs`: `FRAME_SEQ_MASK`, `forward`, `is_newer`,
`cmp`). Bit 31 is not part of the number: in a tile datagram it is the tile
flag. A receiver must not start from "0"; the server's counter is process-wide,
so the first number of a session can be anywhere.

**Channels.**

| Channel | Direction | Carries |
| --- | --- | --- |
| WebTransport datagrams | server to client | FEC frames (section 3) holding tile and H.264 records |
| WebTransport datagrams | client to server | ACK v4, LOSS_REPORT, REPAIR_REQUEST, TILE_NACK, FRAME_ACK (section 6) |
| Feedback stream (a client-opened bidirectional stream) | client to server | FEEDBACK, HELLO, DECODE_ERROR, INPUT, DISPLAY_INFO, DISPLAY_MODE, RESET_REQUEST, STATS_SUBSCRIBE (section 7) |
| The same stream, return half | server to client | stats frames (section 9) |
| Repair-status stream (a second client-opened bidirectional stream) | client to server | RECOVERED, CONTENT_REJECTED, DECLINED (section 8) |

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
| Query value | the client's `WIRE_EPOCH`, a decimal `u16` | `ghostframe_protocol::WIRE_EPOCH` (2 today) |
| Query as a string | `gf_epoch=2` | `ghostframe_protocol::epoch_query()` |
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
- It changes on every change to the wire: a message layout, a type byte,
  framing, or a protocol constant that both sides read. A change to
  server-only behaviour does not touch it.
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
buffered from that stream is discarded (`dispatch_feedback_bytes`).

## 3. Server to client: FEC frames

Every server-to-client datagram is exactly one **frame**
(`ghostframe-protocol/src/fec/frame.rs`). There is no unframed path. A frame
is a SOURCE, REPAIR or PLAIN frame, told apart by bits 7-6 of its first byte.
The header is revision 7 and is frozen. All integers are little-endian.

### 3.1 Byte 0

| Frame | Bits 7-6 | Bit 5 | Bits 4-2 | Bits 1-0 |
| --- | --- | --- | --- | --- |
| SOURCE | `01` (`FEC_FRAME_SOURCE`, 0x40) | LAST (`FEC_FLAG_LAST`, 0x20): the last source of its block | `T_adv` code, 0 to 7 | scheme |
| REPAIR | `10` (`FEC_FRAME_REPAIR`, 0x80) | RTT hint code, 0 to 15: one 4-bit field in bits 5-2 | (same field) | scheme |
| PLAIN | `11` (`FEC_FRAME_PLAIN`, 0xC0) | reserved, 0 | reserved, 0 | reserved, 0 |

Kind `00` is reserved and rejected (`UnknownKind`); it is the escape for any
later format. Scheme 0 is Reed-Solomon over GF(2^8) with a Cauchy matrix
(`FEC_SCHEME_RS_CAUCHY`); any other scheme is `UnknownScheme`. A PLAIN frame
with any of bits 5-0 set is `PlainReservedBits`. A peer of revision 6 sent
kind bytes 0x01 to 0x03, which all fall in kind `00`, so its frames are
rejected, never misread.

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
`[len u16][len bytes]` (`push_record`, `records`, `FEC_RECORD_LEN_PREFIX` 2).
A record that runs past the end of the frame is `RecordOverrun` and ends the
walk. A record is a **tile datagram** (section 4) or an **H.264 frame
fragment** (section 5): the receiver tells them apart by bit 31 of the first
big-endian word, which is the tile flag (`is_tile_datagram`). A client ignores a
record shorter than 20 bytes, an H.264 record shorter than 22 bytes
(`FRAME_HEADER_SIZE`), and drops a tile record shorter than 24 bytes
(`DATAGRAM_HEADER_SIZE + TILE_HEADER_SIZE`) (`reassembly.rs`).

`bundle_seq` is the identity of a frame in the transmission ledger and in the
client's ACK v4. A *bundle* is the set of records in one SOURCE or PLAIN frame.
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

## 4. Records: tile datagrams

A tile datagram is one record. It is one pass of one tile, and it is always
exactly one datagram.

```
[DatagramHeader: 16 bytes][TileHeader: 8 bytes][payload]
```

### 4.1 `DatagramHeader`, 16 bytes (`DATAGRAM_HEADER_SIZE`, big-endian)

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 4 | `frame_seq` | Bit 31 is set (`TILE_DATAGRAM_FLAG`); the low 31 bits are the capture's sequence number, a label for the content. |
| 4 | 2 | `frag_idx` | Always 0 for a tile. |
| 6 | 2 | `frag_total` | Always 1 for a tile. A client treats any other value as hostile and refuses the record. |
| 8 | 4 | `wire_seq` | Transmission id of the record, from the emitter, monotonic in a session, new for every send including retransmissions. `UNSTAMPED_WIRE_SEQ` (0) is only a construction-time placeholder. |
| 12 | 4 | `timestamp_us` | Server emit time in microseconds since the emitter's time base, truncated to 32 bits (it wraps in about 71 minutes). In the frame-dimensions tile it is the capture time; in the eviction notice it is 0. |

### 4.2 `TileHeader`, 8 bytes (`TILE_HEADER_SIZE`, big-endian)

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `tile_x` |
| 1 | 1 | `tile_y` |
| 2 | 1 | `repaint` (bit 7) \| `codec` (bits 6-1) \| `lz4` (bit 0) |
| 3 | 1 | `generation` (high 4 bits) \| `pass` (low 4 bits) |
| 4 | 4 | `payload_len` u32 |

`codec_bits(byte2)` is `(byte2 & 0x7F) >> 1`; every reader of raw header bytes
goes through it. `lz4` is always 0 on the wire today. The payload follows the
header.

**Codec values** (`Codec`, `Codec::from_u8`):

| Value | Codec | Tile payload |
| --- | --- | --- |
| 0 | `Skip` | none; the client does nothing with it (it is the codec of the control tiles) |
| 1 | `H264` | defined, not sent as a tile; H.264 travels as frame fragments (section 5) |
| 2 | `PalRle` | `[flags u8][palette_id u8]`, then, if flags bit 0 (bundled) is set, a palette block, then nibble-packed run-length data. Flags bit 1 selects the `indices_raw` form, which a client advertises in HELLO. At most `MAX_PAL_RLE_PAYLOAD` (1091) bytes. |
| 3 | `Solid` | exactly 4 bytes, the BGRA colour of the whole tile (`SolidDecodeError::WrongSize` otherwise) |
| 4 | none | unassigned; decodes as `UnknownCodec` |
| 5 | `Cdf53` | one progressive pass of the wavelet codec. At most `MAX_PASS_PAYLOAD` (776) bytes; pass 0 starts with a `present_passes` u16. |

Any other value is `UnknownCodec`. The largest tile payload is
`MAX_TILE_PAYLOAD`, the larger of the two limits above. The payload layouts and
the palette protocol are in [codecs.md](codecs.md).

**Generation and pass.**

- `generation` is a 4-bit counter per tile, incremented (wrapping at 16) each
  time the server starts new content for that tile. New work supersedes
  unfinished work of an older generation. A client drops a pass whose
  generation is older than the one it holds, so a late pass cannot corrupt a
  newer image.
- `pass` is the index of a progressive pass, 0 to 15. Solid and PalRle send a
  single pass 0. CDF 5/3 has `CDF53_PASS_COUNT` (14) passes: a sign plane and
  13 magnitude planes; all 14 together are lossless.
- `repaint` (bit 7 of byte 2, `WIRE_EPOCH` 2, #478) marks a tile re-sent to
  restore content the client already had (the repaint after leaving H.264),
  not a change of it. The client holds a repainted CDF 5/3 generation until it
  is complete before it shows it.

### 4.3 Loss and NACK identity

A client names a tile pass by `(frame_seq, tile_x, tile_y, pass)` in a TILE_NACK
(section 6.5). The unit the transport acknowledges is the bundle
(`bundle_seq`), not the record; `wire_seq` identifies a record for the client's
loss statistics and for the server's retransmission bookkeeping.

### 4.4 Control tiles

A tile datagram whose `(tile_x, tile_y)` is a sentinel is not a tile. The
receiver routes on the sentinel without a new datagram type. Both use codec
`Skip`, generation 0 and pass 0.

| Sentinel | Meaning | Payload | Source |
| --- | --- | --- | --- |
| `(0xFF, 0xFF)` | Frame dimensions | 8 bytes: `width u32`, `height u32`, big-endian | `FRAME_DIMENSIONS_SENTINEL_X/_Y`, `build_frame_dimensions_datagram` |
| `(0xFE, 0xFE)` | Eviction notice | 1 byte: the reason; 1 is `DisplacedByNewSession`, any other value is carried as unknown | `EVICTION_SENTINEL_X/_Y`, `eviction.rs` |

The server sends the frame dimensions on a change and repeats them for the next
10 frames, and again at the start of a session. `ClientCore` accepts a size only
within `1..=MAX_FRAME_DIMENSION` (8192, in `ghostframe-client-core`). The eviction notice is best-effort: the server
sends it three times and then closes the connection with code 0x6701; a client
that never sees it still sees the close. A new control message takes another
sentinel pair; each one lowers the largest grid by one tile (see
`protocol.rs`, the sentinel registry).

## 5. Records: H.264 frame fragments

An H.264 access unit is cut into fragments, each one record. A fragment is
distinguished from a tile datagram by bit 31 of its first word being 0
(`frame_seq` is a 31-bit number and `fragment_frame_ref` writes it masked with `FRAME_SEQ_MASK`).

### 5.1 `FrameHeader`, 22 bytes (`FRAME_HEADER_SIZE`, big-endian)

| Offset | Size | Field | Notes |
| --- | --- | --- | --- |
| 0 | 4 | `frame_seq` | Bit 31 always 0. |
| 4 | 2 | `frag_idx` | `frag_idx >= frag_total` is malformed; the client drops it. |
| 6 | 2 | `frag_total` | At most `MAX_FRAME_FRAGMENTS` (16384); the client refuses more. |
| 8 | 4 | `wire_seq` | Ledger identity of the record. `NO_ACK` (0xFFFF_FFFF) is a fragment the ledger does not track. |
| 12 | 4 | `timestamp_us` | Capture time of the frame, microseconds. |
| 16 | 1 | `flags` | Below. |
| 17 | 1 | `slots` | Bits 0-1 `mark_lt_idx`, bits 2-3 `target_lt_idx`; the long-term reference slot. Only slots 0 and 1 exist (`LT_SLOTS`); a client refuses a larger index (`RefuseCause::BadSlot`). |
| 18 | 4 | `ref_frame_seq` | The frame this one predicts from. `REF_FRAME_NONE` (0xFFFF_FFFF) for an IDR or an unknown reference. |

The payload is a slice of the access unit. An access unit is at most
`MAX_H264_ACCESS_UNIT_BYTES` (16 MiB). The last fragment may carry 0 or 1
payload bytes, so the shortest valid record is the 22-byte header.

### 5.2 Frame flags

| Bit | Const | Meaning |
| --- | --- | --- |
| 0x01 | `FRAME_FLAG_IDR` | The frame is an IDR, self-contained. |
| 0x02 | `FRAME_FLAG_NON_REF` | Nothing may reference this frame. |
| 0x04 | `FRAME_FLAG_MARK_LT` | This frame becomes the long-term picture in slot `slots & 3`. |
| 0x08 | `FRAME_FLAG_TARGET_IS_LT` | This frame predicts from a long-term reference; `slots` bits 2-3 name the slot. |
| 0x10 | `FRAME_FLAG_PAD` | Probe padding: a copy of a fragment the client already acknowledged, sent to fill a bandwidth probe. The client acknowledges it and discards it without touching frame assembly. |
| 0x20 | `FRAME_FLAG_MARK_TARGET` | The long-term mark in `slots` bits 0-1 applies to the picture this frame predicts from (`ref_frame_seq`), not to this frame. Set instead of `MARK_LT`, never with it; a client refuses a frame that has both. |

A client reads the 22-byte header whatever its HELLO says. The reference model
and the recovery protocol are in `design/h264-transport.md`.

## 6. Client to server: datagrams

`classify_inbound` (`ghostframe-protocol/src/protocol.rs`) routes a
client-to-server datagram on its first byte. The server calls it after the HELLO
gate.

| First byte | `InboundKind` | Message | Section |
| --- | --- | --- | --- |
| `0x01` | `Hello` | The feedback-stream FEEDBACK type byte. Not a datagram message: counted as unroutable. | 7 |
| `0x02`-`0x04`, `0x06` | `AckBatchV1` | Superseded ACK revisions. Counted and dropped. | 6.6 |
| `0x05` | `TileNack` | TILE_NACK | 6.5 |
| `0x07` | `LossReport` | LOSS_REPORT | 6.2 |
| `0x08` | `AckBatchV4` | ACK v4 | 6.1 |
| `0x0A` | `FrameAck` | FRAME_ACK | 6.4 |
| `0x0B` | `RepairRequest` | REPAIR_REQUEST | 6.3 |
| `0x10`-`0x7F` | `FrameFragment` | Not a client message. Counted as unroutable. | |
| `0x80`-`0xFF` | `TileFragment` | Not a client message. Counted as unroutable. | |
| anything else, and empty | `Unknown`, `Empty` | Counted as unroutable. | |

Inbound type bytes share a namespace with the feedback stream's but are routed
by a different dispatcher; never route a byte of one channel through the other's
(for example `0x05` is TILE_NACK here and INPUT on the stream). A new inbound
type is registered in `INBOUND_DISCRIMINATORS` in the same file, and two tests
fail if a type is routed without being registered or collides with another.

### 6.1 ACK v4, `FEC_ACK_V4_MSG_TYPE` 0x08 (`fec/feedback.rs`)

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x08` |
| 1 | 1 | `count`, 1 to `FEC_MAX_ACK_V4_ENTRIES` (72) |
| 2 | 6 x count | entries |

Entry (`BundleAck`): `bundle_seq u32`, `arrival_time_ms_lo16 u16` (the low 16
bits of the client's arrival time in milliseconds, used by the server's
delay-gradient estimator). There is one entry per bundle. The datagram must be
exactly `2 + 6 * count` bytes; trailing bytes are `TrailingBytes`. A client
repeats recent entries (`ACK_OVERLAP_COUNT` 8 in `ack.rs`; at most
`MAX_FRESH_ENTRIES_PER_BATCH` 64 fresh ones) so that one lost ACK costs
nothing.

### 6.2 LOSS_REPORT, `FEC_LOSS_REPORT_MSG_TYPE` 0x07

64 bytes (`FEC_LOSS_REPORT_LEN`), version 1. A decoder accepts any datagram of
at least 64 bytes and ignores trailing bytes of a later version.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x07` |
| 1 | 1 | version, 1 |
| 2 | 2 | `interval_ms` |
| 4 | 4 | `first_bundle_seq` |
| 8 | 4 | `last_bundle_seq` |
| 12 | 2 | `received` |
| 14 | 2 | `lost_pre_fec` |
| 16 | 2 | `recovered` |
| 18 | 2 | `residual_lost` |
| 20 | 2 | `repair_rx` |
| 22 | 2 | `repair_used` |
| 24 | 2 | `repair_wasted` |
| 26 | 16 | `loss_run_hist`: 8 x u16 |
| 42 | 2 | `reorder_max` |
| 44 | 2 | `recovery_p95_ms` |
| 46 | 2 | `rx_buffer_drops` |
| 48 | 2 | `recovery_allowance_ms` |
| 50 | 2 | `inter_arrival_us` |
| 52 | 2 | `blocks_unrecoverable` |
| 54 | 2 | `repair_requests_sent` |
| 56 | 2 | `repair_late` |
| 58 | 2 | `repair_skipped_deadline` |
| 60 | 2 | `src_lost_pre_fec` |
| 62 | 2 | `h264_frames_lost` |

All fields after byte 1 are u16 except the two sequence numbers. The server
uses the report to tell loss from congestion and to size repair
([repair.md](repair.md), [congestion-control.md](congestion-control.md)).

### 6.3 REPAIR_REQUEST, `FEC_REPAIR_REQUEST_MSG_TYPE` 0x0B

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x0B` |
| 1 | 1 | version, 1 |
| 2 | 1 | `count`, 1 to `FEC_MAX_REPAIR_REQUEST_ENTRIES` (16) |
| 3 | 5 x count | entries |

Entry (`RepairAsk`): `block_id u16`, `have u8` (symbols the client holds),
`missing u8` (rows it asks for), `first_new_idx u8` (the first repair row it
has not seen). The datagram must be exactly `3 + 5 * count` bytes.

### 6.4 FRAME_ACK, `FRAME_ACK_ENVELOPE` 0x0A

21 bytes (`FRAME_ACK_SIZE`), no trailing bytes allowed.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x0A` |
| 1 | 4 | `newest_seq` u32: the newest frame the client handled, decoded or refused |
| 5 | 8 | `decoded_mask` u64: bit `i` is frame `newest_seq - i` decoded |
| 13 | 8 | `refused_mask` u64: bit `i` is frame `newest_seq - i` refused |

Cumulative over the last 64 frames (in 31-bit serial order), so a lost
acknowledgement costs nothing. A client sends it only if it set
`HELLO_CAP_H264_ACKED_REF`.

### 6.5 TILE_NACK, `TILE_NACK_ENVELOPE` 0x05

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x05` |
| 1 | 1 | `count`, at most `TILE_NACK_MAX_ENTRIES` (64) |
| 2 | 7 x count | entries (`TILE_NACK_ENTRY_SIZE` 7) |

Entry: `frame_seq u32`, `tile_x u8`, `tile_y u8`, `pass_idx u8`. A tile pass is one
datagram, so an entry names a pass and no fragment. H.264 frames are never
NACKed: they recover through FEC, retransmission and the reference protocol.

### 6.6 Superseded messages

`0x02`-`0x04` and `0x06` were earlier ACK revisions. A datagram that leads with
one is classified `AckBatchV1`, counted (`ack_datagram_superseded_revision`) and
dropped; it has no decoder. An old client is thereby told apart from garbage.
The 0x06 ACK named a transmission by `wire_seq`; ACK v4 names a bundle.

## 7. The feedback stream

A client opens one bidirectional stream and writes feedback messages to it. A
message is a one-byte type and a fixed-size body, except INPUT, whose first two
bytes give its length. There is no length prefix or delimiter: the type byte
says how many bytes follow. The types are one namespace
(`ghostframe-protocol/src/feedback_stream.rs`); a collision is a failing test.

| Type | Const | Size | Direction | Message |
| --- | --- | --- | --- | --- |
| `0x01` | `FEEDBACK_MSG_TYPE` | 18 | client to server | FEEDBACK |
| `0x03` | `HELLO_MSG_TYPE` | 2 | client to server | HELLO |
| `0x04` | `DECODE_ERROR_MSG_TYPE` | 5 | client to server | DECODE_ERROR |
| `0x05` | `INPUT_MSG_TYPE` | 6 or 8 | client to server | INPUT |
| `0x07` | `DISPLAY_INFO_MSG_TYPE` | 11 | client to server | DISPLAY_INFO |
| `0x08` | `DISPLAY_MODE_MSG_TYPE` | 5 | client to server | DISPLAY_MODE |
| `0x09` | `RESET_REQUEST_MSG_TYPE` | 6 | client to server | RESET_REQUEST |
| `0x0B` | `STATS_SUBSCRIBE_MSG_TYPE` | 2 | client to server | STATS_SUBSCRIBE |

`0x02` and `0x06` are unassigned; `0x0A` is skipped because it is the FRAME_ACK
datagram. No type is 0x80 or above, so a feedback stream never begins with the
repair-status tag (section 8).

**Framing** (`FeedbackStreamReader`). A stream read can split a write, so the
reader keeps the unread tail, at most `FEEDBACK_TAIL_MAX` (64) bytes, until the
rest arrives. A first byte that is no type, or an INPUT message with an unknown
sub-kind, poisons the stream: the reader cannot find the next message, so it
drops everything unread (`Garbage`). A message with a bad value but a known
length (a RESET_REQUEST with an undefined reason, a STATS_SUBSCRIBE whose `on`
is neither 0 nor 1) is skipped and the stream stays in step.

### 7.1 FEEDBACK 0x01 (`ReceiverFeedback`, big-endian, 18 bytes)

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x01` |
| 1 | 8 | `timestamp_ns` u64 |
| 9 | 4 | `datagrams_received` u32 |
| 13 | 4 | `datagrams_recovered_fec` u32 |
| 17 | 1 | flags; bit 0 `suspension_detected` |

The client sends it about every 100 ms.

### 7.2 HELLO 0x03

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 | `0x03` |
| 1 | 1 | capability bits |

| Bit | Const | Meaning |
| --- | --- | --- |
| 0x01 | `HELLO_CAP_INDICES_RAW` | The client decodes PalRle payloads with flags bit 1 (`indices_raw`). |
| 0x02 | `HELLO_CAP_SUPPORTS_H264` | The client can decode H.264 and sample the result. Firefox WebGPU cannot and sends it clear. |
| 0x04 | `HELLO_CAP_H264_ACKED_REF` | The client sends the v2 H.264 feedback: RESET_REQUEST and FRAME_ACK. |
| 0xF8 | `HELLO_CAPS_RESERVED_MASK` | Reserved. A sender sets them to 0; the server ignores them. |

The server serves H.264 only to a client that set both 0x02 and 0x04; a client
with 0x02 alone is served tiles. HELLO is one-shot and is what makes a
connection the live session (section 2).

### 7.3 DECODE_ERROR 0x04

`[0x04][codec u8][tile_x u8][tile_y u8][error_code u8]`. `codec` is a `Codec`
value. `error_code` stays a raw byte so that the server logs a code a newer
client invented. `DecodeErrorCode`:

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

### 7.4 INPUT 0x05 (big-endian)

`[0x05][sub_kind u8][body]`. There is no length field: the sub-kind byte
(byte 1) sets the size (`InputMsg::required_len`). Key events carry X11 keysyms, not scan codes.

| Sub-kind | Event | Body | Size |
| --- | --- | --- | --- |
| `0x01` | pointer move | `x i16`, `y i16` | 6 |
| `0x02` | pointer button | `x i16`, `y i16`, `button u8`, `down u8` (non-zero is down) | 8 |
| `0x03` | wheel | `dx i16`, `dy i16`, in notches (one detent is 1; positive `dy` scrolls down, positive `dx` right) | 6 |
| `0x04` | key down | `keysym u32` | 6 |
| `0x05` | key up | `keysym u32` | 6 |

`INPUT_MAX_SIZE` is 8. Pointer coordinates are in the framebuffer's pixels. The
server clamps a wheel value before it injects it.

### 7.5 DISPLAY_INFO 0x07 and DISPLAY_MODE 0x08 (big-endian)

| Message | Layout | Size |
| --- | --- | --- |
| DISPLAY_INFO | `[0x07][max_w u16][max_h u16][scale_milli u16][mm_w u16][mm_h u16]` | 11 |
| DISPLAY_MODE | `[0x08][w u16][h u16]` | 5 |

`scale_milli` is the scale in thousandths (1000 is 1.0) and is authoritative;
the millimetre fields are advisory and no decision reads them. The server
answers a DISPLAY_MODE with no reply message: it clamps and applies it, and
reports the size it set in a frame-dimensions control tile (section 4.4).

### 7.6 RESET_REQUEST 0x09 (little-endian)

`[0x09][reason u8][frame_seq u32 LE]`, 6 bytes. `frame_seq` is the frame the
client was handling when it gave up. `ResetReason`:

| Value | Name | Sent when |
| --- | --- | --- |
| 1 | `DecoderFailure` | The decoder returned an error. |
| 2 | `Resolution` | Defined; the client's display resolution changed. |
| 3 | `NoDecoder` | No decoder could be opened. The server stops offering H.264 for the session. |
| 4 | `GateReset` | The reference gate found no decodable reference. |

### 7.7 STATS_SUBSCRIBE 0x0B

`[0x0B][on u8]`, 2 bytes, `on` 1 or 0. Only the live session may switch the
stats stream on.

## 8. The repair-status stream

A client opens a second bidirectional stream for the receive-side repair
outcomes that must arrive reliably. Its **first byte** is
`FEC_REPAIR_STATUS_STREAM_TAG` (0xF5), which the server consumes to tell the
stream from a feedback stream. A client may open more than one; the server reads
at most 8 per connection. Everything after the tag is a sequence of records
(`fec/repair_status.rs`):

```
[type u8][len u16 LE][body, len bytes]       len <= FEC_STATUS_MAX_RECORD_BODY (1020)
```

| Type | Const | Body |
| --- | --- | --- |
| `0x10` | `FEC_STATUS_RECOVERED` | `len` is a non-zero multiple of 4: a list of `bundle_seq u32` the client rebuilt from repair symbols. |
| `0x11` | `FEC_STATUS_CONTENT_REJECTED` | `len` is a non-zero multiple of 5: a list of `(bundle_seq u32, record_idx u8)`: the client received the bundle and refused that record's content. |
| `0x12` | `FEC_STATUS_DECLINED` | `[block_id u16][reason u8][k u8][missing bitmap]`, the bitmap `ceil(k/8)` bytes, one bit per source (bit `i` of byte `i/8`), no bit set at or past `k`; `len` is 5 to 36, `k` is non-zero. |

`DeclineReason`: 1 `Pruned`, 2 `Evicted`, 3 `InvalidSymbol`, 4 `LengthBound`,
5 `HeaderMismatch`. A DECLINED record means the client gave up on the block.

A RECOVERED record releases content on the server but acknowledges nothing: it
yields no RTT or bandwidth sample, which only an ACK v4 does. A CONTENT_REJECTED
record makes the server re-encode the tile fresh instead of resending cached bytes that would fail the same check (for an H.264 fragment it makes the frame suspect, as a loss verdict does).

Any violation (an unknown type, a bad length, a malformed DECLINED) is a
protocol error. The reader is failed for good (`StatusReader`), and the server
counts the stream as malformed and ignores its later bytes. A client that sees
a stream fail must open a new one.

## 9. The stats stream

The numbers for the stats panel travel on the **return half of the feedback
stream**, after a client sends STATS_SUBSCRIBE with `on` 1
(`ghostframe-protocol/src/stats.rs`). There is no capability bit and no
compatibility path: the web client is embedded in the server, so both always
ship together. The server's side uses its own type namespace and explicit
framing, because a stream read can split or join messages:

```
[type u8][len u16 LE][payload]          len <= SERVER_FRAME_MAX_LEN (16 KiB)
```

| Type | Const | Payload |
| --- | --- | --- |
| `0x01` | `SERVER_MSG_STATS_SCHEMA` | the metric list |
| `0x02` | `SERVER_MSG_STATS_SAMPLE` | one value per descriptor |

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

## 10. Changing the wire

1. **Edit `ghostframe-protocol`.** A layout, a type byte or a protocol constant
   lives here, with one encoder and one decoder for both sides. Keep the byte
   order rule: new little-endian. Listing variants instead of `_ =>` arms is a
   lint (`clippy::wildcard_enum_match_arm`) so that a new variant is a compile
   error at every site that must decide about it.
2. **Bump `WIRE_EPOCH`** (`ghostframe-protocol/src/lib.rs`) for any change to a
   message layout, type byte, framing or protocol constant that both sides
   read. Do not reuse or reinterpret a bit of the frozen FEC header (kinds `01`
   to `11`); a new frame format goes under kind `00`, which receivers reject
   today.
3. **Update the four crates that consume the wire:** `ghostframe-protocol`,
   `ghostframe-lib` (server), `ghostframe-client-core` (client) and
   `ghostframe-client-wasm` (the JS boundary). The wasm one is the easy one to
   miss, because a per-crate test run never touches it. The browser bundle
   carries the epoch and is embedded in the daemon, so
   `just build-release` is required, not `cargo build -p ghostframe-server`;
   then `just containers-build` for the e2e image.
4. **Register a new inbound datagram type** in `INBOUND_DISCRIMINATORS`
   (`protocol.rs`), and a new feedback-stream type in
   `FEEDBACK_STREAM_MSG_TYPES` and in `FeedbackStreamReader::next`. The test
   `stream_message_types_are_distinct` only checks the registered stream types
   for duplicates; the classifier tests fail on an inbound datagram type that is
   routed without being registered, or that collides.
5. **Regenerate generated headers if the C API changed.** The protocol crate's
   constants do not reach a C header. `ghostframe-server-capi/include/ghostframe.h`
   is checked in and diffed by `just ci-local`.
6. **Pin the bytes.** Golden tests assert the exact bytes of the frame headers
   (`fec/frame.rs`) and the feedback layouts (`fec/feedback.rs`); add one for a
   new layout.
7. **Extend the fuzz targets.** `fuzz/fuzz_targets/` holds cargo-fuzz targets
   outside the workspace, none of which links the AGPL library:

   | Target | Covers |
   | --- | --- |
   | `fec_frame` | `fec::frame` parse, `records`, `source_from_symbol`; encode/parse round trip |
   | `server_inbound_datagram` | every client-to-server datagram: `classify_inbound` and the decoder it names |
   | `feedback_stream` | `FeedbackStreamReader` over the feedback stream |
   | `repair_status_stream` | `StatusReader` |
   | `stats_wire` | the stats codecs |
   | `decode_tile_payload` | the tile payload decoders |
   | `handle_udp` | an unconnected `ClientNet` fed UDP packets (it stops in QUIC header parsing, so it covers little) |
   | `client_core_stateful` | a whole `ClientCore` driven through a sequence of operations |

   `just fuzz <target> <secs>` runs one, `just fuzz-corpus` seeds the corpus from
   the real encoders and `just fuzz-check` compiles every target on stable. A
   new parser needs a target, or a case in an existing one, in the same change.
