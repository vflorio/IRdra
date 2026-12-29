# Roadmap

What is left to build, in order, and how. The target design is described in [README.md](README.md#architecture).
Each phase ends with something that runs and is checked on the board; a phase is done when its exit check passes.

Legend: `[ ]` to do, `[~]` in progress, `[x]` done.

## Board checks to run

The exit checks of the phases written without the board at hand, gathered so they can be run in one session.
Run from `firmware/`; `<IP>` is the address in the `network up` line of the boot log.
Phases 0 and 1 all passed on the board on 2026-12-14.

Phase 0, the firmware still selects channels:

- [x] `./flash.sh -m` builds, flashes and opens the monitor; the log shows `IRdra 0.1.0, irdra-xxxxxx (aa:bb:…)` and `selected CH0`.
- [x] Typing `5` and Enter in the monitor logs `selected CH5 (S3..S0 = 0101)`; `16` and `abc` are refused with a message and change nothing.
- [x] `./console.sh -d 2 $(seq 0 15)` steps through all channels; S0–S3 on the multimeter match the binary value of each.

Phase 1, network:

- [x] Boot log, in order: `PHY ready at MDIO address 0`, `link up, 100 Mbit/s full duplex`, `network up: <IP>/<prefix> via <gateway>`.
- [x] The MAC printed at boot is the one on the sticker (or in `esptool read_mac`) plus 3 in its last byte, the hostname `irdra-xxxxxx` is its last three bytes, and both show up in the router's DHCP lease list.
- [x] `curl -i http://<IP>/status` gives `200` and the JSON of the README; a second call a few seconds later shows `uptimeMs` grown by as much.
- [x] `curl -i -X POST http://<IP>/status` gives `405` with `Allow: GET`; `curl -i http://<IP>/nope` gives `404`; both with a JSON `error`.
- [x] Unplug the cable: the log shows `link down` once (not repeated). Plug it back in: `link up, …` once, and `/status` answers again within a few seconds.
- [x] `seq 20 | xargs -P20 -I{} curl -s -o /dev/null -w '%{http_code}\n' http://<IP>/status | sort | uniq -c` prints `20 200`; repeat it a few times.
- [x] `nc <IP> 80` left idle is closed by the board after about 10 s; while it is open, `curl http://<IP>/status` still answers.
- [x] With the network up and under the 20-request load, the console still selects channels without delay.
- [x] Boot with the cable unplugged: the console works, and plugging the cable in later brings the network up.

When a check fails, copy the log from boot to the failure: the phase notes below say where each piece lives.

## Phase 0 — Repository layout

- [x] Create `core/` (crate `irdra-core`), `no_std`, edition 2024, with its own `rust-toolchain.toml` on stable so `cargo test` runs on the host.
  - How: `core/` is not in a workspace with `firmware/`, because `firmware/.cargo/config.toml` forces the Xtensa target and `build-std`; the firmware depends on it with `irdra-core = { path = "../core" }`.
  - Dependencies kept to `heapless`, `serde` (no default features) and `serde-json-core`, added when phase 2 first uses them.
  - A root `rustfmt.toml` (width 120, `use_small_heuristics = "Max"`) keeps the existing style for both crates.
- [x] Move `Channel` from `firmware/src/lib.rs` to `core/` (it has no hardware in it); `Mux` stays in the firmware.
- [x] Add a `check.sh` at the root: `cargo fmt --check`, `cargo clippy -D warnings` and `cargo test` in `core/`, `cargo build --release` and clippy in `firmware/`.

Exit check: `./check.sh` passes; the firmware still flashes and selects channels as today.
Status: done, checked on the board.

## Phase 1 — Ethernet and the async runtime

The biggest risk: everything else depends on the network, and the esp-hal Ethernet driver is still behind the `unstable` feature.

- [x] Move the firmware to the embassy executor through `esp-rtos`, with `embassy-time` at 1 MHz ticks.
  - esp-rtos 0.4 (the last release on esp-hal 1.2, whose EMAC driver the probe validated; esp-rtos 0.5 needs esp-hal 1.3), embassy-executor 0.10, embassy-net 0.9.
  - The console is now an async task: line editing and command parsing moved to `core::console`.
- [x] PHY probe (`src/bin/phy_probe.rs`, `./flash.sh -b phy-probe -m`): the esp-hal 1.2 EMAC driver with `ApllClock` on GPIO17 finds the PHY at address 0, ID `0007:c0f1` (LAN8710A, revision 1), straps MODE 111 (all capable, auto-negotiation).
  - Found on the way: the PHY must be powered (GPIO12) only after the clock is running, because its nRST has no capacitor. The probe does it from its `Phy::init`, which runs inside `Ethernet::new` after the clock is configured; the real firmware does the same.
- [x] Link up at 100 Mbit/s full duplex and frames received from the network, with the IR circuit wired as in the schematic.
- [x] Bring up embassy-net on top of the async driver (`Ethernet::into_async`), reusing the probe's power-sequencing `Phy` wrapper around `GenericPhy`.
  - `firmware/src/net/phy.rs`: `BoardPhy` powers the PHY from `init`, and reads the link at most every 250 ms: `GenericPhy::poll_link` wakes its caller at once, which would have kept the embassy-net runner reading MDIO in a busy loop. The runner is woken by an embassy timer for the next reading instead.
  - Fallback if the esp-hal driver misbehaves under load: the `esp-emac` or `ph-esp32-mac` crates, both bare metal with embassy-net support.
- [x] DHCP, with the hostname `irdra-XXXXXX` from the last three bytes of the MAC; log the address on the console.
  - MAC and hostname are derived in `core::net::Identity`; the hostname is sent as DHCP option 12. mDNS (so that `irdra-XXXXXX.local` resolves) is still phase 7.
- [x] Minimal HTTP server: a fixed pool of worker tasks, one TCP socket each, a hand-written HTTP/1.1 parser (request line, `Content-Length`, no chunked bodies), `GET /status` returning version, uptime and link state.
  - How: `picoserve` is the alternative if it fits the pool-of-sockets model and builds on Xtensa; decide after a short try, and prefer the hand-written parser if it adds more than it saves.
  - Decided: hand-written. `core::http` parses and renders, `core::api` routes and builds the JSON; `api::serve(bytes, snapshot) -> NeedMore | Reply | Abort` is the whole request handling as one pure function, tested on the host. The firmware's 20 workers only read, call it, write and close.
  - Requests that cannot fit (1 KiB, head and body) are refused with 431 or 413 as soon as that is known; chunked bodies get 501; idle connections are dropped after 10 s.
  - Found on the board: with 20 clients reconnecting back to back (40 rounds of 20), about 1 connection in 1000 is refused with a RST. A worker listens again only after its previous client has closed, so a SYN can find every worker still hanging up. Harmless at the documented limit; solved in phase 7.
- [x] Watch the link: log link down and up, keep the stack running across a cable unplug.
  - Each PHY reading goes through `core::net::link_change`, so every transition is logged once; `/status` reports the last reading.
  - On the board, the network is back about 2 s after the link: embassy-net drops the address on link down and DHCP gets it again.

Static RAM with 20 workers: about 119 KiB of the 192 KiB of DRAM (80 KiB of worker buffers, 18 KiB of Ethernet DMA), leaving about 73 KiB of stack.

Exit check: `curl http://irdra-XXXXXX.local/status` (or by IP) answers; unplugging and replugging the cable, it answers again within a few seconds; 20 parallel `curl` requests are all served.
Status: done, checked on the board by IP (`.local` came with mDNS in phase 7).

## Phase 2 — Codes and signals in `core/`

- [x] `code`: parse and format `protocol:device[.subdevice]:function`; which protocols take a subdevice and what it defaults to when omitted (`nec1` without subdevice means `~device`).
  - Defaults as in IRP: `nec1` and `nec2` take `255 - device`, `necx1` and `necx2` take the device; `panasonic` and `sony20` need one; the others have none.
  - A `Code` is valid by construction (every field within the protocol's range) and stores the subdevice resolved, so `nec1:4:8 == nec1:4.251:8`; formatting leaves out a default subdevice. Protocol names are accepted in any case.
- [x] `signal`: `Signal { carrier_hz, duty, intro, repeat, min_repeats }`, frames as `heapless::Vec<u16, 512>` of marks and spaces starting and ending with a mark, plus the trailing gap in microseconds as a separate `u32`, because some gaps exceed 65 ms.
  - How: frame timing is given either as a fixed gap after the last mark or as a fixed period from the start of the frame (the `^108m` of NEC); both are turned into the trailing gap when the frame is built.
  - Encoders build frames with a `FrameBuilder` in IRP units: same-kind durations merge (biphase), a trailing space joins the gap, and an extent can start inside the frame (JVC). Its errors are encoder bugs, returned as `FrameError` instead of panicking on the board.
  - Duty is a percentage, 33 by default. A `Signal` is about 2.1 KiB (two 1 KiB frames): phase 3 keeps signals in statics, not on task stacks.
- [x] Encoders, with the field layout and timings in a doc comment on each, written in IRP notation (`core/src/ir/encode.rs`):
  - [x] `nec1`, `nec2` (repeats the full frame instead of the ditto), `necx1`, `necx2` (8-unit lead-in);
  - [x] `rc5`, `rc6` mode 0, with the toggle passed in by the caller;
  - [x] `sony12`, `sony15`, `sony20` (three frames at a 45 ms period: `min_repeats = 2`);
  - [x] `panasonic` (Kaseikyo with OEM bytes 2 and 32, XOR check byte);
  - [x] `jvc`, `rca` (58 kHz), `rca38` (38.7 kHz).
  - Carriers are the IRP ones, so the NEC family is at 38.4 kHz, where suitd sent `nec1` at 38.0 kHz; the timings are the same.
- [x] Tests: reference vectors for every protocol from known-good transmitters (the existing vectors for nec1, necx2, rc6, sony, panasonic and rca are ported as they are), total frame length for the period-based protocols, refusal of malformed codes and out-of-range fields.
  - From the lab-director vectors (suitd on the lab's Arduino blasters): `necx2:7.7:104` and `nec1:0.191:21` duration for duration, the TCL `rca`/`rca38` bits `0xF2D0D2`, the Panasonic bytes, the Sony fields and 45 ms frames, the RC6 107 ms frames and toggle.
  - Encoded by hand from the IRP: the full frames of `rc5:5:35`, `rc6:0:32` and `sony12:1:51`; the NECx1 ditto; JVC lead-in and 59.08 ms period.
  - Still without a vector from a real transmitter: `nec2`, `necx1`, `rc5`, `sony20`, `jvc`. The phase 5 loopback shows that the board decodes what it encodes; only a real device can show that both are right.
- [x] Raw keys: `Signal` from `{carrierHz, intro, repeat?, minRepeats?}`, validated (even length, every duration non-zero, no mark over 20 ms, carrier 20–100 kHz, at most 512 durations).
  - Also refused: a space inside a frame over 32 767 µs (the 15 bits of an RMT entry at 1 µs), and `minRepeats` without a repeat frame. Errors name the frame and the index of the bad duration.

Exit check: `cargo test` in `core/` passes, with every protocol covered.
Status: done, 62 tests in `core/` pass.

## Phase 3 — Transmitting one key

- [x] `tx`: RMT TX channel on GPIO4 (GPIO33 since the second perfboard), 4 memory blocks (512 durations), 1 µs ticks, idle level low, carrier modulation on with high and low counts computed from `carrier_hz`, duty and the RMT source clock.
  - How: one frame per RMT transmission (`await` its completion), the trailing gap waited on with an embassy `Timer`. Frames over 512 durations are already refused by validation, so no refill or wrap mode is needed.
  - Done (`firmware/src/ir/tx.rs`). On the ESP32 the RMT runs from its 80 MHz source clock, divided by 80 per channel for the 1 µs ticks; the carrier is counted in source clock cycles (`signal::carrier_cycles`: 38.4 kHz is 2083 cycles, 687 high). `Frame::pulse_pairs` gives the RMT entries, the last with a zero space, which ends the transmission after the last mark; a test checks that every encoded frame stays within the RMT's 15-bit durations.
  - The `Transmitter` owns RMT channel 0 and the mux, so the mux only switches while SIG is low. It waits for the end of the previous frame's gap before each frame, so a key never starts inside the gap of the one before, whichever channel it was on.
  - Its job, signal and RMT entries (`TxMemory`, about 3.5 KiB) live in a static: the job is parsed straight into it (`accept`), so no task future or stack frame carries a 450-byte job or a 2 KiB signal. Clippy counts every formatting temporary of a function towards its frame, so the log lines of the tasks are in small synchronous helpers.
  - Static RAM is now about 166 KiB (the 33 KiB raw pool is the largest addition), leaving about 29 KiB of stack, down from 73 KiB.
- [~] Check the timing: carrier frequency and duty for 36, 38, 40 and 56 kHz; NEC lead-in 9 ms / 4.5 ms; total NEC frame period 108 ms with dittos; Sony three frames at 45 ms.
  - No oscilloscope needed. In this phase: a phone camera shows the IR LED flashing (most front cameras do not filter IR), and the TV tells whether the key works.
  - The precise check comes with phase 4: the board's own receivers measure what it sends (the TSOP at 1 µs, the TSMP98000 counting carrier cycles), so the bench loopback of phase 5 is the timing check.
  - Optional, about 10 €: a USB logic analyser (8 channels, 24 MHz, `fx2lafw` firmware, PulseView) on SIG (GPIO33) shows the carrier and every frame exactly, and is worth having for phase 6.
  - So far: the IR LED flashes on a phone camera, and a TV turns on and off with its NEC power key (38.4 kHz) from channel 0, by console and by HTTP. Codes published by the same maker for its models of another region did not work: device codes can differ by region, so a remote's codes are best learned from the remote itself (phase 4).
  - Checked by the loopback of phase 5: carriers from 36 to 40 kHz (measured 0 to 3 % low, the receiver's error included), the lead-ins within 250 µs, the NEC period of 108 ms and the Sony one of 45 ms within 1 ms. Left: the duty cycle and the carriers of 56 and 58 kHz, which need a logic analyser or an oscilloscope.
- [x] `POST /channels/{n}/send` with no queue yet (busy → `503`), and the console command `send <channel> <code> [holdMs]`.
  - The whole job is sent, keys `keyDelayMs` apart, by the HTTP worker or the console that holds the transmitter's lock; another request gets `503` (`reply_lane_full`) while it is held. `/cancel` answers `501` until the queue of phase 6.
  - Checked on the board: `200` with `durationMs` 67 for one NEC key and 1957 for `holdMs: 2000` (intro and 18 dittos); `503` for a request during a held key; `400` for an unknown protocol or field, `404` for channel 16; an rc5 key and a raw key 300 ms apart.
- [ ] Verify that a held key (`holdMs: 2000`) is seen as held, not as repeated presses, by a real receiver of each protocol family.

Exit check: a real device on a channel reacts to a key of each protocol, short and held.
Status: NEC works on a TV, short; held keys and the other protocol families wait for devices that use them.

## Phase 4 — Capturing

- [x] `rx`: RMT RX channel on GPIO5 (inverted: the TSOP output is active low), 4 memory blocks, 1 µs ticks, glitch filter at the maximum (~3 µs), idle threshold 15 ms; re-arm immediately after each burst. A burst may hold several frames (RCA's gap is 7.4 ms): `capture` splits them at spaces of 6 ms or more, so the threshold may be anything from 6 ms up.
  - Done (`firmware/src/ir/rx.rs`), on RMT channel 4, whose 4 blocks follow the transmitter's. The ESP32 cannot refill an RMT receiver, so a burst over 256 entries is dropped and logged.
  - The receiver task never waits for the learner: it copies each burst into one of 4 shared buffers, queues its index and re-arms; the learner (`firmware/src/ir/learn.rs`) owns the grouper and gives each buffer back. A burst that finds no free buffer is dropped and logged.
- [x] PCNT unit on GPIO14 counting the TSMP98000 carrier pulses; read and clear it at the end of each frame; `carrier = pulses / total mark time`.
  - How to validate: transmit known carriers (36, 38, 40, 56, 58 kHz) from one of the board's own channels at the receivers and compare. If the estimate is off by more than about 2 %, because the TSOP envelope is stretched or shortened by tens of microseconds per mark, switch to measuring the period directly: a second RMT RX channel on GPIO14 at 80 MHz resolution with one memory block records the first few dozen carrier cycles of the frame (the TX and TSOP channels then get 3 and 4 blocks).
  - Validated with the channel 0 LED at about 15 cm from the receivers, read and cleared per burst: 36 kHz +0.04 %, 38 kHz −1.0 to −1.3 %, 40 kHz −1.0 %. Within 2 % without correction, so `MARK_EXCESS_US` stays 0 and no second RMT channel is needed for 36–40 kHz.
  - At 48, 56 and 58 kHz the TSOP38238 does not follow: its output breaks into marks of tens of microseconds, so neither the frame nor the carrier comes out. See the open question on 56–58 kHz remotes.
- [x] `capture` in `core/`: group frames into a key press (ends after 250 ms of silence); split intro and repeats; recognise a ditto (a short frame that differs from the intro) versus full-frame repeats.
  - Done (`core/src/ir/capture.rs`). A `Grouper` takes each burst with its start time and carrier pulse count, and ends a `Press` when a later burst or a `poll` finds 250 ms of silence (`deadline_us` says when to poll). The press keeps the intro, the first repeat frame, the number of repeats and the measured gaps; frames of fewer than two marks are dropped as noise, and a later frame unlike the first repeat marks the press `irregular`.
  - A press is about 2 KiB: the grouper keeps the one it ended and lends it out (`push` and `poll` return `Option<&Press>`, `ended()` gives it again), so the firmware never copies a press onto a stack.
  - Gaps not measured are filled in: 50 ms after a lone frame; after a single repeat, the gap that keeps the intro's period (exact for NEC dittos).
  - Carrier: pulses over the total mark time, with the receiver's mark excess as a parameter, since the TSOP marks are longer than the real ones. Meanwhile the decoder's `rca`/`rca38` threshold is at 45 kHz, so that the low error cannot flip it.
- [x] `POST /learn` returning the raw capture, and the console command `learn`.
  - Every press is decoded, logged on the console in one line, and rendered once into a shared 6.5 KiB buffer with a sequence number. `POST /learn?timeoutMs=` (default 10 000, at most 60 000) waits for the next press and sends the head, then the JSON in pieces copied from the buffer, since it can be larger than a worker's 1 KiB response buffer; `200 {"ok": false, "error": "no key press within … ms"}` on timeout. The console's `learn` waits 30 s and prints the JSON.
- [x] Flag captures overlapping a transmission of the board (`duringTx`): the transmitter publishes the span of the last key it sent, from its first frame to its last mark, and the learner checks it with `Press::overlaps`.

Exit check: a key pressed on a remote comes back with intro, repeats and a carrier within 2 % of the real one; replaying the capture as a raw key works on the device.
Status: done, checked on the board:
- A TV remote's keys decode, NEC at about 37.7 kHz: most keys repeat with dittos (`nec1`), its volume keys repeat the whole frame (`nec2`), which the decoder tells apart.
- Loopback: codes sent by the board come back decoded as sent, flagged `duringTx`, with the carrier above. A held key captured from the remote, replayed as a raw key, comes back with the same code and repeat count and every duration within 34 µs.
- The same held key, replayed as a raw key from channel 0, changes the TV's volume as the remote does.

Found on the way, both in the phase 1 network code, invisible until a reply grew past a few hundred bytes or a request lasted more than 10 s:
- Frames of about 500 bytes and more never left the board. esp-hal asks the EMAC to insert the TCP and IP checksums (smoltcp computes none), and the EMAC skips the insertion when the frame does not fit in its TX FIFO, so the frame goes out with a wrong checksum and every retransmission is dropped too. `firmware/src/net.rs` wraps the driver so that smoltcp computes the outgoing checksums; the EMAC still verifies the incoming ones.
- smoltcp aborts a connection once its timeout passes without a packet from the client, whether or not data waits to be acknowledged, despite its documentation. The socket timeout is now off while the board works on a request (a long job, a learn waiting for a key) and back on while the reply is written.
- The 80 KiB of HTTP worker buffers moved to `dram2`, the 96 KiB the bootloader leaves free (`#[ram(reclaimed)]`, zeroed at boot): about 91 KiB of stack now, with the receiver and learner statics added.

## Phase 5 — Decoding and the learning workflow

This is what makes the board useful for completing key maps, so it comes before the parallel scheduler.

- [x] Decoders in `core/decode`, one per encoder, with a ±25 % timing tolerance:
  - How: measure the protocol's unit from the lead-in or from the shortest durations, then classify each mark and space as a multiple of it; biphase protocols (RC5, RC6) are decoded on the half-bit grid.
  - Disambiguation that timings alone cannot do: carrier (`rca` against `rca38`), lead-in length (`nec1` against `necx2`), repeat kind (`nec1` dittos against `nec2` full frames), bit count (Sony 12, 15 and 20).
  - Report the toggle bit for RC5 and RC6.
  - Done (`core/src/ir/decode.rs`). Each frame is measured for two things: the unit (the remote's clock, within ±25 % of nominal) and the receiver's mark excess (marks longer and spaces shorter by the same time, as the TSOP does, up to 200 µs). Both are solved on the lead-in and the short durations, then refined on every duration of up to four units until stable. So the capture of phase 4 does not need to correct the TSOP.
  - Lead-ins within ±25 %, other durations within 0.45 units of a whole number of units. The NECx1 ditto is too short to measure: it is read on the intro's grid.
  - A short press gives no repeat frame: it decodes as `nec1` or `necx2`, the common variants; `nec2` and `necx1` need the key held. Without a carrier measurement, RCA decodes as `rca`.
- [x] Property tests: for every protocol and a spread of field values, `decode(encode(code))` gives `code` back, also with each duration randomly stretched or shortened by up to 20 %.
  - The 20 % (of the unit) jitter is tested with up to ±5 % of clock error, ±10 % with 10 % jitter, and 80–120 µs of mark excess. Measured on 20 000 frames per case: no failure except RC5 with alternating bits at 20 % jitter, 7 in 20 000, where the noise makes the frame genuinely ambiguous.
- [x] `GET /events` (server-sent events), one `capture` event per key press, several subscribers at once.
  - Done. `core::history` keeps the last two presses rendered and numbered, so a reader still sending one press does not lose it when the next arrives; `/learn` and `/events` read the same buffers. The number is the event's `id`. The second buffer costs 6.5 KiB of RAM, leaving about 87 kB of stack.
  - At most 3 subscribers, since each holds an HTTP worker; one more gets `503`. A client that closes gives its place back at once; one that vanishes is found by the keep-alive comment, sent every 15 s of silence, within 25 s.
  - Checked on the board with the channel 0 LED at the receivers: 3 subscribers get the same events in the same order, 20 keys in 6 s all arrive, captures over 1 KiB arrive whole, 60 clients that come and go leave every place free, and a client cut off the network without closing is dropped after 23 s.
  - Found on the way: `sony20` and `rca38` keys held for 600 ms do not decode, while at 300 ms they do. Their gaps between frames are shorter than the 15 ms idle threshold, so the whole press is one burst; it overflows the 256 RMT entries, is dropped, and only its tail is seen. See the open questions.
- [x] Bench loopback check: a console command and a host script that send each protocol on one channel, with its LED pointed at the receivers, and compare the decoded capture with what was sent.
  - Done. The comparison of the console's `loopback <channel>` is in `core::loopback`: code, exact number of repeats, carrier within 4 %. `tools/loopback.py` goes over `/send` and `/events`, and adds the limits of each field, random codes, short presses, the lead-in, the frame period, the toggle and a raw replay. Its client, `tools/irdra.py`, is the one `tools/learn.py` will use.
  - On the board, on channel 0: 12 protocols of 12 from the console; 540 checks of 540 from the host (7 codes per protocol, 3 seeds). Sent on another channel, every check fails, as it must.
  - Frames start late by 50 to 200 µs typically, 400 at most (0.4 % of a NEC period), part of it being the receiver's own timestamps: each frame is started, and each burst timed, by a task once it wakes up. Harmless to receivers; the lateness adds up over the repeats of a held key, since each period counts from the actual start of the frame before.
  - `rca` is not covered (58 kHz, see the open questions).
- [x] Host tool `tools/learn.py` (Python, standard library only):
  - takes a list of key names, asks to press each in turn, listens on `/events`;
  - asks for every key twice and accepts it only if both presses decode to the same code (or, for raw ones, match within tolerance);
  - warns when a key decodes to the same code as an earlier one, or uses a protocol or device different from the rest of the remote;
  - writes a JSON map `{ "name", "protocol", "codes": { "KEY": "code" or { "raw": … } } }` and can resume an interrupted session;
  - optionally replays each learned key on a channel and asks whether the device reacted.
  - Done. Two presses in a row must agree. A press too short to repeat agrees with a longer one, which then names the variant (`nec1` or `nec2`, `necx1` or `necx2`). A key equal to another is kept only if confirmed; one from another device is only warned about. What it decides is tested by `tools/test_learn.py`, run by `check.sh`.
  - Tried on the board with the channel 0 LED in place of the remote: decoded and raw keys, presses that disagree, duplicates, skipping, going back, resuming, replaying, and a board that resets in the middle of a session (noticed after 35 s of silence; what was learned is kept).

Exit check: a full remote is learned with `tools/learn.py`, and every key of the resulting map, replayed through `/send`, works on the device.
Status: done. A remote was learned with `tools/learn.py` and its map replayed on the device.

## Phase 6 — Parallel channels

- [x] `sched` in `core/`, pure: 16 lanes, each a bounded FIFO of jobs; a `next(now) -> Decision` function returning which lane transmits next, or how long to wait; per-lane toggle state; completion and cancel bookkeeping.
  - How: the firmware task calls it in a loop, performs the decision with `tx` and `mux`, then reports back the frame end times. All the policy is tested on the host with a simulated clock.
  - Done (`core/src/jobs/sched.rs`). `Scheduler<K>` is generic over the key, so the firmware decides what a key holds (a `Code` and `holdMs`, or raw pool slots). `next(now)` answers `Send { lane, key, toggle }`, `Wait { until }`, `Idle`, or `Busy` while a key is in flight; `sent(end, gap)` reports the key done and returns its job when that job is over.
  - Keys move out of the scheduler when sent, and come back in `Finished.unsent` or `Refused.keys` when cancelled or refused, so raw pool slots can always be released.
  - A job reports `Sent { wait_us, duration_us }` (the `waitMs` and `durationMs` of the reply) or `Cancelled`. Size: 16 × 4 jobs × 32 keys, about 32 KiB with 16-byte keys. It goes in a static.
- [x] Policy tests: earliest due key first, ties round-robin; a key holds the transmitter for all its frames; the trailing gap and `keyDelayMs` are given to other lanes; no lane starves when every other lane keeps sending; cancel never cuts a key.
  - After a cancel, the next job of the lane waits for the last key's gap, not for the key delay of the job cancelled.
  - Also: a lone job is timed exactly (key, gap and delay back to back); toggles flip per key and per lane, and carry over to the lane's next job; a cancel between two keys ends the job at once.
- [x] Raw pool: 32 frame slots shared by all lanes, allocated when a request is accepted and freed when its key is about to be sent; a request that does not fit gets `503` before anything is queued.
  - Done (`core/src/jobs/key.rs`, `core/src/jobs/send.rs`). The parser validates each raw duration as it reads it, straight into a pool slot, so a 512-duration frame is never held on the stack. It records every slot it takes and gives them all back if the request is refused at any point.
  - Slots are not `Clone` and are released by value (`Key::release`), so a slot cannot be released twice. The pool is about 33 KiB and goes in a static, behind the same lock as the scheduler.
  - Request buffer: 1 KiB per worker, plus one of 8 KiB shared by all, for the raw keys that need it (the largest, as captured, is 6.6 KiB). A request moves to it once its head gives its size, and holds it only until its body is parsed, 10 s at most; another one waits up to 5 s, then gets `503`.
- [x] Firmware: the arbiter task, the job completion signal back to the HTTP workers, `POST /channels/{n}/cancel`, per-lane queue depth in `/status`.
  - Done (`firmware/src/ir/arbiter.rs` over `core/src/jobs/queue.rs`, which puts the scheduler and the pool behind one lock). Each HTTP worker and the console is a `Client`, with one job at a time and a signal for its end; the ticket of a job is its client's number.
  - The arbiter runs on an interrupt executor. On the executor of the other tasks, requests with raw keys arriving during a held key delayed a repeat by up to 5.9 ms; from the interrupt, by 0.26 ms at most.
  - The receiver's task runs there too, and its idle threshold goes from 15.0 to 15.1 ms. A phase 4 bug found here: Sony codes whose gap is 15.0 ms (`sony20` with six bits set) lost two presses in three, the next frame starting while the RMT was being re-armed. `tools/loopback.py` now always sends codes with the gaps nearest to the threshold.
  - `duringTx` looks at the last 16 keys sent, not only at the last: under load, other channels send between the end of a press and its report.
  - A client that goes away does not cancel its job: the worker finds out when it replies.
  - RAM: 61 KiB for the queue and the pool, 88 of the 96 KiB of `dram2` for HTTP; 60 KiB are left for the stack.
  - Checked on the board: a full lane and a full pool (`503`), cancel with a key in flight, between keys and during the last key, raw keys of two 512-duration frames, 8 of them at once, a client that stops halfway through a large request.
- [ ] Load check on the bench: 16 concurrent sequences of 10 keys, each on its own channel, all complete; every frame on the scope is intact; per-key timing within each lane matches its `keyDelayMs` or more.
  - `tools/load.py` passes: 160 keys in 27 s, no sequence shorter than alone, and the frames of channel 0, seen by the receivers, all intact, also with `keyDelayMs` of 1 s.
  - Left: the frames of the other 15 channels, which need an LED moved to the receivers (`tools/load.py -c`) or a logic analyser.

Exit check: the load check passes, and a single sequence sent alone is timed exactly as in phase 3.
Status: built. Alone, one NEC key takes 67 ms, 2 s of hold 1956 ms, and three keys are `keyDelayMs` apart within 1 ms; the load check passes on channel 0, the other channels are still to be looked at.

## Phase 7 — Hardening

- [x] Hardware watchdog (RWDT) fed by the arbiter loop; a panic or a stuck task reboots the board.
  - Done (`core/src/watch.rs`, `firmware/src/sys/watchdog.rs`, `firmware/src/sys/reset.rs`), in two layers. The arbiter, the main executor and the network stack check in, each saying how long it may take until it does again (the arbiter, for every frame); a task beside the arbiter restarts the board if one is late, and otherwise feeds the RWDT, which resets the chip after 5 s.
  - The cause of a restart is kept in RTC memory, so the next boot tells a panic from a stuck task and from the `reboot` command.
  - Checked on the board with a build that fails on command: a panic, an endless loop in a task, interrupts left off and an arbiter that waits forever each end in a restart, within 7 s, with the right cause in `/status`. A key held for 10 s and a raw key with a gap of 9 s do not.
- [x] HTTP timeouts: a connection that sends nothing for 5 s is closed; a request body larger than the buffer gets `413`.
  - The `413` was there since phase 1. A client that does not acknowledge a reply still has 10 s.
- [x] No refused connections when clients reconnect at once: keep a worker's next socket listening while it hangs up the previous one, or answer from a spare socket with `503`.
  - Neither was the point. Measured with 20 clients reconnecting back to back, there were two causes:
    - The EMAC had 8 receive buffers. Connections that arrive together overflowed them, and a lost SYN is sent again after 1 s: one in four was lost already with 8 clients. Now there are 24, and 16 in 8000 are lost with 20 clients.
    - embassy-net takes every frame there is before any other task runs, so the FINs of 20 clients and their next SYNs went through before a worker could listen again. `firmware/src/net.rs` now hands it 2 frames at a time.
  - With two workers more than clients (22), none of 8000 requests was refused; with 20 workers, 2 of 2000.
  - Spare sockets, tried first, made no difference once the frames came in small batches.
- [x] Counters in `/status`: frames sent per channel, captures, decode failures, refused requests, link drops, last reset reason.
- [x] Network configuration stored in flash (`esp-storage`): static address or DHCP, hostname; set from the console.
  - Done (`core/src/net/settings.rs`, `firmware/src/net/settings.rs`): one record with a CRC in the first sector of the `nvs` partition, applied at the next boot. A record that cannot be read means DHCP and the default hostname.
- [x] mDNS announcement of `irdra-XXXXXX.local` and an `_irdra._tcp` service, so hosts find boards without a DHCP reservation.
  - Done (`core/src/net/mdns.rs`, `firmware/src/net/mdns.rs`), without probing for name conflicts. Checked with Avahi: the name resolves and the service is listed with its address, port and version.
- [x] Version from `git describe` embedded at build time and reported by `/status` and the console banner.

Found on the way: encoding a code took 12 KiB of stack in the arbiter's interrupt, on top of whatever task it interrupted, because signals of 2 KiB were passed by value. Encoders now build short frames, copied into the transmitter's signal in place.
Measured by filling the stack with a pattern: 11.7 KiB used at most by sending, 12.7 KiB while saving the settings, of 30 KiB (the last 4 KiB are beyond the stack guard).

Exit check:

- [x] `tools/loopback.py <IP>` with the channel 0 LED at the receivers: the encoders' output path and the arbiter's loop have changed since it last passed.
  - 136 checks of 136 on channel 0, and as many on channels 14 and 15.
- [x] Unplug the cable and plug it back in: `linkDrops` in `/status` goes up by one, and `irdra-XXXXXX.local` answers again.

Status: done, checked on the board.

## Phase 8 — Two boards, one firmware

The mini is a second, smaller board: an ESP32 DevKit V1 (30 pins, WROOM-32) driving one ULN2803A with eight GPIOs, no mux, no receivers, no Ethernet.
It runs the same firmware, built with the feature `mini`.

- [x] `core/src/board.rs`: name, number of channels, receivers or not. Everything sized by the channels follows (`Channel::COUNT`, `LANES`); without receivers `/learn` and `/events` answer `404`, and `learn` and `loopback` are refused on the console.
- [x] Outputs of the mini (`firmware/src/ir/direct.rs`): the GPIO matrix moves the output of RMT channel 0 from pin to pin, while it is low; the other pins are held low. CH0–CH7 are GPIO 23, 22, 21, 19, 18, 17, 16, 4.
- [x] A network driver whose link never comes up (`firmware/src/offline.rs`, removed in phase 9) stands in for Wi-Fi, so that the stack, the HTTP server and the console are the same code on both boards. Until phase 9 the mini is driven from the console only.
- [x] `"board"` in `/status` and in the boot log; `./flash.sh -B mini`; `check.sh` tests, builds and lints both.
- [ ] On the mini: the boot log says `(mini)`; `./console.sh -d 2 $(seq 0 7)` and a `send` on each channel light only that channel's LED; none lights at power-on or on reset.
  - So far, with a red LED beside the IR one on CH0 only: off at power-on, and off for keys sent on CH1–CH7.
- [ ] Codes sent by the mini, seen by the receivers of a full board: `tools/loopback.py` takes the board that sends and the board that listens as two addresses. `tools/load.py` takes the number of channels from `/status`.
  - So far, from the mini's CH0 to the full board, over Wi-Fi: `nec1`, `rc6` and `sony12` decode with their repeats, and their carrier is measured within 1 % (2 to 4 % low with a 10 kΩ resistor in series with the LED, the TSMP98000 then seeing it only from a few centimetres).

RAM of the mini before Wi-Fi: 92 KiB of statics and 100 KiB of stack in the main DRAM, against 163 and 29 on the full board. With it (phase 9), 60 KiB of stack are left. 13 KiB more are the learner's history, which it never uses: leave it out if they are needed.

Exit check: every protocol sent on every channel of the mini decodes on the full board.
Status: the mini runs, over Wi-Fi since phase 9, and its codes decode on the full board; left: the LED of every channel, and `tools/loopback.py` across two boards.

## Phase 9 — Wi-Fi

For places without a free Ethernet port. The mini has nothing else; the full board is built for one or the other (`--features wifi`), and Ethernet stays as it is.

The biggest unknown is RAM, so a spike comes first, on whichever board is at hand:

- [x] Spike: `esp-radio` on its own, in a program since removed, credentials from the build environment, any HTTP request answered with the state of the heap. Measure the heap at rest and with many requests at once.
  - On the full board: the radio takes 44 KiB of heap, and a scan leaves 52 KiB of the 96 of `dram2` free at the lowest. The driver also has about 20 KiB of statics; its code takes 50 KiB of IRAM, of which the firmware uses 12.
  - Joined, at −50 to −61 dBm: 52 KiB free at rest, 49 at the lowest with 3 clients asking without a pause (250 requests/s), 44 with 16 clients opening a connection per request.
  - A connection that stays open answers in 9 ms (p99 17 ms); one connection per request takes 24 ms (p99 42 ms), and is refused when no worker is free. Hence phase 10.
  - After leaving the network, 5 times out of 5 it came back: in 2.5 s with a fixed address, 2 of them the spike's own pause, but in 14.7 s with DHCP.
  - `esp-radio` 1.0.0-beta.1 is the release for esp-hal 1.2, which the firmware uses. 1.0.0-rc.0 wants esp-hal 1.3 and Rust 1.100: move all the esp crates together, or not at all.
  - It needs a heap (`esp-alloc`), the only one in the firmware: nothing else may allocate.
  - Room for it on the full board: 43 KiB of Ethernet DMA go away, and `dram2` (96 KiB, all HTTP buffers now) is nearly freed by phase 10. If the spike does not fit before that, cut the HTTP workers for the time being.
- [x] RAM, until phase 10 frees the HTTP buffers: `firmware/src/net/wifi.rs` has a heap of 62 KiB on the full board, 34 in `dram2` and 28 in the main DRAM, and 64 on the mini. The HTTP workers go down to 18 with 512-byte socket buffers on the full board, and to 12 on the mini. 23 KiB are left for the stack on the full board, 60 on the mini.
  - The driver may hold 12 frames at once each way instead of 32, so that a burst cannot fill the heap: at most 49 of the 62 KiB used under a flood of requests.
  - Interrupts run on the stack of the thread they cut into, the arbiter's included; `esp-rtos` adds 6 KiB for them to the stack of every thread of the driver.
- [x] Credentials in flash, next to the address: `net wifi <ssid> <password>` on the console, `net wifi forget`. Neither `net` nor `/status` nor the log ever shows the password: a line about Wi-Fi that does not parse is not quoted in the log either.
  - Version 2 of the settings record; version 1 is still read. Console lines are up to 128 characters, and words with spaces go in double quotes.
- [x] DHCP after a reconnection: `discover_timeout` down from 10 s to 2. The address comes 4 s after joining, instead of 12.
- [x] Reconnection: forever, after 1, 2, 4, 8, then 10 s, without a reboot (`core/src/net/wifi.rs`). Power saving off, or replies wait for the next beacon.
  - Checked by making the driver leave the network: joined again after 1 s, with an address at once if it is fixed, after 5 s with DHCP. With a network that does not exist, the console and the rest go on.
  - [x] Checked with the access point itself off and on: with the router's Wi-Fi turned off and on, both boards answered again 34 s after they stopped (the time off included), without a reboot, with `linkDrops` at 1, and HTTP, mDNS and the control connection all back. Both were on DHCP.
- [x] Link state in `/status` for Wi-Fi: `ssid`, `signalDbm`, `linkDrops`. The network task checks in with the watchdog each time it looks at the link, once a second at least, whatever the driver.
- [x] A fixed address: `net static` works as on Ethernet. Clients use the address; the `.local` name stays, for finding a board.
- [~] IR timing with the radio busy. How late the 92 repeats of a key held 10 s start, by the board's own clock, with 12 clients asking for `/status` and sending raw keys back to back as the load:

  | | flash at 40 MHz | at 80 MHz |
  | --- | --- | --- |
  | Ethernet, idle | 28 µs, at most 45 | |
  | Wi-Fi, idle | 158 µs, at most 200 | 88 µs, at most 129 |
  | Wi-Fi, loaded | 220 µs, at most 382 | 121 µs, at most 187 |

  - The driver keeps emptying the instruction cache, so the arbiter's code is read from the flash again for every frame: `flash.sh` now sets it to 80 MHz, which brings the lateness within the 0.26 ms of phase 6.
  - `tools/load.py` over Wi-Fi: 16 channels at once, all complete.
  - [ ] The same as the receivers see it, with `tools/loopback.py`: it needs a LED in front of them.

Exit check: both boards answer over Wi-Fi, come back on their own after the access point restarts, and pass the timing checks under load.

## Phase 10 — One connection per controller

A program that drives the board all day should hold one connection, not open one per key: over Wi-Fi each costs a round trip and can fail on its own, and 22 HTTP workers took 96 KiB.

- [x] The queue follows the channels in use, with nothing to configure (`core/src/jobs/list.rs`): 64 jobs and 1024 keys shared by all lanes, at most 16 jobs per lane, instead of 4 jobs of 32 keys set aside for each.
  - A board cannot tell which channels have an emitter: the ULN2803A only sinks, and nothing comes back from its outputs.
- [x] Raw frames in blocks of 64 durations, instead of 1 KiB each: 85 NEC keys with their ditto at once instead of 16.
  - Found on the way: a raw key with `intro` or `repeat` given twice, or a request followed by something else, kept its frames in the pool until the next boot. Both are now refused and give them back.
- [x] A TCP port of its own, 4747, one JSON object per line in both directions: see README.md, Control connection.
- [x] Jobs of all channels in flight on the one connection: each has a ticket, its entry in the ledger (`core/src/jobs/ledger.rs`).
- [x] Never send a key twice: the board remembers the last 96 jobs by `id`, those still queued included. After a reboot the `boot` number in `hello` changes, and the memory is empty.
- [x] Jobs already accepted go on when the connection drops.
- [x] One controller at a time: a new connection takes the place of the old one. 15 s of silence closes it.
- [x] HTTP stays for `/status`, for `curl` and for the tools, with 4 workers: two `/events` subscribers, a send and `/status`.
- [x] `tools/control.py`, a client; `tools/load.py` uses it; `tools/drops.py` cuts the connection at random and compares the board's frame counters with the jobs.
- [x] The parsing and the bookkeeping are in `core/` (`control`, `ledger`, `queue`), tested on the host.

RAM left for the stack, before and after: 29 and 40 KiB on the full board, 23 and 53 with Wi-Fi, 60 and 67 on the mini. The Wi-Fi heap is now nearly all in `dram2`.

On the boards:

- [~] `tools/load.py` over Wi-Fi: 8 channels at once on the mini, 16 on the full board, all complete. Left: the full board over Ethernet.
- [~] `tools/drops.py` over Wi-Fi, a minute on each board: some 880 jobs and 59 cuts, each sent once. Left: an hour on each, and the full board over Ethernet.
  - 3 reconnections in 118 were refused at first, and accepted within 25 ms: a controller must try again.
- [ ] `tools/loopback.py`: the raw replay goes through the new pool.
- [x] The heap over Wi-Fi under load, now that it is in other memory: at most 49 of 64 KiB on the mini, and on the full board, with three clients asking for `/status` without a pause and the control connection busy.
  - A round trip on the control connection takes 9 ms (p99 15) at -70 dBm, 12 (p99 23) under that load; once, in some 5000, a reply took over 3 s. Three clients without a pause find no free HTTP worker one time in eleven.
- [~] A controller that goes silent is replaced by the next one, and dropped after 15 s if there is none: checked on the mini with a connection left open. Left: with the cable pulled.

Exit check: every channel busy over one connection; with the connection cut at random for an hour, every key is sent exactly once or reported as not sent.
Status: checked on both boards over Wi-Fi, for minutes; not yet with a LED at the receivers.

## Phase 11 — The log, from afar

Boards in a lab have no serial cable: what their console logs has to reach the controller.

- [x] The journal (`core/src/journal.rs`): the last 64 lines, numbered, of up to 78 bytes, each in a slot of its own with a CRC. It sits in RTC fast memory (6 KiB of 8), which a reset leaves alone: after a watchdog reset or a panic, the lines before it are still there. A slot that a reset cut short, or the noise after a power-on, fails its CRC and is dropped alone. The main RAM gives up about 100 bytes.
- [x] The logger (`firmware/src/sys/journal.rs`) prints each line as before and writes it into the journal; the replies that the controller is sent anyway (`sent`, …) stay out of it.
- [x] On the control connection, `{"logs":{"after":N}}` sends the lines after `N`, then the new ones as they come. The controller asks again on each connection, so a drop loses nothing that is still kept.
- [x] `GET /logs`: the lines kept, as JSON lines.
- [x] On the boards, over Wi-Fi: `GET /logs` on both; on the full board a line arrives on the control connection as it is logged, a controller that connects again with `after` gets only the lines it missed, and the replies it is sent anyway stay out. After a `reboot` from the console the 16 lines before it came back with `earlier`, numbered on from 17.
  - A reset from the EN pin (the button, `espflash`, opening the serial port) is a power-on for the chip: esp-hal clears the persistent RTC memory then, and the numbers start from 1 again.
  - [ ] Not seen yet: a reset of the hardware watchdog. esp-hal clears the RTC memory only after a power-on, so the lines should be kept as after a `reboot`.
- [ ] Not kept: the message of a panic, which `esp-backtrace` prints to the UART only. Only the cause, `panic`, survives.

## Later

- [ ] Fill the silence between the repeats of a held key with frames of other channels when they fit entirely in the gap.
- [ ] Firmware update over the network (OTA), with rollback to the previous image.
- [ ] More protocols, as remotes that need them show up (`samsung36`, `sharp`, `denon`, `rc6` mode 6A, `mitsubishi`).
- [ ] Per-channel carrier duty, if some receivers turn out to be picky.

## Open questions

- Authentication: the API has none, on a trusted network. Is that still true on a shared Wi-Fi? A secret in `hello` would be enough to keep others from sending keys by mistake, not to stop an attacker who listens.
- 56–58 kHz remotes: the TSOP38238 does not follow them even at 15 cm (phase 4), so their envelope has to be rebuilt from the TSMP98000 carrier pulses (merge pulses closer than two carrier periods), with a second RMT channel on GPIO14.
- Long presses of `sony20`, `rca` and `rca38` overflow the RMT receiver (found in phase 5). Lowering the idle threshold is not enough for RCA: it must stay above the 9 ms NEC lead-in mark, while RCA's gap is 7.4 ms. Options: keep the entries recorded before the overflow instead of dropping them, or have the host ask for short presses.
