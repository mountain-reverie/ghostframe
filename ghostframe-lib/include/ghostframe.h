/* SPDX-License-Identifier: AGPL-3.0-or-later */

#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>



/**
 * Initial bitrate seed. Sized for a typical broadband first-paint
 * burst (2 Mbps); the estimator will adapt within a few hundred ms.
 */
#define BweWrapper_INITIAL_BPS 2000000

/**
 * Inline capacity for the coverage list per key.
 * Sized for typical bundled-PalRle and single-pass-Cdf53 cases without
 * heap allocation.
 */
#define COVERAGE_INLINE_CAPACITY 8

/**
 * Coverage map capacity. Sized to hold all in-flight passes for a full
 * 1920×1080 Cdf53 emission cycle with headroom: 2040 tiles × 14 passes ×
 * 2 frames of RTT ≈ 57,120 entries. Round up to 60,000.
 *
 * At 5,000 the map evicts entries faster than ACKs arrive, causing
 * `ack_entry_miss` on more than half of all ACK datagrams and permanently
 * blocking `tile_fully_acked` from returning true.
 *
 * TODO(m3.3e): make this a function of `(cols × rows × max_passes × rtt_frames)`
 * instead of a fixed const; at 4K @ 60 fps the worst case grows ~8× further.
 */
#define FRAGMENT_COVERAGE_CAPACITY 60000

#define CACHE_CAPACITY 32768

/**
 * The wire revision this build speaks; see the module docs. Starts at 1.
 */
#define WIRE_EPOCH 1

/**
 * Maximum number of *fresh* entries the client packs into one batch
 * before flushing.
 */
#define MAX_FRESH_ENTRIES_PER_BATCH 64

/**
 * Trailing overlap count the client appends to each batch. A single dropped
 * ACK batch therefore needs ACK_OVERLAP_COUNT + 1 consecutive drops to lose
 * any entry.
 */
#define ACK_OVERLAP_COUNT 8

/**
 * Number of progressive passes emitted per Cdf53 tile.
 * = 1 sign-bit-plane + 13 magnitude bit-planes covering worst-case
 * 14-bit signed coefficients after 3 levels of CDF 5/3 lifting on
 * 8-bit input.
 */
#define CDF53_PASS_COUNT 14

/**
 * Per-tile coefficient count per channel: 1024 (32×32 tile).
 */
#define CDF53_COEFFS_PER_CHANNEL 1024

/**
 * Number of color channels encoded: BGR (alpha dropped, always 0xFF).
 */
#define CDF53_CHANNELS 3

/**
 * Total coefficients per tile = 3072.
 */
#define CDF53_TOTAL_COEFFS (CDF53_CHANNELS * CDF53_COEFFS_PER_CHANNEL)

/**
 * The most bytes one CDF 5/3 pass payload can take, whatever the pixels: three
 * channels of `[u16 len][RLE plane]`, an RLE plane at most twice its 128 bytes
 * (a literal `0x7F` or `0x80..=0xFF` costs a 2-byte escape), plus the 2-byte
 * `present_passes` prefix on pass 0. Reached exactly by an all-ones plane.
 */
#define MAX_PASS_PAYLOAD ((3 * (2 + (2 * (CDF53_COEFFS_PER_CHANNEL / 8)))) + 2)

/**
 * Maximum colors in a PalRLE palette. Tiles with more unique colors fall
 * through the classifier to Cdf53.
 */
#define MAX_PALETTE_COUNT 16

/**
 * Persistent palette table capacity.
 */
#define PALETTE_TABLE_SLOTS 256

/**
 * The most bytes one PalRle payload can take, whatever the tile: flags and
 * palette id (2), the bundled palette's count byte (1) and `MAX_PALETTE_COUNT`
 * BGRA colours, and the nibble-RLE of the 1024 indices at its worst, one byte
 * per pixel when no two neighbours match. (The `indices_raw` variant is 514
 * bytes, so the RLE form is the larger.) Reached exactly by a tile whose
 * indices alternate every pixel.
 */
#define MAX_PAL_RLE_PAYLOAD (((2 + 1) + (MAX_PALETTE_COUNT * 4)) + 1024)

/**
 * Sentinel tile coordinates marking an eviction notice. Distinct from
 * `FRAME_DIMENSIONS_SENTINEL_*` (0xFF) so the two control messages cannot
 * be confused for one another.
 */
#define EVICTION_SENTINEL_X 254

#define EVICTION_SENTINEL_Y 254

/**
 * Most symbols (sources + repair rows) one block can address.
 */
#define FEC_MAX_SYMBOLS 256

#define FEC_LOSS_REPORT_MSG_TYPE 7

#define FEC_ACK_V4_MSG_TYPE 8

#define FEC_REPAIR_REQUEST_MSG_TYPE 11

#define FEC_LOSS_REPORT_LEN 64

#define FEC_MAX_REPAIR_REQUEST_ENTRIES 16

#define FEC_MAX_ACK_V4_ENTRIES 72

/**
 * Byte 0 bits 7-6: the frame kind. Kind 00 is reserved and rejected: it is
 * the escape for any later format (rev 7, a frozen header).
 */
#define FEC_KIND_MASK 192

/**
 * Kind 01. Byte 0 also holds LAST (bit 5), `t_adv` (bits 4-2) and the scheme (bits 1-0).
 */
#define FEC_FRAME_SOURCE 64

/**
 * Kind 10. Byte 0 also holds the RTT hint code (bits 5-2) and the scheme (bits 1-0).
 */
#define FEC_FRAME_REPAIR 128

/**
 * Kind 11. Bits 5-0 are reserved and must be zero.
 */
#define FEC_FRAME_PLAIN 192

#define FEC_SCHEME_RS_CAUCHY 0

/**
 * SOURCE byte 0 bit 5: the last source of its block.
 */
#define FEC_FLAG_LAST 32

#define FEC_SOURCE_HEADER_LEN 8

#define FEC_REPAIR_HEADER_LEN 9

#define FEC_PLAIN_HEADER_LEN 5

#define FEC_RECORD_LEN_PREFIX 2

/**
 * len u16 + bundle_seq u32 in front of the records in a coded symbol.
 */
#define FEC_SYMBOL_OVERHEAD 6

/**
 * A bundle's record bytes must be <= max_datagram - FEC_RECORDS_HEADROOM so the
 * block's repair (FEC_REPAIR_HEADER_LEN + FEC_SYMBOL_OVERHEAD + records) still fits.
 */
#define FEC_RECORDS_HEADROOM (FEC_REPAIR_HEADER_LEN + FEC_SYMBOL_OVERHEAD)

#define FEC_STATUS_RECOVERED 16

#define FEC_STATUS_CONTENT_REJECTED 17

#define FEC_STATUS_DECLINED 18

#define FEC_STATUS_MAX_RECORD_BODY 1020

/**
 * First byte of the repair-status bidi stream, before the first record. The
 * server routes every client-opened bidi stream to its feedback handler, so
 * this tag tells it which stream it is looking at. No feedback-stream message
 * type is >= 0x80, so a feedback stream never begins with it.
 */
#define FEC_REPAIR_STATUS_STREAM_TAG 245

#define FEEDBACK_SIZE 18

/**
 * Receiver loss/suspension report (see [`crate::feedback::ReceiverFeedback`]).
 */
#define FEEDBACK_MSG_TYPE 1

/**
 * One-shot capability advertisement, `[HELLO_MSG_TYPE, caps]`.
 */
#define HELLO_MSG_TYPE 3

/**
 * Encoded length of a HELLO message.
 */
#define HELLO_SIZE 2

/**
 * Per-tile decode failure report.
 */
#define DECODE_ERROR_MSG_TYPE 4

/**
 * Input event (pointer, wheel, key). A sub-kind byte follows.
 */
#define INPUT_MSG_TYPE 5

/**
 * Client request for a fresh IDR, `[RESET_REQUEST_MSG_TYPE, reason,
 * frame_seq u32 LE]`; see [`ResetRequest`].
 */
#define RESET_REQUEST_MSG_TYPE 9

/**
 * Encoded length of a reset request.
 */
#define RESET_REQUEST_SIZE 6

/**
 * Client display capability advertisement.
 */
#define DISPLAY_INFO_MSG_TYPE 7

/**
 * Client display mode request.
 */
#define DISPLAY_MODE_MSG_TYPE 8

/**
 * Client request to start or stop the server's connection-stats stream,
 * `[STATS_SUBSCRIBE_MSG_TYPE, on]` with `on` 1 or 0; see
 * `ghostframe_protocol::stats::StatsSubscribe`. 0x0A is skipped: it is the frame-ack
 * datagram envelope.
 */
#define STATS_SUBSCRIBE_MSG_TYPE 11

/**
 * Encoded length of a stats subscribe message.
 */
#define STATS_SUBSCRIBE_SIZE 2

/**
 * HELLO capability bit 0: the client can decode `indices_raw` PalRLE
 * payloads (PalRLE flags bit 1).
 */
#define HELLO_CAP_INDICES_RAW 1

/**
 * HELLO capability bit 1: the client can decode H.264 and sample the
 * resulting `GPUExternalTexture` (`texture_external`). Firefox WebGPU
 * cannot, and sends this bit clear so the server never emits unplayable
 * H.264.
 */
#define HELLO_CAP_SUPPORTS_H264 2

/**
 * HELLO capability bit 2: the client speaks the v2 H.264 feedback -- it sends
 * reset requests (stream 0x09) and, in later phases, frame acks (datagram
 * 0x0A). It does not gate whether H.264 is sent: that is
 * [`HELLO_CAP_SUPPORTS_H264`] alone. Every client reads the 22-byte v2 frame
 * header; this bit says only that the client also gives feedback.
 */
#define HELLO_CAP_H264_ACKED_REF 4

/**
 * HELLO capability bits that must be zero today; the server ignores them.
 */
#define HELLO_CAPS_RESERVED_MASK 248

/**
 * Encoded length of a DECODE_ERROR message.
 */
#define DECODE_ERROR_SIZE 5

/**
 * Encoded length of a DISPLAY_INFO message.
 */
#define DISPLAY_INFO_SIZE 11

/**
 * Encoded length of a DISPLAY_MODE message.
 */
#define DISPLAY_MODE_SIZE 5

/**
 * The longest INPUT message ([`InputMsg::PointerButton`]), in bytes.
 */
#define INPUT_MAX_SIZE 8

/**
 * The most bytes the reader holds back after [`Next::NeedMore`]. A partial
 * message is shorter than the longest message, [`FEEDBACK_SIZE`] (18); 64 is
 * the bound the server has always asserted and leaves room to grow.
 */
#define FEEDBACK_TAIL_MAX 64

#define DATAGRAM_HEADER_SIZE 16

#define TILE_HEADER_SIZE 8

/**
 * Sentinel `wire_seq` value meaning "not yet stamped by the emitter".
 * Used at construction sites (`fragment_tile`)
 * to make the convention named and greppable. The `ReliableTileEmitter`
 * overwrites this with a real per-session monotonic value at submit time.
 */
#define UNSTAMPED_WIRE_SEQ 0

/**
 * Most source fragments one H.264 access unit may claim.
 *
 * [`MAX_H264_ACCESS_UNIT_BYTES`] at the smallest fragment worth sending
 * (~1 KiB) is 16384; the largest legitimate access unit (an 8K keyframe at
 * ~1.18 KiB per fragment) needs ~14k. The server refuses to send a frame that
 * needs more ([`fragment_frame_ref`]) and the client refuses to assemble one.
 */
#define MAX_FRAME_FRAGMENTS 16384

/**
 * Most payload bytes one H.264 access unit may buffer before it is dropped.
 */
#define MAX_H264_ACCESS_UNIT_BYTES ((16 * 1024) * 1024)

/**
 * Registry of sentinel tile coordinates allocated for control messages.
 * Tile coords are `u8`; each allocation below is structurally impossible
 * as a real tile at any sensible resolution, so the receiver routes on it
 * without a new datagram type or version negotiation. Allocated so far:
 *
 * - `(0xFF, 0xFF)` -- `FRAME_DIMENSIONS_SENTINEL_X`/`_Y`, below.
 * - `(0xFE, 0xFE)` -- `eviction::EVICTION_SENTINEL_X`/`_Y`
 *   (`ghostframe-protocol/src/eviction.rs`).
 *
 * Each sentinel consumed here is a real cost, not a free bit: it lowers
 * the maximum addressable tile column/row by one. Two allocations put the
 * ceiling at 254 tiles (8128 px at the 32px tile size this protocol uses),
 * down from 255 (8160 px) with one. Both are far beyond any resolution
 * this system targets, but the trade is real, so it is recorded here
 * rather than discovered by a future implementer doing the arithmetic.
 *
 * Allocate a fourth control message by extending this list -- or by
 * introducing a `ControlKind` predicate that decodes intent from the
 * sentinel pair instead of adding more magic coordinates, if the list
 * grows past a couple more entries.
 *
 * Sentinel tile coordinates marking a control message that carries the
 * current frame dimensions rather than pixel data. Tile coords are `u8`;
 * 0xFF (255) is structurally impossible at any sensible resolution
 * (would imply >8000 px width), so the receiver can route on the sentinel.
 */
#define FRAME_DIMENSIONS_SENTINEL_X 255

#define FRAME_DIMENSIONS_SENTINEL_Y 255

/**
 * Bit 31 of frame_seq distinguishes tile datagrams from frame datagrams.
 * Frame datagrams: bit 31 = 0. Tile datagrams: bit 31 = 1.
 */
#define TILE_DATAGRAM_FLAG (1 << 31)

#define FRAME_HEADER_SIZE 22

/**
 * `wire_seq` value of a datagram the ledger does not track: the receiver
 * never acknowledges it and the sender never judges it lost.
 */
#define NO_ACK 4294967295

/**
 * `ref_frame_seq` of a frame that references no earlier frame (an IDR), or
 * whose reference the sender does not know.
 */
#define REF_FRAME_NONE 4294967295

/**
 * Frame flag bit 0: the frame is an IDR (self-contained).
 */
#define FRAME_FLAG_IDR 1

/**
 * Frame flag bit 1: nothing may reference this frame.
 */
#define FRAME_FLAG_NON_REF 2

/**
 * Frame flag bit 2: this frame is marked as a long-term reference.
 */
#define FRAME_FLAG_MARK_LT 4

/**
 * Frame flag bit 3: this frame predicts from a long-term reference.
 */
#define FRAME_FLAG_TARGET_IS_LT 8

/**
 * Frame flag bit 4: this datagram is probe padding, a copy of a fragment the
 * receiver already acknowledged, sent to fill a bandwidth-probe cluster. The
 * receiver acknowledges it (that is the measurement) and discards it without
 * touching any frame assembly.
 */
#define FRAME_FLAG_PAD 16

/**
 * Frame flag bit 5: the long-term mark in `slots` bits 0-1 applies to the
 * short-term picture this frame predicts from (`ref_frame_seq`), not to this
 * frame. An encoder that marks with MMCO 3 (openh264) makes the carrier's
 * predecessor the long-term picture, where MMCO 6 (`FRAME_FLAG_MARK_LT`)
 * marks the carrier. Set instead of `FRAME_FLAG_MARK_LT`, never with it (a
 * receiver refuses the frame). A receiver ignores it on a frame that is
 * non-reference or predicts from a long-term picture: neither can carry such
 * a marking.
 */
#define FRAME_FLAG_MARK_TARGET 32

/**
 * Envelope discriminator byte for the per-pass NACK datagram
 * (client → server).
 */
#define TILE_NACK_ENVELOPE 5

/**
 * Size on the wire of a single NACK entry.
 */
#define TILE_NACK_ENTRY_SIZE 7

/**
 * Maximum number of NACK entries per datagram. Mirrors the ACK envelope's
 * cap so a NackBatcher can use the same chunking pattern.
 */
#define TILE_NACK_MAX_ENTRIES 64

/**
 * Datagram discriminator of the H.264 frame acknowledgement.
 */
#define FRAME_ACK_ENVELOPE 10

/**
 * Encoded length of a [`FrameAck`].
 */
#define FRAME_ACK_SIZE (((1 + 4) + 8) + 8)

/**
 * Mask of the frame number: the low 31 bits (bit 31 is the tile flag).
 */
#define FRAME_SEQ_MASK 2147483647

/**
 * Server-to-client frame type: the metric list.
 */
#define SERVER_MSG_STATS_SCHEMA 1

/**
 * Server-to-client frame type: one value per descriptor.
 */
#define SERVER_MSG_STATS_SAMPLE 2

/**
 * Largest payload of one server-to-client frame.
 */
#define SERVER_FRAME_MAX_LEN (16 * 1024)

#define TILE_SIZE 32

#define BPP 4

/**
 * Most tiles per axis a server serves. The wire carries a tile's column and
 * row as one byte, and `0xFE`/`0xFF` mark messages that are not a tile
 * (`EVICTION_SENTINEL_*`, `FRAME_DIMENSIONS_SENTINEL_*`), so a grid of 254
 * keeps every real tile below both sentinels on both axes.
 */
#define MAX_GRID_TILES_PER_AXIS 254

/**
 * The widest or tallest picture, in pixels, a server serves:
 * `MAX_GRID_TILES_PER_AXIS` tiles of `TILE_SIZE`. Display negotiation, the
 * display ceiling and attach mode all stop here, so no mode is granted that
 * the tile grid cannot address.
 */
#define MAX_SERVED_DIMENSION (MAX_GRID_TILES_PER_AXIS * TILE_SIZE)

#define TILE_BYTES (uintptr_t)((TILE_SIZE * TILE_SIZE) * BPP)

/**
 * Bundles a `GhostframeServer` with the tokio `Runtime` that owns its
 * background tasks.  Drop order matters: the server (and its spawned
 * IoBridge task) must be dropped *before* the runtime shuts down.
 *
 * Opaque to C callers (cbindgen emits a forward declaration).
 * Rust callers should use `GhostframeServer` directly.
 */
typedef struct FfiHandle FfiHandle;

/**
 * Opaque pointer returned to C callers.
 */
typedef struct FfiHandle *GfServerHandle;

/**
 * The input events of the connected client, delivered to the embedder.
 * Every function pointer is required except `release_held`.
 *
 * Callbacks run on the library's own threads, never on the thread that
 * called `gf_server_new_with_options`, and may run concurrently with each
 * other and with the display callback: marshal to your own event loop.
 * They must return promptly, must not call back into this library (in
 * particular not `gf_server_destroy`), and must not unwind (no C++
 * exception, no `longjmp`).
 */
typedef struct GfInputCallbacks {
  /**
   * Passed back as the first argument of every callback. It must stay
   * valid until `gf_server_destroy` returns.
   */
  void *user_data;
  void (*pointer_move)(void *user_data, int16_t x, int16_t y);
  void (*pointer_button)(void *user_data, int16_t x, int16_t y, uint8_t button, bool down);
  /**
   * `dx` and `dy` are in notches, already clamped by the library.
   */
  void (*wheel)(void *user_data, int16_t dx, int16_t dy);
  void (*key)(void *user_data, uint32_t keysym, bool down);
  /**
   * Optional (may be NULL). Release every key and button the embedder
   * pressed on the client's behalf and has not released. Called once by
   * `gf_server_destroy`, after all other callbacks have stopped, on the
   * thread that called it: the one callback that runs on the caller's
   * thread.
   */
  void (*release_held)(void *user_data);
} GfInputCallbacks;

/**
 * The display-mode requests of the connected client, delivered to the
 * embedder. The same threading rules as `GfInputCallbacks` apply.
 */
typedef struct GfDisplayCallbacks {
  /**
   * Passed back as the first argument of `set_output`. It must stay valid
   * until `gf_server_destroy` returns.
   */
  void *user_data;
  /**
   * The largest output, in pixels. A request above it is clamped, never
   * rejected. Both must be non-zero.
   */
  uint16_t ceiling_width;
  uint16_t ceiling_height;
  /**
   * Apply a resolution and a scale (1000 is 100 %) together. Returns 0 on
   * success, non-zero on failure. Requests are debounced, so a resize
   * drag arrives as a few calls, not one per pixel.
   */
  int32_t (*set_output)(void *user_data, uint16_t width, uint16_t height, uint16_t scale_milli);
} GfDisplayCallbacks;

/**
 * Everything `gf_server_new_with_options` takes.
 *
 * The struct grows by appending fields. An embedder sets `struct_size` to
 * `sizeof(GfServerOptions)` of the header it was built against, and a newer
 * library accepts that older, smaller struct and reads only the fields
 * `struct_size` covers. A `struct_size` below the first version's size (the
 * end of `display`) is refused.
 */
typedef struct GfServerOptions {
  /**
   * `sizeof(GfServerOptions)` of the caller's header.
   */
  uint32_t struct_size;
  /**
   * The four strings follow the rules of `gf_server_new`: non-null,
   * NUL-terminated.
   */
  const char *hostname;
  const char *authkey;
  const char *state_dir;
  const char *control_url;
  /**
   * NULL: the client's input is dropped.
   */
  const struct GfInputCallbacks *input;
  /**
   * NULL: the client's display-mode requests are dropped.
   */
  const struct GfDisplayCallbacks *display;
} GfServerOptions;

/**
 * A rectangle of a frame, in pixels from its top-left corner.
 */
typedef struct GfRect {
  uint32_t x;
  uint32_t y;
  uint32_t width;
  uint32_t height;
} GfRect;

/**
 * One frame for `gf_server_try_submit_frame`. The struct grows by appending
 * fields, with the rule of `GfServerOptions`: set `struct_size` to
 * `sizeof(GfFrame)` of the header the caller was built against; a newer
 * library accepts a smaller struct and reads only the fields it covers. A
 * `struct_size` below the first version's size (the end of `timestamp_us`)
 * is refused. Zero the whole struct before filling it: a zero in a field
 * added later means what the library did before the field existed.
 */
typedef struct GfFrame {
  /**
   * `sizeof(GfFrame)` of the caller's header.
   */
  uint32_t struct_size;
  uint32_t width;
  uint32_t height;
  /**
   * Bytes per row, at least `width * 4`.
   */
  uint32_t stride;
  /**
   * BGRA pixels, valid for `stride * height` bytes during the call. The
   * library copies them; they need not outlive it.
   */
  const uint8_t *pixels;
  uint32_t timestamp_us;
  /**
   * What changed since the last frame the library took (a call that
   * returned `0`): `damage_count` rectangles, valid during the call. Every
   * pixel that differs from that frame must lie in one of them; the
   * library then skips the rest of the picture. Rectangles may overlap and
   * reach outside the frame. After a call that returned `1`, the next
   * frame's damage must include the dropped frame's.
   *
   * Null means the embedder does not know what changed, and the library
   * compares the whole frame. Send that whenever in doubt.
   *
   * Read, with `damage_count`, only when `struct_size` covers both.
   */
  const struct GfRect *damage;
  /**
   * Rectangles at `damage`. `0` with a non-null `damage` says the pixels
   * are those of the last frame taken.
   */
  uint32_t damage_count;
} GfFrame;



/**
 * Create and start a new GhostframeServer.
 * Returns a handle on success, or null on failure.
 *
 * The node must be able to join without a person: pass a non-empty `authkey`
 * (a Tailscale auth key), or a `state_dir` that already holds a joined node.
 * Sign-in URLs are redacted from the logs, so a node with neither could only
 * wait for a sign-in nobody can see; it fails instead (null).
 *
 * The server has no input injector and no display controller: the client's
 * input and display-mode requests are dropped. Use
 * `gf_server_new_with_options` to receive them.
 *
 * # Safety
 * All string pointers must be valid, NUL-terminated C strings.
 */
GfServerHandle gf_server_new(const char *hostname,
                             const char *authkey,
                             const char *state_dir,
                             const char *control_url);

/**
 * Create and start a new GhostframeServer that hands the client's input and
 * display-mode requests to the embedder. Returns a handle on success, or
 * null on failure. Everything `gf_server_new` says about the strings and the
 * join applies.
 *
 * `options->struct_size` must be the `sizeof(GfServerOptions)` of the header
 * the caller was built against. A library with a larger struct than the
 * caller's accepts it and reads only the fields that size covers, so an
 * embedder built against an older header keeps working. It is refused (null)
 * when below the size of the first version, that is when it does not cover
 * `display`.
 *
 * Fails (null) when `options` is null, `struct_size` is too small, a string
 * is null, a required callback is NULL (`pointer_move`, `pointer_button`,
 * `wheel` and `key` when `input` is given; `set_output` and non-zero
 * ceilings when `display` is given), or the server cannot start.
 *
 * The option structs are copied during the call; they need not outlive it.
 * Each `user_data` must stay valid until `gf_server_destroy` returns.
 *
 * The callbacks run on the library's own threads, never on the calling
 * thread, possibly concurrently with each other. The one exception is
 * `release_held`, run by `gf_server_destroy` on its caller's thread.
 * After `gf_server_destroy` returns no callback is running and none will
 * run.
 *
 * # Safety
 * `options` must point to memory readable for `options->struct_size` bytes,
 * whose string and callback struct pointers are valid as described above.
 */
GfServerHandle gf_server_new_with_options(const struct GfServerOptions *options);

/**
 * Submit a frame for tiling and transmission.
 * Returns 0 on success, -1 on failure (including a null argument, or a frame
 * geometry that is zero, larger than 8128 per edge, has a stride below
 * `width * 4`, or spans 4 GiB or more).
 *
 * # Safety
 * `handle` must be a valid pointer from `gf_server_new`.
 * `pixels` must be valid for `stride * height` bytes.
 */
int32_t gf_server_submit_frame(GfServerHandle handle,
                               uint32_t width,
                               uint32_t height,
                               uint32_t stride,
                               const uint8_t *pixels,
                               uint32_t timestamp_us);

/**
 * Submit a frame without waiting. Never blocks, and may be called from any
 * thread, concurrently with `gf_server_submit_frame`; frames from
 * concurrent callers reach the encoder in the order they took a queue slot.
 *
 * Returns:
 * - `0`  -- queued.
 * - `1`  -- the queue is full: nothing was copied and the frame is dropped.
 *   The library keeps nothing and retries nothing, so the client goes on
 *   showing an older frame until a later call returns `0`. Submit the
 *   *latest* pixels again then, not the dropped ones.
 * - `-1` -- error: a null argument, `frame->struct_size` below the first
 *   version's size, a bad geometry (as for `gf_server_submit_frame`), a
 *   `damage_count` above 65536 (with or without `damage`), or the server
 *   has shut down.
 *
 * Quality refinement of a still picture advances with the submissions, so
 * an embedder whose screen goes still keeps ticking with
 * `gf_server_try_submit_unchanged`.
 *
 * # Safety
 * `handle` must be a valid pointer from `gf_server_new` or
 * `gf_server_new_with_options`. `frame` must point to memory readable for
 * `frame->struct_size` bytes, whose `pixels` is valid for `stride * height`
 * bytes and whose `damage`, when not null, for `damage_count` rectangles.
 */
int32_t gf_server_try_submit_frame(GfServerHandle handle, const struct GfFrame *frame);

/**
 * Tell the library that the screen is still what the last frame it took
 * showed (the last `gf_server_try_submit_frame` that returned `0`), of
 * `width` x `height` pixels. Never blocks; callable from any thread.
 *
 * The library sharpens a picture that stopped changing a little more with
 * every submission, so an embedder that renders nothing while its screen is
 * still calls this instead, at about its frame rate, for as long as a client
 * is connected. It costs no pixel copy.
 *
 * Returns:
 * - `0`  -- queued.
 * - `1`  -- the queue is full: the tick is dropped, and the next one says
 *   the same.
 * - `2`  -- the library holds no screen to apply a tick to: before the
 *   first frame, while a client that just connected is still being sent
 *   whole pictures, after a frame the library dropped. Nothing was queued.
 *   Submit the current pixels (either submit function) and tick again once
 *   they are queued. This repeats for a few tens of frames after a client
 *   connects, and a tick can be answered `2` once more after the pixels
 *   went in. It also repeats for as long as the library drops every frame
 *   (a GPU that fails, say): an embedder that renders only to answer a
 *   `2` should give up after some tens in a row.
 * - `-1` -- error: a null handle, a size the library does not serve, or the
 *   server has shut down.
 *
 * # Safety
 * `handle` must be a valid pointer from `gf_server_new` or
 * `gf_server_new_with_options`.
 */
int32_t gf_server_try_submit_unchanged(GfServerHandle handle,
                                       uint32_t width,
                                       uint32_t height,
                                       uint32_t timestamp_us);

/**
 * Number of WebTransport clients currently connected.
 *
 * `0` means no consumer exists for a frame, so the caller's capture loop
 * should skip the scrape entirely: without this gate a capture backend keeps
 * copying full framebuffers at the frame rate regardless of demand. Returns
 * `0` for a null handle, which is also the "do not capture" answer — a
 * caller that lost its handle has nothing to feed anyway.
 *
 * Non-blocking. Prefer `gf_server_wait_for_client` while idle rather than
 * polling this in a sleep loop: the sleep interval lands in full between a
 * client connecting and the first frame being captured.
 *
 * # Safety
 * `handle` must be a valid pointer from `gf_server_new`, or null.
 */
uintptr_t gf_server_connected_session_count(GfServerHandle handle);

/**
 * Block until at least one WebTransport client is connected.
 *
 * This is the idle gate for a C capture loop: it wakes on the connect event
 * itself, so the first frame goes out without the latency a poll interval
 * would add. Returns as soon as a client is already connected.
 *
 * `timeout_ms` of 0 waits indefinitely.
 *
 * Returns:
 * - `> 0` — the number of connected clients; start capturing.
 * - `0`   — `timeout_ms` elapsed with no client. Call again to keep waiting.
 * - `-1`  — terminal: null handle, or the server event loop has exited and no
 *   client can ever arrive. The caller should stop, not retry.
 *
 * Blocks the calling thread. The server's own event loop runs on its internal
 * multi-threaded runtime and keeps making progress meanwhile, which is what
 * lets the client this call is waiting for actually connect.
 *
 * # Safety
 * `handle` must be a valid pointer from `gf_server_new`, or null.
 */
int32_t gf_server_wait_for_client(GfServerHandle handle, uint32_t timeout_ms);

/**
 * Destroy a GhostframeServer and free its resources.
 *
 * Stops the server's threads and waits for any callback in flight to
 * return, so after this returns no callback is running and none will run.
 * Then calls the input `release_held` callback, if one was given, on the
 * calling thread. Must not be called from a callback.
 *
 * # Safety
 * `handle` must be a valid pointer from `gf_server_new` or
 * `gf_server_new_with_options`, or null.
 */
void gf_server_destroy(GfServerHandle handle);
