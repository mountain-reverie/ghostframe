/* SPDX-License-Identifier: MIT OR Apache-2.0 */
/*
 * Pins the C ABI layout of ghostframe_client.h (revision 1, GF_ABI_VERSION).
 * Compiled, never run, by ci/check-c-header.sh with and without -fshort-enums:
 * a width an enum would take from the compiler, or a field that moved, fails
 * the build.
 *
 * Changing an offset or size here is an ABI break: raise GF_ABI_VERSION
 * (ghostframe-client-capi/src/lib.rs) in the same change. Growing a struct at
 * its end is not a break, but the size below is then revision 2's, and the
 * rule for older callers (src/abi.rs) must still hold. A new field starts at or
 * after the sizeof pinned here, never in the tail padding (gf_client_config has
 * 6 bytes of it, gf_event 3): an older caller's padding is not zeroed.
 */
#include <stddef.h>
#include "ghostframe_client.h"

_Static_assert(sizeof(gf_result) == 4, "gf_result is 32 bits");
_Static_assert(sizeof(gf_event_type) == 4, "gf_event_type is 32 bits");
_Static_assert(sizeof(gf_handle_type) == 4, "gf_handle_type is 32 bits");

_Static_assert(sizeof(gf_rect) == 16, "gf_rect");
_Static_assert(sizeof(gf_plane) == 12, "gf_plane");
_Static_assert(offsetof(gf_plane, fd) == 0, "gf_plane.fd");
_Static_assert(offsetof(gf_plane, offset) == 4, "gf_plane.offset");
_Static_assert(offsetof(gf_plane, stride) == 8, "gf_plane.stride");

_Static_assert(sizeof(gf_display) == 10, "gf_display");
_Static_assert(offsetof(gf_display, max_width) == 0, "gf_display.max_width");
_Static_assert(offsetof(gf_display, max_height) == 2, "gf_display.max_height");
_Static_assert(offsetof(gf_display, scale_milli) == 4, "gf_display.scale_milli");
_Static_assert(offsetof(gf_display, mm_width) == 6, "gf_display.mm_width");
_Static_assert(offsetof(gf_display, mm_height) == 8, "gf_display.mm_height");

_Static_assert(sizeof(gf_client_config) == 80, "gf_client_config");
_Static_assert(offsetof(gf_client_config, struct_size) == 0, "config.struct_size");
_Static_assert(offsetof(gf_client_config, hostname) == 8, "config.hostname");
_Static_assert(offsetof(gf_client_config, state_dir) == 16, "config.state_dir");
_Static_assert(offsetof(gf_client_config, authkey) == 24, "config.authkey");
_Static_assert(offsetof(gf_client_config, supports_h264) == 32, "config.supports_h264");
_Static_assert(offsetof(gf_client_config, indices_raw) == 33, "config.indices_raw");
_Static_assert(offsetof(gf_client_config, n_export_buffers) == 36, "config.n_export_buffers");
_Static_assert(offsetof(gf_client_config, n_preferred_modifiers) == 40, "config.n_preferred_modifiers");
_Static_assert(offsetof(gf_client_config, preferred_modifiers) == 48, "config.preferred_modifiers");
_Static_assert(offsetof(gf_client_config, control_url) == 56, "config.control_url");
_Static_assert(offsetof(gf_client_config, display) == 64, "config.display");

_Static_assert(sizeof(gf_event) == 280, "gf_event");
_Static_assert(offsetof(gf_event, struct_size) == 0, "event.struct_size");
_Static_assert(offsetof(gf_event, kind) == 4, "event.kind");
_Static_assert(offsetof(gf_event, width) == 8, "event.width");
_Static_assert(offsetof(gf_event, height) == 12, "event.height");
_Static_assert(offsetof(gf_event, frame_id) == 16, "event.frame_id");
_Static_assert(offsetof(gf_event, message) == 20, "event.message");
_Static_assert(offsetof(gf_event, disconnect_expected) == 276, "event.disconnect_expected");

_Static_assert(sizeof(gf_frame) == 120, "gf_frame");
_Static_assert(offsetof(gf_frame, struct_size) == 0, "frame.struct_size");
_Static_assert(offsetof(gf_frame, frame_id) == 4, "frame.frame_id");
_Static_assert(offsetof(gf_frame, buffer_id) == 8, "frame.buffer_id");
_Static_assert(offsetof(gf_frame, handle_type) == 12, "frame.handle_type");
_Static_assert(offsetof(gf_frame, width) == 16, "frame.width");
_Static_assert(offsetof(gf_frame, height) == 20, "frame.height");
_Static_assert(offsetof(gf_frame, drm_modifier) == 24, "frame.drm_modifier");
_Static_assert(offsetof(gf_frame, drm_format) == 32, "frame.drm_format");
_Static_assert(offsetof(gf_frame, n_planes) == 36, "frame.n_planes");
_Static_assert(offsetof(gf_frame, planes) == 40, "frame.planes");
_Static_assert(offsetof(gf_frame, acquire_fence_fd) == 88, "frame.acquire_fence_fd");
_Static_assert(offsetof(gf_frame, n_damage) == 92, "frame.n_damage");
_Static_assert(offsetof(gf_frame, damage) == 96, "frame.damage");
/* Appended after revision 1, which ended at `damage` (104 bytes). */
_Static_assert(offsetof(gf_frame, has_input_echo) == 104, "frame.has_input_echo");
_Static_assert(offsetof(gf_frame, input_latency_us) == 108, "frame.input_latency_us");
_Static_assert(offsetof(gf_frame, server_latency_us) == 112, "frame.server_latency_us");
_Static_assert(offsetof(gf_frame, echo_source) == 116, "frame.echo_source");

_Static_assert(GF_ABI_VERSION == 1, "ABI revision 1");
