import { execFile, spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { lookup } from "node:dns/promises";
import { accessSync, chmodSync, constants, mkdirSync, mkdtempSync } from "node:fs";
import { readFile } from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { run, sleep } from "./exec";
import { PLUGIN_DIR } from "./paths";
import {
  arm,
  captureApp,
  close,
  devicectl,
  frames,
  isStopped,
  onMessage,
  packet,
  phones,
  remember,
  type Session,
} from "./phone";
import { stampOf } from "./stamp";
import { STATE_DIR } from "./state";

// An iPhone on iOS 27+: the phone-link helper (Rust, server/phone-link) holds the phone's screen
// stream over Wi-Fi or USB and sends HEVC units; the capture helper in decode mode turns them into
// the JPEG frames the cable path sends. Both are children of this process and talk over their
// stdin/stdout only. Messages: [u8 type][u32 big-endian length][payload].
// From phone-link: 0 unit, 6 keyframe unit, 1 broken (sentence), 7 not now (sentence), 4 info JSON.
// From the decoder: 0 JPEG, 1 fatal, 2 recording finished, 5 keyframe wanted, 8 coded size JSON.

const CRATE = path.join(PLUGIN_DIR, "server", "phone-link");
const BIN = path.join(CRATE, "bin", "phone-link");
// a decoder that stopped reading: more than this waiting for it means it hangs
const DECODER_BACKLOG = 32 * 1024 * 1024;

/** When a phone's live view last broke (not merely busy, asleep or out of reach). */
export const brokenAt = new Map<string, number>();
/** The sentence the device list shows for a phone, until its live view shows a picture. */
export const notice = new Map<string, string>();
// the last phone-link process per phone: the next one waits for it, so two never hold one phone
const helpers = new Map<string, ChildProcess>();

/** Records why a phone's view ended and closes its session; a broken end is also timed. */
export function failure(udid: string, said: string, broken: boolean, s?: Session): void {
  // part of it can be the phone's own words: not more than a couple of lines of them
  const sentence = said.slice(0, 300);
  remember(udid, new Error(sentence));
  notice.set(udid, sentence);
  console.error(`phone-link ${udid.slice(-4)}: ${broken ? "broken" : "not now"}: ${sentence}`);
  if (broken) brokenAt.set(udid, Date.now());
  if (s) void close(s);
}

// --- live touch: lines to phone-link as they happen ---

type Touch = { phase: "begin" | "move" | "end"; x: number; y: number };
// the live session per phone, and where the phone was last touched ("x y\n"). Only a helper that
// ended having released the finger forgets that: an `up` written to it may never have been played.
// shortcut: kept in memory, so a daemon that dies with a finger down forgets it; a file if that shows up
const live = new Map<string, Session>();
const fingers = new Map<string, string>();

/** Whether a phone is on the live route. */
export const isLink = (udid: string) => live.get(udid)?.closed === false || phones.get(udid)?.ios27 === true;

const fraction = (v: number) => Math.min(1, Math.max(0, v || 0)).toFixed(4);
/** The line phone-link reads for a touch: fractions of the screen, whatever numbers came in. */
export const linkLine = ({ phase, x, y }: Touch) =>
  `${{ begin: "down", move: "move", end: "up" }[phase]} ${fraction(x)} ${fraction(y)}\n`;

export async function linkInput(udid: string, touch: Touch): Promise<void> {
  const s = live.get(udid);
  if (!s || s.closed || !s.link?.stdin?.writable)
    throw new Error(notice.get(udid) ?? "Open the iPhone's view first");
  const line = linkLine(touch);
  fingers.set(udid, line.slice(line.indexOf(" ") + 1));
  s.link.stdin.write(line);
}

/**
 * Whether a helper that ended left no finger down: it exited 0 (3: one may be down). One that was owed
 * a lift for the session before must also have shown the screen: without a picture it never got as
 * far as touch.
 */
export const released = (code: number | null, pictures: number, owed: boolean) =>
  code === 0 && (pictures > 0 || !owed);

/** Lifts the finger a panel left down when it went away; a session that ended leaves it to the next one. */
export function lift(s: Session): void {
  const at = fingers.get(s.udid);
  if (at && !s.closed) s.link?.stdin?.write(`up ${at}`);
}

let checked: Promise<string> | undefined;
/** The prebuilt helper, if it was built from the sources next to it. */
const linkBinary = () =>
  (checked ??= (async () => {
    try {
      if ((await readFile(`${BIN}.stamp`, "utf8")) !== (await stampOf(CRATE))) throw new Error("stale");
      // a checkout that lost the mode bit
      try {
        accessSync(BIN, constants.X_OK);
      } catch {
        chmodSync(BIN, 0o755);
      }
      return BIN;
    } catch {
      checked = undefined; // asked again next time: it may have been built meanwhile
      throw new Error("The iPhone view's helper isn't built: run npm run build:link in the plugin folder");
    }
  })());

type Muxed = { udid: string; usb: boolean; network: boolean };
let mux: { at: number; list?: Muxed[] } = { at: 0 };
/** The phones usbmuxd lists, 5 s old at most; undefined when the helper can't be asked. */
export async function usbmuxd(): Promise<Muxed[] | undefined> {
  if (Date.now() - mux.at < 5_000) return mux.list;
  mux = { at: Date.now(), list: mux.list };
  mux.list = await linkBinary()
    .then((bin) => run(bin, ["--list"], 5_000))
    .then((out) => JSON.parse(out) as Muxed[])
    .catch(() => undefined);
  return mux.list;
}

/** The hosts in a `dns-sd -Z _apple-mobdev2._tcp` listing: the phones taking lockdown connections over Wi-Fi. */
export const mobdev = (zone: string): string[] => [
  ...new Set(
    [...zone.matchAll(/\sSRV\s+\d+\s+\d+\s+\d+\s+([A-Za-z0-9-]+\.local)\.\s/g)].map(([, host]) => host),
  ),
];

// Which of them is the phone only its pairing record tells, so the helper tries them all.
// usbmuxd lists Wi-Fi phones too, but not reliably, and connections through it are refused.
// shortcut: IPv4 only; a link-local IPv6 address would need its interface as well
async function wifiCandidates(): Promise<string[]> {
  const zone = await new Promise<string>((resolve) =>
    // dns-sd never ends by itself: a second is enough for what the system already knows
    execFile("/usr/bin/dns-sd", ["-Z", "_apple-mobdev2._tcp", "local."], { timeout: 1_200 }, (_end, out) =>
      resolve(String(out)),
    ),
  );
  const found = await Promise.all(
    mobdev(zone).map((host) =>
      // a name nobody answers for mustn't hold the start up
      Promise.race([lookup(host, { family: 4, all: true }), sleep(1_000).then(() => [])]).then(
        (all) => all.map((one) => one.address),
        () => [],
      ),
    ),
  );
  // shortcut: at most 8, enough for a home or office network
  return [...new Set(found.flat())].slice(0, 8);
}

const alive = (child: ChildProcess) => child.exitCode === null && child.signalCode === null;

/** Starts a helper; its 1 (broken) and 7 (not now) end the session, as does dying without a word. */
function helper(
  s: Session,
  command: string,
  args: string[],
  on: (message: { type: number; payload: Buffer }) => void,
): ChildProcess {
  const child = spawn(command, args, { stdio: ["pipe", "pipe", "ignore"] });
  let pending: Buffer = Buffer.alloc(0);
  let said = false;
  child.stdout!.on("data", (chunk: Buffer) => {
    const parsed = frames(Buffer.concat([pending, chunk]));
    pending = parsed.rest;
    // after a close the plugin asked for, whatever it still says is no failure
    for (const message of parsed.messages)
      if (s.closed) return;
      else if (message.type === 1 || message.type === 7) {
        said = true;
        failure(s.udid, message.payload.toString(), message.type === 1, s);
      } else on(message);
  });
  // a helper that is gone: `close` below says so; a write to it mustn't take the daemon down
  child.on("error", () => {});
  child.stdin!.on("error", () => {});
  // `close`, not `exit`: only then has everything it said been read
  child.on("close", () => {
    if (!s.closed && !said) failure(s.udid, "The iPhone view's helper stopped", true, s);
  });
  return child;
}

async function open(udid: string): Promise<Session> {
  if (isStopped()) throw new Error("The plugin is stopping");
  const previous = helpers.get(udid);
  if (previous && alive(previous)) {
    // it is stopping its streams on the phone: a second one would see them as someone else's
    const gone = once(previous, "close");
    await Promise.race([gone, sleep(5_000)]);
    if (alive(previous)) {
      previous.kill("SIGKILL");
      await gone;
    }
  }
  const [app, bin, candidates] = await Promise.all([
    captureApp(),
    linkBinary(),
    phones.get(udid)?.wired ? [] : wifiCandidates(),
  ]);
  if (isStopped()) throw new Error("The plugin is stopping");
  const leftovers = path.join(STATE_DIR, "phone-link");
  mkdirSync(leftovers, { recursive: true });
  const s: Session = {
    udid,
    dir: mkdtempSync(path.join(os.tmpdir(), "paseo-phone-")),
    server: net.createServer(), // unused: these helpers have no socket
    seq: 0,
    closed: false,
    watchers: new Set(),
    file: "",
    takes: 0,
    kept: false,
  };
  try {
    const decoder = helper(s, path.join(app, "Contents", "MacOS", "capture"), ["decode"], (message) => {
      if (message.type === 5) s.link?.stdin?.write("keyframe\n");
      else if (message.type === 8) void size(s, message.payload);
      else {
        if (message.type === 0 && s.seq === 0) {
          // the first picture: whatever went wrong before is over
          notice.delete(udid);
          brokenAt.delete(udid);
        }
        onMessage(s, message);
      }
    });
    s.decoder = decoder;
    await once(decoder, "spawn");
    const link = helper(s, bin, [udid, leftovers, ...candidates], (message) => {
      if (message.type === 0 || message.type === 6) {
        if (decoder.stdin!.writableLength > DECODER_BACKLOG) decoder.kill("SIGKILL");
        else decoder.stdin!.write(packet(message.type, message.payload));
      } else if (message.type === 4)
        try {
          s.info = JSON.parse(message.payload.toString()) as Session["info"];
        } catch {
          // not ours to trust: keep the last one
        }
    });
    s.link = link;
    helpers.set(udid, link);
    // a finger the last session lost with its connection: the phone keeps it until it is ended there
    const left = fingers.get(udid);
    // it ended cleanly, so it lifted or released the finger itself: lifting it again next time would
    // be a tap. Any other end (3, a kill, a crash, one owed a lift that never got as far as touch) may
    // have left it down on the phone.
    link.on("close", (code) => released(code, s.seq, !!left) && fingers.delete(udid));
    await once(link, "spawn");
    live.set(udid, s);
    // not forgotten here: only a helper that ends cleanly has lifted it (the `close` above)
    if (left) link.stdin!.write(`lift ${left}`);
  } catch (error) {
    void close(s);
    throw new Error(`The iPhone view's helper couldn't start: ${(error as Error).message}`);
  }
  arm(s);
  return s;
}

/** Tells the decoder the screen's real size: the phone pads its video to a multiple of 16. */
async function size(s: Session, coded: Buffer): Promise<void> {
  try {
    const { w, h } = JSON.parse(coded.toString()) as { w: number; h: number };
    const { displays } = await devicectl<{ displays: { nativeSize: number[] }[] }>(s.udid, "displays");
    const [a, b] = displays[0].nativeSize;
    // shortcut: a sideways picture is taken to be the same screen turned; Task 3 reads the orientation
    const [width, height] = w > h === a > b ? [a, b] : [b, a];
    s.decoder?.stdin?.write(packet(1, `size ${width} ${height}`));
  } catch {
    // shortcut: no size (devicectl failed, e.g. no developer image): the picture keeps its padding
  }
}

/** A live session for an iOS 27 iPhone. Whatever stops it from starting counts as a broken link. */
export async function startLink(udid: string): Promise<Session> {
  let s: Session;
  try {
    s = await open(udid);
  } catch (error) {
    if (!isStopped()) failure(udid, (error as Error).message, true);
    throw error;
  }
  // a helper that gave up while the other was starting has said why
  if (s.closed) throw new Error(notice.get(udid) ?? "The iPhone view's helper stopped");
  return s;
}
