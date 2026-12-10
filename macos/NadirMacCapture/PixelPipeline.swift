import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// Hardware-accelerated `VTPixelTransferSession` + `CVPixelBufferPool` scaler/converter.
/// Used both for zero-copy IOSurface NV12 virtual-camera downscaling and BGRA32 preview frames.
final class HardwarePixelScaler {
    private var transferSession: VTPixelTransferSession?
    private var pool: CVPixelBufferPool?
    private var poolWidth: Int = 0
    private var poolHeight: Int = 0
    private var poolPixelFormat: OSType = 0
    private var formatDescription: CMFormatDescription?

    init() {
        var session: VTPixelTransferSession?
        if VTPixelTransferSessionCreate(allocator: kCFAllocatorDefault, pixelTransferSessionOut: &session) == noErr,
            let s = session
        {
            VTSessionSetProperty(
                s,
                key: kVTPixelTransferPropertyKey_ScalingMode,
                value: kVTScalingMode_Letterbox
            )
            VTSessionSetProperty(
                s,
                key: kVTPixelTransferPropertyKey_RealTime,
                value: kCFBooleanTrue
            )
            transferSession = s
        }
    }

    deinit {
        if let s = transferSession {
            VTPixelTransferSessionInvalidate(s)
        }
    }

    /// Compute aspect-preserving target dimensions bounded by `maxSize` without upscaling.
    /// Rounded to even integers when `requireEven` is true (required for NV12 / 4:2:0).
    static func fitSize(
        srcWidth: Int,
        srcHeight: Int,
        maxWidth: Int,
        maxHeight: Int,
        requireEven: Bool
    ) -> (Int, Int) {
        guard srcWidth > 0, srcHeight > 0 else { return (srcWidth, srcHeight) }
        if srcWidth <= maxWidth && srcHeight <= maxHeight {
            return (srcWidth, srcHeight)
        }
        let scale = min(Double(maxWidth) / Double(srcWidth), Double(maxHeight) / Double(srcHeight))
        var dstW = max(2, min(maxWidth, Int((Double(srcWidth) * scale).rounded())))
        var dstH = max(2, min(maxHeight, Int((Double(srcHeight) * scale).rounded())))
        if requireEven {
            dstW = max(2, (dstW / 2) * 2)
            dstH = max(2, (dstH / 2) * 2)
        }
        return (dstW, dstH)
    }

    private func ensurePool(width: Int, height: Int, pixelFormat: OSType) -> CVPixelBufferPool? {
        if let existing = pool, poolWidth == width, poolHeight == height, poolPixelFormat == pixelFormat {
            return existing
        }
        let attrs: NSDictionary = [
            kCVPixelBufferWidthKey: width,
            kCVPixelBufferHeightKey: height,
            kCVPixelBufferPixelFormatTypeKey: pixelFormat,
            kCVPixelBufferIOSurfacePropertiesKey: [CFString: CFTypeRef](),
        ]
        var newPool: CVPixelBufferPool?
        guard CVPixelBufferPoolCreate(kCFAllocatorDefault, nil, attrs, &newPool) == kCVReturnSuccess,
            let created = newPool
        else {
            return nil
        }
        pool = created
        poolWidth = width
        poolHeight = height
        poolPixelFormat = pixelFormat
        formatDescription = nil
        return created
    }

    func transfer(
        source: CVPixelBuffer,
        targetWidth: Int,
        targetHeight: Int,
        targetPixelFormat: OSType
    ) -> CVPixelBuffer? {
        guard let session = transferSession,
            let activePool = ensurePool(width: targetWidth, height: targetHeight, pixelFormat: targetPixelFormat)
        else { return nil }

        var dstBuffer: CVPixelBuffer?
        guard CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, activePool, &dstBuffer) == kCVReturnSuccess,
            let dst = dstBuffer
        else {
            return nil
        }

        let status = VTPixelTransferSessionTransferImage(session, from: source, to: dst)
        return status == noErr ? dst : nil
    }

    /// Wrap a `CVPixelBuffer` into a `CMSampleBuffer` stamped with exact `pts` and `duration`.
    func wrapSampleBuffer(
        pixelBuffer: CVPixelBuffer,
        pts: CMTime,
        duration: CMTime
    ) -> CMSampleBuffer? {
        let w = CVPixelBufferGetWidth(pixelBuffer)
        let h = CVPixelBufferGetHeight(pixelBuffer)
        let pf = CVPixelBufferGetPixelFormatType(pixelBuffer)

        if formatDescription == nil
            || CMVideoFormatDescriptionGetDimensions(formatDescription!).width != Int32(w)
            || CMVideoFormatDescriptionGetDimensions(formatDescription!).height != Int32(h)
            || CMFormatDescriptionGetMediaSubType(formatDescription!) != pf
        {
            var desc: CMFormatDescription?
            guard CMVideoFormatDescriptionCreateForImageBuffer(
                allocator: kCFAllocatorDefault,
                imageBuffer: pixelBuffer,
                formatDescriptionOut: &desc
            ) == noErr, let created = desc else {
                return nil
            }
            formatDescription = created
        }

        guard let desc = formatDescription else { return nil }
        var timing = CMSampleTimingInfo(
            duration: duration,
            presentationTimeStamp: pts,
            decodeTimeStamp: .invalid
        )
        var sb: CMSampleBuffer?
        let status = CMSampleBufferCreateForImageBuffer(
            allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuffer,
            dataReady: true,
            makeDataReadyCallback: nil,
            refcon: nil,
            formatDescription: desc,
            sampleTiming: &timing,
            sampleBufferOut: &sb
        )
        return status == noErr ? sb : nil
    }

    /// Copy a packed BGRA32 `CVPixelBuffer` (stripping any row alignment padding) into `Data`.
    static func copyPackedBGRA(from pixelBuffer: CVPixelBuffer) -> Data? {
        guard CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly) == kCVReturnSuccess else {
            return nil
        }
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }

        guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else { return nil }
        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        let stride = CVPixelBufferGetBytesPerRow(pixelBuffer)
        let rowBytes = width * 4
        guard stride >= rowBytes, width > 0, height > 0 else { return nil }

        if stride == rowBytes {
            return Data(bytes: base, count: rowBytes * height)
        }
        var packed = Data(count: rowBytes * height)
        packed.withUnsafeMutableBytes { dstRaw in
            guard let dstBase = dstRaw.baseAddress else { return }
            for y in 0..<height {
                memcpy(dstBase.advanced(by: y * rowBytes), base.advanced(by: y * stride), rowBytes)
            }
        }
        return packed
    }
}
