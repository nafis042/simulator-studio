import type { PluginServerContext } from "@getpaseo/plugin/server";
import {
  agentToolsRpc,
  assignRpc,
  createRpc,
  frameRpc,
  inputRpc,
  isPhone,
  recordRpc,
  listRpc,
  powerRpc,
  streamSub,
  teamRpc,
  type Device,
} from "./shared/contracts";
import { latestWins } from "./shared/latest";
import * as android from "./server/android";
import { PICKER_SOCKET, injectDeviceTools, syncAgentConfigs, workspaceAt } from "./server/agents";
import { encode, forget, type Frame } from "./server/frames";
import * as ios from "./server/ios";
import {
  closePhoneSession,
  listPhones,
  phoneHome,
  phoneSwipe,
  phoneTap,
  phoneText,
  phoneWatch,
  stopPhones,
} from "./server/phone";
import { isLink, linkInput } from "./server/phone-link";
import {
  startPhoneRecording,
  startRecording,
  stopAllRecordings,
  stopPhoneRecording,
  stopRecording,
} from "./server/record";
import { servePicker, type Picker } from "./server/picker";
import {
  addAssignment,
  agentToolsAllowed,
  allowAgentTools,
  assignments,
  holderOf,
  isOwned,
  loadState,
  owned,
  removeAssignment,
  setOwned,
  setTarget,
  setTeam,
  targetOf,
  team,
} from "./server/state";

type Platform = { available: boolean; reason: string };
type Listed = Omit<Device, "owned" | "agentTools" | "error">;

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));

// Boots run in the background (they outlast the client's 60 s RPC timeout); the list reports them.
const booting = new Map<string, Promise<void>>();
// why the last boot failed, until the device is on or a new boot starts
const failures = new Map<string, string>();

function track(deviceId: string, work: Promise<unknown>): void {
  failures.delete(deviceId);
  const done: Promise<void> = work
    // an emulator that came back under a new serial: point its workspace's agents at it
    .then(() => syncAgentConfigs().catch((error) => console.error("syncing agent-device configs:", error)))
    // a boot that was cancelled (the device turned off meanwhile) isn't a failure
    .catch(
      (error: unknown) => void (booting.get(deviceId) === done && failures.set(deviceId, message(error))),
    )
    .finally(() => {
      if (booting.get(deviceId) === done) booting.delete(deviceId);
      listing = null;
    });
  booting.set(deviceId, done);
}

let availability: { at: number; value: Promise<[Platform, Platform]> } | null = null;
function available() {
  if (!availability || Date.now() - availability.at > 60_000) {
    availability = {
      at: Date.now(),
      value: Promise.all([ios.iosAvailability(), android.androidAvailability()]),
    };
  }
  return availability.value;
}

/** One platform's devices; a failure (adb restarting, simctl busy) leaves the other platform's list alone. */
async function listPlatform(
  platform: Platform,
  load: () => Promise<Listed[]>,
): Promise<{ platform: Platform; devices: Listed[] }> {
  if (!platform.available) return { platform, devices: [] };
  try {
    return { platform, devices: await load() };
  } catch (error) {
    return {
      platform: { available: false, reason: `Couldn't list devices: ${message(error)}` },
      devices: [],
    };
  }
}

async function loadListing() {
  const [iosOk, androidOk] = await available();
  const [iosList, androidList] = await Promise.all([
    // a devicectl failure (no phone support in this Xcode, a hang) leaves the simulators listed
    listPlatform(iosOk, async () =>
      (await Promise.all([ios.listIos(), listPhones().catch(() => [])])).flat(),
    ),
    listPlatform(androidOk, android.listAndroid),
  ]);
  if (androidList.platform.available) {
    // An emulator copy that stopped outside the plugin (a crash, a reboot) can't come back: it ran
    // read-only. Forget it, or the next emulator on its port would be taken for the copy.
    const listed = new Set(androidList.devices.map((d) => d.id));
    const gone = owned().filter(
      (id) =>
        id.startsWith("android:") &&
        !listed.has(id) &&
        !booting.has(id) &&
        !failures.has(id) &&
        // adb can briefly list nothing (another tool restarting its server)
        !android.emulatorRunning(id.slice("android:".length)),
    );
    for (const id of gone) await setOwned(id, false);
    if (gone.length) await syncAgentConfigs();
  }
  return {
    ios: iosList.platform,
    android: androidList.platform,
    devices: [...iosList.devices, ...androidList.devices],
  };
}

// Every client's sidebar polls the list and each poll runs simctl, adb and the emulator: share
// one run for a couple of seconds. Anything that changes devices clears it.
let listing: { at: number; value: ReturnType<typeof loadListing> } | null = null;
function listDevices() {
  if (!listing || Date.now() - listing.at > 2_000) listing = { at: Date.now(), value: loadListing() };
  return listing.value;
}

function withStatus(listed: Listed[]): Device[] {
  const devices: Device[] = listed.map((d) => {
    if (d.state === "booted") failures.delete(d.id);
    return {
      ...d,
      state: booting.has(d.id) ? "booting" : d.state,
      owned: isOwned(d.id),
      agentTools: agentToolsAllowed(d.id),
      error: failures.get(d.id) ?? null,
    };
  });
  // A new emulator isn't in `adb devices` for its first seconds, and a copy that failed to start
  // never is: show both until they boot or are deleted.
  for (const id of new Set([...booting.keys(), ...failures.keys()])) {
    if (devices.some((d) => d.id === id) || (!booting.has(id) && !isOwned(id))) continue;
    const platform = id.startsWith("ios:") ? "ios" : "android";
    devices.push({
      id,
      platform,
      name: "New copy",
      detail: "",
      state: booting.has(id) ? "booting" : "shutdown",
      kind: platform === "ios" ? "simulator" : "emulator",
      owned: isOwned(id),
      agentTools: agentToolsAllowed(id),
      error: failures.get(id) ?? null,
    });
  }
  // A held device that left the host (unplugged, deleted in Xcode, or a listing that failed for a
  // moment) stays its workspace's: shown, so it can be released, and back when it returns.
  for (const { deviceId: id } of assignments()) {
    if (devices.some((d) => d.id === id)) continue;
    devices.push({
      id,
      platform: id.startsWith("ios:") ? "ios" : "android",
      name: "Missing device",
      detail: "not on this host",
      state: "shutdown",
      // nothing to turn on, off, copy or delete: it can only be released
      kind: "physical",
      owned: false,
      agentTools: agentToolsAllowed(id),
      error: null,
    });
  }
  return devices;
}

async function serial(deviceId: string): Promise<string> {
  const s = await android.serialOf(deviceId);
  if (!s) throw new Error("The emulator is off");
  return s;
}

const frameOf = (deviceId: string): Promise<Frame | null> =>
  isPhone(deviceId)
    ? // shortcut: no polling view of an iPhone (phones, the browser); add a devicectl screenshot loop if wanted
      Promise.reject(new Error("The iPhone view is in the desktop app only"))
    : deviceId.startsWith("ios:")
      ? ios.iosFrame(deviceId.slice(4))
      : serial(deviceId).then(android.androidFrame);

/**
 * Ends a workspace's agent-device session on a phone it gave up, so the next holder isn't locked out.
 * shortcut: gives up after 10 s behind a long agent command; the session then lasts until it idles out
 */
const endPhoneSession = (deviceId: string, workspaceId: string) =>
  isPhone(deviceId) && team() ? closePhoneSession(deviceId.slice(4), workspaceId, team()) : undefined;

/** A personal phone's screen and touch are only for a workspace that holds it. */
function held(deviceId: string): void {
  if (!holderOf(deviceId)) throw new Error("Add the iPhone to a workspace first");
}

function boot(deviceId: string): void {
  if (deviceId.startsWith("ios:")) return track(deviceId, ios.bootIos(deviceId.slice(4)));
  if (!deviceId.startsWith("avd:")) throw new Error("Only simulators and emulators can be turned on here");
  // tracked before the first await, so a second request sees it booting
  track(
    deviceId,
    (async () => {
      if (await android.serialOf(deviceId)) return;
      await (
        await android.launchAvd(deviceId.slice(4), false)
      ).ready;
    })(),
  );
}

/** An emulator copy can't come back once off (it runs read-only from its AVD): it is forgotten. */
async function turnOff(deviceId: string): Promise<void> {
  forget(deviceId);
  // stops tracking a boot in progress, so its failure isn't reported
  booting.delete(deviceId);
  failures.delete(deviceId);
  if (deviceId.startsWith("ios:")) return ios.shutdownIos(deviceId.slice(4));
  await android.shutdownAndroid(await serial(deviceId));
  if (deviceId.startsWith("android:") && isOwned(deviceId)) await setOwned(deviceId, false);
}

/** Deletes a device this plugin created: the simulator with its data, or the emulator copy. */
async function deleteOwned(deviceId: string): Promise<void> {
  forget(deviceId);
  failures.delete(deviceId);
  if (deviceId.startsWith("ios:")) await ios.deleteIos(deviceId.slice(4));
  else await android.shutdownAndroid(await serial(deviceId)).catch(() => {}); // already gone is fine
  await setOwned(deviceId, false);
}

export default function contribute(server: PluginServerContext) {
  // files from before an update, or for an emulator that changed while the daemon was down
  const ready = loadState().then(() =>
    syncAgentConfigs().catch((error) => console.error("syncing agent-device configs:", error)),
  );
  const stopReaper = ios.startIdleReaper();
  injectDeviceTools(server, ready);

  // Agents switch between their workspace's devices, or take a free one the user allowed agents on
  const picker: Picker = {
    async list(workspace) {
      await ready;
      const allowed = withStatus((await listDevices()).devices).filter(
        // an iPhone is only its own workspace's, and only for agents started with its signing team
        (d) =>
          d.agentTools &&
          (!isPhone(d.id) || (workspace.phones && holderOf(d.id)?.workspaceId === workspace.workspaceId)),
      );
      if (!allowed.length)
        return "The user hasn't allowed agents on any device. They do that in this workspace's Device panel.";
      const target = targetOf(workspace.workspaceId, Boolean(workspace.phones))?.deviceId;
      return allowed
        .map((d) => {
          const holder = holderOf(d.id);
          const held = !holder
            ? "free"
            : holder.workspaceId !== workspace.workspaceId
              ? `in use by ${holder.workspaceName}`
              : d.id === target
                ? "this workspace's, the device tools drive it"
                : "this workspace's";
          return `${d.id}: ${d.name}${d.detail ? ` (${d.detail})` : ""}, ${d.state}, ${held}`;
        })
        .join("\n");
    },
    async use({ phones, ...workspace }, deviceId) {
      await ready;
      const listed = (await listDevices()).devices;
      const device = withStatus(listed).find((d) => d.id === deviceId);
      if (!device) throw new Error("No such device on this host; call list_devices");
      // listed so the user can release or delete it, not to be driven: a held device that left the
      // host, or an emulator copy that failed to start (it ran read-only, so it can't start again)
      if (!booting.has(deviceId) && !listed.some((d) => d.id === deviceId))
        throw new Error(`${device.name} isn't on this host right now; use another device`);
      if (!device.agentTools)
        throw new Error(`The user hasn't allowed agents on ${device.name}; they do that in the Device panel`);
      if (isPhone(deviceId) && holderOf(deviceId)?.workspaceId !== workspace.workspaceId)
        throw new Error(`${device.name} isn't this workspace's; the user adds it in the Device panel`);
      if (isPhone(deviceId) && !phones)
        throw new Error(`This agent was started before ${device.name} was allowed; the user restarts it`);
      // another workspace's device stays theirs
      await addAssignment(workspace, deviceId, false);
      await setTarget(workspace.workspaceId, deviceId);
      // a USB phone that's offline can't be turned on from here
      if (device.state === "shutdown" && device.kind !== "physical") boot(deviceId);
      await syncAgentConfigs();
      listing = null;
      return device.state === "booted"
        ? `The device tools drive ${device.name} now`
        : `The device tools drive ${device.name} now; they reach it once it's on`;
    },
  };
  const stopPicker = servePicker(PICKER_SOCKET, picker);

  server.handle(listRpc, async () => {
    await ready;
    const { devices, ...platforms } = await listDevices();
    return { ...platforms, devices: withStatus(devices), assignments: [...assignments()], team: team() };
  });

  server.handle(teamRpc, async ({ team: value }) => {
    await ready;
    const old = team();
    if (value !== old) {
      // takes every iPhone from agents first (the user allows them again under the new team),
      // then ends the sessions they and the panel left on phones: none can be reopened meanwhile
      await setTeam(value);
      await syncAgentConfigs();
      if (old)
        for (const a of assignments())
          if (isPhone(a.deviceId)) await closePhoneSession(a.deviceId.slice(4), a.workspaceId, old);
    }
    return { message: value ? "Touch is set up for iPhones" : "Touch is off for iPhones" };
  });

  server.handle(assignRpc, async ({ deviceId, takeOver, release, ...workspace }) => {
    await ready;
    if (release) {
      // a panel a poll behind mustn't release a device another workspace took meanwhile
      if (!(await removeAssignment(workspace.workspaceId, deviceId)))
        throw new Error("It isn't this workspace's device any more");
      await syncAgentConfigs();
      await endPhoneSession(deviceId, workspace.workspaceId);
      return { message: "Released the device" };
    }
    if (!booting.has(deviceId) && !(await listDevices()).devices.some((d) => d.id === deviceId)) {
      throw new Error("That device isn't on this host");
    }
    const before = holderOf(deviceId)?.workspaceId;
    const result = await addAssignment(workspace, deviceId, takeOver);
    await syncAgentConfigs();
    if (before && before !== workspace.workspaceId) await endPhoneSession(deviceId, before);
    return { message: result };
  });

  server.handle(agentToolsRpc, async ({ deviceId, allow }) => {
    await ready;
    if (allow && !(await listDevices()).devices.some((d) => d.id === deviceId)) {
      throw new Error("That device isn't on this host");
    }
    // shortcut: not tied to the asking workspace; a panel a poll behind can allow a phone another
    // workspace just took. Send the workspace and refuse a stale one if that matters.
    // the runner agents use on an iPhone is signed with the team given for touch
    if (allow && isPhone(deviceId) && !team()) throw new Error("Set up touch for this iPhone first");
    await allowAgentTools(deviceId, allow);
    // agents already running read their workspace's file on every call
    await syncAgentConfigs();
    const holder = holderOf(deviceId);
    if (!allow && holder) await endPhoneSession(deviceId, holder.workspaceId);
    return { message: allow ? "Agents in its workspace can drive it" : "Agents can't drive it any more" };
  });

  // An archived workspace gives its devices back. One made for it ("New copy") is turned off, not
  // deleted: archiving can be undone, and a simulator keeps its data until someone deletes it.
  server.on("workspace.archived", async ({ workspace }) => {
    await ready;
    const held = assignments().filter((a) => a.workspaceId === workspace.id);
    if (!held.length) return;
    for (const { deviceId } of held) {
      // another workspace may have taken it over while an earlier copy turned off
      if (!(await removeAssignment(workspace.id, deviceId))) continue;
      if (isOwned(deviceId))
        await turnOff(deviceId).catch((error) => console.error("turning off", deviceId, error));
    }
    await syncAgentConfigs();
    // after the files are gone, so an agent can't reopen what this ends
    for (const { deviceId } of held) await endPhoneSession(deviceId, workspace.id);
    listing = null;
  });

  server.handle(createRpc, async ({ from, ...workspace }) => {
    await ready;
    let deviceId: string;
    if (from.startsWith("ios:")) {
      const simulators = await ios.listIos();
      const source = simulators.find((d) => d.id === from);
      const base = `${source?.name ?? "iPhone"} (${workspace.workspaceName})`;
      // a second copy for one workspace is "… 2", so the panel's switcher tells them apart
      let name = base;
      for (let n = 2; simulators.some((d) => d.name === name); n++) name = `${base} ${n}`;
      const udid = await ios.createIos(from.slice(4), name);
      deviceId = `ios:${udid}`;
      track(deviceId, ios.bootIos(udid));
    } else if (from.startsWith("avd:")) {
      // a read-only instance: runs next to the AVD's own one and forgets its changes when it stops
      const started = await android.launchAvd(from.slice(4), true);
      deviceId = `android:${started.serial}`;
      track(deviceId, started.ready);
    } else {
      throw new Error("Only simulators and emulators can be copied");
    }
    await setOwned(deviceId, true);
    await addAssignment(workspace, deviceId, false);
    await syncAgentConfigs();
    listing = null;
    return { deviceId, message: "Starting a new device for this workspace" };
  });

  server.handle(powerRpc, async ({ deviceId, action }) => {
    await ready;
    try {
      if (isPhone(deviceId)) throw new Error("An iPhone can't be turned on, off or deleted from here");
      if (action === "boot") {
        if (booting.has(deviceId)) return { deviceId, message: "Already starting" };
        boot(deviceId);
        return { deviceId, message: "Starting" };
      }
      if (action === "shutdown") await turnOff(deviceId);
      else if (isOwned(deviceId)) await deleteOwned(deviceId);
      else throw new Error("Only devices created here can be deleted");
      await syncAgentConfigs();
      return { deviceId, message: action === "shutdown" ? "Turned off" : "Deleted" };
    } finally {
      listing = null;
    }
  });

  server.handle(frameRpc, async ({ deviceId, maxWidth, since }) => {
    try {
      const frame = await frameOf(deviceId);
      if (!frame) return { status: "unavailable" as const, reason: "Waiting for the first picture" };
      if (frame.seq === since) return { status: "same" as const, seq: frame.seq };
      const e = await encode(deviceId, frame, maxWidth);
      return { status: "frame" as const, seq: e.seq, jpeg: e.jpeg, width: e.width, height: e.height };
    } catch (error) {
      return { status: "unavailable" as const, reason: message(error) };
    }
  });

  server.handle(streamSub, async ({ deviceId }, { push, signal }) => {
    if (!deviceId.startsWith("ios:")) throw new Error("Live stream is for iOS simulators");
    const phone = isPhone(deviceId);
    if (phone) {
      await ready; // who holds it is in the saved state
      held(deviceId);
    }
    let latest: { image?: Buffer; seq: number; rotate: number } = { seq: 0, rotate: 0 };
    let sentSeq = -1;
    let sentRotate = -1;
    // a failed push ends the stream too, so the panel's retry starts a new one
    const stop = new AbortController();
    if (signal.aborted) stop.abort();
    signal.addEventListener("abort", () => stop.abort(), { once: true });
    const pump = latestWins(async () => {
      // released meanwhile: a phone's screen is only for the workspace holding it
      if (phone && !holderOf(deviceId)) return stop.abort();
      const { image, seq, rotate } = latest;
      if (!image || (seq === sentSeq && rotate === sentRotate)) return;
      sentSeq = seq;
      sentRotate = rotate;
      await push(Buffer.concat([Buffer.from([rotate]), image]));
    });
    return (phone ? phoneWatch : ios.iosWatch)(deviceId.slice(4), stop.signal, (state) => {
      latest = state;
      pump().catch((error) => (console.error("devices.stream:", error), stop.abort()));
    });
  });

  server.handle(inputRpc, async ({ deviceId, input }) => {
    if (isPhone(deviceId)) {
      await ready;
      held(deviceId);
      const udid = deviceId.slice(4);
      if (isLink(udid) && input.kind === "touch") {
        await linkInput(udid, input);
        return { ok: true as const };
      }
      // a panel that hasn't heard yet that this phone's touch is live
      if (isLink(udid) && (input.kind === "tap" || input.kind === "swipe"))
        throw new Error("Touch is live now: try again");
      // touch installs a signed runner app on the phone: only once the user gave their team for it
      const signer = team();
      if (!signer) throw new Error("Set up touch for this iPhone first");
      if (input.kind === "tap") await phoneTap(udid, signer, input.x, input.y, input.holdMs);
      else if (input.kind === "swipe") await phoneSwipe(udid, signer, input.from, input.to, input.durationMs);
      else if (input.kind === "text") await phoneText(udid, signer, input.text);
      else if (input.kind === "button" && input.button === "home") await phoneHome(udid, signer);
      // never on to the simulator code below, which would start Simulator.app for it
      else throw new Error("An iPhone doesn't take that from here");
      return { ok: true as const };
    }
    if (deviceId.startsWith("ios:")) {
      const udid = deviceId.slice(4);
      if (input.kind === "tap") await ios.iosTap(udid, input.x, input.y, input.holdMs);
      else if (input.kind === "swipe") await ios.iosSwipe(udid, input.from, input.to, input.durationMs);
      else if (input.kind === "text") await ios.iosText(udid, input.text);
      else if (input.kind === "button") await ios.iosButton(udid, input.button);
      else if (input.kind === "rotate") await ios.iosRotate(udid, input.orientation);
      else await ios.iosTouch(udid, input.phase, input.x, input.y);
      return { ok: true as const };
    }
    const s = await serial(deviceId);
    if (input.kind === "tap") await android.androidTap(s, input.x, input.y, input.holdMs);
    else if (input.kind === "swipe") await android.androidSwipe(s, input.from, input.to, input.durationMs);
    else if (input.kind === "text") await android.androidText(s, input.text);
    else if (input.kind === "button") await android.androidButton(s, input.button);
    else if (input.kind === "rotate") await android.androidRotate(s, input.orientation);
    else throw new Error("Live touch is for iOS simulators");
    return { ok: true as const };
  });

  server.handle(recordRpc, async ({ deviceId, on }, { paseo }) => {
    if (!deviceId.startsWith("ios:")) throw new Error("Recording is for iOS simulators");
    const phone = isPhone(deviceId);
    if (!on) return { path: await (phone ? stopPhoneRecording : stopRecording)(deviceId.slice(4)) };
    // The video goes into a real Paseo workspace's folder: the one around the folder the device's
    // holder gave, which came from a client and so isn't trusted as a place to write.
    const holder = holderOf(deviceId);
    const workspace = holder && (await workspaceAt(paseo, holder.directory));
    if (!workspace) throw new Error("Add the device to a workspace first");
    await (phone ? startPhoneRecording : startRecording)(deviceId.slice(4), workspace.directory);
    return { path: "" };
  });

  return async () => {
    stopReaper();
    stopPicker();
    await stopAllRecordings();
    await stopPhones();
  };
}
