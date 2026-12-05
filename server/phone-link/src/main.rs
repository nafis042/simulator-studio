//! Holds an iPhone's displayservice screen session and writes its HEVC access units to stdout as framed
//! messages. A child of the plugin: stdin and stdout only, diagnostics on stderr when PHONE_LINK_DEBUG is set.
//! Parts are adapted from idevice, iphone-cli and iphone-control (all MIT, see NOTICE).
mod proto;

use idevice::{
    IdeviceError, IdeviceService, ReadWrite, RemoteXpcClient, RsdService,
    core_device::{
        CallInfoBlob, hid::{TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE, UniversalHidServiceClient}, HevcDepacketizer, RtpPacket, build_frame_ack, build_keyframe_request, build_liveness, build_rctl,
        build_screen_audio_offer, build_screen_video_offer, build_start_audio_parameters, build_start_video_parameters,
        is_rtcp,
    },
    core_device_proxy::CoreDeviceProxy,
    heartbeat::HeartbeatClient,
    lockdown::LockdownClient,
    provider::{IdeviceProvider, TcpProvider},
    rsd::RsdHandshake,
    tcp::handle::{AdapterHandle, UdpSocketHandle},
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice},
    xpc::{Dictionary, XPCObject},
};
use proto::{Cause, Command, end_kind, message, parse};
use serde_json::json;
use std::{borrow::Cow, collections::VecDeque, convert::Infallible, fmt::Debug, future::Future, net::IpAddr, path::PathBuf, sync::{Arc, atomic::{AtomicBool, Ordering::Relaxed}}, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    signal::unix::{SignalKind, signal},
    sync::{mpsc::{self, Receiver, Sender, UnboundedReceiver}, oneshot},
    task::JoinHandle,
    time::{Instant, interval, sleep, sleep_until, timeout},
};
use uuid::Uuid;

macro_rules! log {
    ($($a:tt)*) => { if std::env::var_os("PHONE_LINK_DEBUG").is_some() { eprintln!($($a)*) } };
}

/// Limit of each connection step.
const STEP: Duration = Duration::from_secs(10);
/// No RTP for this long: the phone stopped sending.
const SILENT: Duration = Duration::from_millis(2500);
/// A keyframe wanted this long while units keep arriving: the view is broken.
const STARVED: Duration = Duration::from_secs(3);
const KEYFRAME_EVERY: Duration = Duration::from_millis(300);
const MAX_UNIT: usize = 8 << 20;
/// What we say we support (Device Hub sends 140); the device's own mask makes it negotiate an invalid video config.
const FEATURES: u64 = 140;
const SERVICE: &str = "com.apple.coredevice.displayservice";
const START: &str = "com.apple.coredevice.feature.startmediastream";
const STOP: &str = "com.apple.coredevice.feature.stopmediastream";
const STOP_ACTION: &str = "com.apple.coredevice.action.mediastreamstop";
const STATUS: &str = "com.apple.coredevice.feature.getmediastreamserverstatus";

const UNREACHABLE: &str = "The iPhone isn't reachable over Wi-Fi: unlock it, or connect it with a cable once to turn on its Wi-Fi view";
const IN_USE: &str = "The iPhone's screen is in use (Xcode's Device Hub or another viewer). Close that and reopen the view";
const STOPPED: &str = "The iPhone stopped sending its screen (locked, asleep or out of reach)";

/// Why the helper ends, and what went wrong in the phone's or the library's words.
struct End {
    cause: Cause,
    what: String,
}

impl End {
    fn new(cause: Cause, what: impl Into<String>) -> Self {
        Self { cause, what: what.into() }
    }

    fn other(e: impl Debug) -> Self {
        Self::new(Cause::Other, format!("{e:?}"))
    }
}

/// The user-facing sentence of an end (the plan's wording).
fn sentence(e: &End, usb: bool, seen_rtp: bool) -> String {
    match e.cause {
        Cause::Starved => "The iPhone view stopped updating".into(),
        Cause::NotListed => UNREACHABLE.into(),
        Cause::InUse => IN_USE.into(),
        _ if seen_rtp => STOPPED.into(),
        Cause::Silent => STOPPED.into(),
        Cause::LockdownRefused if usb => "Unlock the iPhone and trust this Mac".into(),
        Cause::LockdownRefused => "Connect the iPhone with a cable once to turn on its Wi-Fi view".into(),
        Cause::ConnectTimeout if !usb => UNREACHABLE.into(),
        _ => format!("The iPhone view failed: {}", e.what),
    }
}

/// One connection step, limited to `STEP`.
async fn step<T, E: Debug>(
    on_timeout: Cause,
    on_error: Cause,
    what: &str,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, End> {
    match timeout(STEP, f).await {
        Ok(r) => r.map_err(|e| End::new(on_error, format!("{what}: {e:?}"))),
        Err(_) => Err(End::new(on_timeout, format!("{what} timed out"))),
    }
}

async fn devices() -> Result<Vec<UsbmuxdDevice>, IdeviceError> {
    UsbmuxdConnection::default().await?.get_devices().await
}

/// `--list`: one JSON line from usbmuxd's device list.
async fn list() {
    let Ok(Ok(devs)) = timeout(STEP, devices()).await else { std::process::exit(1) };
    let mut by_udid = std::collections::BTreeMap::<String, (bool, bool)>::new();
    for d in devs {
        let e = by_udid.entry(d.udid).or_default();
        match d.connection_type {
            Connection::Usb => e.0 = true,
            Connection::Network(_) => e.1 = true,
            _ => {}
        }
    }
    let out: Vec<_> = by_udid.into_iter().map(|(udid, (usb, network))| json!({ "udid": udid, "usb": usb, "network": network })).collect();
    println!("{}", json!(out));
}

// From iphone-cli (src/device/media.rs): the display service over our own RemoteXPC wrapper, so a stream is stopped by its RemoteSSRC.
struct Link(RemoteXpcClient<Box<dyn ReadWrite>>);

impl RsdService for Link {
    fn rsd_service_name() -> Cow<'static, str> {
        SERVICE.into()
    }

    async fn from_stream(stream: Box<dyn ReadWrite>) -> Result<Self, IdeviceError> {
        let mut xpc = RemoteXpcClient::new(stream).await?;
        xpc.do_handshake().await?;
        Ok(Self(xpc))
    }
}

struct Control {
    adapter: AdapterHandle,
    rsd: RsdHandshake,
    /// A request cut off by a timeout leaves its answer on the connection: such a connection is dropped and the next request opens a new one.
    link: Option<Link>,
    /// The client session id of our streams, kept in `marker` while they may run on the phone.
    id: Uuid,
    marker: PathBuf,
    started: bool,
}

impl Control {
    async fn invoke(&mut self, feature: &str, input: Dictionary, action: Option<&str>) -> Result<plist::Value, End> {
        let call = async {
            let mut link = match self.link.take() {
                Some(l) => l,
                None => Link::connect_rsd(&mut self.adapter, &mut self.rsd).await.map_err(|e| match e {
                    IdeviceError::ServiceNotFound => End::new(Cause::NoDisplayService, "the iPhone offers no display service"),
                    e => End::other(e),
                })?,
            };
            link.0.send_object(request(feature, input, action), true).await.map_err(End::other)?;
            let res = link.0.recv().await.map_err(End::other)?;
            self.link = Some(link);
            output(res)
        };
        timeout(STEP, call).await.unwrap_or_else(|_| Err(End::new(Cause::ServiceTimeout, format!("{feature} timed out"))))
    }

    async fn status(&mut self) -> Result<plist::Value, End> {
        self.invoke(STATUS, Dictionary::new(), None).await
    }

    async fn start(&mut self, params: Dictionary) -> Result<(), End> {
        self.invoke(START, params, None).await.map(drop).map_err(|mut e| {
            if e.cause == Cause::Other {
                e.cause = Cause::StartRefused;
            }
            e
        })
    }

    /// Stop the streams of client session `id` and no other's: by RemoteSSRC, `stopAll` only if nothing else is listed.
    async fn stop(&mut self, id: &str) -> Result<(), End> {
        let (mut asked, mut settle) = (0, Instant::now());
        loop {
            let status = self.status().await?;
            let next = next_stop(&status, id, asked);
            if next == Stop::Done {
                return Ok(());
            }
            if Instant::now() < settle {
                sleep(Duration::from_millis(100)).await;
                continue;
            }
            let mut input = Dictionary::new();
            match next {
                Stop::Named(ssrcs) => {
                    input.insert("stopAll".into(), XPCObject::Bool(false));
                    // The phone decodes each as a UInt32 and refuses an int64.
                    input.insert("identifiers".into(), XPCObject::Array(ssrcs.into_iter().map(|s| XPCObject::UInt64(s.into())).collect()));
                }
                Stop::All => {
                    input.insert("stopAll".into(), XPCObject::Bool(true));
                }
                _ => return Err(End::other(format!("the phone kept the streams of session {id}"))),
            }
            asked += 1;
            let stopped = self.invoke(STOP, input, Some(STOP_ACTION)).await;
            settle = Instant::now() + if stopped.is_ok() { Duration::from_millis(1500) } else { Duration::ZERO };
        }
    }

    /// Stop our own streams within 3 s; the marker goes once the phone lists none of them.
    async fn finish(&mut self) {
        if self.started && timeout(Duration::from_secs(3), self.stop(&self.id.to_string())).await.is_ok_and(|r| r.is_ok()) {
            let _ = std::fs::remove_file(&self.marker);
        }
    }
}

// From iphone-cli (src/device/media.rs): a CoreDevice invocation as the device library builds it.
fn request(feature: &str, input: Dictionary, action: Option<&str>) -> Dictionary {
    let s = |v: &str| XPCObject::String(v.into());
    let version: Dictionary = [
        ("originalComponentsCount", XPCObject::Int64(2)),
        ("components", XPCObject::Array(vec![XPCObject::UInt64(629), XPCObject::UInt64(3)])),
        ("stringValue", s("629.3")),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v))
    .collect();
    let mut req: Dictionary = [
        ("CoreDevice.CoreDeviceDDIProtocolVersion", XPCObject::Int64(if action.is_some() { 2 } else { 0 })),
        ("CoreDevice.action", XPCObject::Dictionary(Dictionary::new())),
        ("CoreDevice.coreDeviceVersion", XPCObject::Dictionary(version)),
        ("CoreDevice.deviceIdentifier", s(&Uuid::new_v4().to_string())),
        ("CoreDevice.featureIdentifier", s(feature)),
        ("CoreDevice.input", XPCObject::Dictionary(input)),
        ("CoreDevice.invocationIdentifier", s(&Uuid::new_v4().to_string())),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v))
    .collect();
    if let Some(a) = action {
        req.insert("CoreDevice.actionIdentifier".into(), s(a));
    }
    req
}

// From iphone-cli (src/device/media.rs): the output of a CoreDevice answer, or its error.
fn output(answer: plist::Value) -> Result<plist::Value, End> {
    let mut res = answer.into_dictionary().ok_or_else(|| End::other("the answer is not a dictionary"))?;
    res.remove("CoreDevice.output").ok_or_else(|| End::other(res.get("CoreDevice.error")))
}

// From iphone-cli (src/device/media.rs): the phone's list of streams.
fn sessions(status: &plist::Value) -> impl Iterator<Item = &plist::Value> {
    status.as_dictionary().and_then(|d| d.get("sessions")).and_then(|v| v.as_array()).into_iter().flatten()
}

/// The `RemoteSSRC` of a stream, the name the phone stops it by.
fn remote_ssrc(stream: &plist::Value) -> Option<u32> {
    let config = stream.as_dictionary()?.get("connection")?.as_dictionary()?.get("streamConfig")?.as_dictionary()?;
    u32::try_from(config.get("RemoteSSRC")?.as_unsigned_integer()?).ok()
}

/// The names of the streams the phone runs for client session `id`.
fn streams_of(status: &plist::Value, id: &str) -> Vec<Option<u32>> {
    let client = |s: &plist::Value| -> Option<String> {
        let options = s.as_dictionary()?.get("connection")?.as_dictionary()?.get("options")?.as_dictionary()?;
        let uuid = options.get("avcMediaStreamOptionClientSessionID")?.as_dictionary()?.get("uuid")?;
        uuid.as_string().map(str::to_lowercase)
    };
    sessions(status).filter(|s| client(s).as_deref() == Some(&id.to_lowercase())).map(remote_ssrc).collect()
}

/// What to do next to stop the streams of one client session.
#[derive(Debug, PartialEq)]
enum Stop {
    Done,
    /// Stop these by RemoteSSRC.
    Named(Vec<u32>),
    /// Nothing but our session is listed: `stopAll` ends only it.
    All,
    /// Another client's streams are listed, `stopAll` was tried, or the list's shape is unknown: stop nothing more.
    Kept,
}

// From iphone-cli (src/device/media.rs): `asked` is 0 before any stop, 1 after one by name, 2 after `stopAll`.
fn next_stop(status: &plist::Value, id: &str, asked: u8) -> Stop {
    // shortcut: without a `sessions` list nothing can be told apart, so no `stopAll` (I6) and the marker stays for a retry; the shape is unseen, send `stopAll` like iphone-cli once it is seen on an idle phone.
    if status.as_dictionary().and_then(|d| d.get("sessions")).and_then(|v| v.as_array()).is_none() {
        return Stop::Kept;
    }
    let ours = streams_of(status, id);
    if ours.is_empty() {
        return Stop::Done;
    }
    match ours.iter().copied().collect::<Option<Vec<u32>>>() {
        Some(ssrcs) if asked == 0 => Stop::Named(ssrcs),
        _ if asked < 2 && sessions(status).count() == ours.len() => Stop::All,
        _ => Stop::Kept,
    }
}

/// shortcut: a reused pid hides a leftover file, until the next start finds the pid dead.
fn dead(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

struct St {
    /// The connection is a `Usb` entry (true until usbmuxd says otherwise).
    usb: bool,
    /// Set by the receive loop at the first RTP packet; the touch bring-up waits for it.
    seen_rtp: Arc<AtomicBool>,
    ctl: Option<Control>,
    /// Touch commands from stdin, until the touch task takes them over.
    cmds: Option<UnboundedReceiver<Command>>,
    /// The touch task and its stop signal (dropping the sender stops it, after a release if a finger is down).
    hid: Option<(oneshot::Sender<()>, JoinHandle<bool>)>,
}

/// A candidate phone address: IPv4, or IPv6 with a numeric scope id (`fe80::1%14`).
type Addr = (IpAddr, Option<u32>);

fn parse_addr(s: &str) -> Option<Addr> {
    let (ip, scope) = match s.split_once('%') {
        Some((ip, n)) => (ip, Some(n.parse().ok()?)),
        None => (s, None),
    };
    Some((ip.parse().ok()?, scope))
}

/// Connect, start the streams and receive until something ends the session. Always `Err`: the end.
async fn go(st: &mut St, udid: &str, dir: &str, addrs: &[Addr], tx: &Sender<Vec<u8>>, kf: &mut Receiver<()>) -> Result<Infallible, End> {
    let devs = step(Cause::ConnectTimeout, Cause::Other, "usbmuxd", devices()).await?;
    // A Usb entry wins; Network entries are ignored (usbmuxd's Wi-Fi path fails the TLS session and drops the IPv6 scope).
    let usb = devs.iter().find(|d| d.udid == udid && d.connection_type == Connection::Usb);
    st.usb = usb.is_some();
    let provider: Box<dyn IdeviceProvider> = match usb {
        Some(d) => Box::new(d.to_provider(UsbmuxdAddr::default(), "phone-link")),
        None => {
            let pairing = step(Cause::ConnectTimeout, Cause::NotListed, "pair record", async {
                UsbmuxdConnection::default().await?.get_pair_record(udid).await
            })
            .await?;
            // Every candidate at once. A phone accepts the session only from the Mac in its pairing record, so another phone refuses at once.
            // shortcut: the peer itself isn't checked (idevice accepts any TLS server certificate), so a host on this network that poses
            // as the phone gets the session: a fake screen, and the touches meant for the phone. Pin the pairing record's
            // DeviceCertificate (and check the handshake signature) in idevice's sni.rs before this is used on networks that aren't trusted.
            // The address that worked last time joins the candidates (mDNS adverts come and go). The folder is per-user state and
            // the UDID in the file name is validated by the parent (no path separators).
            let saved = PathBuf::from(dir).join(format!("{udid}.addr"));
            let mut cands = addrs.to_vec();
            cands.extend(std::fs::read_to_string(&saved).ok().and_then(|s| parse_addr(s.trim())).filter(|a| !addrs.contains(a)));
            let mut set = tokio::task::JoinSet::new();
            for (addr, scope_id) in cands {
                let p = TcpProvider { addr, scope_id, pairing_file: pairing.clone(), label: "phone-link".into() };
                set.spawn(async move {
                    // From iphone-cli (src/device/conn.rs): over Wi-Fi the phone drops service connections unless a client answers its heartbeat.
                    // A sleeping phone is slow to answer: 2 s for the connect and more than 6 s in all were seen. iphone-cli waits 10 s for the first Marco.
                    let started = timeout(Duration::from_secs(12), async {
                        let mut c = HeartbeatClient::connect(&p).await?;
                        let every = c.get_marco(10).await?;
                        c.send_polo().await?;
                        Ok::<_, IdeviceError>((c, every))
                    })
                    .await;
                    started.ok().and_then(|r| r.map_err(|e| log!("candidate {addr}: {e:?}")).ok()).map(|(c, every)| (p, c, every))
                });
            }
            let mut found = None;
            while let Some(r) = set.join_next().await {
                if let Ok(Some(f)) = r {
                    found = Some(f);
                    break;
                }
            }
            drop(set); // aborts the other candidates and closes their connections
            let (p, mut hb, mut every) = found.ok_or_else(|| End::new(Cause::NotListed, "no candidate address answered"))?;
            let text = p.scope_id.map_or(p.addr.to_string(), |n| format!("{}%{n}", p.addr));
            let tmp = saved.with_extension("addr.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &saved);
            }
            tokio::spawn(async move {
                while let Ok(n) = hb.get_marco(every + 5).await {
                    every = n;
                    if hb.send_polo().await.is_err() {
                        break;
                    }
                }
            });
            Box::new(p)
        }
    };
    let wifi = step(Cause::ConnectTimeout, Cause::LockdownRefused, "lockdown", async {
        let mut l = LockdownClient::connect(&*provider).await?;
        l.start_session(&provider.get_pairing_file().await?).await?;
        let mut on = true;
        for k in ["EnableWifiConnections", "EnableWifiDebugging"] {
            let v = l.get_value(Some(k), Some("com.apple.mobile.wireless_lockdown")).await;
            on &= v.ok().and_then(|v| v.as_boolean()) == Some(true);
        }
        Ok::<_, IdeviceError>(on)
    })
    .await?;
    let proxy = step(Cause::ConnectTimeout, Cause::LockdownRefused, "tunnel", CoreDeviceProxy::connect(&*provider)).await?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let mut adapter = proxy.create_software_tunnel().map_err(End::other)?.to_async_handle();
    let rsd = step(Cause::ConnectTimeout, Cause::Other, "RSD", async { RsdHandshake::new(adapter.connect(rsd_port).await?).await }).await?;
    let marker = PathBuf::from(dir).join(format!("{udid}-{}.id", std::process::id()));
    let c = st.ctl.insert(Control { adapter, rsd, link: None, id: Uuid::new_v4(), marker, started: false });

    // Streams left by a dead phone-link of this phone keep encoding for an hour: stop them by the id in their file.
    let prefix = format!("{udid}-");
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        let pid = name.strip_prefix(&prefix).and_then(|n| n.strip_suffix(".id")).and_then(|n| n.parse::<i32>().ok());
        let Some(pid) = pid.filter(|p| *p > 0 && *p as u32 != std::process::id() && dead(*p)) else { continue };
        let Ok(id) = std::fs::read_to_string(f.path()) else { continue };
        if timeout(STEP, c.stop(id.trim())).await.is_ok_and(|r| r.is_ok()) {
            let _ = std::fs::remove_file(f.path());
        } else {
            log!("leftover of pid {pid} not stopped");
        }
    }
    // Another client's streams: leave its screen alone.
    if sessions(&c.status().await?).next().is_some() {
        return Err(End::new(Cause::InUse, "streams of another client"));
    }
    let _ = tx.send(message(4, json!({ "usb": st.usb, "wifi": wifi }).to_string().as_bytes())).await;

    // From idevice (tools/src/coredevice_stream.rs): audio offer first to set the session up, then video on the same client session id.
    let (audio_udp, video_udp) = (c.adapter.bind_udp(0).await.map_err(End::other)?, c.adapter.bind_udp(0).await.map_err(End::other)?);
    let (receiver_ip, sender_ip) = (c.adapter.host_ip().to_string(), c.adapter.peer_ip().to_string());
    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let call = || Uuid::new_v4().to_string().to_uppercase();
    let id = c.id;
    c.started = true;
    let _ = std::fs::write(&c.marker, id.to_string());
    let offer = build_screen_audio_offer(&call(), &call_info).map_err(End::other)?;
    let params = build_start_audio_parameters(&receiver_ip, audio_udp.local_port(), &sender_ip, 50000, offer, FEATURES, id);
    let audio = match c.start(params).await {
        Ok(()) => Some(&audio_udp),
        // CoreDevice 9022: the phone refuses audio during a call; video alone sets the session up.
        Err(e) if e.what.contains("Integer(9022)") => None,
        Err(e) => return Err(e),
    };
    let ssrc = Uuid::new_v4().as_u128() as u32;
    let offer = build_screen_video_offer(&call(), &call_info, ssrc).map_err(End::other)?;
    let params = build_start_video_parameters(&receiver_ip, video_udp.local_port(), &sender_ip, 50001, offer, FEATURES, 1, id);
    c.start(params).await?;
    // Touch runs on its own task and connection, so it never blocks the RTP loop; its failure never ends the session.
    if let Some(rx) = st.cmds.take() {
        let (stop, stopped) = oneshot::channel();
        st.hid = Some((stop, tokio::spawn(hid_task(c.adapter.clone(), c.rsd.clone(), st.seen_rtp.clone(), rx, stopped))));
    }

    let mut end = receive(&video_udp, audio, ssrc, tx, kf, &st.seen_rtp).await;
    // RTP stopped: another client's streams in the list tell "in use" from "asleep".
    if end.cause != Cause::Starved
        && let Ok(Ok(s)) = timeout(Duration::from_secs(2), c.status()).await
        && sessions(&s).count() > streams_of(&s, &id.to_string()).len()
    {
        end = End::new(Cause::InUse, "streams of another client");
    }
    Err(end)
}

// From iphone-control (crates/ictl-device/src/media.rs): the receive loop with frame ACKs, RCTL, liveness and keyframe requests.
async fn receive(
    video: &UdpSocketHandle,
    audio: Option<&UdpSocketHandle>,
    ssrc: u32,
    tx: &Sender<Vec<u8>>,
    kf: &mut Receiver<()>,
    seen_rtp: &AtomicBool,
) -> End {
    let mut depack = HevcDepacketizer::new();
    let (mut unit, mut huge) = (Vec::new(), false);
    let (mut ts, mut first, mut next) = (0u32, 0u16, None::<u16>);
    let (mut port, mut media, mut frames, mut fir) = (0u16, 0u32, 0u16, 0u8);
    // Since when a keyframe is wanted, and when it was last asked for.
    let (mut want, mut asked, mut wrote_key) = (None::<Instant>, None::<Instant>, None::<Instant>);
    // A still screen sends no video at all, so anything from the phone (video, its reports, audio) counts as life.
    let (start, mut last_seen) = (Instant::now(), Instant::now());
    let (mut rctl, mut live) = (interval(Duration::from_millis(50)), interval(Duration::from_secs(1)));
    loop {
        tokio::select! {
            r = async { match audio { Some(a) => a.recv().await.map(drop), None => std::future::pending().await } } => {
                if let Err(e) = r {
                    return End::other(e);
                }
                last_seen = Instant::now();
            }
            r = video.recv() => {
                let dg = match r {
                    Ok(d) => d,
                    Err(e) => return End::other(e),
                };
                last_seen = Instant::now();
                if is_rtcp(&dg.data) {
                    continue;
                }
                let Some(p) = RtpPacket::parse(&dg.data) else { continue };
                if !seen_rtp.load(Relaxed) {
                    first = p.sequence_number;
                }
                (port, media) = (dg.source_port, p.ssrc);
                seen_rtp.store(true, Relaxed);
                // The tunnel loses nothing: a gap means the phone dropped a packet.
                if next.is_some_and(|n| n != p.sequence_number) {
                    depack = HevcDepacketizer::new();
                    unit.clear();
                    want.get_or_insert_with(Instant::now);
                }
                next = Some(p.sequence_number.wrapping_add(1));
                // A unit ends at the marker bit, or at a timestamp change if the marker was lost.
                let mut done = Vec::new();
                if !unit.is_empty() && p.timestamp != ts {
                    done.push((std::mem::take(&mut unit), ts, std::mem::take(&mut huge)));
                }
                ts = p.timestamp;
                depack.push(p.sequence_number, p.timestamp, p.payload);
                unit.extend(depack.take_output());
                if unit.len() > MAX_UNIT {
                    (huge, unit) = (true, Vec::new());
                    want.get_or_insert_with(Instant::now);
                }
                if p.marker {
                    done.push((std::mem::take(&mut unit), ts, std::mem::take(&mut huge)));
                }
                for (u, t, huge) in done {
                    let (vcl, key) = scan(&u);
                    if huge || !vcl {
                        continue;
                    }
                    frames = frames.wrapping_add(1);
                    let _ = video.send_to(port, build_frame_ack(ssrc, t)).await;
                    if want.is_some() && !key {
                        if want.is_some_and(|w| w.elapsed() > STARVED) {
                            return End::new(Cause::Starved, "no keyframe for 3 s");
                        }
                        continue;
                    }
                    // Full channel (or a gone writer): drop it and want a keyframe, restarting the 3 s.
                    match tx.try_send(message(if key { 6 } else { 0 }, &u)) {
                        Ok(()) if key => (want, wrote_key) = (None, Some(Instant::now())),
                        Ok(()) => {}
                        Err(_) => want = Some(Instant::now()),
                    }
                }
            }
            Some(()) = kf.recv() => {
                // A request still in flight when the keyframe went out is stale.
                if wrote_key.is_none_or(|t| t.elapsed() > Duration::from_millis(150)) {
                    want.get_or_insert_with(Instant::now);
                }
            }
            _ = rctl.tick() => {
                // The first picture always comes: no video 5 s after the start is as dead as silence later.
                if last_seen.elapsed() > SILENT || (!seen_rtp.load(Relaxed) && start.elapsed() > 2 * SILENT) {
                    return End::new(Cause::Silent, "nothing from the phone for 2.5 s");
                }
                if port != 0 {
                    let rel = next.unwrap_or(0).wrapping_sub(first.wrapping_add(1));
                    let _ = video.send_to(port, build_rctl(ssrc, (start.elapsed().as_millis() & 0xffff) as u16, frames, rel)).await;
                }
            }
            _ = live.tick() => {
                if port != 0 {
                    let _ = video.send_to(port, build_liveness(ssrc, "phone-link", &[])).await;
                }
            }
        }
        if want.is_some() && port != 0 && asked.is_none_or(|t| t.elapsed() >= KEYFRAME_EVERY) {
            asked = Some(Instant::now());
            fir = fir.wrapping_add(1);
            let _ = video.send_to(port, build_keyframe_request(ssrc, "phone-link", media, &[], fir)).await;
        }
    }
}

type Hid = UniversalHidServiceClient<Box<dyn ReadWrite>>;

/// How often a held finger is reported again (some apps read a single report as a tap).
const RESEND: Duration = Duration::from_millis(100);

/// 0..1 → the HID range 0..=65535.
fn hid_coord(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16 // NaN clamps to NaN and casts to 0
}

/// Commands waiting for the touch task. `Lift`, `Home` and `Key` always wait; a touch gesture that began before the
/// connection was ready is dropped whole, and a `Move` replaces a `Move` still waiting at the end.
#[derive(Default)]
struct Queue {
    items: VecDeque<Command>,
    dropping: bool,
}

impl Queue {
    fn push(&mut self, c: Command, ready: bool) {
        if matches!(c, Command::Down(..) | Command::Move(..) | Command::Up(..)) {
            let skip = !ready || (self.dropping && !matches!(c, Command::Down(..)));
            self.dropping = skip && !matches!(c, Command::Up(..));
            if skip {
                return;
            }
            if let Some(last @ Command::Move(..)) = self.items.back_mut().filter(|_| matches!(c, Command::Move(..))) {
                *last = c;
                return;
            }
        }
        self.items.push_back(c);
    }
}

/// Whether a `Lift` was never played, in the queue or still on its way to it: the last session's finger is then still down.
fn unplayed_lift(q: &mut Queue, rx: &mut UnboundedReceiver<Command>) -> bool {
    while let Ok(c) = rx.try_recv() {
        q.push(c, false);
    }
    q.items.iter().any(|c| matches!(c, Command::Lift(..)))
}

// Bring-up from iphone-cli (src/device/input.rs): a release first, 300 ms and the first RTP packet, the release again.
async fn bring_up(adapter: &mut AdapterHandle, rsd: &RsdHandshake, flowing: &AtomicBool) -> Result<Hid, IdeviceError> {
    // `connect_rsd` is not `Send` as seen from a spawned task, so its two steps are spelled out.
    let port = rsd.services.get(&*Hid::rsd_service_name()).ok_or(IdeviceError::ServiceNotFound)?.port;
    let connect = async { Hid::from_stream(Box::new(adapter.connect(port).await?)).await };
    let mut hid = timeout(STEP, connect).await.map_err(|_| IdeviceError::Timeout)??;
    // The phone answers the list once it has made this connection's devices. An answer that comes too late would be
    // read as the answer to the list after the last release, so without one touch stays off.
    timeout(STEP, hid.list_connected_services()).await.map_err(|_| IdeviceError::Timeout)??;
    hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, 65535, 65535, None).await?;
    sleep(Duration::from_millis(300)).await;
    let waited = Instant::now();
    while !flowing.load(Relaxed) && waited.elapsed() < Duration::from_secs(3) {
        sleep(Duration::from_millis(50)).await;
    }
    hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, 65535, 65535, None).await?;
    Ok(hid)
}

// From iphone-control (crates/ictl-device/src/hid.rs): one report per sample; `Lift` is a contact, 30 ms, a release.
// shortcut: one touchscreen, the main display only (surface 257), until a phone with several is tested.
async fn apply(hid: &mut Hid, c: Command, down: &mut Option<(u16, u16)>) -> Result<(), IdeviceError> {
    let at = |x, y| (hid_coord(x), hid_coord(y));
    match c {
        Command::Down(x, y) | Command::Move(x, y) => {
            let (x, y) = at(x, y);
            *down = Some((x, y));
            hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None).await
        }
        Command::Up(x, y) => {
            let (x, y) = at(x, y);
            *down = None;
            hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None).await
        }
        Command::Lift(x, y) => {
            let (x, y) = at(x, y);
            *down = None;
            hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None).await?;
            sleep(Duration::from_millis(30)).await;
            hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None).await
        }
        _ => Ok(()), // Home, Key and Wifi come with later tasks
    }
}

/// The touch task: brings the HID connection up while collecting commands, then plays them. Ends on `stop` (after
/// releasing a finger that is down) or when touch stops working. True when a finger may still be down on the phone.
// shortcut: opening the connection runs in the tunnel's one loop and holds the video up for about a round trip.
async fn hid_task(mut adapter: AdapterHandle, rsd: RsdHandshake, flowing: Arc<AtomicBool>, mut rx: UnboundedReceiver<Command>, mut stop: oneshot::Receiver<()>) -> bool {
    let mut q = Queue::default();
    let bring = bring_up(&mut adapter, &rsd, &flowing);
    tokio::pin!(bring);
    let mut hid = loop {
        tokio::select! {
            r = &mut bring => match r {
                Ok(h) => break h,
                Err(e) => {
                    log!("touch is off: {e:?}");
                    return unplayed_lift(&mut q, &mut rx);
                }
            },
            Some(c) = rx.recv() => q.push(c, false),
            _ = &mut stop => return unplayed_lift(&mut q, &mut rx),
        }
    };
    let (mut down, mut resend) = (None::<(u16, u16)>, Instant::now());
    loop {
        while let Ok(c) = rx.try_recv() {
            q.push(c, true);
        }
        let Some(c) = q.items.pop_front() else {
            tokio::select! {
                Some(c) = rx.recv() => q.push(c, true),
                _ = sleep_until(resend), if down.is_some() => {
                    let (x, y) = down.unwrap_or_default();
                    if let Err(e) = hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None).await {
                        log!("touch is off: {e:?}");
                        return true;
                    }
                    resend = Instant::now() + RESEND;
                }
                _ = &mut stop => break,
            }
            continue;
        };
        if let Err(e) = apply(&mut hid, c, &mut down).await {
            log!("touch is off: {e:?}");
            return true; // whatever `down` says: the report that failed may have been the release
        }
        resend = Instant::now() + RESEND;
    }
    let Some((x, y)) = down else { return false };
    // A report has no answer and "succeeds" into a link that is gone; the list after it is answered only by a phone
    // that read both.
    // shortcut: only this last release is checked; an `up` played just before the link went is taken as delivered.
    let release = async {
        hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None).await?;
        hid.list_connected_services().await
    };
    !matches!(timeout(Duration::from_millis(500), release).await, Ok(Ok(_)))
}

/// Whether an Annex-B unit holds a VCL NAL and an IRAP NAL (HEVC types 0..=31 and 16..=23).
fn scan(unit: &[u8]) -> (bool, bool) {
    let types = unit.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| (w[3] >> 1) & 0x3f);
    types.fold((false, false), |(vcl, key), t| (vcl || t < 32, key || (16..=23).contains(&t)))
}

/// The writer: the only user of stdout. Ends when the channel closes or a write fails (which closes the channel).
async fn write(mut rx: Receiver<Vec<u8>>) {
    let mut out = tokio::io::stdout();
    while let Some(m) = rx.recv().await {
        if out.write_all(&m).await.is_err() || out.flush().await.is_err() {
            break;
        }
    }
}

async fn sig(kind: SignalKind) {
    match signal(kind) {
        Ok(mut s) => drop(s.recv().await),
        Err(_) => std::future::pending().await,
    }
}

/// True when a finger may still be down on the phone at the end.
async fn session(udid: &str, dir: &str, addrs: &[Addr]) -> bool {
    let (tx, rx) = mpsc::channel(30);
    let writer = tokio::spawn(write(rx));
    let (kf_tx, mut kf) = mpsc::channel(1);
    // shortcut: unbounded, so lines sent before the touch task starts wait; the queue drops gestures begun before it is ready.
    let (cmd_tx, cmds) = mpsc::unbounded_channel();
    let stdin = tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            // Unknown lines are ignored; a closed touch channel (touch is off) drops the rest.
            match parse(&l) {
                Some(Command::Keyframe) => drop(kf_tx.try_send(())),
                Some(c) => drop(cmd_tx.send(c)),
                None => {}
            }
        }
    });
    let mut st = St { usb: true, seen_rtp: Arc::default(), ctl: None, cmds: Some(cmds), hid: None };
    // stdin EOF, a stdout write error and the signals end quietly; anything else is an end the plugin is told about.
    let end = tokio::select! {
        _ = stdin => None,
        _ = tx.closed() => None,
        _ = sig(SignalKind::terminate()) => None,
        _ = sig(SignalKind::interrupt()) => None,
        _ = sig(SignalKind::hangup()) => None,
        r = go(&mut st, udid, dir, addrs, &tx, &mut kf) => r.err(),
    };
    // A finger left down is released before the streams stop; a task that gave no answer may have left one.
    // Longer than the release's own limit, so a release that landed isn't taken for one that didn't.
    let mut left = false;
    if let Some((stop, mut task)) = st.hid.take() {
        drop(stop);
        left = !matches!(timeout(Duration::from_millis(1500), &mut task).await, Ok(Ok(false)));
        task.abort();
    }
    if let Some(e) = end {
        let seen = st.seen_rtp.load(Relaxed);
        let kind = end_kind(e.cause, st.usb, seen);
        log!("end {kind}: {:?} {}", e.cause, e.what);
        let _ = timeout(Duration::from_secs(3), tx.send(message(kind, sentence(&e, st.usb, seen).as_bytes()))).await;
    }
    if let Some(c) = &mut st.ctl {
        c.finish().await;
    }
    drop(tx);
    let _ = timeout(Duration::from_secs(1), writer).await;
    left
}

fn usage() {
    eprintln!("usage: phone-link --list | phone-link <udid> <leftover folder> [<address>...]");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut left = false;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--list"] => list().await,
        [udid, dir, ref rest @ ..] => match rest.iter().map(|a| parse_addr(a)).collect::<Option<Vec<_>>>() {
            Some(addrs) => left = session(udid, dir, &addrs).await,
            None => usage(),
        },
        _ => usage(),
    }
    // A blocking read of stdin may still be pending. 3 tells the plugin a finger may still be down on the phone.
    std::process::exit(if left { 3 } else { 0 });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(pairs: Vec<(&str, plist::Value)>) -> plist::Value {
        plist::Value::Dictionary(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// A stream as the phone lists it (iOS 27.2), started by client session `id`; no `ssrc` means no RemoteSSRC.
    fn stream(id: &str, ssrc: Option<u64>) -> plist::Value {
        let uuid = dict(vec![("uuid", plist::Value::String(id.into()))]);
        let options = dict(vec![("avcMediaStreamOptionClientSessionID", uuid)]);
        let config = ssrc.map(|s| dict(vec![("RemoteSSRC", plist::Value::Integer(s.into()))]));
        let mut conn = vec![("options", options)];
        conn.extend(config.map(|c| ("streamConfig", c)));
        dict(vec![("connection", dict(conn))])
    }

    fn status(sessions: Vec<plist::Value>) -> plist::Value {
        dict(vec![("sessions", plist::Value::Array(sessions))])
    }

    #[test]
    fn stops_only_our_own_streams() {
        let ours = "f608fea1-4ad9-4b5e-be7b-de38a2fbb0df";
        let theirs = stream("0b7e9d3c-1111-4c2a-9e43-5d1f0a6b7c88", Some(11));
        let named = |n| stream(ours, Some(n));
        let nameless = stream(ours, None);
        let all = status(vec![named(2_292_078_377), theirs.clone(), stream(&ours.to_uppercase(), Some(5))]);
        assert_eq!(streams_of(&all, ours), vec![Some(2_292_078_377), Some(5)], "by client session id, any case");
        assert!(streams_of(&status(vec![theirs.clone()]), ours).is_empty());
        assert_eq!(next_stop(&status(vec![theirs.clone()]), ours, 0), Stop::Done, "nothing of ours is listed");
        assert_eq!(next_stop(&status(vec![named(5), theirs.clone()]), ours, 0), Stop::Named(vec![5]));
        assert_eq!(next_stop(&status(vec![named(5)]), ours, 1), Stop::All, "asked by name, still listed, nothing else");
        assert_eq!(next_stop(&status(vec![named(5), theirs.clone()]), ours, 1), Stop::Kept, "never stopAll beside another client");
        assert_eq!(next_stop(&status(vec![nameless.clone()]), ours, 0), Stop::All, "no name, nothing else");
        assert_eq!(next_stop(&status(vec![nameless.clone(), theirs]), ours, 0), Stop::Kept);
        assert_eq!(next_stop(&status(vec![nameless]), ours, 2), Stop::Kept, "still listed after stopAll");
        assert_eq!(next_stop(&status(vec![]), ours, 2), Stop::Done);
        assert_eq!(next_stop(&dict(vec![]), ours, 0), Stop::Kept, "a list of unknown shape stops nothing");
    }

    #[test]
    fn parses_addresses() {
        assert_eq!(parse_addr("192.0.2.1"), Some(("192.0.2.1".parse().unwrap(), None)));
        assert_eq!(parse_addr("fe80::2%14"), Some(("fe80::2".parse().unwrap(), Some(14))));
        assert!(parse_addr("fe80::1").is_some()); // no scope: parses, fails to connect
        for bad in ["", "not-an-address", "fe80::1%en0", "1.2.3.4%", "%1"] {
            assert_eq!(parse_addr(bad), None, "{bad}");
        }
    }

    #[test]
    fn maps_fractions_to_hid_coordinates() {
        let got = [0.0, 1.0, 0.5, -1.0, 2.0, f32::NAN].map(hid_coord);
        assert_eq!(got, [0, 65535, 32768, 0, 65535, 0]);
    }

    #[test]
    fn queue_drops_gestures_begun_before_ready_and_coalesces_moves() {
        use Command::*;
        let mut q = Queue::default();
        let lines = [
            (Lift(0.1, 0.1), false), // waits
            (Down(0.0, 0.0), false), // a gesture begun before ready: dropped whole,
            (Move(0.0, 0.0), true),  // even after ready,
            (Up(0.0, 0.0), true),    // up to its Up
            (Down(0.2, 0.2), true),
            (Move(0.3, 0.3), true),
            (Move(0.4, 0.4), true), // replaces the waiting Move
            (Lift(0.6, 0.6), true),
            (Move(0.5, 0.5), true), // not at the end of a Move run: kept
        ];
        for (c, ready) in lines {
            q.push(c, ready);
        }
        assert_eq!(q.items, [Lift(0.1, 0.1), Down(0.2, 0.2), Move(0.4, 0.4), Lift(0.6, 0.6), Move(0.5, 0.5)]);
    }

    #[test]
    fn scans_nal_types() {
        assert_eq!(scan(&[0, 0, 0, 1, 0x26, 1, 9, 9]), (true, true)); // IDR_W_RADL
        assert_eq!(scan(&[0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x02, 1]), (true, false)); // VPS, TRAIL_R
        assert_eq!(scan(&[0, 0, 0, 1, 0x40, 1]), (false, false));
    }

    #[test]
    fn a_refused_audio_stream_is_found_in_the_error_text() {
        let error = plist::Value::Dictionary([("code".to_string(), plist::Value::Integer(9022.into()))].into_iter().collect());
        assert!(format!("{:?}", End::other(Some(&error)).what).contains("Integer(9022)"));
    }
}
