import CoreMedia
import CoreMediaIO
import CoreVideo
import Foundation

/// Deterministic primary virtual camera UUIDs matching `nadir-core::config`.
/// Keeping this primary device registered lets `Nadir.app` discover the extension
/// via CoreMediaIO and push dynamic roster updates without App Group sandbox issues.
enum NadirCameraConstants {
    static let primaryDeviceUUID = UUID(uuidString: "6E616469-722D-7663-616D-2D6465760001")!
    static let primarySourceStreamUUID = UUID(uuidString: "6E616469-722D-7663-616D-2D7372630001")!
    static let primarySinkStreamUUID = UUID(uuidString: "6E616469-722D-7663-616D-2D736E6B0001")!

    static let providerName = "Nadir"
    static let providerManufacturer = "Nadir"
    static let deviceModel = "Nadir Virtual Camera"

    /// Custom CoreMediaIO 4CC property (`'ndrc'`, global scope, element 0) carrying a JSON
    /// array of `VirtualCameraDescriptor`s so the host app can add, rename, or remove cameras.
    static let rosterProperty = CMIOExtensionProperty(rawValue: "4cc_ndrc_glob_0000")

    static let maxVirtualCameras = 8
    static let defaultFrameRate: Int32 = 60
}

struct VirtualCameraDescriptor: Codable, Equatable {
    let id: UUID
    let sourceStreamId: UUID
    let sinkStreamId: UUID
    var name: String
    var constantFps: Bool

    enum CodingKeys: String, CodingKey {
        case id
        case sourceStreamId
        case sinkStreamId
        case name
        case constantFps
    }

    init(id: UUID, sourceStreamId: UUID, sinkStreamId: UUID, name: String, constantFps: Bool = false) {
        self.id = id
        self.sourceStreamId = sourceStreamId
        self.sinkStreamId = sinkStreamId
        self.name = name
        self.constantFps = constantFps
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(UUID.self, forKey: .id)
        sourceStreamId = try container.decode(UUID.self, forKey: .sourceStreamId)
        sinkStreamId = try container.decode(UUID.self, forKey: .sinkStreamId)
        name = try container.decode(String.self, forKey: .name)
        constantFps = try container.decodeIfPresent(Bool.self, forKey: .constantFps) ?? false
    }

    /// True when the immutable CMIO device identity (name or stream UUIDs) differs and the
    /// `CMIOExtensionDevice` must be recreated rather than updated in-place.
    func requiresDeviceRecreation(comparedTo other: VirtualCameraDescriptor) -> Bool {
        id != other.id
            || sourceStreamId != other.sourceStreamId
            || sinkStreamId != other.sinkStreamId
            || name != other.name
    }

    static var defaultPrimary: VirtualCameraDescriptor {
        VirtualCameraDescriptor(
            id: NadirCameraConstants.primaryDeviceUUID,
            sourceStreamId: NadirCameraConstants.primarySourceStreamUUID,
            sinkStreamId: NadirCameraConstants.primarySinkStreamUUID,
            name: "Nadir Camera 1",
            constantFps: false
        )
    }
}

enum NadirCameraRosterStore {
    private static let rosterDefaultsKey = "NadirVirtualCameraRosterV1"

    static func normalized(_ raw: [VirtualCameraDescriptor]) -> [VirtualCameraDescriptor] {
        var seenDeviceIds = Set<UUID>()
        var result: [VirtualCameraDescriptor] = []

        for item in raw {
            guard !seenDeviceIds.contains(item.id) else { continue }
            seenDeviceIds.insert(item.id)
            let trimmed = item.name.trimmingCharacters(in: .whitespacesAndNewlines)
            let safeName = trimmed.isEmpty ? "Nadir Camera \(result.count + 1)" : String(trimmed.prefix(64))
            result.append(
                VirtualCameraDescriptor(
                    id: item.id,
                    sourceStreamId: item.sourceStreamId,
                    sinkStreamId: item.sinkStreamId,
                    name: safeName,
                    constantFps: item.constantFps
                )
            )
            if result.count >= NadirCameraConstants.maxVirtualCameras {
                break
            }
        }

        if !result.contains(where: { $0.id == NadirCameraConstants.primaryDeviceUUID }) {
            result.insert(.defaultPrimary, at: 0)
            if result.count > NadirCameraConstants.maxVirtualCameras {
                result = Array(result.prefix(NadirCameraConstants.maxVirtualCameras))
            }
        }

        return result
    }

    static func load() -> [VirtualCameraDescriptor] {
        guard let data = UserDefaults.standard.data(forKey: rosterDefaultsKey),
            let decoded = try? JSONDecoder().decode([VirtualCameraDescriptor].self, from: data)
        else {
            return [.defaultPrimary]
        }
        return normalized(decoded)
    }

    static func save(_ roster: [VirtualCameraDescriptor]) {
        if let data = try? JSONEncoder().encode(roster) {
            UserDefaults.standard.set(data, forKey: rosterDefaultsKey)
        }
    }

    static func encodeJSON(_ roster: [VirtualCameraDescriptor]) -> String {
        guard let data = try? JSONEncoder().encode(roster),
            let text = String(data: data, encoding: .utf8)
        else {
            return "[]"
        }
        return text
    }
}

struct NadirVideoFormat: Equatable, CustomStringConvertible {
    let width: Int32
    let height: Int32
    let pixelFormat: OSType
    let frameDuration: CMTime

    static let maximumDimension: Int32 = 16384
    static let minAllowedFrameDuration = CMTime(value: 1, timescale: 240)
    static let maxAllowedFrameDuration = CMTime(value: 1, timescale: 1)

    static let defaultFormat = NadirVideoFormat(
        width: 1920,
        height: 1080,
        pixelFormat: kCVPixelFormatType_32BGRA,
        frameDuration: CMTime(value: 1, timescale: NadirCameraConstants.defaultFrameRate)
    )

    static let commonShortSides: [Int32] = [2160, 1440, 1080, 720, 540, 360]

    var isValid: Bool {
        width > 0 && height > 0
            && width <= Self.maximumDimension && height <= Self.maximumDimension
            && pixelFormat != 0
            && frameDuration.isNumeric
            && CMTimeCompare(frameDuration, Self.minAllowedFrameDuration) >= 0
            && CMTimeCompare(frameDuration, Self.maxAllowedFrameDuration) <= 0
    }

    var description: String {
        let chars = [24, 16, 8, 0].map { Character(UnicodeScalar(UInt8((pixelFormat >> $0) & 0xff))) }
        let fps = frameDuration.seconds > 0 ? (1.0 / frameDuration.seconds) : 0
        return String(format: "%dx%d '%@' @ %.2f fps", width, height, String(chars), fps)
    }

    func withDimensions(width: Int32, height: Int32) -> NadirVideoFormat {
        NadirVideoFormat(width: width, height: height, pixelFormat: pixelFormat, frameDuration: frameDuration)
    }

    /// Advertise the native output format first followed by common 16:9 downscale variants.
    /// macOS CoreMediaIO's DAL performs per-client format/resolution/pixel-format conversion
    /// from the delivered sample buffers, preventing WebRTC/video apps from failing with
    /// OverconstrainedError when the primary feed is 4K.
    func advertisedVariants() -> [NadirVideoFormat] {
        let shortSide = min(width, height)
        var formats: [NadirVideoFormat] = [self]
        for targetShort in Self.commonShortSides where targetShort < shortSide {
            let scale = Double(targetShort) / Double(shortSide)
            let scaledW = max(2, Int32((Double(width) * scale / 2.0).rounded()) * 2)
            let scaledH = max(2, Int32((Double(height) * scale / 2.0).rounded()) * 2)
            let candidate = withDimensions(width: scaledW, height: scaledH)
            if !formats.contains(candidate) {
                formats.append(candidate)
            }
        }
        return formats
    }

    func makeFormatDescription() -> CMFormatDescription? {
        var desc: CMFormatDescription?
        let status = CMVideoFormatDescriptionCreate(
            allocator: kCFAllocatorDefault,
            codecType: pixelFormat,
            width: width,
            height: height,
            extensions: nil,
            formatDescriptionOut: &desc
        )
        return status == noErr ? desc : nil
    }

    func makeStreamFormat() -> CMIOExtensionStreamFormat? {
        guard let desc = makeFormatDescription() else { return nil }
        return CMIOExtensionStreamFormat(
            formatDescription: desc,
            maxFrameDuration: frameDuration,
            minFrameDuration: frameDuration,
            validFrameDurations: nil
        )
    }

    static func load(for deviceUUID: UUID) -> NadirVideoFormat {
        let key = "NadirOutputFormat_\(deviceUUID.uuidString)"
        guard let stored = UserDefaults.standard.dictionary(forKey: key),
            let w = stored["width"] as? Int, let width = Int32(exactly: w),
            let h = stored["height"] as? Int, let height = Int32(exactly: h),
            let pf = stored["pixelFormat"] as? Int, let pixelFormat = OSType(exactly: pf)
        else {
            return defaultFormat
        }
        var duration = defaultFormat.frameDuration
        if let val = stored["frameDurationValue"] as? Int,
            let ts = stored["frameDurationTimescale"] as? Int,
            let timescale = Int32(exactly: ts)
        {
            duration = CMTime(value: CMTimeValue(val), timescale: timescale)
        }
        let candidate = NadirVideoFormat(
            width: width,
            height: height,
            pixelFormat: pixelFormat,
            frameDuration: duration
        )
        return candidate.isValid ? candidate : defaultFormat
    }

    func save(for deviceUUID: UUID) {
        let key = "NadirOutputFormat_\(deviceUUID.uuidString)"
        let payload: [String: Int] = [
            "width": Int(width),
            "height": Int(height),
            "pixelFormat": Int(pixelFormat),
            "frameDurationValue": Int(frameDuration.value),
            "frameDurationTimescale": Int(frameDuration.timescale),
        ]
        UserDefaults.standard.set(payload, forKey: key)
    }
}
