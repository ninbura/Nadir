import CoreMedia
import CoreMediaIO
import CoreVideo
import Foundation

private func fourCC(_ s: String) -> UInt32 {
    var result: UInt32 = 0
    for byte in s.utf8.prefix(4) {
        result = (result << 8) | UInt32(byte)
    }
    return result
}

private let kNadirDeviceModel = "Nadir Virtual Camera"
private let kNadirPrimaryDeviceUUID = "6E616469-722D-7663-616D-2D6465760001"
private let kNadirRosterPropertySelector: CMIOObjectPropertySelector = fourCC("ndrc")

// MARK: - CoreMediaIO Discovery & Sink Publishing

private final class ActiveSinkTarget {
    var config: VirtualCameraTarget
    let deviceID: CMIODeviceID
    let sinkStreamID: CMIOStreamID
    let queue: CMSimpleQueue
    let scaler: HardwarePixelScaler
    var consecutiveFullFrames: Int = 0

    init(
        config: VirtualCameraTarget,
        deviceID: CMIODeviceID,
        sinkStreamID: CMIOStreamID,
        queue: CMSimpleQueue,
        scaler: HardwarePixelScaler
    ) {
        self.config = config
        self.deviceID = deviceID
        self.sinkStreamID = sinkStreamID
        self.queue = queue
        self.scaler = scaler
    }
}

final class CMIOSinkManager: @unchecked Sendable {
    private let lock = NSLock()
    private var activeSinks: [String: ActiveSinkTarget] = [:]
    private var desiredTargets: [VirtualCameraTarget] = []
    private var desiredRoster: [RosterEntry]?
    private var rosterSynced: Bool = false
    private var lastRescanTime: CFAbsoluteTime = 0
    private var lastKnownDeviceCount: Int = 0

    func updateTargets(_ targets: [VirtualCameraTarget]) {
        lock.lock()
        desiredTargets = targets
        reconcileSinksLocked(force: true)
        lock.unlock()
    }

    func activeTargetIDs() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return Array(activeSinks.keys).sorted()
    }

    func stopAll() {
        lock.lock()
        for (_, sink) in activeSinks {
            stopAndDrainSink(sink)
        }
        activeSinks.removeAll()
        lock.unlock()
    }

    func countRegisteredNadirDevices() -> Int {
        let devices = discoverNadirDevices()
        var pendingRoster: [RosterEntry]?
        lock.lock()
        lastKnownDeviceCount = devices.count
        if !devices.isEmpty && !rosterSynced {
            pendingRoster = desiredRoster
        }
        lock.unlock()
        if let roster = pendingRoster {
            _ = pushRosterToDevices(roster, devices: devices)
        }
        return devices.count
    }

    /// Push the user's dynamic virtual camera roster JSON to `NadirCameraExtension`
    /// via the custom CoreMediaIO 4CC property `'ndrc'`.
    @discardableResult
    func syncRoster(_ roster: [RosterEntry]) -> Bool {
        lock.lock()
        desiredRoster = roster
        rosterSynced = false
        lock.unlock()

        let devices = discoverNadirDevices()
        return pushRosterToDevices(roster, devices: devices)
    }

    @discardableResult
    private func pushRosterToDevices(_ roster: [RosterEntry], devices: [String: CMIODeviceID]) -> Bool {
        guard let data = try? JSONEncoder().encode(roster),
            let json = String(data: data, encoding: .utf8)
        else { return false }

        guard let controlDeviceID = devices[kNadirPrimaryDeviceUUID] ?? devices.values.first else {
            return false
        }

        var addr = CMIOObjectPropertyAddress(
            mSelector: kNadirRosterPropertySelector,
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var cfStr: CFString = json as CFString
        let status = withUnsafePointer(to: &cfStr) { ptr in
            CMIOObjectSetPropertyData(
                controlDeviceID,
                &addr,
                0,
                nil,
                UInt32(MemoryLayout<CFString>.size),
                ptr
            )
        }
        if status == noErr {
            // Roster changes (including renames) recreate CMIOExtensionDevices with fresh CMIODeviceIDs.
            // Schedule a clean reconnect on the next frame tick after CoreMediaIO finishes updating.
            lock.lock()
            rosterSynced = true
            lastRescanTime = 0
            lock.unlock()
        }
        return status == noErr
    }

    func publishFrame(
        nativeSampleBuffer: CMSampleBuffer,
        pixelBuffer: CVPixelBuffer,
        pts: CMTime,
        duration: CMTime
    ) {
        lock.lock()
        defer { lock.unlock() }

        let now = CFAbsoluteTimeGetCurrent()
        let enabledCount = desiredTargets.filter { $0.enabled }.count
        let rescanInterval: CFAbsoluteTime = lastKnownDeviceCount == 0 ? 5.0 : 1.0
        if enabledCount > 0 && activeSinks.count != enabledCount && (now - lastRescanTime) > rescanInterval {
            reconcileSinksLocked(force: false)
        }
        guard !activeSinks.isEmpty else { return }

        let srcW = CVPixelBufferGetWidth(pixelBuffer)
        let srcH = CVPixelBufferGetHeight(pixelBuffer)
        let srcPF = CVPixelBufferGetPixelFormatType(pixelBuffer)
        let srcHasIOSurface = CVPixelBufferGetIOSurface(pixelBuffer) != nil

        var staleIds: [String] = []
        for (id, sink) in activeSinks {
            if CMSimpleQueueGetCount(sink.queue) >= CMSimpleQueueGetCapacity(sink.queue) {
                sink.consecutiveFullFrames += 1
                // If the sink consumer stopped draining (e.g. device recreated or extension restarted),
                // mark the sink stale so it reconnects cleanly.
                if sink.consecutiveFullFrames >= 45 {
                    staleIds.append(id)
                }
                continue
            }
            sink.consecutiveFullFrames = 0

            let desiredRes = sink.config.outputResolution
            let needsScale: Bool
            let dstW: Int
            let dstH: Int
            if let res = desiredRes, res.count == 2, res[0] > 0, res[1] > 0 {
                let (fitW, fitH) = HardwarePixelScaler.fitSize(
                    srcWidth: srcW,
                    srcHeight: srcH,
                    maxWidth: res[0],
                    maxHeight: res[1],
                    requireEven: true
                )
                dstW = fitW
                dstH = fitH
                needsScale = (dstW != srcW || dstH != srcH)
            } else {
                dstW = srcW
                dstH = srcH
                needsScale = false
            }

            let outSample: CMSampleBuffer?
            if !needsScale && srcHasIOSurface {
                outSample = copyWithDuration(nativeSampleBuffer, pts: pts, duration: duration)
            } else {
                let targetPF: OSType = (srcPF == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                    || srcPF == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                    || srcPF == kCVPixelFormatType_32BGRA)
                    ? srcPF
                    : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                if let scaledPB = sink.scaler.transfer(
                    source: pixelBuffer,
                    targetWidth: dstW,
                    targetHeight: dstH,
                    targetPixelFormat: targetPF
                ) {
                    outSample = sink.scaler.wrapSampleBuffer(pixelBuffer: scaledPB, pts: pts, duration: duration)
                } else {
                    outSample = nil
                }
            }

            guard let sb = outSample else { continue }
            let retained = Unmanaged.passRetained(sb).toOpaque()
            let enqStatus = CMSimpleQueueEnqueue(sink.queue, element: retained)
            if enqStatus != noErr {
                Unmanaged<CMSampleBuffer>.fromOpaque(retained).release()
                staleIds.append(id)
            }
        }

        if !staleIds.isEmpty {
            for id in staleIds {
                if let sink = activeSinks.removeValue(forKey: id) {
                    stopAndDrainSink(sink)
                }
            }
            lastRescanTime = 0
        }
    }

    private func stopAndDrainSink(_ sink: ActiveSinkTarget) {
        _ = CMIODeviceStopStream(sink.deviceID, sink.sinkStreamID)
        // Reclaim any unconsumed retained CMSampleBuffers still queued after the sink stops.
        while let raw = CMSimpleQueueDequeue(sink.queue) {
            Unmanaged<CMSampleBuffer>.fromOpaque(raw).release()
        }
    }

    private func copyWithDuration(_ sb: CMSampleBuffer, pts: CMTime, duration: CMTime) -> CMSampleBuffer? {
        var timing = CMSampleTimingInfo(
            duration: duration,
            presentationTimeStamp: pts,
            decodeTimeStamp: .invalid
        )
        var copy: CMSampleBuffer?
        let status = CMSampleBufferCreateCopyWithNewTiming(
            allocator: kCFAllocatorDefault,
            sampleBuffer: sb,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleBufferOut: &copy
        )
        return status == noErr ? copy : nil
    }

    private func reconcileSinksLocked(force: Bool) {
        lastRescanTime = CFAbsoluteTimeGetCurrent()
        let enabledById = Dictionary(
            uniqueKeysWithValues: desiredTargets
                .filter { $0.enabled }
                .map { ($0.id.uppercased(), $0) }
        )

        // Stop sinks that were disabled, removed, or renamed / changed stream UUIDs
        // (renaming recreates the CMIOExtensionDevice with a new CMIODeviceID).
        for (id, sink) in activeSinks {
            guard let target = enabledById[id] else {
                stopAndDrainSink(sink)
                activeSinks.removeValue(forKey: id)
                continue
            }
            if sink.config.name != target.name
                || sink.config.sourceStreamId != target.sourceStreamId
                || sink.config.sinkStreamId != target.sinkStreamId
            {
                stopAndDrainSink(sink)
                activeSinks.removeValue(forKey: id)
            } else if sink.config.outputResolution != target.outputResolution
                || sink.config.constantFps != target.constantFps
            {
                // Output downscale and CFR pacing update in-place without recreating the sink.
                sink.config = target
            }
        }

        let missing = enabledById.filter { activeSinks[$0.key] == nil }
        guard !missing.isEmpty else { return }
        if !force && lastKnownDeviceCount == 0 && missing.isEmpty { return }

        let devices = discoverNadirDevices()
        lastKnownDeviceCount = devices.count
        for (id, target) in missing {
            guard let devID = devices[id] else { continue }
            guard let sinkStreamID = findSinkStreamID(deviceID: devID) else { continue }

            var unmanagedQueue: Unmanaged<CMSimpleQueue>?
            let qStatus = CMIOStreamCopyBufferQueue(
                sinkStreamID,
                { _, _, _ in },
                nil,
                &unmanagedQueue
            )
            guard qStatus == noErr, let queue = unmanagedQueue?.takeRetainedValue() else { continue }

            let startStatus = CMIODeviceStartStream(devID, sinkStreamID)
            if startStatus == noErr {
                activeSinks[id] = ActiveSinkTarget(
                    config: target,
                    deviceID: devID,
                    sinkStreamID: sinkStreamID,
                    queue: queue,
                    scaler: HardwarePixelScaler()
                )
            }
        }
    }

    /// Returns `[UPPERCASED_DEVICE_UUID: CMIODeviceID]` for every device published by Nadir's CMIOExtension.
    private func discoverNadirDevices() -> [String: CMIODeviceID] {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CMIOObjectPropertySelector(kCMIOHardwarePropertyDevices),
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var dataSize: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(CMIOObjectID(kCMIOObjectSystemObject), &addr, 0, nil, &dataSize) == noErr,
            dataSize > 0
        else { return [:] }

        let count = Int(dataSize) / MemoryLayout<CMIODeviceID>.size
        var deviceIDs = [CMIODeviceID](repeating: 0, count: count)
        var used: UInt32 = 0
        let status = deviceIDs.withUnsafeMutableBytes { rawBuf in
            CMIOObjectGetPropertyData(
                CMIOObjectID(kCMIOObjectSystemObject),
                &addr,
                0,
                nil,
                dataSize,
                &used,
                rawBuf.baseAddress
            )
        }
        guard status == noErr else { return [:] }

        var found: [String: CMIODeviceID] = [:]
        for devID in deviceIDs {
            guard let uid = readCFStringProperty(objectID: devID, selector: CMIOObjectPropertySelector(kCMIODevicePropertyDeviceUID)) else {
                continue
            }
            let model = readCFStringProperty(objectID: devID, selector: CMIOObjectPropertySelector(kCMIODevicePropertyModelUID)) ?? ""
            if model == kNadirDeviceModel || uid.uppercased() == kNadirPrimaryDeviceUUID {
                found[uid.uppercased()] = devID
            }
        }
        return found
    }

    /// Find the device's sink stream by `kCMIOStreamPropertyDirection == 0` (never by stream array index,
    /// because replacing source stream formats reorders streams).
    private func findSinkStreamID(deviceID: CMIODeviceID) -> CMIOStreamID? {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CMIOObjectPropertySelector(kCMIODevicePropertyStreams),
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var dataSize: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(deviceID, &addr, 0, nil, &dataSize) == noErr, dataSize > 0 else {
            return nil
        }
        let count = Int(dataSize) / MemoryLayout<CMIOStreamID>.size
        var streamIDs = [CMIOStreamID](repeating: 0, count: count)
        var used: UInt32 = 0
        let status = streamIDs.withUnsafeMutableBytes { rawBuf in
            CMIOObjectGetPropertyData(deviceID, &addr, 0, nil, dataSize, &used, rawBuf.baseAddress)
        }
        guard status == noErr else { return nil }

        for streamID in streamIDs {
            var dirAddr = CMIOObjectPropertyAddress(
                mSelector: CMIOObjectPropertySelector(kCMIOStreamPropertyDirection),
                mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
            )
            var direction: UInt32 = 1
            var dirUsed: UInt32 = 0
            let dirStatus = CMIOObjectGetPropertyData(
                streamID,
                &dirAddr,
                0,
                nil,
                UInt32(MemoryLayout<UInt32>.size),
                &dirUsed,
                &direction
            )
            if dirStatus == noErr && direction == 0 {
                return streamID
            }
        }
        return nil
    }

    private func readCFStringProperty(objectID: CMIOObjectID, selector: CMIOObjectPropertySelector) -> String? {
        var addr = CMIOObjectPropertyAddress(
            mSelector: selector,
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var dataSize: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(objectID, &addr, 0, nil, &dataSize) == noErr,
            dataSize == UInt32(MemoryLayout<CFString>.size)
        else { return nil }

        var unmanagedStr: Unmanaged<CFString>?
        var used: UInt32 = 0
        let status = withUnsafeMutablePointer(to: &unmanagedStr) { ptr in
            CMIOObjectGetPropertyData(objectID, &addr, 0, nil, dataSize, &used, ptr)
        }
        guard status == noErr, let cfStr = unmanagedStr?.takeRetainedValue() else { return nil }
        return cfStr as String
    }
}

// MARK: - OSSystemExtensionManager Lifecycle Controller (delegated to Nadir.app CFBundleExecutable)

private struct LauncherForwardedEvent: Decodable {
    let state: String
    let message: String?
    let registeredDeviceCount: Int
}

final class ExtensionController: @unchecked Sendable {
    private let extensionIdentifier: String
    private let writer: EventWriter
    private let sinkManager: CMIOSinkManager
    private let procLock = NSLock()
    private var activeProcess: Process?

    init(extensionIdentifier: String, writer: EventWriter, sinkManager: CMIOSinkManager) {
        self.extensionIdentifier = extensionIdentifier
        self.writer = writer
        self.sinkManager = sinkManager
    }

    func shutdown() {
        procLock.lock()
        let proc = activeProcess
        activeProcess = nil
        procLock.unlock()
        proc?.terminate()
    }

    func emitCurrentStatus() {
        let count = sinkManager.countRegisteredNadirDevices()
        if count > 0 {
            writer.send(
                ExtensionStatusEvent(
                    state: "active",
                    message: "Virtual camera extension active (\(count) camera\(count == 1 ? "" : "s") registered)",
                    registeredDeviceCount: count
                )
            )
        } else {
            writer.send(
                ExtensionStatusEvent(
                    state: "not_installed",
                    message: "Install Nadir.app in /Applications and click Activate Virtual Camera",
                    registeredDeviceCount: 0
                )
            )
        }
    }

    func activate() {
        runLauncherExtensionAction(flag: "--activate-extension")
    }

    func deactivate() {
        runLauncherExtensionAction(flag: "--deactivate-extension")
    }

    private func runLauncherExtensionAction(flag: String) {
        writer.send(
            ExtensionStatusEvent(
                state: "installing",
                message: "Submitting camera extension request…",
                registeredDeviceCount: sinkManager.countRegisteredNadirDevices()
            )
        )

        let exeURL = URL(fileURLWithPath: CommandLine.arguments[0]).resolvingSymlinksInPath()
        let launcherURL = exeURL.deletingLastPathComponent().appendingPathComponent("Nadir")
        guard FileManager.default.isExecutableFile(atPath: launcherURL.path) else {
            writer.send(
                ExtensionStatusEvent(
                    state: "error",
                    message: "Build and launch Nadir.app in /Applications to activate the virtual camera extension",
                    registeredDeviceCount: sinkManager.countRegisteredNadirDevices()
                )
            )
            return
        }

        // Terminate any prior pending activation helper before starting a fresh one.
        shutdown()

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let self else { return }
            let proc = Process()
            proc.executableURL = launcherURL
            proc.arguments = [flag, self.extensionIdentifier]
            let pipe = Pipe()
            proc.standardOutput = pipe
            proc.standardError = FileHandle.nullDevice

            self.procLock.lock()
            self.activeProcess = proc
            self.procLock.unlock()

            do {
                try proc.run()
            } catch {
                self.procLock.lock()
                if self.activeProcess === proc { self.activeProcess = nil }
                self.procLock.unlock()
                self.writer.send(
                    ExtensionStatusEvent(
                        state: "error",
                        message: "Failed to invoke Nadir extension helper: \(error.localizedDescription)",
                        registeredDeviceCount: self.sinkManager.countRegisteredNadirDevices()
                    )
                )
                return
            }

            let handle = pipe.fileHandleForReading
            var buffer = Data()
            var sawActivated = false
            while true {
                let chunk = handle.availableData
                if chunk.isEmpty { break }
                buffer.append(chunk)
                while let nl = buffer.firstIndex(of: 0x0A) {
                    let lineData = buffer[..<nl]
                    buffer.removeSubrange(...nl)
                    if let decoded = try? JSONDecoder().decode(LauncherForwardedEvent.self, from: lineData) {
                        if decoded.state == "active" {
                            sawActivated = true
                        }
                        let liveCount = self.sinkManager.countRegisteredNadirDevices()
                        let count = decoded.state == "active" ? liveCount : max(decoded.registeredDeviceCount, liveCount)
                        self.writer.send(
                            ExtensionStatusEvent(
                                state: decoded.state,
                                message: decoded.message,
                                registeredDeviceCount: count
                            )
                        )
                    }
                }
            }
            proc.waitUntilExit()
            self.procLock.lock()
            if self.activeProcess === proc { self.activeProcess = nil }
            self.procLock.unlock()
            if proc.terminationStatus == 0 {
                let liveCount = self.sinkManager.countRegisteredNadirDevices()
                if sawActivated && liveCount == 0 {
                    // CoreMediaIO in an already-running helper may not discover a newly activated
                    // CMIOExtension until the helper process respawns; signal `nadir-app` via
                    // state == "active" with registeredDeviceCount == 0 instead of overwriting
                    // with "not_installed".
                    self.writer.send(
                        ExtensionStatusEvent(
                            state: "active",
                            message: "Virtual camera extension activated — reconnecting helper…",
                            registeredDeviceCount: 0
                        )
                    )
                } else {
                    self.emitCurrentStatus()
                }
            }
        }
    }
}
