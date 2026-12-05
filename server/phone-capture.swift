import AVFoundation
import CoreImage
import CoreMediaIO

// Captures a cabled iPhone's screen and streams it to the plugin server over a Unix socket.
// shortcut: it serves whoever starts it with a socket, so once camera access is granted any program
// running as this user can watch the cabled phone through it (as it can already take screenshots
// with devicectl). Check the peer's code signature if that has to be closed.
// Args: <socket path>. Wire format to the server: [u8 type][u32 big-endian length][payload]:
// 0 = JPEG frame, 1 = fatal message, 2 = recording finished (empty = ok, else error), 3 = pid.
// From the server: lines "name <device name>", "record <path>", "stop".
// `capture decode` instead decodes a phone-link stream: no camera, no socket, framed messages both ways.
// stdin: 0 = HEVC access unit (Annex-B), 6 = unit holding a keyframe, 1 = command ("size W H" crops to the screen).
// stdout: 0 = JPEG frame, 1 = fatal message, 5 = keyframe wanted, 8 = coded size JSON {"w":1296,"h":2816}.

signal(SIGPIPE, SIG_IGN)
guard CommandLine.arguments.count > 1 else { exit(1) }
// kept for the life of the process: without it macOS naps a background app and frames slow down
let activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .latencyCritical], reason: "iPhone capture")

let session = AVCaptureSession()
// frames, and everything that touches the recording; each frame's buffers are freed as it ends
let queue = DispatchQueue(label: "capture", autoreleaseFrequency: .workItem)
let sendLock = NSLock(), quitLock = NSLock()
var fd: Int32 = -1
var recordPath: String?
var writer: AVAssetWriter?
var input: AVAssetWriterInput?
if CommandLine.arguments[1] == "decode" { decodeMain() }

// Decode mode: HEVC units from stdin -> JPEG frames on stdout. Three threads: reader, decoder (this one), encoder.
func decodeMain() -> Never {
  fd = 1
  let c = NSCondition()  // guards what the threads share
  // wantSince: a keyframe is wanted since then, until a picture decodes; skip: units are dropped until a keyframe comes
  var units: [(UInt8, [UInt8])] = [], latest: CVImageBuffer?, crop = (0, 0), wantSince: Date?, skip = false
  func want() { c.lock(); wantSince = wantSince ?? Date(); skip = true; c.unlock() }
  func readN(_ n: Int) -> [UInt8] {
    var b = [UInt8](repeating: 0, count: n), got = 0
    while got < n {
      let r = b.withUnsafeMutableBytes { read(0, $0.baseAddress! + got, n - got) }
      if r < 0, errno == EINTR { continue }
      if r <= 0 { exit(0) }
      got += r
    }
    return b
  }
  Thread.detachNewThread {
    while true {
      let h = readN(5), p = readN(Int(h[1]) << 24 | Int(h[2]) << 16 | Int(h[3]) << 8 | Int(h[4]))  // shortcut: trusts the length, the plugin is the only writer
      c.lock()
      if h[0] == 1 {
        let w = String(decoding: p, as: UTF8.self).split(separator: " ")  // shortcut: turn, record and stop are ignored until recording lands
        if w.count == 3, w[0] == "size", let a = Int(w[1]), let b = Int(w[2]) { crop = (a, b) }
      } else {
        if units.count >= 60 { units.removeAll(); wantSince = wantSince ?? Date(); skip = true }
        units.append((h[0], p))
      }
      c.broadcast()
      c.unlock()
    }
  }
  Thread.detachNewThread {
    let ci = CIContext()
    var coded = (0, 0)
    while true {
      c.lock()
      while latest == nil { c.wait() }
      let pb = latest!, (cw, ch) = crop
      latest = nil
      c.unlock()
      autoreleasepool {
        let (w, h) = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb))
        if (w, h) != coded { coded = (w, h); send(8, Data(#"{"w":\#(w),"h":\#(h)}"#.utf8)) }
        var image = CIImage(cvPixelBuffer: pb)
        // the padding is right and bottom; CIImage's origin is bottom-left
        if cw > 0, ch > 0, cw <= w, ch <= h { image = image.transformed(by: CGAffineTransform(translationX: 0, y: CGFloat(ch - h))).cropped(to: CGRect(x: 0, y: 0, width: cw, height: ch)) }
        if let data = jpeg(image, ci) { send(0, data) }
      }
    }
  }
  // Annex-B access unit -> NAL units
  func nals(_ d: [UInt8]) -> [[UInt8]] {
    var starts: [Int] = [], i = 0
    while i + 2 < d.count {
      if d[i] == 0, d[i + 1] == 0, d[i + 2] == 1 { starts.append(i + 3); i += 3 } else { i += 1 }
    }
    return starts.enumerated().map { k, s in
      var e = k + 1 < starts.count ? starts[k + 1] - 3 : d.count
      while e > s, d[e - 1] == 0 { e -= 1 }
      return Array(d[s..<e])
    }
  }
  var ps: [UInt8: [UInt8]] = [:], fmt: CMVideoFormatDescription?, sess: VTDecompressionSession?
  var last5 = Date.distantPast, pts: Int64 = 0
  while true {
    c.lock()
    while units.isEmpty { c.wait() }
    let (t, d) = units.removeFirst()
    if t == 6 { skip = false }
    let since = wantSince, dropping = skip
    c.unlock()
    if let since {  // the 5s only go out as units arrive; a keyframe that doesn't decode doesn't stop the clock
      if Date().timeIntervalSince(since) > 3 { send(1, Data("The iPhone view stopped updating".utf8)); exit(0) }
      if Date().timeIntervalSince(last5) >= 0.3 { last5 = Date(); send(5) }
    }
    if dropping { continue }
    var vcl = Data(), changed = false
    for n in nals(d) where n.count > 1 {
      let k = (n[0] >> 1) & 63
      if (32...34).contains(k) { if ps[k] != n { ps[k] = n; changed = true } }
      else if k < 32 { vcl += withUnsafeBytes(of: UInt32(n.count).bigEndian) { Data($0) } + n }  // VCL only: AUD, SEI and parameter sets are dropped
    }
    if changed, ps.count == 3 {
      let sets = [32, 33, 34].map { ps[$0]! }, flat = sets.flatMap { $0 }
      flat.withUnsafeBufferPointer { b in
        var o = 0
        let ptrs = sets.map { s -> UnsafePointer<UInt8> in defer { o += s.count }; return b.baseAddress! + o }
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(allocator: nil, parameterSetCount: 3, parameterSetPointers: ptrs, parameterSetSizes: sets.map(\.count), nalUnitHeaderLength: 4, extensions: nil, formatDescriptionOut: &fmt)
      }
      if let s = sess { VTDecompressionSessionInvalidate(s) }
      sess = nil
      if let f = fmt { VTDecompressionSessionCreate(allocator: nil, formatDescription: f, decoderSpecification: nil, imageBufferAttributes: [kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA] as CFDictionary, outputCallback: nil, decompressionSessionOut: &sess) }
    }
    if vcl.isEmpty { continue }
    guard let s = sess, let f = fmt else { want(); continue }
    var bb: CMBlockBuffer?, sb: CMSampleBuffer?, size = vcl.count
    var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: CMTime(value: pts, timescale: 60), decodeTimeStamp: .invalid)
    pts += 1
    CMBlockBufferCreateWithMemoryBlock(allocator: nil, memoryBlock: nil, blockLength: size, blockAllocator: nil, customBlockSource: nil, offsetToData: 0, dataLength: size, flags: 0, blockBufferOut: &bb)
    vcl.withUnsafeBytes { _ = CMBlockBufferReplaceDataBytes(with: $0.baseAddress!, blockBuffer: bb!, offsetIntoDestination: 0, dataLength: size) }
    CMSampleBufferCreateReady(allocator: nil, dataBuffer: bb, formatDescription: f, sampleCount: 1, sampleTimingEntryCount: 1, sampleTimingArray: &timing, sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sb)
    var flags = VTDecodeInfoFlags()
    let status = VTDecompressionSessionDecodeFrame(s, sampleBuffer: sb!, flags: [], infoFlagsOut: &flags) { st, _, img, _, _ in
      guard st == 0, let img else { return want() }
      // replaces a frame the encoder hasn't taken yet; a picture from before the queue was emptied doesn't end the wait
      c.lock(); latest = img; if !skip { wantSince = nil }; c.broadcast(); c.unlock()
    }
    if status != 0 { want() }
  }
}

@Sendable func send(_ type: UInt8, _ payload: Data = Data()) {
  var message = Data([type]) + withUnsafeBytes(of: UInt32(payload.count).bigEndian) { Data($0) } + payload
  sendLock.lock()
  defer { sendLock.unlock() }
  // a failed write means the server closed the socket; the reader thread notices and quits
  while !message.isEmpty {
    let n = message.withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
    if n < 0, errno == EINTR { continue }  // a signal (a stopped process continuing): half a message would garble the rest
    if n <= 0 { return }
    message = message.dropFirst(n)
  }
}

func finishRecording() {
  guard recordPath != nil else { return }
  recordPath = nil
  guard let w = writer, let i = input else { return send(2, Data("No frame arrived to record".utf8)) }
  (writer, input) = (nil, nil)
  i.markAsFinished()
  let done = DispatchSemaphore(value: 0)
  w.finishWriting { done.signal() }
  done.wait()
  send(2, Data((w.status == .completed ? "" : w.error?.localizedDescription ?? "The recording failed").utf8))
}

// The one way out: stop capturing, close the recording, say why, exit. Later callers wait for exit.
func quit(_ message: String? = nil) -> Never {
  quitLock.lock()
  session.stopRunning()
  queue.sync(execute: finishRecording)
  if let message { send(1, Data(message.utf8)) }
  exit(0)
}

func jpeg(_ image: CIImage, _ ci: CIContext) -> Data? {
  let k = min(1, 1568 / max(image.extent.width, image.extent.height))
  let quality = CIImageRepresentationOption(rawValue: kCGImageDestinationLossyCompressionQuality as String)
  return ci.jpegRepresentation(of: image.transformed(by: CGAffineTransform(scaleX: k, y: k)), colorSpace: CGColorSpace(name: CGColorSpace.sRGB)!, options: [quality: 0.7])
}

final class Frames: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
  let ci = CIContext()
  func captureOutput(_ o: AVCaptureOutput, didOutput sb: CMSampleBuffer, from c: AVCaptureConnection) {
    guard let pb = CMSampleBufferGetImageBuffer(sb) else { return }
    let (w, h) = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb))
    if let path = recordPath, writer == nil {
      try? FileManager.default.removeItem(atPath: path)
      do {
        let wr = try AVAssetWriter(url: URL(fileURLWithPath: path), fileType: .mp4)
        let inp = AVAssetWriterInput(mediaType: .video, outputSettings: [
          AVVideoCodecKey: AVVideoCodecType.h264, AVVideoWidthKey: w, AVVideoHeightKey: h,
        ])
        inp.expectsMediaDataInRealTime = true
        wr.add(inp)
        guard wr.startWriting() else { throw wr.error ?? CocoaError(.fileWriteUnknown) }
        wr.startSession(atSourceTime: CMSampleBufferGetPresentationTimeStamp(sb))
        (writer, input) = (wr, inp)
      } catch {
        recordPath = nil
        send(2, Data(error.localizedDescription.utf8))
      }
    }
    if let inp = input, inp.isReadyForMoreMediaData { inp.append(sb) }
    // a smaller JPEG keeps the stream light; the recording above keeps the full size
    if let data = jpeg(CIImage(cvPixelBuffer: pb), ci) {
      send(0, data)  // blocks while the server is slow; with late frames discarded that drops frames
    }
  }
}

// --- connect, then read the server's commands on a thread ---
let path = Array(CommandLine.arguments[1].utf8CString)
var addr = sockaddr_un()
addr.sun_family = sa_family_t(AF_UNIX)
guard path.count <= MemoryLayout.size(ofValue: addr.sun_path) else { exit(1) }
withUnsafeMutableBytes(of: &addr.sun_path) { path.withUnsafeBytes($0.copyMemory) }
fd = socket(AF_UNIX, SOCK_STREAM, 0)
let connected = withUnsafePointer(to: &addr) {
  $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
}
guard connected == 0 else { exit(1) }

var name = ""
let named = DispatchSemaphore(value: 0)
Thread.detachNewThread {
  var pending = Data()
  var chunk = [UInt8](repeating: 0, count: 4096)
  while true {
    let n = read(fd, &chunk, chunk.count)
    if n <= 0 { quit() }
    pending += chunk[..<n]
    while let end = pending.firstIndex(of: 10) {
      let line = String(decoding: pending[..<end], as: UTF8.self)
      pending = Data(pending[(end + 1)...])
      if line.hasPrefix("name ") { name = String(line.dropFirst(5)); named.signal() }
      else if line.hasPrefix("record ") { let p = String(line.dropFirst(7)); queue.async { recordPath = p } }
      else if line == "stop" { queue.async(execute: finishRecording) }
    }
  }
}
send(3, Data(String(getpid()).utf8))
if named.wait(timeout: .now() + 10) != .success { quit() }

// --- permission, device, capture ---
let asked = DispatchSemaphore(value: 0)
var allowed = false
AVCaptureDevice.requestAccess(for: .video) { allowed = $0; asked.signal() }
asked.wait()
if !allowed { quit("Allow camera access for Simulator Studio Capture in System Settings › Privacy & Security › Camera") }

// the phone's screen is only offered as a capture device after this opt-in
var opt = CMIOObjectPropertyAddress(
  mSelector: CMIOObjectPropertySelector(kCMIOHardwarePropertyAllowScreenCaptureDevices),
  mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
  mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain))
var yes: UInt32 = 1
CMIOObjectSetPropertyData(CMIOObjectID(kCMIOObjectSystemObject), &opt, 0, nil, UInt32(MemoryLayout<UInt32>.size), &yes)

var phone: AVCaptureDevice?
for _ in 0..<20 where phone == nil {
  phone = AVCaptureDevice.DiscoverySession(deviceTypes: [.external], mediaType: .muxed, position: .unspecified)
    .devices.first { $0.localizedName == name }
  if phone == nil { RunLoop.main.run(until: Date().addingTimeInterval(0.25)) }
}
guard let phone, let source = try? AVCaptureDeviceInput(device: phone) else { quit("Connect the iPhone with a cable and unlock it") }

let output = AVCaptureVideoDataOutput()
output.videoSettings = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA]
output.alwaysDiscardsLateVideoFrames = true
let frames = Frames()
output.setSampleBufferDelegate(frames, queue: queue)
guard session.canAddInput(source), session.canAddOutput(output) else { quit("The iPhone could not be captured") }
session.addInput(source)
session.addOutput(output)
for note in [(AVCaptureSession.runtimeErrorNotification, session as AnyObject), (AVCaptureDevice.wasDisconnectedNotification, phone)] {
  NotificationCenter.default.addObserver(forName: note.0, object: note.1, queue: nil) { _ in quit("The iPhone was disconnected") }
}
session.startRunning()
dispatchMain()
