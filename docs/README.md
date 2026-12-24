# Ghostframe documentation

Start with [architecture.md](architecture.md); it names every component and
points at the document that covers it in depth. For building, testing and the
repository layout, read [DEVELOPERS.md](../DEVELOPERS.md); for the traps that are
expensive to rediscover, and for reading a live session's logs,
[AGENTS.md](../AGENTS.md).

| Document | Covers |
|---|---|
| [architecture.md](architecture.md) | Components, threads, the server pipeline from capture to the wire, the clients, the session lifecycle |
| [wire-protocol.md](wire-protocol.md) | Every message on the wire, with byte layouts, and how to make a wire change |
| [codecs.md](codecs.md) | Tiles, dirty detection, the tile codecs (Solid, PalRle, CDF 5/3), H.264 in summary, the frame-mode decision, the lossless guarantee |
| [repair.md](repair.md) | How a lost datagram is repaired: the ledger, ARQ, FEC v2, and how they hand off |
| [congestion-control.md](congestion-control.md) | How the send rate is chosen: the bandwidth estimator, probing, the published estimate and its consumers |
| [design/h264-transport.md](design/h264-transport.md) | The H.264 path in full: acknowledged references, recovery, the rate policy, probes |
| [design/cdf53-gpu-encode.md](design/cdf53-gpu-encode.md) | The fused CDF 5/3 GPU encoder and its self-test |
| [design/diagnostics-and-traces.md](design/diagnostics-and-traces.md) | Diagnostics bundle and end-to-end input-to-display trace design, implemented Phase 0/1 scope and later phases |
| [ci.md](ci.md) | The CI jobs and how to reproduce them locally |
| [go-crash-cores.md](go-crash-cores.md) | Collecting a Go crash core from a test binary |

`specs/` holds measured baselines, a few design notes and the FEC v2 revisions
(for example [specs/fec-v2/fec-v2-rev7.md](specs/fec-v2/fec-v2-rev7.md), the
frozen FEC frame header). `reviews/` holds dated project reviews; they describe
the code as it was on their date, and the remediation plans they once linked to
are no longer in the tree.
