import AVFoundation
import CoreMedia
import CoreVideo
import Foundation

private func fourCCString(_ code: OSType) -> String {
    let chars = [24, 16, 8, 0].map { Character(UnicodeScalar(UInt8((code >> $0) & 0xff))) }
    return String(chars)
}

private final class SendableBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var _value: T
    init(_ initial: T) { _value = initial }
    var value: T {
        get { lock.lock(); defer { lock.unlock() }; return _value }
        set { lock.lock(); defer { lock.unlock() }; _value = newValue }
    }
}

private struct UncheckedSendableBox<T>: @unchecked Sendable {
    let value: T
}

private struct FrameTelemetrySnapshot {
    var observedWidth: Int = 0
    var observedHeight: Int = 0
    var observedFourCC: String = ""
    var measuredFps: Double = 0
    var effectiveFrameDuration: CMTime = CMTime(value: 1, timescale: 60)
}

final class CaptureEngine: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate, @unchecked Sendable {
    private let writer: EventWriter
    private let previewSocket: PreviewSocketClient
    let sinkManager: CMIOSinkManager

    private let captureQueue = DispatchQueue(label: "com.ninbura.nadir.capture-control", qos: .userInitiated)
    private let videoQueue = DispatchQueue(label: "com.ninbura.nadir.video-frames", qos: .userInteractive)
    private let previewQueue = DispatchQueue(label: "com.ninbura.nadir.preview-convert", qos: .userInitiated)

    // Owned exclusively by captureQueue.
    private var session: AVCaptureSession?
    private var device: AVCaptureDevice?
    private var captureActivity: NSObjectProtocol?
    private var holdsDeviceLock = false
    private var lockState = "idle"
    private var warningMessage: String?
    private var externalChangeDetected = false
    private var configGeneration: UInt64 = 0
    private var requestedCaptureResolution: (Int, Int)?
    private var requestedCaptureFps: Int?
    private var kvoObservations: [NSKeyValueObservation] = []
    private var notificationTokens: [NSObjectProtocol] = []

    // Owned exclusively by videoQueue.
    private var previewEnabled = true
    private var previewResolution: (Int, Int)? = (1280, 720)
    private var fpsWindowStart: CFAbsoluteTime = 0
    private var fpsFrames: Int = 0
    private var lastStatusEmit: CFAbsoluteTime = 0

    // Owned exclusively by previewQueue.
    private let previewScaler = HardwarePixelScaler()

    // Shared safely between captureQueue and videoQueue via telemetryLock.
    private let telemetryLock = NSLock()
    private var telemetry = FrameTelemetrySnapshot()

    init(writer: EventWriter, previewSocket: PreviewSocketClient, sinkManager: CMIOSinkManager) {
        self.writer = writer
        self.previewSocket = previewSocket
        self.sinkManager = sinkManager
        super.init()
    }

    // MARK: - Device Discovery

    func enumerateDevices() -> [CaptureDeviceInfo] {
        var deviceTypes: [AVCaptureDevice.DeviceType] = [.builtInWideAngleCamera]
        if #available(macOS 14.0, *) {
            deviceTypes.append(.external)
            deviceTypes.append(.continuityCamera)
        } else {
            deviceTypes.append(.externalUnknown)
        }
        let discovery = AVCaptureDevice.DiscoverySession(
            deviceTypes: deviceTypes,
            mediaType: .video,
            position: .unspecified
        )
        return discovery.devices.map { dev in
            let isNadirVirtual = dev.modelID == "Nadir Virtual Camera"
            let lower = dev.localizedName.lowercased()
            let isVirtual = isNadirVirtual || lower.contains("virtual")
            return CaptureDeviceInfo(
                name: dev.localizedName,
                uniqueId: dev.uniqueID,
                isVirtual: isVirtual,
                modes: summarizeModes(for: dev)
            )
        }
    }

    private func summarizeModes(for device: AVCaptureDevice) -> [DeviceModeInfo] {
        var bestByRes: [String: (Int, Int, Double, Double)] = [:]
        for format in device.formats {
            let dims = CMVideoFormatDescriptionGetDimensions(format.formatDescription)
            let w = Int(dims.width)
            let h = Int(dims.height)
            guard w >= 320, h >= 180 else { continue }
            var minFps = Double.greatestFiniteMagnitude
            var maxFps = 0.0
            for range in format.videoSupportedFrameRateRanges {
                minFps = min(minFps, range.minFrameRate)
                maxFps = max(maxFps, range.maxFrameRate)
            }
            guard maxFps > 0 else { continue }
            let key = "\(w)x\(h)"
            if let existing = bestByRes[key] {
                bestByRes[key] = (w, h, min(existing.2, minFps), max(existing.3, maxFps))
            } else {
                bestByRes[key] = (w, h, minFps, maxFps)
            }
        }
        return bestByRes.values
            .sorted { ($0.0 * $0.1, $0.0) < ($1.0 * $1.1, $1.0) }
            .map { DeviceModeInfo(width: $0.0, height: $0.1, minFps: $0.2, maxFps: $0.3) }
    }

    // MARK: - Capture Lifecycle

    func start(
        deviceName: String?,
        captureResolution: (Int, Int)?,
        captureFps: Int?,
        lockConfig: Bool,
        previewEnabled: Bool,
        previewResolution: (Int, Int)?,
        virtualCameras: [VirtualCameraTarget]
    ) {
        captureQueue.async { [weak self] in
            self?.startLocked(
                deviceName: deviceName,
                captureResolution: captureResolution,
                captureFps: captureFps,
                lockConfig: lockConfig,
                previewEnabled: previewEnabled,
                previewResolution: previewResolution,
                virtualCameras: virtualCameras
            )
        }
    }

    func updateOutputs(
        previewEnabled: Bool?,
        previewResolution: (Int, Int)??,
        virtualCameras: [VirtualCameraTarget]?
    ) {
        captureQueue.async { [weak self] in
            guard let self else { return }
            self.videoQueue.sync {
                if let enabled = previewEnabled {
                    self.previewEnabled = enabled
                }
                if let res = previewResolution {
                    self.previewResolution = res
                }
            }
            if let vcams = virtualCameras {
                self.sinkManager.updateTargets(vcams)
            }
            self.emitStatusLocked(error: nil)
        }
    }

    func setLockConfig(_ wantLock: Bool) {
        captureQueue.async { [weak self] in
            guard let self, let dev = self.device, let activeSession = self.session, activeSession.isRunning else {
                return
            }
            if wantLock && !self.holdsDeviceLock {
                do {
                    try dev.lockForConfiguration()
                    self.holdsDeviceLock = true
                    self.configGeneration &+= 1
                    activeSession.beginConfiguration()
                    if let chosen = self.selectBestFormat(
                        for: dev,
                        targetResolution: self.requestedCaptureResolution,
                        targetFps: self.requestedCaptureFps
                    ) {
                        dev.activeFormat = chosen
                        if let fps = self.requestedCaptureFps,
                            let duration = self.clampedFrameDuration(for: chosen, targetFps: Double(fps))
                        {
                            dev.activeVideoMinFrameDuration = duration
                            dev.activeVideoMaxFrameDuration = duration
                        }
                    }
                    activeSession.commitConfiguration()
                    self.updateEffectiveFrameDurationLocked(from: dev)
                    self.lockState = "locked"
                    self.warningMessage = nil
                    self.externalChangeDetected = false
                } catch let err as NSError {
                    if err.domain == AVFoundationErrorDomain
                        && err.code == AVError.deviceLockedForConfigurationByAnotherProcess.rawValue
                    {
                        self.lockState = "external_lock"
                        self.warningMessage = "Locked by another app — cannot acquire exclusive lock"
                    } else {
                        self.warningMessage = "Could not lock device: \(err.localizedDescription)"
                    }
                }
            } else if !wantLock {
                if self.holdsDeviceLock {
                    dev.unlockForConfiguration()
                    self.holdsDeviceLock = false
                    self.lockState = "cooperative"
                    self.warningMessage = nil
                } else if self.lockState == "external_lock" {
                    self.warningMessage = "Configuration locked by another app — reading active feed"
                }
            }
            self.emitStatusLocked(error: nil)
        }
    }

    func stop() {
        captureQueue.sync {
            stopLocked()
            emitStatusLocked(error: nil)
        }
    }

    private func updateEffectiveFrameDurationLocked(from dev: AVCaptureDevice) {
        let minDur = dev.activeVideoMinFrameDuration
        let effective: CMTime
        if minDur.isNumeric && CMTimeCompare(minDur, .zero) > 0 {
            effective = minDur
        } else if let fps = requestedCaptureFps, fps > 0 {
            effective = CMTime(value: 1, timescale: Int32(fps))
        } else {
            effective = CMTime(value: 1, timescale: 60)
        }
        telemetryLock.lock()
        telemetry.effectiveFrameDuration = effective
        telemetryLock.unlock()
    }

    private func startLocked(
        deviceName: String?,
        captureResolution: (Int, Int)?,
        captureFps: Int?,
        lockConfig: Bool,
        previewEnabled: Bool,
        previewResolution: (Int, Int)?,
        virtualCameras: [VirtualCameraTarget]
    ) {
        stopLocked()

        let auth = AVCaptureDevice.authorizationStatus(for: .video)
        if auth == .denied || auth == .restricted {
            emitStatusLocked(
                error: "Camera access not authorized — grant Camera permission in System Settings > Privacy & Security > Camera"
            )
            return
        }
        if auth == .notDetermined {
            let sem = DispatchSemaphore(value: 0)
            let granted = SendableBox(false)
            AVCaptureDevice.requestAccess(for: .video) { ok in
                granted.value = ok
                sem.signal()
            }
            _ = sem.wait(timeout: .now() + 30)
            if !granted.value {
                emitStatusLocked(
                    error: "Camera access denied — enable Nadir in System Settings > Privacy & Security > Camera"
                )
                return
            }
        }

        guard let targetDevice = resolveDevice(preferredName: deviceName) else {
            emitStatusLocked(error: "No local UVC camera devices found")
            return
        }

        let newSession = AVCaptureSession()
        let input: AVCaptureDeviceInput
        do {
            input = try AVCaptureDeviceInput(device: targetDevice)
        } catch {
            emitStatusLocked(error: "Failed to open \(targetDevice.localizedName): \(error.localizedDescription)")
            return
        }

        let output = AVCaptureVideoDataOutput()
        output.videoSettings = nil
        output.alwaysDiscardsLateVideoFrames = true
        output.setSampleBufferDelegate(self, queue: videoQueue)

        videoQueue.sync {
            self.previewEnabled = previewEnabled
            self.previewResolution = previewResolution
            self.fpsWindowStart = CFAbsoluteTimeGetCurrent()
            self.fpsFrames = 0
            self.lastStatusEmit = 0
        }
        telemetryLock.lock()
        telemetry = FrameTelemetrySnapshot()
        telemetryLock.unlock()

        self.device = targetDevice
        self.session = newSession
        self.requestedCaptureResolution = captureResolution
        self.requestedCaptureFps = captureFps
        self.warningMessage = nil
        self.externalChangeDetected = false
        self.configGeneration &+= 1

        var acquiredLock = false
        var externalLock = false
        do {
            try targetDevice.lockForConfiguration()
            acquiredLock = true
            holdsDeviceLock = true
        } catch let err as NSError {
            if err.domain == AVFoundationErrorDomain
                && err.code == AVError.deviceLockedForConfigurationByAnotherProcess.rawValue
            {
                externalLock = true
                lockState = "external_lock"
                warningMessage = "Configuration locked by another app — reading active feed"
            } else {
                emitStatusLocked(error: "Failed to configure \(targetDevice.localizedName): \(err.localizedDescription)")
                stopLocked()
                return
            }
        }

        newSession.beginConfiguration()
        if newSession.canAddInput(input) {
            newSession.addInput(input)
        } else {
            newSession.commitConfiguration()
            stopLocked()
            emitStatusLocked(error: "Could not attach input for \(targetDevice.localizedName)")
            return
        }
        if newSession.canAddOutput(output) {
            newSession.addOutput(output)
        } else {
            newSession.commitConfiguration()
            stopLocked()
            emitStatusLocked(error: "Could not attach video output for \(targetDevice.localizedName)")
            return
        }

        if acquiredLock {
            if let chosenFormat = selectBestFormat(
                for: targetDevice,
                targetResolution: captureResolution,
                targetFps: captureFps
            ) {
                targetDevice.activeFormat = chosenFormat
                if let fps = captureFps,
                    let duration = clampedFrameDuration(for: chosenFormat, targetFps: Double(fps))
                {
                    targetDevice.activeVideoMinFrameDuration = duration
                    targetDevice.activeVideoMaxFrameDuration = duration
                }
            }
        }
        newSession.commitConfiguration()

        // Start session BEFORE releasing cooperative lock (prevents AVFoundation from resetting activeFormat).
        newSession.startRunning()

        guard newSession.isRunning else {
            stopLocked()
            emitStatusLocked(error: "Capture session failed to start on \(targetDevice.localizedName)")
            return
        }

        if captureActivity == nil {
            captureActivity = ProcessInfo.processInfo.beginActivity(
                options: [.userInitiatedAllowingIdleSystemSleep, .latencyCritical],
                reason: "Nadir live UVC capture and virtual camera feed"
            )
        }

        if acquiredLock {
            if !lockConfig {
                targetDevice.unlockForConfiguration()
                holdsDeviceLock = false
                lockState = "cooperative"
            } else {
                lockState = "locked"
            }
        } else if !externalLock {
            lockState = "cooperative"
        }

        updateEffectiveFrameDurationLocked(from: targetDevice)
        sinkManager.updateTargets(virtualCameras)
        installObserversLocked(for: targetDevice, session: newSession, generation: self.configGeneration)
        emitStatusLocked(error: nil)
    }

    private func stopLocked() {
        kvoObservations.removeAll()
        let nc = NotificationCenter.default
        for token in notificationTokens {
            nc.removeObserver(token)
        }
        notificationTokens.removeAll()

        if let s = session {
            if s.isRunning {
                s.stopRunning()
            }
        }
        if holdsDeviceLock, let dev = device {
            dev.unlockForConfiguration()
        }
        if let act = captureActivity {
            ProcessInfo.processInfo.endActivity(act)
            captureActivity = nil
        }
        holdsDeviceLock = false
        session = nil
        device = nil
        lockState = "idle"
        warningMessage = nil
        externalChangeDetected = false
        sinkManager.stopAll()
        videoQueue.sync {
            fpsFrames = 0
        }
        // Drain any in-flight preview conversion so a stopped session never emits a stale frame.
        previewQueue.sync {}
        telemetryLock.lock()
        telemetry.measuredFps = 0
        telemetryLock.unlock()
    }

    private func installObserversLocked(
        for dev: AVCaptureDevice,
        session activeSession: AVCaptureSession,
        generation: UInt64
    ) {
        kvoObservations.removeAll()
        let nc = NotificationCenter.default
        for token in notificationTokens {
            nc.removeObserver(token)
        }
        notificationTokens.removeAll()

        let onExternalChange: @Sendable () -> Void = { [weak self] in
            guard let strongSelf = self else { return }
            strongSelf.captureQueue.async {
                guard strongSelf.configGeneration == generation, let liveDev = strongSelf.device else { return }
                strongSelf.updateEffectiveFrameDurationLocked(from: liveDev)
                if !strongSelf.holdsDeviceLock {
                    strongSelf.externalChangeDetected = true
                    strongSelf.warningMessage = "Format or FPS changed by another app"
                    strongSelf.emitStatusLocked(error: nil)
                }
            }
        }
        kvoObservations.append(
            dev.observe(\.activeFormat, options: [.new]) { _, _ in onExternalChange() }
        )
        kvoObservations.append(
            dev.observe(\.activeVideoMinFrameDuration, options: [.new]) { _, _ in onExternalChange() }
        )
        kvoObservations.append(
            dev.observe(\.activeVideoMaxFrameDuration, options: [.new]) { _, _ in onExternalChange() }
        )

        let runtimeErrToken = nc.addObserver(
            forName: AVCaptureSession.runtimeErrorNotification,
            object: activeSession,
            queue: nil
        ) { [weak self] note in
            let errText = (note.userInfo?[AVCaptureSessionErrorKey] as? NSError)?.localizedDescription
                ?? "Capture runtime error"
            guard let strongSelf = self else { return }
            strongSelf.captureQueue.async {
                guard strongSelf.configGeneration == generation else { return }
                strongSelf.stopLocked()
                strongSelf.emitStatusLocked(error: "Capture interrupted: \(errText)")
            }
        }
        let disconnectToken = nc.addObserver(
            forName: AVCaptureDevice.wasDisconnectedNotification,
            object: dev,
            queue: nil
        ) { [weak self] _ in
            guard let strongSelf = self else { return }
            strongSelf.captureQueue.async {
                guard strongSelf.configGeneration == generation else { return }
                strongSelf.stopLocked()
                strongSelf.emitStatusLocked(error: "Camera disconnected")
            }
        }
        notificationTokens = [runtimeErrToken, disconnectToken]
    }

    private func resolveDevice(preferredName: String?) -> AVCaptureDevice? {
        var deviceTypes: [AVCaptureDevice.DeviceType] = [.builtInWideAngleCamera]
        if #available(macOS 14.0, *) {
            deviceTypes.append(.external)
            deviceTypes.append(.continuityCamera)
        } else {
            deviceTypes.append(.externalUnknown)
        }
        let devices = AVCaptureDevice.DiscoverySession(
            deviceTypes: deviceTypes,
            mediaType: .video,
            position: .unspecified
        ).devices

        if let name = preferredName, !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            if let exact = devices.first(where: { $0.localizedName == name || $0.uniqueID == name }) {
                return exact
            }
        }
        if let tail2 = devices.first(where: {
            let l = $0.localizedName.lowercased()
            return (l.contains("tail 2") || l.contains("tail2"))
                && !l.contains("virtual")
                && $0.modelID != "Nadir Virtual Camera"
        }) {
            return tail2
        }
        if let obsbot = devices.first(where: {
            let l = $0.localizedName.lowercased()
            return l.contains("obsbot") && !l.contains("virtual") && $0.modelID != "Nadir Virtual Camera"
        }) {
            return obsbot
        }
        return devices.first(where: { $0.modelID != "Nadir Virtual Camera" }) ?? devices.first
    }

    private func pixelFormatRank(_ fourCC: OSType) -> Int {
        switch fourCC {
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: return 0
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: return 1
        case kCVPixelFormatType_422YpCbCr8: return 2
        case kCVPixelFormatType_422YpCbCr8_yuvs: return 3
        case kCVPixelFormatType_32BGRA: return 4
        default: return 10
        }
    }

    private func formatSupportsFps(_ format: AVCaptureDevice.Format, fps: Double) -> Bool {
        format.videoSupportedFrameRateRanges.contains { range in
            fps >= (range.minFrameRate - 0.15) && fps <= (range.maxFrameRate + 0.15)
        }
    }

    private func clampedFrameDuration(for format: AVCaptureDevice.Format, targetFps: Double) -> CMTime? {
        for range in format.videoSupportedFrameRateRanges {
            if targetFps >= (range.minFrameRate - 0.15) && targetFps <= (range.maxFrameRate + 0.15) {
                let desired = CMTime(value: 1, timescale: Int32(max(1, Int(targetFps.rounded()))))
                if CMTimeCompare(desired, range.minFrameDuration) < 0 {
                    return range.minFrameDuration
                }
                if CMTimeCompare(desired, range.maxFrameDuration) > 0 {
                    return range.maxFrameDuration
                }
                return desired
            }
        }
        return format.videoSupportedFrameRateRanges
            .min(by: { CMTimeCompare($0.minFrameDuration, $1.minFrameDuration) < 0 })?
            .minFrameDuration
    }

    private func selectBestFormat(
        for device: AVCaptureDevice,
        targetResolution: (Int, Int)?,
        targetFps: Int?
    ) -> AVCaptureDevice.Format? {
        let formats = device.formats
        guard !formats.isEmpty else { return nil }

        let desiredFps = targetFps.map(Double.init)

        var candidates = formats
        if let (tw, th) = targetResolution {
            let exact = formats.filter { fmt in
                let d = CMVideoFormatDescriptionGetDimensions(fmt.formatDescription)
                return Int(d.width) == tw && Int(d.height) == th
            }
            if !exact.isEmpty {
                candidates = exact
            }
        }

        if let fps = desiredFps {
            let fpsCapable = candidates.filter { formatSupportsFps($0, fps: fps) }
            if !fpsCapable.isEmpty {
                candidates = fpsCapable
            }
        }

        return candidates.min { a, b in
            let da = CMVideoFormatDescriptionGetDimensions(a.formatDescription)
            let db = CMVideoFormatDescriptionGetDimensions(b.formatDescription)
            if targetResolution == nil {
                let areaA = Int(da.width) * Int(da.height)
                let areaB = Int(db.width) * Int(db.height)
                if areaA != areaB {
                    return areaA > areaB
                }
            }
            let maxA = a.videoSupportedFrameRateRanges.map(\.maxFrameRate).max() ?? 0
            let maxB = b.videoSupportedFrameRateRanges.map(\.maxFrameRate).max() ?? 0
            if desiredFps == nil && abs(maxA - maxB) > 0.5 {
                return maxA > maxB
            }
            let rankA = pixelFormatRank(CMFormatDescriptionGetMediaSubType(a.formatDescription))
            let rankB = pixelFormatRank(CMFormatDescriptionGetMediaSubType(b.formatDescription))
            if rankA != rankB {
                return rankA < rankB
            }
            return maxA > maxB
        }
    }

    private func emitStatusLocked(error: String?) {
        let running = session?.isRunning ?? false
        let dev = device

        telemetryLock.lock()
        let snap = telemetry
        telemetryLock.unlock()

        var srcW: Int? = snap.observedWidth > 0 ? snap.observedWidth : nil
        var srcH: Int? = snap.observedHeight > 0 ? snap.observedHeight : nil
        var srcPF: String? = snap.observedFourCC.isEmpty ? nil : snap.observedFourCC
        var configuredFps: Double? = nil

        if let d = dev {
            let dims = CMVideoFormatDescriptionGetDimensions(d.activeFormat.formatDescription)
            if srcW == nil { srcW = Int(dims.width) }
            if srcH == nil { srcH = Int(dims.height) }
            if srcPF == nil { srcPF = fourCCString(CMFormatDescriptionGetMediaSubType(d.activeFormat.formatDescription)) }
            let minDur = d.activeVideoMinFrameDuration
            if minDur.isNumeric && minDur.seconds > 0 {
                configuredFps = 1.0 / minDur.seconds
            }
        }

        writer.send(
            CaptureStatusEvent(
                running: running,
                device: dev?.localizedName,
                sourceWidth: srcW,
                sourceHeight: srcH,
                sourcePixelFormat: srcPF,
                configuredFps: configuredFps,
                measuredFps: snap.measuredFps,
                lockState: lockState,
                externalChange: externalChangeDetected,
                warning: warningMessage,
                error: error,
                activeVirtualCameras: sinkManager.activeTargetIDs()
            )
        )
    }

    // MARK: - AVCaptureVideoDataOutputSampleBufferDelegate

    func captureOutput(
        _ output: AVCaptureOutput,
        didOutput sampleBuffer: CMSampleBuffer,
        from connection: AVCaptureConnection
    ) {
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }

        let srcW = CVPixelBufferGetWidth(pixelBuffer)
        let srcH = CVPixelBufferGetHeight(pixelBuffer)
        let srcPF = CVPixelBufferGetPixelFormatType(pixelBuffer)
        guard srcW > 0, srcH > 0 else { return }

        let now = CFAbsoluteTimeGetCurrent()
        fpsFrames += 1
        let elapsed = now - fpsWindowStart
        var updatedFps: Double?
        if elapsed >= 0.5 {
            updatedFps = Double(fpsFrames) / elapsed
            fpsWindowStart = now
            fpsFrames = 0
        }

        let fourCC = fourCCString(srcPF)
        let formatChanged: Bool
        let frameDuration: CMTime
        let currentMeasuredFps: Double

        telemetryLock.lock()
        formatChanged = (srcW != telemetry.observedWidth || srcH != telemetry.observedHeight || fourCC != telemetry.observedFourCC)
        telemetry.observedWidth = srcW
        telemetry.observedHeight = srcH
        telemetry.observedFourCC = fourCC
        if let fps = updatedFps {
            telemetry.measuredFps = fps
        }
        currentMeasuredFps = telemetry.measuredFps
        frameDuration = telemetry.effectiveFrameDuration
        telemetryLock.unlock()

        let pts = CMClockGetTime(CMClockGetHostTimeClock())

        // 1. Fan out to all enabled CMIOExtension virtual cameras first (highest priority, zero-copy when native).
        sinkManager.publishFrame(
            nativeSampleBuffer: sampleBuffer,
            pixelBuffer: pixelBuffer,
            pts: pts,
            duration: frameDuration
        )

        // 2. Optionally downscale & stream BGRA32 preview frame to GPUI on a dedicated queue
        //    so high-res preview conversion/copy never stalls videoQueue or CMIO virtual cameras.
        if previewEnabled && previewSocket.tryBeginFrame() {
            let targetRes = previewResolution
            let fpsForFrame = Float(currentMeasuredFps)
            let pbBox = UncheckedSendableBox(value: pixelBuffer)
            let sock = previewSocket
            previewQueue.async { [weak self] in
                guard let self else {
                    sock.cancelFrame()
                    return
                }
                let pbSrc = pbBox.value
                let dstW: Int
                let dstH: Int
                if let (maxW, maxH) = targetRes {
                    (dstW, dstH) = HardwarePixelScaler.fitSize(
                        srcWidth: srcW,
                        srcHeight: srcH,
                        maxWidth: maxW,
                        maxHeight: maxH,
                        requireEven: false
                    )
                } else {
                    dstW = srcW
                    dstH = srcH
                }

                let bgraBuffer: CVPixelBuffer?
                if dstW == srcW && dstH == srcH && srcPF == kCVPixelFormatType_32BGRA {
                    bgraBuffer = pbSrc
                } else {
                    bgraBuffer = self.previewScaler.transfer(
                        source: pbSrc,
                        targetWidth: dstW,
                        targetHeight: dstH,
                        targetPixelFormat: kCVPixelFormatType_32BGRA
                    )
                }

                if let pb = bgraBuffer, let packed = HardwarePixelScaler.copyPackedBGRA(from: pb) {
                    self.previewSocket.submitFrame(
                        bgraBytes: packed,
                        width: UInt32(dstW),
                        height: UInt32(dstH),
                        srcWidth: UInt32(srcW),
                        srcHeight: UInt32(srcH),
                        measuredFps: fpsForFrame
                    )
                } else {
                    self.previewSocket.cancelFrame()
                }
            }
        }

        if formatChanged || (now - lastStatusEmit) >= 1.0 {
            lastStatusEmit = now
            captureQueue.async { [weak self] in
                self?.emitStatusLocked(error: nil)
            }
        }
    }
}
