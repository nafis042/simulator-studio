# Phone Link (Wi-Fi live view and live touch, iOS 27) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A paired iPhone on iOS 27+ gets the simulator's Device panel experience (≈60 fps view, live touch, typing, recording, pencil, Home) over Wi-Fi or USB, with no Team ID and no XCTest runner.

**Architecture:** A new Rust helper (`server/phone-link`, built on the `idevice` crate) holds the phone's displayservice media session, writes HEVC access units to its stdout and reads touch lines on its stdin. The plugin forwards the units to the existing Swift helper running in a new `decode` mode, which turns them into the same JPEG frames (and mp4 recordings) the cable path produces, so the panel, pencil and recording code are untouched. `server/phone.ts` picks the path per phone when a session starts.

**Tech Stack:** TypeScript (Node, plugin server), Swift (VideoToolbox, AVFoundation), Rust (`idevice` 0.1.68 at git rev `49e95846aede47a819177fcd51fcfbf92f1087a1`, tokio, `ring`).

**Spec:** the user's brief "Wi-Fi live view and live touch for real iPhones (iOS 27) in Simulator Studio" (first message of the session), the facts and the user's decisions below.

## Requirements

- R1. iPhone on iOS ≥ 27 with Developer Mode on, wired or Wi-Fi: live view, live touch (`down`/`move`/`up` as they happen), Home, typing, recording, pencil. No Team ID needed for any of these.
- R2. A phone on iOS < 27, an iPhone with Developer Mode off, and every iPad (`// shortcut:` until one is tested): today's behaviour, with no link attempt at all. That code path (`start()`, `build()`, `act()` in `server/phone.ts`; cable mode in `server/phone-capture.swift`) is not refactored or moved, since no such device is here to test; the one edit is extracting the JPEG lines into a function both modes call.
- R3. Team ID is still required for agent tools on every phone (agent-device needs its runner).
- R4. If phone-link is broken (not merely busy, asleep or out of reach), the phone uses the fallback for the next 5 minutes, then the live view is tried again: a wired phone gets today's cable path with today's touch rules; a Wi-Fi phone gets a devicectl screenshot loop (~1 fps) with today's touch rules. Both show a user-facing sentence. A Wi-Fi phone that devicectl reaches but usbmuxd doesn't list yet gets the screenshot loop with `This iPhone's Wi-Fi view isn't available yet: wake it, or connect it with a cable once to turn it on`, until usbmuxd lists it; then the live view is tried.
- R5. A media session that ends mid-use (call, FaceTime, Device Hub, phone locked or out of reach) closes the session with a sentence; the panel's existing retry reopens it. Once a session has shown a picture, only a helper that fails or dies on its own, or a picture that stops updating, can trigger the fallback, and the helper never starts a stream while another client's streams run on the phone.
- R6. Docs: OVERVIEW.md (requirements; "Security, data and installs"), README (build step), plugin descriptions; credit idevice (MIT, Jackson Coxson), iphone-cli (MIT) and iphone-control (MIT) next to copied code; ship the licenses of every crate linked into the prebuilt binary.

## Invariants (must hold after every task)

- I1. The two new helpers are child processes of the plugin and talk to it only over their own stdin/stdout (stderr ignored). They open no socket to the plugin and no network listener. The cable helper keeps its owner-only socket unchanged.
- I2. A new helper exits when its stdin closes or its stdout write fails, after stopping its own streams on the phone (bounded to 3 s). The backstop kill goes through the child handle, only while `exitCode === null && signalCode === null`. A dead child never crashes the daemon (`error` handlers on the child and on its `stdin`).
- I3. Every phone RPC stays behind the existing `held()` check (some workspace holds the phone), `wifiRpc` included.
- I4. Nothing from the client reaches a helper unescaped: lines are built from clamped numbers and fixed words only; the UDID is validated by the existing `deviceId` regex and passed as an argv element, never through a shell.
- I5. Sessions close 5 s after the last watcher and recording are gone (`arm()` / `close()`), for every route. A close the plugin asked for is never recorded as a failure.
- I6. The helper stops only streams it started (matched by client session id), never `stopAll` while other streams are listed. At most one phone-link process per UDID is started by one plugin instance at a time.
- I7. Nothing is downloaded while the plugin runs.
- I8. `npm run typecheck`, `npm test`, `npx prettier@3.6.2 --check .` and (for tasks that touch Rust) `cargo test --locked --manifest-path server/phone-link/Cargo.toml` pass after every task.

## Facts verified on this Mac (2026-12-04/05)

- Stream and touch work through upstream `idevice` over USB and over Wi-Fi on iPhone 14 Pro Max (iOS 27.0.1) and iPhone 15 Pro Max (iOS 27.2.1): first RTP in ~1.0 s, 43–50 fps on a still screen.
- HEVC is coded 1296×2816 for a 1290×2796 screen: the padding is black, on the **right (6 px) and bottom (20 px)**; a top-left crop matches a devicectl screenshot.
- **Wi-Fi needs a one-time cable step per phone.** Lockdown refuses a Wi-Fi session (`early eof`) until `com.apple.mobile.wireless_lockdown` has `EnableWifiConnections` and `EnableWifiDebugging` set to boolean `true`. After that usbmuxd lists the phone as `Network` as well as `Usb`. Both test phones are set up.
- devicectl and usbmuxd disagree about Wi-Fi phones: an asleep phone showed `localNetwork` / `tunnelState: connecting` / `ddiServicesAvailable: false` in devicectl while usbmuxd listed it as `Network`; another showed `connected` / `ddiServicesAvailable: true` and was absent from usbmuxd. Phones devicectl can't reach have no `transportType`.
- `devicectl device info displays` returns `nativeSize`, `pointScale`, `currentOrientation` (`rot0`…) and `backlightState`; it took 17 s for an asleep Wi-Fi phone and failed on the other with "The developer disk image could not be mounted" (CoreDevice 12040), although that phone reported `ddiServicesAvailable: true`. The iOS version is `deviceProperties.osVersionNumber` in `devicectl list devices`, present for paired phones it can't reach too, as is `deviceProperties.developerModeStatus` (`enabled` on both test phones).
- `idevice-tools hid button home` (Indigo client) had no visible effect in 3 tries on 2 phones.
- Not yet known (Task 1 Step 3 / Task 3 Step 1 / Task 5 Step 3): whether displayservice and HID need the developer disk image mounted and what mounts it with Xcode closed; what an asleep or locked phone sends; how the stream behaves in landscape; whether Device Hub's streams show in the phone's stream list.

## Found while building Task 1 (2026-12-05, real phone) — these replace what the tasks below say

- **Wi-Fi goes by direct TCP, not through usbmuxd.** A connection through usbmuxd's `Network` entry is refused (`tls handshake eof`), and usbmuxd's Wi-Fi listing is often empty while the phone is awake. The plugin finds candidates with `dns-sd -Z _apple-mobdev2._tcp` (SRV host → IPv4 by the system resolver; the address inside the mDNS instance name is not the phone's) and passes them as arguments: `phone-link <udid> <folder> [address...]`. The helper tries them at once with the pairing record from usbmuxd; another phone answers `InvalidHostID` immediately. The address that worked is kept in `<folder>/<udid>.addr` and tried too, since the mDNS advert comes and goes. So `muxed`, the "not listed by usbmuxd" screenshot route and `usbmuxd()` for Wi-Fi are gone; `phone-link --list` only says whether a phone is on USB.
- A sleeping phone can take more than 6 s to answer the first heartbeat: the helper waits 12 s (iphone-cli: 10 s for the first Marco). A locked phone streams its lock screen.
- Liveness is "anything from the phone" (video, its RTCP, audio), with "no video 5 s after the start" as the start-up check: a still screen may send no video.
- Measured through the helper + decoder: 60 units/s, first picture 1.1–2.7 s after start, clean stop 0.1 s after stdin closes, a `kill -9` leftover is stopped by the next start, a decoder frozen 5 s recovers through one keyframe request. In Paseo: the panel shows the 15 Pro Max over Wi-Fi with no cable; a session ran 110 s until the plugin was reloaded, decoder ~12% CPU, helper ~1.5%.
- The panel streams only while Paseo's window is visible (`document.hidden`), so a covered window has no session; that is today's behaviour.
- Still open from Step 3: the rebooted-phone / developer-image check, the "screen in use" check against Device Hub, a phone call.

## Found while building Task 2 (2026-12-05, real phone, lock screen, Wi-Fi)

- Verified: a finger stays down on the phone after the helper holding it is killed (seen twice, 5–10 s later), and the next session's ordinary start (its releases at 65535, 65535) does not lift it. A `lift` (contact plus release at that point) through the next session does.
- Seen twice: the stuck finger was gone once the lock screen had dimmed. Not tested on an unlocked phone.
- Not settled: whether a release alone at that point (no contact, so never a tap) lifts it. Both tries were spoilt (the helper drops an `up` that arrives before touch is ready; the screen dimmed first). If it does, the exit-code bookkeeping can go.
- A finger down then stdin closed: the helper releases it and exits 0 in 0.1–0.7 s.
- Open after review round 4 (not fixed): a touch sent in a session that never shows a picture leaves an entry that the next session lifts (a tap); a release sent into a link that is already lost counts as sent, so that finger is forgotten.

## Facts from the reference code (read, not run here)

- idevice `DisplayServiceClient::stop_media_stream` always sends `stopAll: true`, its inner client is private, and `invoke_with_plist_action` sends integers as `Int64`, which the phone refuses for stream identifiers. iphone-cli has its own `RsdService` wrapper over `RemoteXpcClient` that lists streams and stops its own by `RemoteSSRC` as `UInt64` (`iphone-cli/src/device/media.rs:41-53, 111-150`).
- Streams left by a killed client keep running for their RTCP timeout, an hour (`iphone-cli/src/device/media.rs:213-218`).
- During a call the phone refuses only the audio stream (CoreDevice 9022); video alone starts the session (`iphone-cli/src/device/input.rs:414-421`).
- jktcp gives each UDP port an unbounded queue, so both the audio and the video socket must be drained (iphone-control `media.rs`, `ScreenMediaStream` docs and the `receive` loop).
- The tunnel runs over the lockdown TCP stream, so RTP isn't lost or reordered on the way; a sequence gap means the phone itself dropped a packet. `HevcDepacketizer` then holds its output until 128 packets queue up. An access unit ends at the RTP marker bit, or at a timestamp change if the marker was lost. Keyframes sent on request carry no parameter sets; `HevcDepacketizer` re-inserts the ones it cached (`display_stream/hevc.rs:85-92, 218-229`).
- HID bring-up that works in iphone-cli: connect the touch client, list its surfaces, send a release at (65535, 65535), wait 300 ms and for the first stream packet (3 s cap), send the release again (`input.rs:453-500`). Buttons: connect Indigo, list surfaces again on the touch client, wait 300 ms, then press (`input.rs:723-734`). The main-keyboard path waits 700 ms after attaching (`input.rs:67`).
- A request cut off by a timeout leaves its answer on the connection, so the next read gets the wrong reply; iphone-cli drops such a connection and makes a new one (`iphone-cli/src/device/media.rs:57-63`). Its `MediaControl` does status, both starts and stop over one connection (`media.rs:87-103`).
- A finger left down by a lost connection needs a contact plus a release at that point through the next session; a held finger should be re-reported every 100 ms or some apps read a tap (`iphone-control/.../hid.rs:263-283`).

## Decisions

- D1. **Decoding in Swift, not Rust.** `phone-capture.swift` gets a `decode` mode. It already owns the JPEG (1568 px, quality 0.7) and AVAssetWriter code and Xcode's `swiftc` is already required; VideoToolbox through Rust FFI would be several times the code, all `unsafe`. Decode mode uses no camera.
- D2. **The plugin is the hub**: link stdout → plugin → decoder stdin → plugin. One hop inside Node (≈1–5 Mbit/s) keeps the panel path unchanged and lets the plugin relay "keyframe wanted".
- D3. **One persistent decoder per session**, so a new watcher needs no keyframe. The decoder asks for keyframes (recording start, decode error, dropped units) and caches the parameter sets itself.
- D4. **Stdio pipes, not sockets, for the new helpers (user, 2026-12-04).**
- D5. **Prebuilt binary only at runtime (user, 2026-12-04).** `server/phone-link/bin/phone-link` (arm64) is committed with `phone-link.stamp` (hash of the Rust sources) and `THIRD_PARTY` (licenses of the linked crates). `npm run build:link` (developers, needs cargo) rebuilds all three. A stamp mismatch or a binary that won't start counts as "broken" (R4). Trade-off: ~5 MB in git per helper change, and the binary can't be verified against its source without rebuilding.
- D6. **Wi-Fi setup is explicit consent (user, 2026-12-04).** A cabled iOS 27 phone with the flags off gets an "Allow Wi-Fi" button with a dialog; the helper sets both flags and reads them back. Never silent. Like the other phone RPCs it trusts any client of the workspace that holds the phone.
- D7. **Typing over the HID keyboard with no Team ID (user, 2026-12-04)**, reusing `shared/keyboard.ts`; Indigo `send_keyboard` first, the touch client's main keyboard if Task 3 shows Indigo keys don't land.
- D8. **`idevice` pinned by git rev**, `default-features = false`, features `ring`, `usbmuxd`, `tcp`, `core_device_proxy`, `tunnel_tcp_stack`, `rsd`, `xpc`, `core_device`, `display_stream`, `heartbeat`; `Cargo.lock` committed; every cargo call `--locked`.
- D9. **The route is chosen once, when a session starts, and kept for that session** (in a `routes` map by UDID, set when `session()` picks, cleared in `close()`). `device.link` / `isLink(udid)` mean "the live route": the running session's route if one exists, else what `route()` would pick now. The time of the last broken end lives in its own `brokenAt` map, written only by `failure(…, true)`, so other failure sentences can't erase it. `routes`, `brokenAt`, `notice`, `failure`, `route`, `isLink` all live in `phone-link.ts`. A fallback session is closed when its 5 minutes are over (after a running recording ends), so the panel's retry starts a new session on the live route. Everything keyed on it (panel touch mode, `inputRpc` routing, Team ID requirement) is today's behaviour whenever it is false. `device.wifi === false` (wired link sessions only) means the cable step is still needed.
- D10. **Message types tell the plugin what a helper's end means:** `1` = broken (starts a fallback), `7` = not now (shown, never a fallback). One broken end is enough: the fallback lasts 5 minutes. What counts as broken depends on the phase: before the first RTP packet, anything that isn't about reaching the phone; after it, only a helper that fails or dies on its own, or a keyframe that doesn't come for 3 s while units keep arriving.
- D11. **Display size and orientation come from `devicectl … displays` in Node**, not from a custom Rust service. If it fails, the picture is shown uncropped and as sent (`// shortcut:` note).
- D12. **Backpressure lives in the two helpers, not in Node.** The decoder's reader thread always drains stdin: commands are acted on at once, units go into a queue of at most 60. Rust's writer has a channel of 30. Either one that overflows drops units until the next keyframe and keeps asking for one; a side that has wanted a keyframe for 3 s while units keep arriving (a keyframe it had to drop itself restarts the 3 s) ends as broken (`The iPhone view stopped updating`). Node only forwards.
- D13. **No fight with Device Hub.** Before starting, and when RTP stops, the helper reads the phone's stream list; another client's streams mean "screen in use" (`7`) and no start. Streams it left itself are found through its own leftover files.

## Wire formats

All framed messages are `[u8 type][u32 BE length][payload]` (as today).

| Direction                 | Messages                                                                                                                                                                 |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| phone-link → plugin       | `0` HEVC access unit (Annex-B) · `6` unit holding a keyframe · `1` broken, sentence · `7` not now, sentence · `4` info JSON `{"usb":true,"wifi":true}`                  |
| plugin → phone-link       | lines: `down x y` · `move x y` · `up x y` (decimal fractions 0..1) · `lift x y` · `button home` · `key down N` · `key up N` (HID usage 0..255) · `keyframe` · `wifi on` |
| plugin → capture `decode` | framed: `0` unit · `6` keyframe unit · `1` command text (`size W H`, `turn N`, `record <path>`, `stop`)                                                                 |
| capture `decode` → plugin | `0` JPEG · `1` fatal sentence · `2` recording finished (empty = ok) · `5` keyframe wanted (empty) · `8` coded size JSON `{"w":1296,"h":2816}` (first unit and changes) |

`phone-link --list` (no session) prints one JSON line `[{"udid":"…","usb":true,"network":true}]` from usbmuxd and exits.

## File structure

- `server/phone-link/Cargo.toml`, `Cargo.lock`, `src/main.rs` (connection, media session, RTCP loop, HID, stdio), `src/proto.rs` (framing, command parser; unit-tested), `NOTICE` (MIT texts of idevice, iphone-cli, iphone-control), `build.ts` (`npm run build:link`), `bin/{phone-link,phone-link.stamp,THIRD_PARTY}`.
- `server/stamp.ts`: `stampOf(files: string[]): Promise<string>` (sha256 over the sorted paths' contents; imports only `node:`), used by `phone-link.ts` and `build.ts`.
- `server/phone-capture.swift`: `func decodeMain() -> Never`, called by one inserted line `if CommandLine.arguments[1] == "decode" { decodeMain() }` right after the globals it uses (`fd`, `send`, `queue`, the recording globals; decode sets `fd = 1`). No cable statement moves. The JPEG lines of `Frames.captureOutput` become `func jpeg(_ image: CIImage, _ ci: CIContext) -> Data?`, called by both modes with their own context.
- `server/phone-link.ts`: link and shots sessions, forwarding, touch, typing, fallback bookkeeping. It owns the `routes`, `brokenAt` and `notice` maps and imports `Session`, `close`, `remember`, `arm`, `onMessage`, `phones`, `captureApp`, `isStopped` from `phone.ts` (exported for it; used only inside functions, so the import cycle is harmless). `phone.ts` gains those exports, the routing in `session()`, the listing fields, and `Session` gains `link?` / `decoder?: ChildProcess` and `info?: { usb: boolean; wifi: boolean }` (`server` stays required; a link or shots session holds an unused `net.createServer()`, which `close()` already closes).
- `shared/contracts.ts`, `shared/keyboard.ts` (error wording), `client/panel.tsx`, `client/ui.tsx` (status line), `index.server.ts`, `server/record.ts` (comment), `paseo-plugin.json`, `package.json`.
- `server/logic.test.ts`: framing, the lines the plugin writes, version routing, orient, route, isBroken (the helper's parsing of those lines is tested in `proto.rs`, where the parser lives) (with `let link: typeof import("./phone-link")` loaded in `before()` after the config is written).

## Review Focus

1. Phone rotated to landscape: picture upright and a touch lands where the pointer is (Task 3, real phone; `orient()` unit test).
2. Plugin or decoder slower than the phone: memory stays bounded and the picture recovers by keyframe (Task 1: D12; checked on the phone by pausing the decoder with `kill -STOP` for 5 s, then `-CONT`).
3. Panel closed, daemon killed or helper killed while a finger is down or a stream runs: no stuck touch, no stream left encoding for an hour, no daemon crash from a dead pipe (Task 1: signals, bounded stop, leftover files, `stdin` error handlers; Task 2: lift; checked on the phone).
4. Panel hidden and shown twice in a few seconds, phone locked or asleep, Device Hub open: the live view comes back; none of these lands in the fallback (Task 1 Step 8, Task 5 Step 3 on the phone; the `broken` classification unit test in Task 5).
5. During a fallback, touch, Home and typing follow the running session's route and never a link that isn't there; when the 5 minutes end the session closes and the live view is retried (Task 5 unit test on `routeOf`; real phone).

---

### Task 1 (step a): the stream reaches the panel over Wi-Fi

**Files:**

- Create: `server/phone-link/{Cargo.toml,Cargo.lock,NOTICE,build.ts}`, `server/phone-link/src/{main,proto}.rs`, `server/stamp.ts`, `server/phone-link.ts`
- Modify: `server/phone-capture.swift`, `server/phone.ts`, `package.json` (`"build:link": "tsx server/phone-link/build.ts"`), `.gitignore` (`server/phone-link/target`), `.prettierignore` (`server/phone-link/target`, `docs`)
- Test: `server/logic.test.ts`, `server/phone-link/src/proto.rs`

**Interfaces (produced):**

- Rust `phone-link <udid> <leftover folder>`:
  - Display service access: one own `RsdService` wrapper over `RemoteXpcClient` for status, both starts and stop (after iphone-cli `MediaControl`, `media.rs:41-53, 87-150`: list streams, stop by `RemoteSSRC` sent as `UInt64`, `stopAll` only if nothing else is listed), with the start parameters built by idevice's `build_start_*_parameters` as in `tools/src/coredevice_stream.rs`. A request that times out drops that connection; the next request opens a new one. The RTCP sender SSRC is the one in the video offer.
  - Leftovers: on start, for every `<folder>/<udid>-<pid>.id` whose pid is dead, stop that client session id's streams if the phone lists them and delete the file; then write its own `<udid>-<own pid>.id` (the folder is created by `startLink`), deleted once the phone's list no longer shows its streams, or when none was started. (Step 3 also tries a 10 s `timeout` in the start parameters instead of the default 3600: if the phone then ends orphaned streams by itself within ~10 s, drop the leftover files.)
  - Connect through usbmuxd (a `Usb` entry for the UDID wins over `Network`; on `Network` answer the heartbeat service) → CoreDeviceProxy → software tunnel → RSD → displayservice. If the stream list shows another client's streams → `7` "in use". Audio offer, then video on the same client session id, `CLIENT_SUPPORTED_FEATURES = 140`. Audio refused with 9022 → drop the audio socket, continue with video only. Each step is limited to 10 s. Info `4` (`usb`, `wifi` flags from the lockdown session) is sent once connected.
  - Loop: a reader task `select!`s on video RTP, audio RTP (discarded), the 50 ms RCTL tick, the 1 s liveness tick and the keyframe channel; a writer task owns stdout; a bounded channel of 30 units joins them. RTP → `HevcDepacketizer` → a unit ends at the marker bit (or at a timestamp change) → frame ACK → `6` if it holds an IRAP NAL else `0`. A sequence gap → a fresh `HevcDepacketizer` and "want keyframe"; a full channel or a unit > 8 MB → "want keyframe". While a keyframe is wanted, non-keyframe units are dropped and a request goes out every 300 ms until a keyframe unit is written.
  - End: stdin EOF, a stdout write error, SIGTERM, SIGINT or SIGHUP → stop own streams, limited to 3 s, exit 0. Every failure after the audio stream started takes the same stop first.
  - Not now (`7`, then exit), before the first RTP packet: not in usbmuxd → `The iPhone isn't reachable: unlock it and check it is on this Mac's Wi-Fi or cable`; lockdown session or service refused on a `Network` entry → `Connect the iPhone with a cable once to turn on its Wi-Fi view`, on `Usb` → `Unlock the iPhone and trust this Mac`; another client's streams listed → `The iPhone's screen is in use (Xcode's Device Hub or another viewer). Close that and reopen the view`; no RTP for 2.5 s → `The iPhone stopped sending its screen (locked, asleep or out of reach)` (`// shortcut:` a service that starts but never sends isn't told apart from a sleeping phone); a connection step (usbmuxd, lockdown, tunnel, RSD handshake) over its limit on a `Network` connection → the "isn't reachable" sentence.
  - Not now, after the first RTP packet: every end — a connection error, a failed read, RTP silent for 2.5 s — with the "stopped sending" sentence, or "in use" when the stream list (read with a 2 s limit) shows another client's streams; except the keyframe case below.
  - Broken (`1`, then exit): before the first RTP packet, a connection step over its limit on `Usb`, a displayservice request (status, start) over its limit on either transport, no displayservice in RSD (the sentence Step 3 settles on), a start refused with any other error, anything else → `The iPhone view failed: <what>`; at any time, a keyframe wanted for 3 s while units keep arriving → `The iPhone view stopped updating`.
- `proto.rs`: `pub fn message(kind: u8, payload: &[u8]) -> Vec<u8>`; `pub enum Command { Down(f32, f32), Move(f32, f32), Up(f32, f32), Lift(f32, f32), Home, Key(bool, u8), Keyframe, Wifi }`; `pub fn parse(line: &str) -> Option<Command>` (non-finite or out-of-range numbers and unknown words are `None`). Task 1 acts on `Keyframe` only. `pub enum Cause { NotListed, LockdownRefused, ConnectTimeout, ServiceTimeout, NoDisplayService, InUse, StartRefused, Silent, Starved, Other }` and `pub fn end_kind(cause: Cause, usb: bool, seen_rtp: bool) -> u8` return `1` or `7` exactly as the lists above say; `main.rs` sends every end through it.
- Swift `capture decode` (stdin/stdout): a reader thread always drains stdin; a type-`1` command is acted on at once (as cable mode does), units go into a queue (D12: over 60 → clear it and want a keyframe). Decode thread: parameter sets found in a unit are cached and build the `CMVideoFormatDescription`; Annex-B becomes length-prefixed NALs with AUD and parameter-set NALs removed; `VTDecompressionSession` → BGRA; a new coded size sends `8`; once `size W H` has arrived the picture is cropped to its top-left `W×H` (in CIImage's bottom-left coordinates: `CGRect(0, codedH - H, W, H)`), until then it is sent uncropped; `jpeg()`; while one JPEG is being encoded, newer decoded frames replace the waiting one. A decode error or a unit before any parameter set also wants a keyframe. While a keyframe is wanted, non-keyframe units are dropped and `5` is sent every 300 ms; after 3 s of wanting while units keep arriving, `1` `The iPhone view stopped updating`. Exits when stdin closes.
- `server/phone.ts`: `export const usesLink = (deviceType: string, osVersion: string | undefined, developerMode: string | undefined) => deviceType === "iPhone" && developerMode === "enabled" && Number.parseInt(osVersion ?? "", 10) >= 27` (from `deviceProperties.osVersionNumber` and `.developerModeStatus`); `export const packet = (type: number, payload: Buffer | string): Buffer`; `phones` values gain `ios27` (= `usesLink`), `reachable` (devicectl `connected`), `muxed` (usbmuxd lists it; `ios27` phones only) and, for `ios27` phones only, `wired = devicectl wired || usbmuxd usb`; `session()` calls `startLink` when `route()` says `link` (Task 1: always for an iOS 27 iPhone) and today's `start()` otherwise; `close()` also ends both children's stdin and arms the child-handle backstop.
- `server/phone-link.ts`:
  - `startLink(udid): Promise<Session>`: any rejection inside it goes through `failure(udid, message, true)` first (a stale stamp, no Xcode for the decoder, a spawn that throws); `session()`'s catch then records nothing more for a link route and drops the UDID from `routes`; rejects if stopped; awaits the previous link child of this UDID (up to 4 s, then SIGKILL); `mkdtemp` session folder; creates `STATE_DIR/phone-link`; `linkBinary()`; spawns the decoder (`<captureApp()>/Contents/MacOS/capture decode`) and, once it runs, phone-link with the leftover folder `STATE_DIR/phone-link`; both `stdio: ["pipe", "pipe", "ignore"]` with `error` handlers on the child and on `child.stdin`. Link `0`/`6` → `decoder.stdin.write(packet(…))`, and a decoder whose `stdin.writableLength` passes 32 MB is killed (a hung decoder; its close is an unasked one); link `4` → `s.info`; decoder `0`/`2` → the existing `onMessage`; decoder `5` → `keyframe\n`; decoder `8` → `devicectl … displays` → `size W H` (none on failure). It resolves once both children are spawned; the first decoder `0` clears the UDID's failure sentence.
  - Ends are classified on each child's `close` event (after its stdout ended), never on `exit`, through `isBroken` (Task 5; until then inline): link `1`, decoder `1`, or a child that closed while `!s.closed` without a sentence (`The iPhone view's helper stopped`) → `failure(udid, sentence, true)`; link `7` → `failure(udid, sentence, false)`; a close after `s.closed` → nothing. `failure` does `remember` + `close(s)` and, when broken, sets `brokenAt`; in Task 1 `brokenAt` is only stored.
  - `linkBinary()`: `bin/phone-link` when `bin/phone-link.stamp` equals `stampOf(sources)` (computed once per process); `chmod 755` if it isn't executable; otherwise throws `The iPhone view's helper isn't built: run npm run build:link in the plugin folder`. `stampOf` covers `Cargo.toml`, `Cargo.lock` and `src/*.rs`, hashing each name relative to the crate folder with its contents.
  - `usbmuxd(): Promise<{ udid: string; usb: boolean; network: boolean }[]>` runs `phone-link --list` (only when the stamp matches), cached 5 s, `undefined` when it can't run (then `muxed` is unknown and counts as true); `listPhones` calls it whenever an `ios27` phone is listed and treats such a phone that isn't `connected` in devicectl as on when `pairingState` is `paired` and usbmuxd lists it. Other phones never look at usbmuxd.
- `build.ts`: `cargo build --release --locked --target aarch64-apple-darwin`; copy to `bin/phone-link.tmp`, chmod 755, rename; write the stamp; write `bin/THIRD_PARTY` from `cargo metadata --locked --filter-platform aarch64-apple-darwin` walking `resolve` over normal dependencies (name, version, license, and each package's `LICENSE*`/`COPYING*`/`NOTICE*` files, looked for in the package folder and then in its repository root for git packages such as idevice; the SPDX id alone where neither has one).

- [ ] **Step 1: failing tests** in `server/logic.test.ts`:

```ts
test("iPhones on iOS 27+ with Developer Mode use phone-link; older, unknown, iPads and Developer Mode off keep the cable path", () => {
  const versions = ["27.0.1", "27.2", "28.0", "26.4", "17.5.1", "", undefined, "x"];
  assert.deepEqual(
    versions.map((v) => phone.usesLink("iPhone", v, "enabled")),
    [true, true, true, false, false, false, false, false],
  );
  assert.equal(phone.usesLink("iPad", "27.1", "enabled"), false);
  assert.equal(phone.usesLink("iPhone", "27.1", "disabled"), false); // Developer Mode off: today's view
  assert.equal(phone.usesLink("iPhone", "27.1", undefined), false);
});

test("packet() is the inverse of frames()", () => {
  const sent = Buffer.concat([phone.packet(6, Buffer.from([1, 2, 3])), phone.packet(1, "stop")]);
  const { messages, rest } = phone.frames(sent);
  assert.deepEqual(
    messages.map((m) => [m.type, m.payload.toString("hex")]),
    [
      [6, "010203"],
      [1, Buffer.from("stop").toString("hex")],
    ],
  );
  assert.equal(rest.length, 0);
});
```

- [ ] **Step 2:** `npm test` → both fail (`usesLink` / `packet` are not functions); the `link` import is added with the module in Step 7.
- [ ] **Step 3: facts on the real phone first** (test-clone tools, the user present): reboot the 14 Pro Max, keep Xcode closed, cable out. Does `idevice-tools … screencapture` still get a first RTP? If not: does RSD list displayservice, does `xcrun devicectl device info ddiServices --device <udid>` (or `displays`) make it work, and does `ddiServicesAvailable` predict it? Then with the phone asleep, and locked: does RTP flow? With the cable in and the panel opened before the first unlock after the reboot: which error comes back. And the 10 s `timeout` experiment from the leftover bullet (a watched stream must also outlive 60 s with it). And whether `CVImageBufferGetCleanRect` on a decoded frame already says 1290×2796: if so the decoder crops by it and `8` / `size` are dropped. Write the answers here; map whatever a locked, asleep or not-yet-unlocked phone returns to not-now causes in `end_kind` and its test; and settle on one of "nothing to do", "`startLink` runs that devicectl call first", or the sentence `Open Xcode's Devices window once with the iPhone connected (its developer disk image isn't mounted)`.
- [ ] **Step 4: Rust tests** in `proto.rs`: `parse("down 0.5 0.25") == Some(Down(0.5, 0.25))`; `"down nan 0"`, `"down 1.5 0"`, `"down 1"`, `"reboot"`, `"button power"`, `"key down 256"`, `"key sideways 4"` are `None`; `"button home"` → `Home`; `"key up 4"` → `Key(false, 4)`; `"lift 0 1"` → `Lift(0.0, 1.0)`; `"keyframe"` → `Keyframe`; `"wifi on"` → `Wifi`; `end_kind`: `(ConnectTimeout, usb, before RTP)` → 1 and on Network → 7; `(LockdownRefused, …)` → 7 on both; `(ServiceTimeout | NoDisplayService | StartRefused | Other, …, before RTP)` → 1; `(Other | Silent | ConnectTimeout | ServiceTimeout, …, after RTP)` → 7; `(Silent, …, before RTP)` → 7; `(InUse | NotListed, …)` → 7; `(Starved, …)` → 1; `message(3, b"12") == [3, 0, 0, 0, 2, b'1', b'2']`.
- [ ] **Step 5:** implement `proto.rs` and `main.rs` (a one-line credit above each part taken from idevice tools, iphone-cli or iphone-control; their MIT texts in `NOTICE`). `cargo test --locked`; `npm run build:link`.
- [ ] **Step 6:** Swift `decode` mode; `swiftc -O server/phone-capture.swift` compiles; `git diff` of the cable code shows only the inserted `decode` line and `captureOutput` calling `jpeg()`.
- [ ] **Step 7:** `stamp.ts`, `phone-link.ts`, the `phone.ts` changes, and one more test: `bin/phone-link.stamp` equals `stampOf` of the crate sources (so I8 fails whenever the Rust sources and the built binary diverge). I8 passes.
- [ ] **Step 8: on the real phone** (15 Pro Max, cable out): reload the plugin, open the Device panel → the phone shows as on and the picture arrives within ~3 s, no black stripe at the right or bottom, follows the phone; ≥ 50 frames/s reach `s.seq` over 10 s of scrolling (temporary log); hide and show the panel three times in 10 s → the view returns each time; close the panel → both helpers gone within 10 s (`pgrep -fl 'phone-link|capture decode'`) and no sharing indicator in the Dynamic Island; `kill -9` the helper → the daemon stays up, the view returns on reopen and the leftover session is gone from the phone's list; `kill -STOP` the decoder for 5 s, `-CONT` → the picture recovers within 2 s and the daemon's memory is back near where it was; lock the phone → what Step 3 predicted, unlock → the view returns; during a phone call the picture still arrives.
- [ ] **Step 9:** `reviewer` on the diff; fix.

### Task 2 (step b): live touch

**Files:** `server/phone-link/src/main.rs`, `server/phone-link.ts`, `server/phone.ts`, `shared/contracts.ts`, `index.server.ts`, `client/panel.tsx`, `server/logic.test.ts`

**Interfaces:**

- Rust HID, on its own task fed by a channel, started once the video start succeeded; it never blocks the RTP loop. Bring-up: connect `UniversalHidServiceClient`, list surfaces, release at (65535, 65535), wait 300 ms and for the first RTP packet (3 s cap), release again → ready. Before ready: `Lift`, `Home` and `Key` wait in the queue; a touch gesture is dropped whole (until its `Up`). Once ready: `Move` replaces a waiting `Move`; nothing else is dropped. `Down`/`Move`/`Up` → one touchscreen report each, `round(v * 65535)`. While a finger is down and no line arrives, the last contact is re-sent every 100 ms. `Lift(x, y)` → contact, 30 ms, release at that point. On shutdown with a finger down: release before stopping the streams.
- `phone-link.ts`: `export const linkLine = (input: { kind: "touch"; phase: "begin" | "move" | "end"; x: number; y: number }): string` → `"down 0.5000 0.2500\n"`; numbers clamped to 0..1, `NaN` → 0. `export function linkInput(udid: string, input: TouchInput): Promise<void>` writes to the link session's stdin; no link session → rejects with the UDID's last failure sentence or `Open the iPhone's view first`. It keeps the last down point per UDID: a session that ends with a finger down leaves it for the next `startLink`, which sends `lift x y` first. `phoneWatch` sends `up` when a link session's last watcher leaves with a finger down (as `iosWatch` does). `export const isLink = (udid: string) => (routes.get(udid) ?? pick(udid)) === "link"`, where `routes` holds each running session's route and `pick` is what a new session would get (Task 2: `link` for an iOS 27 iPhone).
- `contracts.ts`: `link: z.boolean().optional()` and `wifi: z.boolean().optional()` on `device`, one comment line each (D9); `listPhones` fills `link` from `isLink`.
- `index.server.ts` `inputRpc`: when `isLink(udid)`, `touch` goes to `linkInput` with no team, and `tap`/`swipe` (a panel that hasn't refreshed yet) reject with `Touch is live now: try again`; every other input keeps today's branch in this task.
- `client/panel.tsx`: `touch={phone ? (device.link ? "live" : team ? "whole" : "off") : "live"}`; the key includes `device.link`. `PhoneTouch` for a link phone: text "Touch is live. A Team ID is only needed for agent tools.", button "Add Team ID" ("Remove Team ID" once one is saved); its dialog keeps the runner explanation and drops the cable and portrait sentences for link phones.

- [ ] **Step 1: failing test:**

```ts
test("linkLine: phases map to down/move/up and bad coordinates are clamped", () => {
  const t = (phase: "begin" | "move" | "end", x: number, y: number) =>
    link.linkLine({ kind: "touch", phase, x, y });
  assert.equal(t("begin", 0.5, 0.25), "down 0.5000 0.2500\n");
  assert.equal(t("move", -1, 7), "move 0.0000 1.0000\n");
  assert.equal(t("end", Number.NaN, 1), "up 0.0000 1.0000\n");
});
```

- [ ] **Step 2:** implement; I8 passes.
- [ ] **Step 3: on the real phone over Wi-Fi, no Team ID saved:** a slow drag moves a home-screen page under the pointer while the button is down; a click opens Settings; press and hold on an icon without moving → the context menu, not a tap; close the panel mid-drag and reopen → the first drag works, 10 times out of 10.
- [ ] **Step 4:** `reviewer` with `model: opus` and the attacker pass (I3/I4 path); fix.

### Task 3 (step c): Home, typing, rotation

**Files:** `server/phone-link/src/main.rs`, `server/phone-link.ts`, `server/phone-capture.swift`, `shared/keyboard.ts`, `index.server.ts`, `client/panel.tsx`, `server/logic.test.ts`

**Interfaces:**

- Rust buttons and keys: on the first `Home` or `Key`, connect `IndigoHidClient`, list surfaces on the touch client, wait 300 ms. `Home` = `send_button(0x0C, 0x40, Down)`, 100 ms, `Up`. `Key(down, usage)` = `send_keyboard`. If Home fails twice on the phone in Step 4, replace it with a bottom-edge swipe through the touch client and say why in a `// shortcut:` note; if keys fail, use `create_main_keyboard` (700 ms after attaching) / `main_keyboard_key_down` / `_up` on the touch client and remove the keyboard when the batch ends (a registered keyboard hides the on-screen one).
- `phone-link.ts`: `linkHome(udid)`; `linkText(udid, text)` = `keyEvents(text)` → `key down N` / `key up N` lines 4 ms apart, one text at a time per UDID (a second call waits). `inputRpc` routes `button: "home"` and `text` there when `isLink(udid)`. Panel: `input={!phone || device.link || Boolean(team)}`. `shared/keyboard.ts`: the error reads `This keyboard can't type …: US keyboard characters only`.
- Rotation (D11): on decoder `8` and every 2 s while watched, Node reads `displays` → `currentOrientation` (one call at a time; after a failure the next try waits 10 s; only the newest answer is applied); a change sends the decoder `size W H` and `turn N` as Step 1 dictates, so JPEGs are upright and the stream's rotate byte stays 0. `export function orient(p: { x: number; y: number }, rotation: 0 | 90 | 180 | 270): { x: number; y: number }` maps a point on the upright picture to the panel's portrait space; `linkInput` applies it before `linkLine`.
- `// shortcut:` notes: one touchscreen, the main display only; the phone's hardware-keyboard layout is taken to be US.

- [ ] **Step 1: facts on the real phone first:** rotate the phone in Photos; note whether the coded size changes or the content turns inside the portrait frame, what `currentOrientation` reads in each of the four orientations and how long the call takes on an awake Wi-Fi phone, and whether touch fractions stay in portrait space. Write the answer under this step before coding; if the 2 s poll costs more than ~5% CPU, poll only on `8` and on a JPEG whose aspect flips.
- [ ] **Step 2: failing tests:** `orient` for all four rotations of `{ x: 0.25, y: 0.1 }` with the exact values Step 1 implies; the lines for `"aB\n"` are `key down 4`, `key up 4`, `key down 225`, `key down 5`, `key up 5`, `key up 225`, `key down 40`, `key up 40`.
- [ ] **Step 3:** implement; I8 passes.
- [ ] **Step 4: on the real phone:** Home from a non-first home page returns to the first page; "Type text" with `Hello, World 123!` in Notes types exactly that with no Team ID, and the on-screen keyboard is back afterwards; in landscape the picture is upright and a click on a visible button presses it.
- [ ] **Step 5:** `reviewer`; fix.

### Task 4 (step d): recording

**Files:** `server/phone-capture.swift`, `server/phone-link.ts`, `server/phone.ts` (the three `s.conn?.write` sites in `phoneRecord` / `phoneStopRecording`), `shared/contracts.ts` (comment)

**Interfaces:** decode mode `record <path>`: want a keyframe; at the next keyframe unit start an `AVAssetWriter` (`.mp4`, input with `outputSettings: nil`, source format hint = the HEVC format description) and append each unit's compressed `CMSampleBuffer` (length-prefixed, `kCMSampleAttachmentKey_NotSync` on non-keyframes, timestamps from arrival). If the input isn't ready for a unit, skip units until the next keyframe and want one. A parameter-set change while recording finishes the take (`// shortcut:` rotation ends a recording; a landscape take isn't turned; the take keeps the coded size with its black padding; asking for the keyframe pauses the live picture for a moment). `stop` finishes and sends `2`. The three write sites send `packet(1, …)` to the decoder for a link session and reject with `Recording needs the live view` for a shots session; the 5 minute cap and "didn't finish" timers are shared.

- [ ] **Step 1:** implement.
- [ ] **Step 2: on the real phone:** record 10 s of scrolling over Wi-Fi → the mp4 lands in the workspace's `.paseo/recordings`; `ffprobe` shows `hevc` and 10 ± 1 s; it plays in QuickTime from the first frame without smearing. Stop before any keyframe → "No frame arrived to record".
- [ ] **Step 3:** `reviewer`; fix.

### Task 5 (step e): fallback, Wi-Fi setup, Device Hub

**Files:** `server/phone-link/src/main.rs`, `server/phone-link.ts`, `server/phone.ts`, `index.server.ts`, `shared/contracts.ts`, `client/panel.tsx`, `client/ui.tsx`, `server/logic.test.ts`

**Interfaces:**

- `failure(udid, sentence, broken)`: `remember` as today, and `brokenAt.set(udid, now)` when broken; `brokenAt` is cleared by a link session's first picture. `export const isBroken = (end: { type: 1 | 7 } | { closed: "asked" | "unasked"; sentence: boolean }) => boolean` — true for a `1` and for an unasked close without a sentence, false for a `7` and for a close the plugin asked for. `export function route(phone: { ios27: boolean; wired: boolean; muxed: boolean; reachable: boolean }, brokenAt: number, now: number): "link" | "cable" | "shots"`: not iOS 27 → `cable` (today's `start()`, which still throws its cable sentence for a Wi-Fi phone); iOS 27 with `now - brokenAt < 300_000` → `cable` if wired else `shots`; iOS 27 on Wi-Fi with `reachable` (devicectl `connected`) and not `muxed` → `shots` (R4's "isn't available yet" sentence goes into `notice`; `listPhones`, polled every 8 s by the panel, closes this session with no failure recorded as soon as usbmuxd lists the phone); else `link`. `export const routeOf = (running: Route | undefined, picked: Route) => running ?? picked`. `session()` puts the route in `routes`; a fallback session started because of `brokenAt` is closed (no failure) when the 5 minutes end, or when its recording ends if one is running then. A broken end skips `session()`'s 10 s gate, so the fallback starts on the panel's next retry.
- `shots` session: one `devicectl device capture screenshot` at a time into the session folder, JPEG through `sharp`, as `s.frame`; no children; five failed screenshots in a row close it with `The iPhone isn't reachable…`; panel touch follows today's rules (`whole` with a Team ID, else off).
- The sentence: only for an `ios27` phone, `device.error` in `listRpc` is `notice.get(udid)`: set by `failure` and by the not-muxed route, cleared by the first frame of a link session and when a fallback ends (it is separate from `failed`, so it never trips the 10 s gate); older phones and iPads show no sentence there, as today; the status line (`client/ui.tsx`) shows it without its "failed:" prefix for phones.
- Wi-Fi setup (D6): `Wifi` (USB connection only) sets both flags to boolean `true` over the lockdown session, reads them back and sends `4` again. `contracts.ts` `wifiRpc` (`{ deviceId }` → `{ message: string }`, as `useAction` expects) behind `held()`: rejects unless the phone has a link session whose info says `usb`; resolves when a `4` with `wifi: true` arrives, rejects `The iPhone didn't turn on Wi-Fi` after 5 s. `device.wifi` is the session's `info.wifi` while `info.usb`. Panel: "Allow Wi-Fi" button and dialog (what it changes, that it stays on, and that turning it off is manual — OVERVIEW says how) when `device.link && device.wifi === false`. 

- [ ] **Step 1: failing tests:**

```ts
test("route: an iOS 27 phone leaves the live route only for 5 minutes after a broken end, or when usbmuxd can't see it", () => {
  const at = 10_000_000;
  const r = (ios27: boolean, wired: boolean, brokenAt = 0, muxed = true) =>
    link.route({ ios27, wired, muxed, reachable: true }, brokenAt, at);
  assert.deepEqual([r(true, true), r(true, false), r(false, true), r(false, false)], ["link", "link", "cable", "cable"]);
  assert.deepEqual([r(true, true, at - 1_000), r(true, false, at - 1_000)], ["cable", "shots"]);
  assert.equal(r(true, false, at - 300_001), "link"); // the 5 minutes are over
  assert.equal(r(true, false, 0, false), "shots"); // devicectl reaches it, usbmuxd doesn't
  assert.equal(link.route({ ios27: true, wired: false, muxed: false, reachable: false }, 0, at), "link"); // neither does: the helper says why
  assert.equal(link.routeOf("shots", "link"), "shots"); // inputs follow the running session
  assert.equal(link.routeOf(undefined, "link"), "link");
});

test("isBroken: only a helper's own failure starts a fallback", () => {
  assert.equal(link.isBroken({ type: 1 }), true);
  assert.equal(link.isBroken({ type: 7 }), false); // locked, asleep, in use, out of reach
  assert.equal(link.isBroken({ closed: "unasked", sentence: false }), true); // the helper died
  assert.equal(link.isBroken({ closed: "asked", sentence: false }), false); // the panel went away
});

test("a later failure that isn't broken doesn't end the fallback", () => {
  link.failure("U1", "The iPhone view failed: x", true);
  const at = link.brokenAt.get("U1");
  link.failure("U1", "The iPhone isn't reachable", false);
  phone.remember("U1", new Error("The iPhone was disconnected"));
  assert.equal(link.brokenAt.get("U1"), at);
});
```

- [ ] **Step 2:** implement; I8 passes.
- [ ] **Step 3: on the real phone:** Device Hub first, then the panel → the "in use" sentence, Device Hub undisturbed, and the view arrives by itself within ~15 s of closing Device Hub. The panel first, then Device Hub → note what happens to our stream and that the panel doesn't take it back while Device Hub shows the phone. If Device Hub's streams don't appear in the phone's list, say so here and replace D13's check with what does tell them apart. `kill -9` `phone-link` on Wi-Fi → the 1 fps view with the sentence on the next retry, touch per today's rules; after 5 minutes the live view comes back by itself; on a cable → the cable view. Unplug the cable mid-view and, separately, turn the phone's Wi-Fi off mid-view → a sentence, no fallback. Wake a Wi-Fi phone and open the panel at once → at worst a few list refreshes of the 1 fps view with the "isn't available yet" sentence showing, then the live view. During a Wi-Fi fallback let the phone sleep until the screenshots fail, wake it → still the fallback until its 5 minutes end. Move the binary away → the build sentence and the fallback, the daemon stays up. Lock the phone twice in 30 s → no fallback. Set both flags `false` on the 14 Pro Max over USB, open the panel → "Allow Wi-Fi" → both read back `true`, the button goes; unplug → the view continues over Wi-Fi after one reopen.
- [ ] **Step 4:** `reviewer` with `model: opus` and the attacker pass; fix.

### Task 6 (step f): docs and shipping

**Files:** `OVERVIEW.md`, `README.md`, `package.json` and `paseo-plugin.json` descriptions, `server/phone-link/bin/*`, `client/panel.tsx` wording

- [ ] **Step 1 (run last, after Step 3's review and its fixes):** `npm run build:link` on the final sources. This step needs the branch committed, binary included: ask the user for that commit once the reviewer has passed the branch. Remove the dev install, then install the branch the way users do (`paseo plugin add` from a local git URL) with cargo off `PATH` → the view starts, and `pgrep -fl phone-link` shows the binary's path inside that install, not the dev checkout. Reinstall the dev checkout; editing a Rust file there gives the "run npm run build:link" sentence.
- [ ] **Step 2:** OVERVIEW requirements (iPhone on iOS 27 with Developer Mode on for Wi-Fi, live touch and typing; with it off, iPads and older iOS as before; US keyboard characters; Developer Mode; pairing; the developer disk image as Task 1 Step 3 found; the one-time "Allow Wi-Fi" step and how to undo it) and "Security, data and installs" (what phone-link does; private Apple services reverse-engineered by idevice that an iOS update can break; the fallbacks; the prebuilt binary, its `THIRD_PARTY` file and how to rebuild it; camera access asked again once after this update, since the capture helper is rebuilt). README: the Rust build step under Develop. Credits for idevice, iphone-cli, iphone-control. Remove "cable only" / "portrait only" wording for link phones.
- [ ] **Step 3:** I8 in full; final `reviewer` with `model: opus` on the whole branch.
