import AudioToolbox
import CoreMedia
import Foundation

/// Normalizes ReplayKit `audioApp` CMSampleBuffers (often Big-Endian Int16, Float32, or non-interleaved)
/// into 48,000 Hz Stereo Interleaved Signed 16-bit Little-Endian PCM bytes.
final class AudioProcessor {
    private static let targetRate: Double = 48_000.0
    private var resamplePhase: Double = 0.0
    private var prevFrame: (Float, Float) = (0.0, 0.0)

    func process(sampleBuffer: CMSampleBuffer) -> (data: Data, ptsUs: UInt64)? {
        guard let fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(fmtDesc) else {
            return nil
        }
        let asbd = asbdPtr.pointee
        guard asbd.mFormatID == kAudioFormatLinearPCM else { return nil }

        let srcRate = asbd.mSampleRate > 0 ? asbd.mSampleRate : Self.targetRate
        let channels = max(1, Int(asbd.mChannelsPerFrame))
        let bits = Int(asbd.mBitsPerChannel)
        let isFloat = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0
        let isBigEndian = (asbd.mFormatFlags & kAudioFormatFlagIsBigEndian) != 0
        let isNonInterleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0

        let numFrames = CMSampleBufferGetNumSamples(sampleBuffer)
        guard numFrames > 0 else { return nil }

        var blockBuffer: CMBlockBuffer?
        let bufListSize = MemoryLayout<AudioBufferList>.size + max(0, channels - 1) * MemoryLayout<AudioBuffer>.size
        let rawList = UnsafeMutableRawPointer.allocate(
            byteCount: bufListSize,
            alignment: MemoryLayout<AudioBufferList>.alignment
        )
        defer { rawList.deallocate() }
        let ablPtr = rawList.bindMemory(to: AudioBufferList.self, capacity: 1)

        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: nil,
            bufferListOut: ablPtr,
            bufferListSize: bufListSize,
            blockBufferAllocator: kCFAllocatorDefault,
            blockBufferMemoryAllocator: kCFAllocatorDefault,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            blockBufferOut: &blockBuffer
        )
        guard status == noErr else { return nil }

        let buffers = UnsafeMutableAudioBufferListPointer(ablPtr)
        guard !buffers.isEmpty else { return nil }

        var stereoFrames = [(Float, Float)]()
        stereoFrames.reserveCapacity(numFrames)

        if isNonInterleaved {
            let bufL = buffers[0]
            let bufR = buffers.count >= 2 ? buffers[1] : buffers[0]
            guard let ptrL = bufL.mData, let ptrR = bufR.mData else { return nil }
            for i in 0..<numFrames {
                let l = readSample(ptr: ptrL, index: i, bits: bits, isFloat: isFloat, isBigEndian: isBigEndian)
                let r = readSample(ptr: ptrR, index: i, bits: bits, isFloat: isFloat, isBigEndian: isBigEndian)
                stereoFrames.append((l, r))
            }
        } else {
            guard let ptr = buffers[0].mData else { return nil }
            for i in 0..<numFrames {
                let base = i * channels
                let l = readSample(ptr: ptr, index: base, bits: bits, isFloat: isFloat, isBigEndian: isBigEndian)
                let r = channels >= 2
                    ? readSample(ptr: ptr, index: base + 1, bits: bits, isFloat: isFloat, isBigEndian: isBigEndian)
                    : l
                stereoFrames.append((l, r))
            }
        }

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsSec = CMTimeGetSeconds(pts)
        let ptsUs: UInt64 = ptsSec.isFinite && ptsSec >= 0 ? UInt64(ptsSec * 1_000_000.0) : 0

        var out = Data()
        if abs(srcRate - Self.targetRate) < 1.0 {
            out.reserveCapacity(stereoFrames.count * 4)
            for (l, r) in stereoFrames {
                appendStereoLE(&out, l: l, r: r)
            }
        } else {
            let step = srcRate / Self.targetRate
            var pos = resamplePhase
            let count = Double(stereoFrames.count)
            out.reserveCapacity(Int(count / step + 4) * 4)
            while pos < count {
                let idx = Int(floor(pos))
                let frac = Float(pos - Double(idx))
                let s0 = idx < 0 ? prevFrame : stereoFrames[idx]
                let s1 = (idx + 1) >= stereoFrames.count ? stereoFrames[stereoFrames.count - 1] : stereoFrames[idx + 1]
                let l = s0.0 + (s1.0 - s0.0) * frac
                let r = s0.1 + (s1.1 - s0.1) * frac
                appendStereoLE(&out, l: l, r: r)
                pos += step
            }
            resamplePhase = pos - count
        }

        if let last = stereoFrames.last {
            prevFrame = last
        }

        return (out, ptsUs)
    }

    @inline(__always)
    private func readSample(
        ptr: UnsafeMutableRawPointer,
        index: Int,
        bits: Int,
        isFloat: Bool,
        isBigEndian: Bool
    ) -> Float {
        if isFloat && bits == 32 {
            let raw = ptr.loadUnaligned(fromByteOffset: index * 4, as: UInt32.self)
            let bitsVal = isBigEndian ? UInt32(bigEndian: raw) : UInt32(littleEndian: raw)
            return Float(bitPattern: bitsVal)
        } else if bits == 16 {
            let raw = ptr.loadUnaligned(fromByteOffset: index * 2, as: UInt16.self)
            let hostU16 = isBigEndian ? UInt16(bigEndian: raw) : UInt16(littleEndian: raw)
            let signed = Int16(bitPattern: hostU16)
            return Float(signed) / 32768.0
        } else if bits == 32 {
            let raw = ptr.loadUnaligned(fromByteOffset: index * 4, as: UInt32.self)
            let hostU32 = isBigEndian ? UInt32(bigEndian: raw) : UInt32(littleEndian: raw)
            let signed = Int32(bitPattern: hostU32)
            return Float(Double(signed) / 2147483648.0)
        }
        return 0.0
    }

    @inline(__always)
    private func appendStereoLE(_ data: inout Data, l: Float, r: Float) {
        let cl = max(-1.0, min(1.0, l))
        let cr = max(-1.0, min(1.0, r))
        let il = Int16((cl * 32767.0).rounded()).littleEndian
        let ir = Int16((cr * 32767.0).rounded()).littleEndian
        withUnsafeBytes(of: il) { data.append(contentsOf: $0) }
        withUnsafeBytes(of: ir) { data.append(contentsOf: $0) }
    }
}
