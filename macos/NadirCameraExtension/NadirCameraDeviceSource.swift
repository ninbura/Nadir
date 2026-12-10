import CoreGraphics
@preconcurrency import CoreMedia
@preconcurrency import CoreMediaIO
import CoreText
import CoreVideo
import Foundation
import IOKit.audio
import os.log

final class NadirCameraDeviceSource: NSObject, CMIOExtensionDeviceSource, @unchecked Sendable {
    private var _descriptor: VirtualCameraDescriptor
    var descriptor: VirtualCameraDescriptor {
        streamLock.lock()
        defer { streamLock.unlock() }
        return _descriptor
    }
    private weak var providerSource: NadirCameraProviderSource?
    private(set) var device: CMIOExtensionDevice!

    private let streamLock = NSLock()
    private var sourceStream: NadirCameraSourceStream!
    private var sinkStream: NadirCameraSinkStream!
    private var outputFormat: NadirVideoFormat

    private let workQueue: DispatchQueue
    private var lastAttemptedFormat: NadirVideoFormat?
    private var sourceClientCount: Int = 0
    private var sinkClient: CMIOExtensionClient?
    private var sinkActive: Bool = false
    private var sinkGeneration: UInt64 = 0
    private var inFlightConsume: Bool = false
    private var immediateDrainCount: Int = 0
    private var tornDown: Bool = false
    private var constantFpsEnabled: Bool
    private var pendingTimeDiscontinuity: Bool = false

    private var placeholderTimer: DispatchSourceTimer?
    private var sinkPollTimer: DispatchSourceTimer?
    private var cfrPacingTimer: DispatchSourceTimer?
    private var streamActivity: NSObjectProtocol?

    private var placeholderFormatDesc: CMFormatDescription?
    private var cachedStandbyBuffer: CVPixelBuffer?
    private var latestSinkPixelBuffer: CVPixelBuffer?
    private var latestSinkFormatDesc: CMFormatDescription?
    private var lastSinkFrameWallTime: CFAbsoluteTime = 0
    private var lastEmittedPts: CMTime = .invalid

    /// Stop repeating the last cached frame in Constant FPS mode if the source stalls for >1s.
    private static let cfrStallTimeoutSeconds: CFAbsoluteTime = 1.0

    init(descriptor: VirtualCameraDescriptor, providerSource: NadirCameraProviderSource) {
        self._descriptor = descriptor
        self.constantFpsEnabled = descriptor.constantFps
        self.providerSource = providerSource
        self.outputFormat = NadirVideoFormat.load(for: descriptor.id)
        self.workQueue = DispatchQueue(
            label: "com.ninbura.nadir.vcam.\(descriptor.id.uuidString)",
            qos: .userInteractive,
            autoreleaseFrequency: .workItem
        )

        super.init()

        self.device = CMIOExtensionDevice(
            localizedName: descriptor.name,
            deviceID: descriptor.id,
            legacyDeviceID: nil,
            source: self
        )

        configurePlaceholder(width: outputFormat.width, height: outputFormat.height)

        guard let sinkFormat = NadirVideoFormat.defaultFormat.makeStreamFormat() else {
            fatalError("Failed to create sink stream format")
        }

        guard let initialSource = buildSourceStream(for: outputFormat) else {
            fatalError("Failed to create initial source stream")
        }
        self.sourceStream = initialSource
        self.sinkStream = NadirCameraSinkStream(
            localizedName: "\(descriptor.name) Sink",
            streamID: descriptor.sinkStreamId,
            streamFormat: sinkFormat,
            device: device
        )

        do {
            try device.addStream(sourceStream.stream)
            try device.addStream(sinkStream.stream)
        } catch {
            fatalError("Failed to attach virtual camera streams: \(error.localizedDescription)")
        }
    }

    func setConstantFps(_ enabled: Bool) {
        streamLock.lock()
        _descriptor.constantFps = enabled
        streamLock.unlock()
        workQueue.async { [weak self] in
            guard let self, !self.tornDown else { return }
            if self.constantFpsEnabled != enabled {
                self.pendingTimeDiscontinuity = true
            }
            self.constantFpsEnabled = enabled
            if !enabled {
                self.stopCfrPacingTimerLocked()
                self.latestSinkPixelBuffer = nil
                self.latestSinkFormatDesc = nil
                self.lastSinkFrameWallTime = 0
            }
        }
    }

    func teardown() {
        workQueue.sync {
            tornDown = true
            sourceClientCount = 0
            sinkActive = false
            sinkGeneration &+= 1
            sinkClient = nil
            latestSinkPixelBuffer = nil
            latestSinkFormatDesc = nil
            lastSinkFrameWallTime = 0
            lastEmittedPts = .invalid
            stopPlaceholderTimerLocked()
            stopSinkPollTimerLocked()
            stopCfrPacingTimerLocked()
            updateLatencyActivityLocked()
        }
    }

    private func updateLatencyActivityLocked() {
        // Hold latency-critical activity only while actively streaming live camera frames,
        // and allow macOS idle system sleep so an open preview/standby card never blocks sleep.
        let shouldHold = !tornDown && sinkActive
        if shouldHold && streamActivity == nil {
            streamActivity = ProcessInfo.processInfo.beginActivity(
                options: [.userInitiatedAllowingIdleSystemSleep, .latencyCritical],
                reason: "Nadir virtual camera streaming"
            )
        } else if !shouldHold, let act = streamActivity {
            ProcessInfo.processInfo.endActivity(act)
            streamActivity = nil
        }
    }

    private func buildSourceStream(for format: NadirVideoFormat) -> NadirCameraSourceStream? {
        let formats = format.advertisedVariants().compactMap { $0.makeStreamFormat() }
        guard !formats.isEmpty else {
            os_log(.error, log: nadirExtensionLog, "Failed to create source stream formats for %{public}@", format.description)
            return nil
        }
        return NadirCameraSourceStream(
            localizedName: "\(descriptor.name) Source",
            streamID: descriptor.sourceStreamId,
            streamFormats: formats,
            device: device
        )
    }

    private var activeSourceStream: NadirCameraSourceStream {
        streamLock.lock()
        defer { streamLock.unlock() }
        return sourceStream
    }

    private var activeOutputFormat: NadirVideoFormat {
        streamLock.lock()
        defer { streamLock.unlock() }
        return outputFormat
    }

    private func configurePlaceholder(width: Int32, height: Int32) {
        let bgraFormat = NadirVideoFormat(
            width: width,
            height: height,
            pixelFormat: kCVPixelFormatType_32BGRA,
            frameDuration: outputFormat.frameDuration
        )
        guard let desc = bgraFormat.makeFormatDescription() else { return }
        let attrs: NSDictionary = [
            kCVPixelBufferWidthKey: width,
            kCVPixelBufferHeightKey: height,
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
            kCVPixelBufferIOSurfacePropertiesKey: [CFString: CFTypeRef](),
        ]
        var pb: CVPixelBuffer?
        if CVPixelBufferCreate(
            kCFAllocatorDefault,
            Int(width),
            Int(height),
            kCVPixelFormatType_32BGRA,
            attrs,
            &pb
        ) == kCVReturnSuccess, let rendered = pb {
            drawStandbyCard(into: rendered, title: descriptor.name)
            placeholderFormatDesc = desc
            cachedStandbyBuffer = rendered
        }
    }

    private func formatsEquivalent(_ a: NadirVideoFormat, _ b: NadirVideoFormat) -> Bool {
        a.width == b.width
            && a.height == b.height
            && a.pixelFormat == b.pixelFormat
            && abs(a.frameDuration.seconds - b.frameDuration.seconds) < 0.0002
    }

    private func updateOutputFormatLocked(_ format: NadirVideoFormat) {
        guard !tornDown else { return }
        let previous = activeOutputFormat
        guard format.isValid, !formatsEquivalent(format, previous) else { return }
        if let last = lastAttemptedFormat, formatsEquivalent(format, last) { return }
        lastAttemptedFormat = format

        os_log(
            .info, log: nadirExtensionLog,
            "[%{public}@] Updating advertised format %{public}@ -> %{public}@",
            descriptor.name, previous.description, format.description
        )

        guard let newSource = buildSourceStream(for: format) else { return }
        let oldSource = activeSourceStream

        do {
            try device.removeStream(oldSource.stream)
        } catch {
            os_log(.error, log: nadirExtensionLog, "Failed to remove source stream: %{public}@", error.localizedDescription)
            return
        }

        do {
            try device.addStream(newSource.stream)
        } catch {
            os_log(.error, log: nadirExtensionLog, "Failed to add replacement source stream: %{public}@", error.localizedDescription)
            try? device.addStream(oldSource.stream)
            return
        }

        streamLock.lock()
        sourceStream = newSource
        outputFormat = format
        streamLock.unlock()

        stopPlaceholderTimerLocked()
        stopCfrPacingTimerLocked()
        latestSinkPixelBuffer = nil
        latestSinkFormatDesc = nil
        lastSinkFrameWallTime = 0
        lastEmittedPts = .invalid
        pendingTimeDiscontinuity = false
        sourceClientCount = 0
        updateLatencyActivityLocked()

        if let pollTimer = sinkPollTimer {
            pollTimer.schedule(
                deadline: .now(),
                repeating: sinkPollInterval(for: format),
                leeway: .microseconds(250)
            )
        }

        configurePlaceholder(width: format.width, height: format.height)
        format.save(for: descriptor.id)
    }

    private func sinkPollInterval(for format: NadirVideoFormat) -> Double {
        let base = max(format.frameDuration.seconds, 1.0 / 240.0)
        return max(1.0 / 240.0, min(base / 3.0, 1.0 / 60.0))
    }

    // MARK: - CMIOExtensionDeviceSource

    var availableProperties: Set<CMIOExtensionProperty> {
        [.deviceTransportType, .deviceModel, NadirCameraConstants.rosterProperty]
    }

    func deviceProperties(forProperties properties: Set<CMIOExtensionProperty>) throws
        -> CMIOExtensionDeviceProperties
    {
        let props = CMIOExtensionDeviceProperties(dictionary: [:])
        if properties.contains(.deviceTransportType) {
            props.transportType = kIOAudioDeviceTransportTypeVirtual
        }
        if properties.contains(.deviceModel) {
            props.model = NadirCameraConstants.deviceModel
        }
        if properties.contains(NadirCameraConstants.rosterProperty) {
            let json = providerSource?.currentRosterJSON() ?? "[]"
            props.setPropertyState(
                CMIOExtensionPropertyState(value: json as NSString),
                forProperty: NadirCameraConstants.rosterProperty
            )
        }
        return props
    }

    func setDeviceProperties(_ deviceProperties: CMIOExtensionDeviceProperties) throws {
        if let state = deviceProperties.propertiesDictionary[NadirCameraConstants.rosterProperty],
            let json = state.value as? String
        {
            providerSource?.applyRosterJSON(json)
        }
    }

    // MARK: - Source Stream Lifecycle

    func startStreaming(from streamSource: NadirCameraSourceStream) {
        workQueue.async { [weak self] in
            guard let self, !self.tornDown, streamSource === self.activeSourceStream else { return }
            self.sourceClientCount += 1
            self.updateLatencyActivityLocked()
            if self.sourceClientCount == 1 {
                if !self.sinkActive {
                    self.startPlaceholderTimerLocked()
                } else if self.constantFpsEnabled && self.latestSinkPixelBuffer != nil {
                    self.armCfrGapFillTimerLocked()
                }
            }
        }
    }

    func stopStreaming(from streamSource: NadirCameraSourceStream) {
        workQueue.async { [weak self] in
            guard let self, streamSource === self.activeSourceStream else { return }
            self.sourceClientCount = max(0, self.sourceClientCount - 1)
            if self.sourceClientCount == 0 {
                self.stopPlaceholderTimerLocked()
                self.stopCfrPacingTimerLocked()
                self.lastEmittedPts = .invalid
                self.pendingTimeDiscontinuity = false
            }
            self.updateLatencyActivityLocked()
        }
    }

    private func startPlaceholderTimerLocked() {
        guard placeholderTimer == nil, cachedStandbyBuffer != nil else { return }
        let timer = DispatchSource.makeTimerSource(flags: .strict, queue: workQueue)
        let interval = max(activeOutputFormat.frameDuration.seconds, 1.0 / 60.0)
        timer.schedule(deadline: .now(), repeating: interval, leeway: .milliseconds(2))
        timer.setEventHandler { [weak self] in
            self?.emitPlaceholderFrameLocked()
        }
        placeholderTimer = timer
        timer.resume()
    }

    private func stopPlaceholderTimerLocked() {
        placeholderTimer?.cancel()
        placeholderTimer = nil
    }

    private func emitPlaceholderFrameLocked() {
        guard !tornDown, !sinkActive, sourceClientCount > 0,
            let pb = cachedStandbyBuffer,
            let desc = placeholderFormatDesc
        else { return }

        var timing = CMSampleTimingInfo(
            duration: activeOutputFormat.frameDuration,
            presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()),
            decodeTimeStamp: .invalid
        )
        var sampleBuffer: CMSampleBuffer?
        let sbStatus = CMSampleBufferCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pb,
            dataReady: true,
            makeDataReadyCallback: nil,
            refcon: nil,
            formatDescription: desc,
            sampleTiming: &timing,
            sampleBufferOut: &sampleBuffer
        )
        if sbStatus == noErr, let sb = sampleBuffer {
            let hostNs = UInt64(max(0.0, timing.presentationTimeStamp.seconds) * Double(NSEC_PER_SEC))
            activeSourceStream.stream.send(
                sb,
                discontinuity: [],
                hostTimeInNanoseconds: hostNs
            )
        }
    }

    private func drawStandbyCard(into pixelBuffer: CVPixelBuffer, title: String) {
        guard CVPixelBufferLockBaseAddress(pixelBuffer, []) == kCVReturnSuccess else { return }
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, []) }
        guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else { return }

        let w = CVPixelBufferGetWidth(pixelBuffer)
        let h = CVPixelBufferGetHeight(pixelBuffer)
        let bpr = CVPixelBufferGetBytesPerRow(pixelBuffer)
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue
        guard let ctx = CGContext(
            data: base,
            width: w,
            height: h,
            bitsPerComponent: 8,
            bytesPerRow: bpr,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ) else { return }

        // Dark studio slate background.
        ctx.setFillColor(red: 0.055, green: 0.075, blue: 0.115, alpha: 1.0)
        ctx.fill(CGRect(x: 0, y: 0, width: w, height: h))

        // Minimal geometric crosshair reticle in center.
        let cx = CGFloat(w) * 0.5
        let cy = CGFloat(h) * 0.54
        let radius = min(CGFloat(w), CGFloat(h)) * 0.10
        ctx.setStrokeColor(red: 0.25, green: 0.56, blue: 0.96, alpha: 0.65)
        ctx.setLineWidth(max(2.0, radius * 0.04))
        ctx.strokeEllipse(in: CGRect(x: cx - radius, y: cy - radius, width: radius * 2, height: radius * 2))

        let tick = radius * 1.35
        ctx.move(to: CGPoint(x: cx - tick, y: cy))
        ctx.addLine(to: CGPoint(x: cx - radius * 0.6, y: cy))
        ctx.move(to: CGPoint(x: cx + radius * 0.6, y: cy))
        ctx.addLine(to: CGPoint(x: cx + tick, y: cy))
        ctx.move(to: CGPoint(x: cx, y: cy - tick))
        ctx.addLine(to: CGPoint(x: cx, y: cy - radius * 0.6))
        ctx.move(to: CGPoint(x: cx, y: cy + radius * 0.6))
        ctx.addLine(to: CGPoint(x: cx, y: cy + tick))
        ctx.strokePath()

        drawCenteredText(
            ctx: ctx,
            text: title,
            fontSize: max(22.0, CGFloat(h) * 0.042),
            color: CGColor(red: 0.92, green: 0.95, blue: 0.99, alpha: 1.0),
            centerX: cx,
            baselineY: cy - radius * 1.9
        )
        drawCenteredText(
            ctx: ctx,
            text: "Standby — start capture in Nadir",
            fontSize: max(14.0, CGFloat(h) * 0.024),
            color: CGColor(red: 0.56, green: 0.64, blue: 0.74, alpha: 1.0),
            centerX: cx,
            baselineY: cy - radius * 2.55
        )
    }

    private func drawCenteredText(
        ctx: CGContext,
        text: String,
        fontSize: CGFloat,
        color: CGColor,
        centerX: CGFloat,
        baselineY: CGFloat
    ) {
        let font = CTFontCreateWithName("HelveticaNeue-Medium" as CFString, fontSize, nil)
        let attrs: [NSAttributedString.Key: Any] = [
            NSAttributedString.Key(kCTFontAttributeName as String): font,
            NSAttributedString.Key(kCTForegroundColorAttributeName as String): color,
        ]
        let attrString = NSAttributedString(string: text, attributes: attrs)
        let line = CTLineCreateWithAttributedString(attrString)
        let bounds = CTLineGetBoundsWithOptions(line, [])
        ctx.saveGState()
        ctx.textMatrix = .identity
        ctx.textPosition = CGPoint(x: centerX - bounds.width * 0.5, y: baselineY)
        CTLineDraw(line, ctx)
        ctx.restoreGState()
    }

    // MARK: - Sink Stream Lifecycle

    func startStreamingSink(client: CMIOExtensionClient) {
        workQueue.async { [weak self] in
            guard let self, !self.tornDown else { return }
            self.sinkGeneration &+= 1
            self.sinkClient = client
            self.sinkActive = true
            self.immediateDrainCount = 0
            self.latestSinkPixelBuffer = nil
            self.latestSinkFormatDesc = nil
            self.lastSinkFrameWallTime = 0
            self.pendingTimeDiscontinuity = true
            self.stopPlaceholderTimerLocked()
            self.updateLatencyActivityLocked()
            self.startSinkPollTimerLocked()
        }
    }

    func stopStreamingSink() {
        workQueue.async { [weak self] in
            guard let self else { return }
            self.sinkGeneration &+= 1
            self.sinkActive = false
            self.sinkClient = nil
            self.latestSinkPixelBuffer = nil
            self.latestSinkFormatDesc = nil
            self.lastSinkFrameWallTime = 0
            self.lastEmittedPts = .invalid
            self.pendingTimeDiscontinuity = false
            self.stopSinkPollTimerLocked()
            self.stopCfrPacingTimerLocked()
            self.updateLatencyActivityLocked()
            if self.sourceClientCount > 0 && !self.tornDown {
                self.startPlaceholderTimerLocked()
            }
        }
    }

    private func startSinkPollTimerLocked() {
        stopSinkPollTimerLocked()
        let timer = DispatchSource.makeTimerSource(flags: .strict, queue: workQueue)
        timer.schedule(
            deadline: .now(),
            repeating: sinkPollInterval(for: activeOutputFormat),
            leeway: .microseconds(250)
        )
        timer.setEventHandler { [weak self] in
            self?.immediateDrainCount = 0
            self?.pollSinkLocked()
        }
        sinkPollTimer = timer
        timer.resume()
    }

    private func stopSinkPollTimerLocked() {
        sinkPollTimer?.cancel()
        sinkPollTimer = nil
    }

    /// Arm (or reset) a phase-locked gap-fill timer in Constant FPS mode.
    /// Real camera frames are forwarded immediately on arrival (zero beat-frequency stutter when
    /// running at nominal FPS); if no new frame arrives within `1.35 * frameDuration`, this timer
    /// repeats the latest frame at exact `frameDuration` spacing until the source recovers or stalls.
    private func armCfrGapFillTimerLocked() {
        let dur = max(activeOutputFormat.frameDuration.seconds, 1.0 / 240.0)
        let firstDelay = dur * 1.35
        if let existing = cfrPacingTimer {
            existing.schedule(
                deadline: .now() + firstDelay,
                repeating: dur,
                leeway: .microseconds(150)
            )
            return
        }
        let timer = DispatchSource.makeTimerSource(flags: .strict, queue: workQueue)
        timer.schedule(
            deadline: .now() + firstDelay,
            repeating: dur,
            leeway: .microseconds(150)
        )
        timer.setEventHandler { [weak self] in
            self?.emitGapFillFrameLocked()
        }
        cfrPacingTimer = timer
        timer.resume()
    }

    private func stopCfrPacingTimerLocked() {
        cfrPacingTimer?.cancel()
        cfrPacingTimer = nil
    }

    /// Guarantee emitted presentation timestamps advance strictly monotonically across both
    /// Pass-through and Constant FPS modes (preventing backward PTS on mode switches or dips).
    private func nextMonotonicPtsLocked(desired: CMTime) -> (CMTime, CMIOExtensionStream.DiscontinuityFlags) {
        var flags: CMIOExtensionStream.DiscontinuityFlags = []
        if pendingTimeDiscontinuity {
            flags.insert(.time)
            pendingTimeDiscontinuity = false
        }
        let base = desired.isNumeric ? desired : CMClockGetTime(CMClockGetHostTimeClock())
        let chosen: CMTime
        if lastEmittedPts.isValid && CMTimeCompare(base, lastEmittedPts) <= 0 {
            let minStep = CMTime(value: 1, timescale: 1000)
            chosen = CMTimeAdd(lastEmittedPts, minStep)
            flags.insert(.time)
        } else {
            chosen = base
        }
        lastEmittedPts = chosen
        return (chosen, flags)
    }

    private func emitGapFillFrameLocked() {
        guard !tornDown, sinkActive, constantFpsEnabled, sourceClientCount > 0,
            let pb = latestSinkPixelBuffer,
            let desc = latestSinkFormatDesc
        else {
            stopCfrPacingTimerLocked()
            return
        }

        // Stop repeating frozen frames if the upstream source has stalled.
        let nowWall = CFAbsoluteTimeGetCurrent()
        if lastSinkFrameWallTime > 0 && (nowWall - lastSinkFrameWallTime) > Self.cfrStallTimeoutSeconds {
            stopCfrPacingTimerLocked()
            latestSinkPixelBuffer = nil
            latestSinkFormatDesc = nil
            return
        }

        let dur = activeOutputFormat.frameDuration
        let hostNow = CMClockGetTime(CMClockGetHostTimeClock())
        let desiredPts: CMTime
        if lastEmittedPts.isValid {
            let stepped = CMTimeAdd(lastEmittedPts, dur)
            desiredPts = abs(stepped.seconds - hostNow.seconds) > max(dur.seconds * 2.0, 0.05) ? hostNow : stepped
        } else {
            desiredPts = hostNow
        }
        let (pts, flags) = nextMonotonicPtsLocked(desired: desiredPts)

        var timing = CMSampleTimingInfo(
            duration: dur,
            presentationTimeStamp: pts,
            decodeTimeStamp: .invalid
        )
        var sb: CMSampleBuffer?
        let status = CMSampleBufferCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pb,
            dataReady: true,
            makeDataReadyCallback: nil,
            refcon: nil,
            formatDescription: desc,
            sampleTiming: &timing,
            sampleBufferOut: &sb
        )
        if status == noErr, let sample = sb {
            let hostNs = UInt64(max(0.0, pts.seconds) * Double(NSEC_PER_SEC))
            activeSourceStream.stream.send(sample, discontinuity: flags, hostTimeInNanoseconds: hostNs)
        }
    }

    private func pollSinkLocked() {
        guard !tornDown, sinkActive, !inFlightConsume, let client = sinkClient else { return }
        inFlightConsume = true
        let expectedGen = sinkGeneration
        sinkStream.stream.consumeSampleBuffer(from: client) {
            [weak self] sampleBuffer, sequenceNumber, _, _, _ in
            guard let self else { return }
            self.workQueue.async {
                self.inFlightConsume = false
                guard self.sinkGeneration == expectedGen else { return }
                if let sb = sampleBuffer {
                    self.handleConsumedSampleLocked(sb, sequenceNumber: sequenceNumber)
                    if self.immediateDrainCount < 1 {
                        self.immediateDrainCount += 1
                        self.pollSinkLocked()
                    }
                } else {
                    self.immediateDrainCount = 0
                }
            }
        }
    }

    private func handleConsumedSampleLocked(_ sampleBuffer: CMSampleBuffer, sequenceNumber: UInt64) {
        guard !tornDown, sinkActive else { return }
        if let desc = sampleBuffer.formatDescription {
            let dims = CMVideoFormatDescriptionGetDimensions(desc)
            let cur = activeOutputFormat
            let sbDur = sampleBuffer.duration
            let frameDur = (sbDur.isNumeric && CMTimeCompare(sbDur, .zero) > 0) ? sbDur : cur.frameDuration
            let nextFormat = NadirVideoFormat(
                width: dims.width,
                height: dims.height,
                pixelFormat: CMFormatDescriptionGetMediaSubType(desc),
                frameDuration: frameDur
            )
            if nextFormat != cur {
                updateOutputFormatLocked(nextFormat)
            }
        }

        let now = CMClockGetTime(CMClockGetHostTimeClock())
        let nowNs = UInt64(max(0.0, now.seconds) * Double(NSEC_PER_SEC))
        let scheduled = CMIOExtensionScheduledOutput(
            sequenceNumber: sequenceNumber,
            hostTimeInNanoseconds: nowNs
        )

        if constantFpsEnabled {
            if let pb = CMSampleBufferGetImageBuffer(sampleBuffer), let desc = sampleBuffer.formatDescription {
                latestSinkPixelBuffer = pb
                latestSinkFormatDesc = desc
                lastSinkFrameWallTime = CFAbsoluteTimeGetCurrent()
            }
        }

        if sourceClientCount > 0 {
            let rawPts = sampleBuffer.presentationTimeStamp
            let desiredPts = rawPts.isNumeric ? rawPts : now
            let (pts, flags) = nextMonotonicPtsLocked(desired: desiredPts)
            let hostNs = UInt64(max(0.0, pts.seconds) * Double(NSEC_PER_SEC))

            if rawPts.isNumeric && CMTimeCompare(pts, rawPts) == 0 {
                activeSourceStream.stream.send(sampleBuffer, discontinuity: flags, hostTimeInNanoseconds: hostNs)
            } else {
                var timing = CMSampleTimingInfo(
                    duration: activeOutputFormat.frameDuration,
                    presentationTimeStamp: pts,
                    decodeTimeStamp: .invalid
                )
                var retimed: CMSampleBuffer?
                if CMSampleBufferCreateCopyWithNewTiming(
                    allocator: kCFAllocatorDefault,
                    sampleBuffer: sampleBuffer,
                    sampleTimingEntryCount: 1,
                    sampleTimingArray: &timing,
                    sampleBufferOut: &retimed
                ) == noErr, let copy = retimed {
                    activeSourceStream.stream.send(copy, discontinuity: flags, hostTimeInNanoseconds: hostNs)
                }
            }

            if constantFpsEnabled && latestSinkPixelBuffer != nil {
                armCfrGapFillTimerLocked()
            }
        }

        sinkStream.stream.notifyScheduledOutputChanged(scheduled)
    }
}
