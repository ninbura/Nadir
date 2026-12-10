import Darwin
import Foundation

// MARK: - Control Channel Messages (stdin -> stdout JSON-lines)

struct VirtualCameraTarget: Codable, Equatable {
    let id: String
    let sourceStreamId: String
    let sinkStreamId: String
    let name: String
    let enabled: Bool
    let outputResolution: [Int]?
    let constantFps: Bool?
}

struct RosterEntry: Codable, Equatable {
    let id: String
    let sourceStreamId: String
    let sinkStreamId: String
    let name: String
    let constantFps: Bool?
}

struct HelperCommand: Decodable {
    let cmd: String
    let device: String?
    let captureResolution: [Int]?
    let captureFps: Int?
    let lockConfig: Bool?
    let previewEnabled: Bool?
    let previewResolution: [Int]?
    let clearPreviewResolution: Bool?
    let virtualCameras: [VirtualCameraTarget]?
    let roster: [RosterEntry]?
}

struct DeviceModeInfo: Encodable {
    let width: Int
    let height: Int
    let minFps: Double
    let maxFps: Double
}

struct CaptureDeviceInfo: Encodable {
    let name: String
    let uniqueId: String
    let isVirtual: Bool
    let modes: [DeviceModeInfo]
}

struct DevicesEvent: Encodable {
    let event = "devices"
    let devices: [CaptureDeviceInfo]
}

struct CaptureStatusEvent: Encodable {
    let event = "status"
    let running: Bool
    let device: String?
    let sourceWidth: Int?
    let sourceHeight: Int?
    let sourcePixelFormat: String?
    let configuredFps: Double?
    let measuredFps: Double
    let lockState: String
    let externalChange: Bool
    let warning: String?
    let error: String?
    let activeVirtualCameras: [String]
}

struct ExtensionStatusEvent: Encodable {
    let event = "extension_status"
    let state: String
    let message: String?
    let registeredDeviceCount: Int
}

final class EventWriter: @unchecked Sendable {
    private let lock = NSLock()
    private let encoder = JSONEncoder()

    func send<T: Encodable>(_ payload: T) {
        guard let data = try? encoder.encode(payload) else { return }
        lock.lock()
        defer { lock.unlock() }
        var line = data
        line.append(0x0A)
        line.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var remaining = rawBuf.count
            var offset = 0
            while remaining > 0 {
                let written = Darwin.write(STDOUT_FILENO, base.advanced(by: offset), remaining)
                if written <= 0 {
                    if errno == EINTR { continue }
                    break
                }
                offset += written
                remaining -= written
            }
        }
    }
}

// MARK: - Binary Preview Frame Socket (Unix stream socket)

/// Streams tightly packed BGRA32 preview frames to `nadir-app` with a 28-byte header.
/// Drops new frames while a write is in flight so AVFoundation and CMIO sinks never stall.
final class PreviewSocketClient: @unchecked Sendable {
    private static let magic: UInt32 = 0x4E44_5246 // "NDRF"

    private let socketPath: String?
    private let sendQueue = DispatchQueue(label: "com.ninbura.nadir.preview-socket", qos: .utility)
    private let gateLock = NSLock()
    private var inFlight = false
    private var fd: Int32 = -1

    init(socketPath: String?) {
        self.socketPath = socketPath
        if socketPath != nil {
            sendQueue.async { [weak self] in
                self?.connectIfNeeded()
            }
        }
    }

    deinit {
        closeSocket()
    }

    func closeSocket() {
        sendQueue.sync {
            if fd >= 0 {
                Darwin.close(fd)
                fd = -1
            }
        }
    }

    /// Returns true if the caller may prepare a preview frame; caller must invoke `submitFrame`
    /// or `cancelFrame` when done.
    func tryBeginFrame() -> Bool {
        guard socketPath != nil else { return false }
        gateLock.lock()
        defer { gateLock.unlock() }
        if inFlight { return false }
        inFlight = true
        return true
    }

    func cancelFrame() {
        gateLock.lock()
        inFlight = false
        gateLock.unlock()
    }

    func submitFrame(
        bgraBytes: Data,
        width: UInt32,
        height: UInt32,
        srcWidth: UInt32,
        srcHeight: UInt32,
        measuredFps: Float
    ) {
        sendQueue.async { [weak self] in
            guard let self else { return }
            defer {
                self.gateLock.lock()
                self.inFlight = false
                self.gateLock.unlock()
            }
            guard self.connectIfNeeded() else { return }

            var header = Data(capacity: 28)
            func appendLE(_ value: UInt32) {
                var v = value.littleEndian
                withUnsafeBytes(of: &v) { header.append(contentsOf: $0) }
            }
            appendLE(Self.magic)
            appendLE(width)
            appendLE(height)
            appendLE(srcWidth)
            appendLE(srcHeight)
            appendLE(measuredFps.bitPattern)
            appendLE(UInt32(bgraBytes.count))

            if !self.writeAll(header) || !self.writeAll(bgraBytes) {
                if self.fd >= 0 {
                    Darwin.close(self.fd)
                    self.fd = -1
                }
            }
        }
    }

    @discardableResult
    private func connectIfNeeded() -> Bool {
        if fd >= 0 { return true }
        guard let path = socketPath else { return false }

        let sock = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard sock >= 0 else { return false }

        // Prevent SIGPIPE if nadir-app closes the preview socket cleanly.
        var noSigPipe: Int32 = 1
        setsockopt(sock, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = path.utf8CString
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count <= maxLen else {
            Darwin.close(sock)
            return false
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
            pathBytes.withUnsafeBytes { src in
                rawBuf.copyMemory(from: src)
            }
        }
        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let rc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(sock, sockPtr, addrLen)
            }
        }
        if rc != 0 {
            Darwin.close(sock)
            return false
        }
        fd = sock
        return true
    }

    private func writeAll(_ data: Data) -> Bool {
        guard fd >= 0 else { return false }
        return data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return true }
            var remaining = rawBuf.count
            var offset = 0
            while remaining > 0 {
                let n = Darwin.write(fd, base.advanced(by: offset), remaining)
                if n <= 0 {
                    if errno == EINTR { continue }
                    return false
                }
                offset += n
                remaining -= n
            }
            return true
        }
    }
}
