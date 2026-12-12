import AudioToolbox
import CoreMedia
import Foundation

/// Normalizes ReplayKit `audioApp` CMSampleBuffers (often Big-Endian Int16, Float32, or non-interleaved)
/// into 48,000 Hz Stereo Interleaved Signed 16-bit Little-Endian PCM bytes.
final class AudioProcessor {
    private static let targetRate: Double = 48_000.0

    private let lock = NSLock()
    private var resamplePhase: Double = 0.0
    private var prevFrame: (Float, Float) = (0.0, 0.0)

    private var callbacks: UInt64 = 0
    private var produced: UInt64 = 0
    private var failures: UInt64 = 0
    private var lastErrorCode: Int32 = 0
    private var lastSampleRate: Double = 0.0
    private var lastChannels: Int = 0
    private var lastBits: Int = 0
    private var lastFormatFlags: UInt32 = 0
    private var lastNumFrames: Int = 0
    private var peakAbs: Float = 0.0

    func takeDiagnosticSummary() -> String {
        lock.lock()
        let summary = String(
            format: "audio_cb=%llu ok=%llu err=%llu last_err=%d sr=%d ch=%d bits=%d flags=0x%X frames=%d peak=%.2f",
            callbacks,
            produced,
            failures,
            lastErrorCode,
            Int(lastSampleRate),
            lastChannels,
            lastBits,
            lastFormatFlags,
            lastNumFrames,
            peakAbs
        )
        peakAbs = 0.0
        lock.unlock()
        return summary
    }

    func process(sampleBuffer: CMSampleBuffer) -> (data: Data, ptsUs: UInt64)? {
        lock.lock()
        defer { lock.unlock() }

        callbacks += 1

        guard CMSampleBufferDataIsReady(sampleBuffer) else {
            failures += 1
            lastErrorCode = -4
            return nil
        }

        guard let fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(fmtDesc) else {
            failures += 1
            lastErrorCode = -1
            return nil
        }

        let asbd = asbdPtr.pointee
        guard asbd.mFormatID == kAudioFormatLinearPCM else {
            failures += 1
            lastErrorCode = -2
            return nil
        }

        let srcRate = asbd.mSampleRate > 0 ? asbd.mSampleRate : Self.targetRate
        let channels = max(1, Int(asbd.mChannelsPerFrame))
        let bits = Int(asbd.mBitsPerChannel)
        let bytesPerSample = max(1, bits / 8)
        let isFloat = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0
        let isBigEndian = (asbd.mFormatFlags & kAudioFormatFlagIsBigEndian) != 0
        let isSignedInt = (asbd.mFormatFlags & kAudioFormatFlagIsSignedInteger) != 0
        let isNonInterleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0

        let numFrames = CMSampleBufferGetNumSamples(sampleBuffer)
        lastSampleRate = srcRate
        lastChannels = channels
        lastBits = bits
        lastFormatFlags = asbd.mFormatFlags
        lastNumFrames = numFrames

        guard numFrames > 0 else {
            failures += 1
            lastErrorCode = -3
            return nil
        }

        var stereoFrames = [(Float, Float)]()
        stereoFrames.reserveCapacity(numFrames)
        var primaryStatus: OSStatus = noErr

        // Primary extraction path: two-step size query + explicit extended lifetime on CMBlockBuffer
        var neededSize: Int = 0
        let sizeStatus = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: &neededSize,
            bufferListOut: nil,
            bufferListSize: 0,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: 0,
            blockBufferOut: nil
        )
        if sizeStatus == noErr && neededSize > 0 {
            let allocBytes = max(neededSize, MemoryLayout<AudioBufferList>.size)
            let rawList = UnsafeMutableRawPointer.allocate(
                byteCount: allocBytes,
                alignment: MemoryLayout<AudioBufferList>.alignment
            )
            rawList.initializeMemory(as: UInt8.self, repeating: 0, count: allocBytes)
            defer { rawList.deallocate() }
            let ablPtr = rawList.bindMemory(to: AudioBufferList.self, capacity: 1)

            var blockBuffer: CMBlockBuffer?
            primaryStatus = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sampleBuffer,
                bufferListSizeNeededOut: nil,
                bufferListOut: ablPtr,
                bufferListSize: allocBytes,
                blockBufferAllocator: kCFAllocatorDefault,
                blockBufferMemoryAllocator: kCFAllocatorDefault,
                flags: 0,
                blockBufferOut: &blockBuffer
            )

            if primaryStatus == noErr {
                withExtendedLifetime(blockBuffer) {
                    let buffers = UnsafeMutableAudioBufferListPointer(ablPtr)
                    guard !buffers.isEmpty else { return }

                    if isNonInterleaved {
                        let bufL = buffers[0]
                        let bufR = buffers.count >= 2 ? buffers[1] : buffers[0]
                        guard let ptrL = bufL.mData, let ptrR = bufR.mData else { return }
                        let availL = Int(bufL.mDataByteSize) / bytesPerSample
                        let availR = Int(bufR.mDataByteSize) / bytesPerSample
                        let frames = min(numFrames, min(availL, availR))
                        for i in 0..<frames {
                            let l = readSample(
                                ptr: UnsafeRawPointer(ptrL),
                                byteOffset: i * bytesPerSample,
                                bits: bits,
                                isFloat: isFloat,
                                isSignedInt: isSignedInt,
                                isBigEndian: isBigEndian
                            )
                            let r = readSample(
                                ptr: UnsafeRawPointer(ptrR),
                                byteOffset: i * bytesPerSample,
                                bits: bits,
                                isFloat: isFloat,
                                isSignedInt: isSignedInt,
                                isBigEndian: isBigEndian
                            )
                            stereoFrames.append((l, r))
                        }
                    } else {
                        for buf in buffers {
                            guard let ptr = buf.mData, buf.mDataByteSize > 0 else { continue }
                            let chInBuf = max(1, buf.mNumberChannels > 0 ? Int(buf.mNumberChannels) : channels)
                            let frameStride = max(chInBuf * bytesPerSample, Int(asbd.mBytesPerFrame))
                            guard frameStride > 0 else { continue }
                            let framesInBuf = min(
                                max(0, numFrames - stereoFrames.count),
                                Int(buf.mDataByteSize) / frameStride
                            )
                            let rawPtr = UnsafeRawPointer(ptr)
                            for i in 0..<framesInBuf {
                                let baseOffset = i * frameStride
                                let l = readSample(
                                    ptr: rawPtr,
                                    byteOffset: baseOffset,
                                    bits: bits,
                                    isFloat: isFloat,
                                    isSignedInt: isSignedInt,
                                    isBigEndian: isBigEndian
                                )
                                let r = chInBuf >= 2
                                    ? readSample(
                                        ptr: rawPtr,
                                        byteOffset: baseOffset + bytesPerSample,
                                        bits: bits,
                                        isFloat: isFloat,
                                        isSignedInt: isSignedInt,
                                        isBigEndian: isBigEndian
                                    )
                                    : l
                                stereoFrames.append((l, r))
                            }
                        }
                    }
                }
            }
        } else {
            primaryStatus = sizeStatus
        }

        // Fallback path: copy raw bytes directly from CMBlockBuffer
        if stereoFrames.isEmpty, let dataBuffer = CMSampleBufferGetDataBuffer(sampleBuffer) {
            let totalBytes = CMBlockBufferGetDataLength(dataBuffer)
            if totalBytes > 0 {
                var rawBytes = [UInt8](repeating: 0, count: totalBytes)
                let copyStatus = rawBytes.withUnsafeMutableBytes { dst -> OSStatus in
                    guard let base = dst.baseAddress else { return -1 }
                    return CMBlockBufferCopyDataBytes(
                        dataBuffer,
                        atOffset: 0,
                        dataLength: totalBytes,
                        destination: base
                    )
                }
                if copyStatus == kCMBlockBufferNoErr {
                    rawBytes.withUnsafeBytes { buf in
                        guard let base = buf.baseAddress else { return }
                        if isNonInterleaved && channels >= 2 {
                            let planeBytes = totalBytes / channels
                            let planeFrames = min(numFrames, planeBytes / bytesPerSample)
                            for i in 0..<planeFrames {
                                let l = readSample(
                                    ptr: base,
                                    byteOffset: i * bytesPerSample,
                                    bits: bits,
                                    isFloat: isFloat,
                                    isSignedInt: isSignedInt,
                                    isBigEndian: isBigEndian
                                )
                                let r = readSample(
                                    ptr: base,
                                    byteOffset: planeBytes + i * bytesPerSample,
                                    bits: bits,
                                    isFloat: isFloat,
                                    isSignedInt: isSignedInt,
                                    isBigEndian: isBigEndian
                                )
                                stereoFrames.append((l, r))
                            }
                        } else {
                            let frameStride = max(channels * bytesPerSample, Int(asbd.mBytesPerFrame))
                            guard frameStride > 0 else { return }
                            let availFrames = min(numFrames, totalBytes / frameStride)
                            for i in 0..<availFrames {
                                let baseOffset = i * frameStride
                                let l = readSample(
                                    ptr: base,
                                    byteOffset: baseOffset,
                                    bits: bits,
                                    isFloat: isFloat,
                                    isSignedInt: isSignedInt,
                                    isBigEndian: isBigEndian
                                )
                                let r = channels >= 2
                                    ? readSample(
                                        ptr: base,
                                        byteOffset: baseOffset + bytesPerSample,
                                        bits: bits,
                                        isFloat: isFloat,
                                        isSignedInt: isSignedInt,
                                        isBigEndian: isBigEndian
                                    )
                                    : l
                                stereoFrames.append((l, r))
                            }
                        }
                    }
                }
            }
        }

        guard !stereoFrames.isEmpty else {
            failures += 1
            lastErrorCode = primaryStatus != noErr ? primaryStatus : -5
            return nil
        }

        for (l, r) in stereoFrames {
            let m = max(abs(l), abs(r))
            if m > peakAbs {
                peakAbs = m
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

        produced += 1
        lastErrorCode = 0
        return (out, ptsUs)
    }

    @inline(__always)
    private func readSample(
        ptr: UnsafeRawPointer,
        byteOffset: Int,
        bits: Int,
        isFloat: Bool,
        isSignedInt: Bool,
        isBigEndian: Bool
    ) -> Float {
        if isFloat && bits == 32 {
            let raw = ptr.loadUnaligned(fromByteOffset: byteOffset, as: UInt32.self)
            let bitsVal = isBigEndian ? UInt32(bigEndian: raw) : UInt32(littleEndian: raw)
            let val = Float(bitPattern: bitsVal)
            return val.isFinite ? val : 0.0
        } else if isFloat && bits == 64 {
            let raw = ptr.loadUnaligned(fromByteOffset: byteOffset, as: UInt64.self)
            let bitsVal = isBigEndian ? UInt64(bigEndian: raw) : UInt64(littleEndian: raw)
            let val = Float(Double(bitPattern: bitsVal))
            return val.isFinite ? val : 0.0
        } else if bits == 16 {
            let raw = ptr.loadUnaligned(fromByteOffset: byteOffset, as: UInt16.self)
            let hostU16 = isBigEndian ? UInt16(bigEndian: raw) : UInt16(littleEndian: raw)
            if isSignedInt {
                return Float(Int16(bitPattern: hostU16)) / 32768.0
            } else {
                return (Float(hostU16) - 32768.0) / 32768.0
            }
        } else if bits == 24 {
            let b0 = Int32(ptr.loadUnaligned(fromByteOffset: byteOffset, as: UInt8.self))
            let b1 = Int32(ptr.loadUnaligned(fromByteOffset: byteOffset + 1, as: UInt8.self))
            let b2 = Int32(ptr.loadUnaligned(fromByteOffset: byteOffset + 2, as: UInt8.self))
            let raw24 = isBigEndian
                ? ((b0 << 16) | (b1 << 8) | b2)
                : ((b2 << 16) | (b1 << 8) | b0)
            if isSignedInt {
                let signed24 = (raw24 << 8) >> 8
                return Float(Double(signed24) / 8_388_608.0)
            } else {
                return Float((Double(raw24) - 8_388_608.0) / 8_388_608.0)
            }
        } else if bits == 32 {
            let raw = ptr.loadUnaligned(fromByteOffset: byteOffset, as: UInt32.self)
            let hostU32 = isBigEndian ? UInt32(bigEndian: raw) : UInt32(littleEndian: raw)
            if isSignedInt {
                return Float(Double(Int32(bitPattern: hostU32)) / 2_147_483_648.0)
            } else {
                return Float((Double(hostU32) - 2_147_483_648.0) / 2_147_483_648.0)
            }
        } else if bits == 8 {
            let raw = ptr.loadUnaligned(fromByteOffset: byteOffset, as: UInt8.self)
            if isSignedInt {
                return Float(Int8(bitPattern: raw)) / 128.0
            } else {
                return (Float(raw) - 128.0) / 128.0
            }
        }
        return 0.0
    }

    @inline(__always)
    private func appendStereoLE(_ data: inout Data, l: Float, r: Float) {
        let cl = max(-1.0, min(1.0, l.isFinite ? l : 0.0))
        let cr = max(-1.0, min(1.0, r.isFinite ? r : 0.0))
        let il = Int16((cl * 32767.0).rounded()).littleEndian
        let ir = Int16((cr * 32767.0).rounded()).littleEndian
        withUnsafeBytes(of: il) { data.append(contentsOf: $0) }
        withUnsafeBytes(of: ir) { data.append(contentsOf: $0) }
    }
}
