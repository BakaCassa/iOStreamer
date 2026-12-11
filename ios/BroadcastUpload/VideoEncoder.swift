import CoreMedia
import CoreVideo
import Foundation
import ImageIO
import ReplayKit
import VideoToolbox

final class VideoEncoder {
    typealias OutputCallback = (_ annexB: Data, _ ptsUs: UInt64, _ isKeyframe: Bool, _ rotation: IOSTProtocol.Rotation) -> Void

    private let queue = DispatchQueue(label: "com.iostreamer.videoencoder")
    private var session: VTCompressionSession?
    private var codec: IOSTProtocol.VideoCodec = .h264
    private var bitrateBps: UInt32 = 25_000_000
    private var targetFps: UInt8 = 60
    private var maxLongEdge: UInt32 = 0

    private var encodedWidth: Int32 = 0
    private var encodedHeight: Int32 = 0
    private var forceNextKeyframe = true
    private let outputCallback: OutputCallback

    init(outputCallback: @escaping OutputCallback) {
        self.outputCallback = outputCallback
    }

    deinit {
        invalidateSession()
    }

    func updateConfig(_ cfg: IOSTProtocol.ConfigUpdate) {
        queue.async { [weak self] in
            guard let self = self else { return }
            let needsRecreate = self.codec != cfg.videoCodec || self.maxLongEdge != cfg.maxLongEdge
            self.codec = cfg.videoCodec
            self.bitrateBps = cfg.bitrateBps
            self.targetFps = max(15, cfg.targetFps)
            self.maxLongEdge = cfg.maxLongEdge

            if needsRecreate {
                self.invalidateSession()
                self.forceNextKeyframe = true
            } else if let session = self.session {
                self.applyRuntimeProperties(to: session)
            }
        }
    }

    func requestKeyframe() {
        queue.async { [weak self] in
            self?.forceNextKeyframe = true
        }
    }

    func encode(sampleBuffer: CMSampleBuffer) {
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsSeconds = CMTimeGetSeconds(pts)
        let ptsUs: UInt64 = ptsSeconds.isFinite && ptsSeconds >= 0 ? UInt64(ptsSeconds * 1_000_000.0) : 0
        let rotation = Self.extractRotation(from: sampleBuffer)

        queue.async { [weak self] in
            self?.encodeOnQueue(pixelBuffer: pixelBuffer, pts: pts, ptsUs: ptsUs, rotation: rotation)
        }
    }

    func stop() {
        queue.sync {
            invalidateSession()
        }
    }

    private func encodeOnQueue(
        pixelBuffer: CVPixelBuffer,
        pts: CMTime,
        ptsUs: UInt64,
        rotation: IOSTProtocol.Rotation
    ) {
        let srcW = CVPixelBufferGetWidth(pixelBuffer)
        let srcH = CVPixelBufferGetHeight(pixelBuffer)
        guard srcW > 0, srcH > 0 else { return }

        let (dstW, dstH) = computeTargetSize(srcW: srcW, srcH: srcH, maxLongEdge: Int(maxLongEdge))

        if session == nil || encodedWidth != Int32(dstW) || encodedHeight != Int32(dstH) {
            if !createSession(width: Int32(dstW), height: Int32(dstH)) {
                return
            }
        }

        guard let session = session else { return }

        var frameProps: CFDictionary?
        if forceNextKeyframe {
            frameProps = [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary
            forceNextKeyframe = false
        }

        let box = Unmanaged.passRetained(FrameContext(ptsUs: ptsUs, rotation: rotation, owner: self)).toOpaque()
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: pts,
            duration: CMTime(value: 1, timescale: CMTimeScale(targetFps)),
            frameProperties: frameProps,
            sourceFrameRefcon: box,
            infoFlagsOut: nil
        )
        if status != noErr {
            Unmanaged<FrameContext>.fromOpaque(box).release()
            invalidateSession()
            forceNextKeyframe = true
        }
    }

    private func computeTargetSize(srcW: Int, srcH: Int, maxLongEdge: Int) -> (Int, Int) {
        var w = srcW
        var h = srcH
        if maxLongEdge > 0 {
            let longSide = max(srcW, srcH)
            if longSide > maxLongEdge {
                let scale = Double(maxLongEdge) / Double(longSide)
                w = Int((Double(srcW) * scale).rounded())
                h = Int((Double(srcH) * scale).rounded())
            }
        }
        // VideoToolbox requires even dimensions
        return (max(2, w & ~1), max(2, h & ~1))
    }

    private func createSession(width: Int32, height: Int32) -> Bool {
        invalidateSession()

        let vtCodec: CMVideoCodecType = (codec == .hevc) ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        var newSession: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: width,
            height: height,
            codecType: vtCodec,
            encoderSpecification: nil,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: vtOutputCallback,
            refcon: nil,
            compressionSessionOut: &newSession
        )
        guard status == noErr, let created = newSession else {
            return false
        }

        VTSessionSetProperty(created, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(created, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(created, key: kVTCompressionPropertyKey_ColorPrimaries, value: kCVImageBufferColorPrimaries_ITU_R_709_2)
        VTSessionSetProperty(created, key: kVTCompressionPropertyKey_TransferFunction, value: kCVImageBufferTransferFunction_ITU_R_709_2)
        VTSessionSetProperty(created, key: kVTCompressionPropertyKey_YCbCrMatrix, value: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        if codec == .hevc {
            VTSessionSetProperty(created, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_HEVC_Main_AutoLevel)
        } else {
            VTSessionSetProperty(created, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_High_AutoLevel)
        }

        applyRuntimeProperties(to: created)
        VTCompressionSessionPrepareToEncodeFrames(created)

        self.session = created
        self.encodedWidth = width
        self.encodedHeight = height
        self.forceNextKeyframe = true
        return true
    }

    private func applyRuntimeProperties(to session: VTCompressionSession) {
        let br = NSNumber(value: bitrateBps)
        let fps = NSNumber(value: targetFps)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: br)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: fps)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: fps)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, value: NSNumber(value: 1.0))
    }

    private func invalidateSession() {
        if let session = session {
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(session)
            self.session = nil
        }
        encodedWidth = 0
        encodedHeight = 0
    }

    private static func extractRotation(from sampleBuffer: CMSampleBuffer) -> IOSTProtocol.Rotation {
        guard let attachment = CMGetAttachment(
            sampleBuffer,
            key: RPVideoSampleOrientationKey as CFString,
            attachmentModeOut: nil
        ) as? NSNumber else {
            return .deg0
        }
        switch CGImagePropertyOrientation(rawValue: attachment.uint32Value) {
        case .right:
            return .deg90
        case .down:
            return .deg180
        case .left:
            return .deg270
        default:
            return .deg0
        }
    }

    fileprivate func handleEncodedSample(
        status: OSStatus,
        sampleBuffer: CMSampleBuffer?,
        ctx: FrameContext
    ) {
        guard status == noErr, let sampleBuffer = sampleBuffer else { return }

        var isKeyframe = false
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[CFString: Any]],
           let first = attachments.first {
            let notSync = (first[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false
            isKeyframe = !notSync
        } else {
            isKeyframe = true
        }

        var annexB = Data()
        let startCode: [UInt8] = [0x00, 0x00, 0x00, 0x01]

        // Prepend parameter sets (VPS/SPS/PPS) to every keyframe so receiver decodes immediately
        if isKeyframe, let fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer) {
            if codec == .hevc {
                var paramCount = 0
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmtDesc, parameterSetIndex: 0, parameterSetPointerOut: nil,
                    parameterSetSizeOut: nil, parameterSetCountOut: &paramCount, nalUnitHeaderLengthOut: nil
                )
                for idx in 0..<paramCount {
                    var ptr: UnsafePointer<UInt8>?
                    var size = 0
                    if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        fmtDesc, parameterSetIndex: idx, parameterSetPointerOut: &ptr,
                        parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                    ) == noErr, let ptr = ptr, size > 0 {
                        annexB.append(contentsOf: startCode)
                        annexB.append(ptr, count: size)
                    }
                }
            } else {
                var paramCount = 0
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmtDesc, parameterSetIndex: 0, parameterSetPointerOut: nil,
                    parameterSetSizeOut: nil, parameterSetCountOut: &paramCount, nalUnitHeaderLengthOut: nil
                )
                for idx in 0..<paramCount {
                    var ptr: UnsafePointer<UInt8>?
                    var size = 0
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmtDesc, parameterSetIndex: idx, parameterSetPointerOut: &ptr,
                        parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                    ) == noErr, let ptr = ptr, size > 0 {
                        annexB.append(contentsOf: startCode)
                        annexB.append(ptr, count: size)
                    }
                }
            }
        }

        guard let blockBuffer = CMSampleBufferGetDataBuffer(sampleBuffer) else { return }
        let totalLength = CMBlockBufferGetDataLength(blockBuffer)
        guard totalLength > 0 else { return }

        var copiedData: Data?
        var dataPointer: UnsafeMutablePointer<Int8>?
        if CMBlockBufferIsRangeContiguous(blockBuffer, atOffset: 0, length: totalLength) {
            let blockStatus = CMBlockBufferGetDataPointer(
                blockBuffer,
                atOffset: 0,
                lengthAtOffsetOut: nil,
                totalLengthOut: nil,
                dataPointerOut: &dataPointer
            )
            if blockStatus != kCMBlockBufferNoErr {
                dataPointer = nil
            }
        }
        if dataPointer == nil {
            var tmp = Data(count: totalLength)
            let copyStatus = tmp.withUnsafeMutableBytes { raw -> OSStatus in
                guard let dst = raw.baseAddress else { return -1 }
                return CMBlockBufferCopyDataBytes(blockBuffer, atOffset: 0, dataLength: totalLength, destination: dst)
            }
            guard copyStatus == kCMBlockBufferNoErr else { return }
            copiedData = tmp
        }

        let parseBytes: (UnsafePointer<UInt8>) -> Void = { baseU8 in
            var offset = 0
            while offset + 4 <= totalLength {
                var naluLenBE: UInt32 = 0
                memcpy(&naluLenBE, baseU8.advanced(by: offset), 4)
                let naluLen = Int(UInt32(bigEndian: naluLenBE))
                offset += 4
                if naluLen <= 0 || offset + naluLen > totalLength {
                    break
                }
                annexB.append(contentsOf: startCode)
                annexB.append(baseU8.advanced(by: offset), count: naluLen)
                offset += naluLen
            }
        }

        if let ptr = dataPointer {
            parseBytes(UnsafeRawPointer(ptr).assumingMemoryBound(to: UInt8.self))
        } else if let data = copiedData {
            data.withUnsafeBytes { raw in
                if let ptr = raw.baseAddress?.assumingMemoryBound(to: UInt8.self) {
                    parseBytes(ptr)
                }
            }
        }

        if !annexB.isEmpty {
            outputCallback(annexB, ctx.ptsUs, isKeyframe, ctx.rotation)
        }
    }
}

private final class FrameContext {
    let ptsUs: UInt64
    let rotation: IOSTProtocol.Rotation
    weak var owner: VideoEncoder?

    init(ptsUs: UInt64, rotation: IOSTProtocol.Rotation, owner: VideoEncoder) {
        self.ptsUs = ptsUs
        self.rotation = rotation
        self.owner = owner
    }
}

private func vtOutputCallback(
    outputCallbackRefCon: UnsafeMutableRawPointer?,
    sourceFrameRefCon: UnsafeMutableRawPointer?,
    status: OSStatus,
    infoFlags: VTEncodeInfoFlags,
    sampleBuffer: CMSampleBuffer?
) {
    guard let refCon = sourceFrameRefCon else { return }
    let ctx = Unmanaged<FrameContext>.fromOpaque(refCon).takeRetainedValue()
    ctx.owner?.handleEncodedSample(status: status, sampleBuffer: sampleBuffer, ctx: ctx)
}
