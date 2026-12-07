import CoreGraphics
@preconcurrency import CoreMedia
@preconcurrency import CoreMediaIO
import CoreText
import CoreVideo
import Foundation
import IOKit.audio
import os.log

final class NadirCameraDeviceSource: NSObject, CMIOExtensionDeviceSource, @unchecked Sendable {
    let descriptor: VirtualCameraDescriptor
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
    private var inFlightConsume: Bool = false
    private var tornDown: Bool = false

    private var placeholderTimer: DispatchSourceTimer?
    private var sinkPollTimer: DispatchSourceTimer?

    private var placeholderFormatDesc: CMFormatDescription?
    private var cachedStandbyBuffer: CVPixelBuffer?

    init(descriptor: VirtualCameraDescriptor, providerSource: NadirCameraProviderSource) {
        self.descriptor = descriptor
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

    func teardown() {
        workQueue.sync {
            tornDown = true
            sourceClientCount = 0
            sinkActive = false
            sinkClient = nil
            stopPlaceholderTimerLocked()
            stopSinkPollTimerLocked()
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
        sourceClientCount = 0

        if let pollTimer = sinkPollTimer {
            pollTimer.schedule(
                deadline: .now(),
                repeating: sinkPollInterval(for: format),
                leeway: .microseconds(500)
            )
        }

        configurePlaceholder(width: format.width, height: format.height)
        format.save(for: descriptor.id)
    }

    private func sinkPollInterval(for format: NadirVideoFormat) -> Double {
        let base = max(format.frameDuration.seconds, 1.0 / 240.0)
        return max(1.0 / 240.0, min(base / 2.0, 1.0 / 30.0))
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

    func startStreaming() {
        workQueue.async { [weak self] in
            guard let self, !self.tornDown else { return }
            self.sourceClientCount += 1
            if self.sourceClientCount == 1 && !self.sinkActive {
                self.startPlaceholderTimerLocked()
            }
        }
    }

    func stopStreaming() {
        workQueue.async { [weak self] in
            guard let self else { return }
            self.sourceClientCount = max(0, self.sourceClientCount - 1)
            if self.sourceClientCount == 0 {
                self.stopPlaceholderTimerLocked()
            }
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
            self.sinkClient = client
            self.sinkActive = true
            self.stopPlaceholderTimerLocked()
            self.startSinkPollTimerLocked()
        }
    }

    func stopStreamingSink() {
        workQueue.async { [weak self] in
            guard let self else { return }
            self.sinkActive = false
            self.sinkClient = nil
            self.stopSinkPollTimerLocked()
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
            leeway: .microseconds(500)
        )
        timer.setEventHandler { [weak self] in
            self?.pollSinkLocked()
        }
        sinkPollTimer = timer
        timer.resume()
    }

    private func stopSinkPollTimerLocked() {
        sinkPollTimer?.cancel()
        sinkPollTimer = nil
    }

    private func pollSinkLocked() {
        guard !tornDown, sinkActive, !inFlightConsume, let client = sinkClient else { return }
        inFlightConsume = true
        sinkStream.stream.consumeSampleBuffer(from: client) {
            [weak self] sampleBuffer, sequenceNumber, _, _, _ in
            guard let self else { return }
            self.workQueue.async {
                self.inFlightConsume = false
                if let sb = sampleBuffer {
                    self.handleConsumedSampleLocked(sb, sequenceNumber: sequenceNumber)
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

        if sourceClientCount > 0 {
            let pts = sampleBuffer.presentationTimeStamp
            let hostNs = pts.isNumeric
                ? UInt64(max(0.0, pts.seconds) * Double(NSEC_PER_SEC))
                : nowNs
            activeSourceStream.stream.send(sampleBuffer, discontinuity: [], hostTimeInNanoseconds: hostNs)
        }

        sinkStream.stream.notifyScheduledOutputChanged(scheduled)
    }
}
