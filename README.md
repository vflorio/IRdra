# IRdra

An ESP32-POE-ISO emits the modulated IR pulse on GPIO33 and picks the channel with four select bits.
A CD74HC4067 mux routes the pulse to one of 16 outputs; two ULN2803A sink the current of the IR LED on that channel.
Two receivers capture codes from the original remotes.

The board is driven over the network, Ethernet or Wi-Fi: a client sends it a sequence of IR codes and a channel, and the board composes the pulses, transmits them and replies once transmission is done.
It also learns: point a remote at the receivers, press a key, and the board reports the decoded code, its carrier and the raw timings.

[![Schematic](schema/schematic.png)](schema/schematic.png)

## Architecture

> Status: this section is the design the firmware is being built towards.
> Progress, and how each piece will be built, is tracked in [ROADMAP.md](ROADMAP.md).

### Constraints that shape the design

- **One transmitter, sixteen outputs.** There is a single pulse line (GPIO33 → mux SIG): only one channel can emit at a time.
  Requests for different channels are accepted in parallel but transmitted one frame-group at a time, so the firmware's core is a scheduler, not just a queue.
- **Never switch channel while SIG is high.** The four select lines are not written at the same instant; switching mid-pulse would leak a few nanoseconds of carrier onto other channels. The scheduler switches only between frames, with the transmitter idle low.
- **No LED lights up at boot.** Before the firmware drives GPIO33, R0 (10 kΩ) holds SIG low, whatever channel the floating or pulled-up select lines happen to pick; the ULN2803A inputs of the unselected channels float and stay off.
- **Bare metal, no heap** but the one the Wi-Fi driver needs for itself. Rust on esp-hal with the embassy async executor. Every buffer has a fixed size, so the limits below are hard limits and requests over them are refused up front, never half-executed.

### Boards

One firmware, built for either of two boards. What follows describes the full one; the mini differs only in this table.

| | full | mini |
| --- | --- | --- |
| Module | ESP32-POE-ISO | ESP32 DevKit V1, 30 pins |
| Channels | 16, through a CD74HC4067 and two ULN2803A | 8, each on its own GPIO, through one ULN2803A |
| Transmitter pin | GPIO33 (SIG) | CH0–CH7 on GPIO 23, 22, 21, 19, 18, 17, 16, 4 |
| Receivers | TSOP38238 and TSMP98000 | none: `/learn` and `/events` answer `404` |
| Network | Ethernet, or Wi-Fi if built with `--features wifi` | Wi-Fi |
| Build | default | `--features mini` |

Codes learned on the full board work on the mini as they are.

### Hardware resources

| Resource | Use |
| --- | --- |
| GPIO33, RMT TX channel (4 memory blocks) | IR pulse with hardware carrier modulation, idle low |
| GPIO13 / GPIO15 / GPIO16 / GPIO32 | mux select S0 / S1 / S2 / S3 |
| GPI36, RMT RX channel (4 memory blocks) | TSOP38238: demodulated envelope (marks and spaces) |
| GPIO14, PCNT unit | TSMP98000: carrier pulses, to measure the carrier frequency |
| EMAC (RMII) + LAN8710A PHY | Ethernet; 50 MHz RMII clock out on GPIO17, PHY power on GPIO12, MDC GPIO23, MDIO GPIO18, PHY address 0 |
| UART0 (USB) | logs and the bench console |

The board is revision N1 with the ESP32-WROOM-32E module ([schematic](datasheet/ESP32-POE-ISO-schema-rev-N1.pdf)).
GPIO16 is only routed on the WROOM variant: on the WROVER variant it is taken by the PSRAM, the RMII clock moves to GPIO0, and R42 joins the EXT2 pin of GPIO16 to GPIO33, which would tie S2 to SIG. Use the WROOM variant only.

The pins are picked so that the wires leave the EXT2 header without crossing.
Pull-ups already on the Olimex board, harmless for this use: 2.2 kΩ on GPIO13 and GPIO16 (UEXT I2C) and 10 kΩ on GPIO15 (microSD CMD, also a strapping pin), so at reset S0, S1 and S2 are high and the mux selects channel 7 or 15, with SIG held low; 10 kΩ on GPI36 (UEXT RXD), in parallel with the TSOP's internal 30 kΩ.
The TSMP98000 stays on GPIO14, which has no pull-up, only 10 Ω to the microSD clock: on GPIO13 the 2.2 kΩ would ask it to sink about 2.2 mA, against the 0.5 mA its low level is specified at.
GPI36 is input only. An ESP32 erratum (GPIO-3.11) pulls it low for about 80 ns when the SAR ADCs power on: the receiver's 3 µs glitch filter drops that.
GPIO14 and GPIO15 also reach the microSD slot: keep the slot empty.

The PHY must be powered **after** the RMII clock is running: its nRST is only pulled up, so it leaves reset as soon as GPIO12 powers it, and without a clock at that moment it never answers on MDIO.

### Software layout

```
core/       irdra-core: no_std, no hardware, tested on the host with `cargo test`
  board         the board built for: its name, its channels, whether it has receivers
  channel       the IR outputs of the board
  watch         which tasks are alive, and which is late
  journal       the last lines of the log, numbered, kept whole through resets, as JSON lines
  ir/         infrared: signals, codes, and the protocols between them
    code          IR code notation: parse and format `protocol:device[.subdevice]:function`
    signal        Signal model: carrier, intro frame, repeat frame, minimum repeats
    encode        one encoder per protocol: Code → Signal
    decode        one decoder per protocol: captured frames → Code
    capture       frame splitting, repeat detection, carrier estimate
    loopback      the bench loopback check: what to send, and how what comes back may differ
  jobs/       the work of the channels: from a request to keys, to the next one sent
    key           queued keys, and the pool holding the frames of raw keys
    list          lists that share one fixed pool of entries: the jobs of a lane, the keys of a job
    sched         scheduling policy: lanes, arbitration, toggle state (pure, time passed in)
    send          the send request, parsed straight into keys and pool frames
    control       the lines of the control connection: parsed, rendered, cut out of the bytes received
    ledger        how the last jobs of the control connection ended, by id
    queue         the scheduler and the pool together: from a request to a job, to its outcome
  net         board identity (MAC, hostname), link and IPv4 state
  net/
    wifi          the Wi-Fi network to join, and when to try again
    settings      the network settings: which make sense, and how they are stored in flash
    mdns          the answers to mDNS queries: the board's name, its address, its service
  api         routes, JSON request and response types (serde-json-core), `serve`: request bytes → reply
  api/
    http          HTTP/1.1 request parsing and response rendering
    history       the last key presses as JSON, for the readers of /learn and /events
    status        what /status reports: counters, the cause of the last reset
    console       line editing and command parsing for the bench console
firmware/   the ESP32 binary: hardware drivers and async tasks, no protocol knowledge
  bin/main      the boot: the hardware set up, the static memory, every task spawned
  ir/         the transmitter, the receivers, and the arbiter between them and the queue
    arbiter       the task that owns the transmitter: queued jobs in, outcomes back to who waits
    tx            RMT transmitter: frames out, carrier, timing between frames
    mux           CD74HC4067 select lines (full board)
    direct        one GPIO per channel, through the GPIO matrix (mini)
    rx            RMT receiver + PCNT: frames in, carrier count
    learn         bursts into key presses, decoded and kept for /learn, /events and the console
  net         the Ethernet or Wi-Fi driver as the network stack sees it
  net/
    phy           LAN8710A power sequencing and paced link polling
    wifi          the radio and its heap, and the task that keeps the board on its network
    mdns          the mDNS responder: queries in, answers out
    settings      the network settings in flash
  api/        how hosts and people talk to the board
    http          the HTTP workers: request bytes into `serve`, replies, jobs and captures out
    control       the control connection: lines in, replies, outcomes and captures out
    console       serial bench console
  sys/        the board itself
    watchdog      reboots the board when a task or the whole firmware hangs
    reset         restarts the board and remembers why
    counters      what happened since boot, for /status
    journal       the logger: serial console, and the journal in RTC memory for the controller
tools/      host scripts, Python standard library only
  irdra       client of the HTTP API, for the other tools
  control     client of the control connection, for the other tools
  drops       cuts the control connection at random: every key sent exactly once
  loopback    the loopback check from a host, with more codes and the timings
  load        a sequence on every channel at once: all sent, none cut short
  learn       learns a remote, key by key, into a JSON map
```

Everything that can be tested without a chip lives in `core/`; `firmware/` only moves bytes between the peripherals and `core/`.
`core/` builds on stable Rust for the host and on the `esp` toolchain for the chip.

### Tasks

```
                ┌──────────────┐  jobs   ┌───────────────┐  frames  ┌────────┐
 HTTP ─────────►│ http workers │────────►│   scheduler   │─────────►│ RMT TX │──► mux ──► CH0..CH15
                │  (N sockets) │◄────────│ 16 lanes +    │◄─────────│ GPIO33 │
                └──────────────┘  done   │ arbiter       │  sent    └────────┘
                       ▲                 └───────────────┘
                       │ captures
                ┌──────┴───────┐         ┌────────┐  ┌──────────┐
                │   learner    │◄────────│ RMT RX │◄─│ TSOP     │ GPI36
                │ decode/group │◄────────│ PCNT   │◄─│ TSMP     │ GPIO14
                └──────────────┘         └────────┘  └──────────┘
```

- **net**: runs the embassy-net stack (DHCP by default) and a fixed pool of HTTP worker tasks, one socket each.
- **http workers**: parse a request into `core::api` types, validate it completely, then hand a job to the scheduler and await its completion signal.
- **control**: two sockets, one serving the controller and one listening for the next; passes its lines to the same scheduler and tells it how each job ended.
- **scheduler**: owns the transmitter and the mux; the only task that touches them. It runs in an interrupt, as the receiver's task does, over all the others, so that a frame starts on time while a long request is being parsed.
- **learner**: owns the receivers; turns raw captures into reports and publishes them to the waiting `/learn` requests and `/events` subscribers.
- **console**: the serial bench console, which calls the same entry points as the HTTP API.
- **mdns**: answers for `<hostname>.local` and announces the `_irdra._tcp` service.
- **watchdog**: the scheduler, the network stack and the executor of the other tasks check in, each saying when it will again. If one is late the board restarts. The same task feeds the hardware watchdog, which resets the chip if the whole firmware hangs for 5 s. After a panic the board restarts too.

### IR codes

A key is either a **code** or **raw** timings.

A code uses the notation common to IR protocol databases: `protocol:device[.subdevice]:function`, numbers in decimal, for example `nec1:4.251:8` or `rc6:0:12`.
The protocol names the encoding; device, subdevice and function are its fields.
An omitted subdevice takes the protocol's default: `255 - device` for `nec1` and `nec2`, the device itself for `necx1` and `necx2`; `panasonic` and `sony20` need one, and the other protocols have none.
Planned protocols, all both encoded and decoded: `nec1`, `nec2`, `necx1`, `necx2`, `rc5`, `rc6`, `sony12`, `sony15`, `sony20`, `panasonic` (Kaseikyo), `jvc`, `rca`, `rca38`.

Raw timings are the fallback for anything else, and the format captures come back in, so a learned key can be replayed verbatim:

```json
{ "carrierHz": 38000, "intro": [9000, 4500, 560, 560, 560, 1690, "…", 560, 40000], "repeat": [9000, 2250, 560, 96000], "minRepeats": 0 }
```

Durations are in microseconds, alternating mark and space, starting with a mark and ending with the space that follows the frame.

### Signal model

Every key, code or raw, becomes a `Signal` before transmission:

- `carrier_hz` and duty cycle (default 1/3);
- `intro`: the frame sent once when the key is pressed;
- `repeat`: the frame sent while the key is held (a NEC "ditto", or the intro again for protocols that repeat the full frame);
- `min_repeats`: repeats sent even on a short press, for receivers that need more than one frame (Sony needs three frames in all).

Holding a key for `holdMs` sends the intro, then repeat frames until `holdMs` has elapsed and at least `min_repeats` were sent.
Toggle-bit protocols (RC5, RC6) keep their toggle **per channel**: it flips at every new key, not between the repeats of the same key, so consecutive presses of the same key are not mistaken for a held key.

### Transmit path and scheduler

Each channel has a **lane**: a FIFO of jobs, where a job is one request's keys and `keyDelayMs`.
Jobs and keys are in pools that all lanes share: a board with four channels in use gives them the room of the others, with nothing to configure, and the limit per lane keeps one channel from taking it all.
A lane runs one job at a time and its keys in order. Lanes are independent: a slow sequence on one channel never blocks another channel's queue, only shares the transmitter with it.

The **arbiter** owns the transmitter. In a loop it:

1. picks, among the lanes with work, the one whose next key is due first (ties go round-robin);
2. waits until that key is due, or until new work arrives;
3. selects the channel on the mux, with SIG idle low;
4. transmits the whole key (intro plus repeats), keeping the transmitter for the duration, gaps between its frames included, because a receiver expects repeats at the protocol's period;
5. marks the lane ready again at `end of last mark + trailing gap + keyDelayMs`.

Step 5 is what makes parallel requests cheap: the trailing gap after a key and the `keyDelayMs` before the next one are free time for other channels.
`keyDelayMs` is therefore a minimum, not an exact delay. A single key costs the transmitter 70–150 ms, so sixteen channels each asking for one key at the same instant finish within two to three seconds.

Within a frame, timing is exact: the RMT peripheral plays the marks and spaces from its own memory, with the carrier generated in hardware.
Between frames, the arbiter waits on an embassy timer with 1 µs ticks.
The spaces inside a frame are always far below the RMT's 15-bit limit (32 ms at 1 µs); the trailing gap is not sent to the RMT but waited on by the arbiter.

A key is never cut mid-frame. Cancelling a lane drops its queued jobs and stops the running one after its current key; if that was its last key, the job completes as usual. The key delay of a cancelled job is dropped with it: the next job on the lane waits only for the trailing gap of the last key.

### Receive path and learning

The two receivers complement each other:

- **TSOP38238** (GPI36) outputs the demodulated envelope. The RMT receiver records it at 1 µs resolution in bursts that end after 15.1 ms of silence (no protocol's gap), and is re-armed at once. A burst is usually one frame; where the gap between frames is shorter (RCA's is 7.4 ms), the learner splits it at every space of 6 ms or more, longer than any space inside a frame of the known protocols.
  It is tuned to 38 kHz and still works, with reduced range, from about 30 to 56 kHz.
- **TSMP98000** (GPIO14) outputs one pulse per carrier cycle, 30–60 kHz. A PCNT unit counts the pulses of each frame; the count divided by the total mark time from the envelope gives the carrier frequency.
  The carrier is what tells apart protocols with identical timings, such as `rca` (58 kHz) and `rca38`.

A key press is the sequence of frames up to 250 ms of silence. The learner then:

1. splits it into the intro frame and the repeats, and tells apart ditto repeats from full-frame repeats;
2. tries every decoder on the intro frame, with a ±25 % timing tolerance;
3. reports the decoded code if a decoder matched, and always the raw timings, the carrier, the repeat count and the toggle bit seen.

A capture that overlapped a transmission of the board itself is flagged `duringTx`, because the receiver may have seen the board's own LEDs.
Codes the board cannot decode still come back raw, so a host can run a full decoder on them.

Building a complete key map is then a host-side loop: subscribe to `/events`, press each key of the remote in turn, record what comes back. [`tools/learn.py`](#learn-a-remote) does it.

### HTTP API

JSON over HTTP/1.1, no authentication: the board belongs on a trusted network.

| Method and path | Purpose |
| --- | --- |
| `POST /channels/{n}/send` | queue a sequence on channel `n` and reply when it has been transmitted |
| `POST /channels/{n}/cancel` | drop the lane's queued jobs and stop the running one after its current key |
| `POST /learn?timeoutMs=10000` | reply with the next key press seen by the receivers |
| `GET /events` | server-sent events: one `capture` event per key press, for learning sessions |
| `GET /status` | board, firmware version, uptime, cause of the last reset, link, jobs on each channel, counters |
| `GET /logs` | the last lines of the board's log, one JSON object a line, as the [control connection](#control-connection) sends them |

A send request:

```json
{
  "id": "optional, echoed back and logged",
  "keys": [
    { "code": "nec1:4.251:8" },
    { "code": "nec1:4.251:9", "holdMs": 800 },
    { "raw": { "carrierHz": 38000, "intro": [9000, 4500, "…"] } }
  ],
  "keyDelayMs": 250
}
```

Every key has either `code` or `raw`, and an optional `holdMs` (default 0, at most 10 000). `keyDelayMs` defaults to 250 and is at most 10 000; `id` is at most 32 bytes. Unknown fields are refused, so a misspelt `holdMS` does not go unnoticed.

Replies:

- `200 {"id", "ok": true, "waitMs", "durationMs"}`: transmitted. `waitMs` is the time spent waiting for the transmitter, `durationMs` the time from the first frame to the end of the last.
- `400`: malformed or invalid request (unknown protocol, field out of range, raw frame too long). Nothing was queued. The error names the key and the duration at fault, as in `keys[2]: raw: intro[4]: mark longer than 20000 us`.
- `413`: the request is over 8 KiB, head included. `431`: its head alone is over 1 KiB.
- `503`: the lane, the queue all lanes share or the raw pool is full, or the buffer for requests over 1 KiB is taken by another for more than 5 s. Nothing was queued; retry later.
- `200 {"ok": false, "error": "cancelled"}`: the job was cancelled before it completed.

`POST /channels/{n}/cancel` replies `200 {"ok": true, "cancelled": n}`, the number of jobs it ended.

A capture, as returned by `/learn` and `/events`:

```json
{ "code": "nec1:4.251:8", "carrierHz": 37950, "repeats": 3, "repeatKind": "ditto", "toggle": null,
  "duringTx": false, "irregular": false,
  "raw": { "carrierHz": 37950, "intro": ["…"], "repeat": ["…"], "minRepeats": 3 } }
```

`code` is `null` when no decoder matched.
`repeatKind` is `none` (a single frame), `same` (the intro sent again) or `ditto` (a different repeat frame).
`irregular` means a later frame differed from the first repeat, so the raw key is not a faithful copy of the press.
`raw` is a raw key as `/send` takes it: a learned key replays verbatim. Its `minRepeats` is the number of repeats seen, so keys are best learned with a short press, and its `carrierHz` is 38 000 when the carrier was not measured (top-level `carrierHz` is then `null`).

`GET /events` sends every key press from the moment of the request, as [server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html), until the client closes the connection:

```
event: capture
id: 12
data: {"code":"nec1:4.251:8","carrierHz":37950, …}

```

The `id` counts the key presses since boot, the same for every subscriber: a client that sees it skip has lost that many. There is no replay of past events, and the count restarts when the board does.
After 15 s without a key press the stream carries a `: keep-alive` comment, so a client that hears nothing for longer knows the board is gone.
One subscriber too many gets `503`.

`GET /status`, besides what the [example below](#firmware) shows:

- `lastReset` is why the board last started: `powerOn` (the reset button and opening the serial port count as well), `reboot` (from the console), `panic`, `stuckTask` (a task stopped checking in), `watchdog` (the whole firmware hung), `brownOut` or `other`.
- `link` is the Ethernet link, with `speedMbps` and `duplex`, or the Wi-Fi one, with the `ssid` of the network the board is set to join and, once joined, `signalDbm`: about -50 is strong, below -75 is weak. What does not apply is `null`.
- `counters` count from boot: `framesSent` on each channel, repeats included; `captures`, the key presses seen by the receivers, and `undecoded`, those no decoder matched; `refused`, the requests answered with an error status; `linkDrops`.

A client that sends nothing for 5 s while its request is incomplete is disconnected.

### Control connection

A program that drives the board all day holds one TCP connection, on port 4747, instead of opening one for every request: jobs for all the channels are in flight on it together.
Both sides send JSON objects, one per line. The board speaks first:

```json
{"hello":{"board":"mini","name":"irdra-123459","version":"0.1.0+b64f177","channels":8,"receivers":false,"boot":2774612291}}
```

| Controller | Board |
| --- | --- |
| `{"send":{"id":"a1","channel":3,"keys":[…],"keyDelayMs":250}}` | at once `{"accepted":{"id":"a1"}}`, or `{"refused":{"id":"a1","error":"…","retry":true}}` |
| | then `{"sent":{"id":"a1","waitMs":5,"durationMs":67}}`, `{"cancelled":{"id":"a1"}}` or `{"failed":{"id":"a1"}}` |
| `{"cancel":{"channel":3}}` | `{"cancel":{"channel":3,"jobs":2}}`, the jobs ended |
| `{"outcome":{"id":"a1"}}` | how it ended, as above; `accepted` if it has not yet; `{"unknown":{"id":"a1"}}` if the board does not remember it |
| `{"ping":{}}` | `{"pong":{}}` |
| | `{"capture":{"seq":12,"press":{…}}}` for every key press, as `/events` sends it |
| `{"logs":{"after":1234}}` | `{"logs":{"first":1200,"next":1240}}`, then every line of the log after 1234, and the new ones as they come |

- `keys` and `keyDelayMs` are those of a send request. `id` and `channel` are required; the `id` is up to 32 plain characters, never used before. Put it first, so that a refusal can name it.
- **A job is never sent twice.** A `send` with an `id` the board remembers transmits nothing, and is answered with how that job stands. After a drop, connect again and repeat every `send` without an outcome.
- The board forgets when it restarts, and `boot` in its `hello` is then another number. What became of the jobs without an outcome cannot be known: do not repeat a power key blindly.
- A `refused` job is not remembered. `retry` says whether the same line may work later (a queue is full) or never will. A line that cannot be understood is refused too, with `id` `null` if it was not read.
- Jobs accepted go on when the connection drops, and are told on the next one if they ended meanwhile. An outcome may have been lost with the connection, and one may be told twice.
- One controller at a time: a new connection takes the place of the old one. Just after a drop it may be refused, for some tens of milliseconds: try again. Send a `ping` every 5 s; after 15 s of silence the board closes the connection.
- A line is at most 8 KiB; a longer one closes the connection.

The board's log, the lines that its serial console shows, can follow on the same connection. The board keeps the last 64 in RTC memory, which a reset leaves alone but a power-on clears, so after a `reboot`, `panic`, `stuckTask` or `watchdog` reset the lines before it are still there. The reset button, flashing and opening the serial port reset the chip as a power-on does (`lastReset` is then `powerOn`), and clear them too:

```json
{"log":{"seq":1235,"ms":5021,"level":"warn","text":"address lost"}}
{"log":{"seq":1236,"ms":81240,"level":"info","text":"controller connected","earlier":true}}
```

- Nothing comes until the controller asks with `logs`, then lines come for as long as the connection lasts. Ask again on every connection, with the `seq` of the last line received, or without `after` for every line kept.
- `seq` numbers the lines, through resets. A gap means the lines between were overwritten before they could be sent: more than 64 while the controller was away. `first` and `next` in the reply say which lines the board still has.
- After a power-on the numbers start from 1 again: a `next` not above the `after` asked for says so, and every line kept follows.
- `ms` counts from the boot the line was written in. `earlier: true` marks the lines of an earlier boot.
- `level` is `error`, `warn`, `info`, `debug` or `trace`, from `info` up unless the firmware was built with another `ESP_LOG`. A `text` is at most 78 bytes, cut with `…`; control characters become spaces. The replies the controller is sent anyway, such as `sent`, stay out of the log.

`tools/control.py` is a client in Python.

### Limits

Initial sizes, to be tuned once memory use is measured:

| Limit | Value |
| --- | --- |
| keys per request | 32 |
| jobs queued at once, all lanes, the running ones included | 64 |
| keys queued at once, all lanes | 1024 |
| jobs per lane, the running one included | 16 |
| size of an HTTP request, head included | 8 KiB, enough for any raw key; over 1 KiB, one at a time is received |
| durations per raw frame | 512 (the RMT memory of a channel) |
| raw frames held at once, all lanes | 255 blocks of 64 durations: 85 NEC keys with their ditto, or 31 of the longest frames |
| concurrent HTTP connections | 4. One too many is refused, and may retry |
| control connections | 1: a new one takes the place of the old |
| jobs of the control connection remembered by `id` | 96, those still queued included |
| `/events` subscribers | 2 (each holds a connection while it stays) |
| lines of the log kept | 64, of up to 78 bytes, in RTC memory |
| longest mark in a raw frame | 20 ms, to keep the LEDs out of continuous drive |

### Testing

- `core/` runs on the host: reference vectors for every encoder, encode → decode round trips for every protocol and field value, decoding with random timing jitter, and the scheduling policy driven by a simulated clock.
- On the bench, with one channel's LED pointed at the receivers, a loopback check sends each protocol and compares the decoded capture with what was sent: see [Loopback check](#loopback-check). A load check sends on all the channels at once: see [Load check](#load-check).

## Firmware

Rust, bare metal on [esp-hal](https://github.com/esp-rs/esp-hal), in [firmware/](firmware/).
It joins the network, over DHCP unless [set otherwise](#network-settings), answers `GET /status`, transmits keys and captures them: `POST /channels/{n}/send` queues a request's keys on channel `n` and replies when they are out, `POST /channels/{n}/cancel` drops them, `POST /learn` replies with the next key press the receivers see, and `GET /events` streams all of them.
A controller does the same over [one connection that stays open](#control-connection).
Requests for different channels share the transmitter key by key. A client that disconnects before its reply does not cancel its job.

```sh
curl http://<board address>/status
# {"board":"full","version":"0.1.0+b64f177","uptimeMs":12345,"lastReset":"powerOn",
#  "hostname":"irdra-123459","mac":"24:0a:c4:12:34:59",
#  "link":{"up":true,"speedMbps":100,"duplex":"full","ssid":null,"signalDbm":null},
#  "ipv4":{"address":"192.168.1.50","prefixLen":24,"gateway":"192.168.1.1"},
#  "queued":[1,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],   jobs on each channel
#  "counters":{"framesSent":[3,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"captures":0,"undecoded":0,"refused":0,"linkDrops":0}}

curl -X POST http://<board address>/channels/0/send -d '{"id":"power","keys":[{"code":"nec1:4:8"}]}'
# {"id":"power","ok":true,"waitMs":1,"durationMs":67}

curl -N http://<board address>/events   # one event per key press, Ctrl+C to quit

curl http://<board address>/logs        # the last lines of the log
```
curl /status

The version is that of the crate and the commit it was built from, with `-dirty` if files had been changed since.

The board answers to its name, `irdra-` and the last three bytes of its MAC, wherever the host resolves `.local` names (mDNS); its address is also logged on the console. To list the boards of a network:

```sh
curl http://irdra-123459.local/status
avahi-browse -rt _irdra._tcp           # Linux
dns-sd -B _irdra._tcp                  # macOS
```

On the serial console, a number from 0 to 15 (0 to 7 on the mini) selects that channel on the mux (S0–S3, with SIG low) until the next key is sent, `send <channel> <code> [holdMs]` transmits one key, `learn` prints the next key press in full, `loopback <channel>` runs the [loopback check](#loopback-check), `net` shows and changes the [network settings](#network-settings), and `reboot` restarts the board.
Every key press the receivers see is also logged on the console in one line, with its decoded code and carrier.

### Setup

The ESP32 is an Xtensa chip and needs the `esp` Rust toolchain, installed by espup through rustup.
`core/` uses the stable toolchain instead, so its tests run on the host.

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # rustup and stable Rust
cargo install espup espflash --locked
export PATH="$HOME/.cargo/bin:$PATH"   # add it to your shell profile too
espup install
```

### Flash

Connect the board over USB, then from `firmware/`:

```sh
./flash.sh                  # build in release mode and flash
./flash.sh -m               # flash, then open the serial monitor
./flash.sh -B mini          # build for the mini instead of the full board
./flash.sh -w               # the full board with Wi-Fi instead of Ethernet
./flash.sh -p /dev/ttyUSB0  # pick the port explicitly
```

The script sources `~/export-esp.sh` on its own.

### Check

```sh
./check.sh   # from the repository root: fmt, clippy and tests of core/, tests of tools/, build and clippy of firmware/, for both boards and both networks
```

### Console

```sh
./console.sh                     # interactive monitor (resets the board), Ctrl+C to quit
./console.sh 5                   # select channel 5 and print the reply
./console.sh -d 2 $(seq 0 15)    # step through all channels, 2 s each
./console.sh -p /dev/ttyUSB0 7   # pick the port explicitly
```

Without `-p`, `console.sh` uses the only `/dev/ttyUSB*` or `/dev/ttyACM*` it finds, and `flash.sh` lets espflash pick the board it recognizes.

### Network settings

Set from the serial console, kept in flash (the `nvs` partition, which flashing the firmware does not touch), and applied at the next boot:

```
net                                        show the settings
net static 192.168.1.50/24 192.168.1.1     a fixed address, and the gateway if there is one
net dhcp                                   back to DHCP
net hostname rack-2                        another name, for DHCP and mDNS
net hostname default                       back to irdra-xxxxxx
net wifi "My network" "its password"       the Wi-Fi network to join; quotes only if there are spaces
net wifi forget                            no network, and its password erased
reboot                                     apply them
```

Wi-Fi is 2.4 GHz with WPA2. A board that loses its network, or does not find it, tries again forever, at most 10 s apart. Its MAC, and so its default name, are not those it has over Ethernet.
The password is kept in the flash as it is, so whoever has the board can read it; nothing shows it, neither `net` nor `/status` nor the log, though the terminal echoes it as it is typed. On Wi-Fi builds `net` also shows the link and the most the driver has used of its heap.

Two boards must not be given the same name: the board does not check. If the settings in flash cannot be read, it starts with the defaults. Saving can delay a key being sent by some tens of milliseconds.

### Learn a remote

```sh
tools/learn.py <board address> tv.json                       # the usual keys of a television
tools/learn.py <board address> tv.json POWER INPUT OK        # these keys
tools/learn.py <board address> tv.json --redo OK             # OK again, though already learned
tools/learn.py <board address> tv.json --replay 0            # then send every key on channel 0
```

Point the remote at the board's receivers and press each key as it is asked for, briefly, twice: a key is learned when two presses in a row agree.
Type Enter to skip a key, `b` to go back, `q` to quit. The map is saved after every key, and the same command resumes where it stopped.
The script asks before keeping a key equal to another one, and warns when a key uses another protocol or device than the rest of the remote.

```json
{
  "name": "tv",
  "protocol": "nec1",
  "codes": {
    "POWER": "nec1:4:8",
    "INPUT": {"raw": {"carrierHz": 37950, "intro": ["…"], "minRepeats": 0}}
  }
}
```

A key the board cannot decode is kept as the raw key `/send` takes.
With `--replay`, put the channel's LED in front of the device: the script sends the keys one by one, asks whether the device reacted, and lists those to learn again.

### Loopback check

Point a channel's LED at the board's receivers, about 15 cm away, and the board checks its own transmitter.

From the console, `loopback 0` holds one key of every protocol for 300 ms on channel 0, and compares the code, the number of repeats and the carrier of what comes back. It takes about 10 s.

From a host, more thoroughly:

```sh
tools/loopback.py <board address>               # on channel 0, about a minute
tools/loopback.py <board address> -c 5 -n 20    # on channel 5, 20 random codes per protocol
tools/loopback.py <board address> -p nec1 -s 7  # one protocol, random codes from seed 7
```

It sends each protocol's lowest, highest and random codes, as a short press and held, and also checks the lead-in, the frame period and the toggle bit, then replays a capture as a raw key. It exits with an error if any check fails.

`rca` is not checked: the TSOP38238 does not follow its 58 kHz carrier. The encoders and decoders being checked against each other are both the board's: that a real device accepts the codes is for a real device to say.

### Load check

```sh
tools/load.py <board address>                # 10 keys on each channel, about a minute in all
tools/load.py <board address> -c 5 -d 1000   # channel 5's LED at the receivers, 1 s between keys
```

It sends a sequence alone on a few channels, then one on every channel at once, over the control connection: every one must complete, and none faster than it would alone. With a channel's LED at the receivers, as for the loopback check, every key of that channel must also come back whole and in order.

### Drop check

```sh
tools/drops.py <board address>             # 45 s
tools/drops.py <board address> -t 3600     # an hour
```

It cuts the control connection at random while it sends keys, repeats the jobs without an outcome, and compares the frames the board counted with the jobs: every key must have gone out exactly once. It needs no LED, and nothing else may use the board meanwhile.
