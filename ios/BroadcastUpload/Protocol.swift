import Foundation

enum IOSTProtocol {
    static let magic: [UInt8] = [0x49, 0x4F, 0x53, 0x54] // "IOST"
    static let headerSize = 20
    static let defaultPort: UInt16 = 48260

    enum MsgType: UInt8 {
        case hello = 1
        case videoAccessUnit = 2
        case audioPcm = 3
        case ping = 4
        case configUpdate = 5
        case requestKeyframe = 6
    }

    enum VideoCodec: UInt8 {
        case h264 = 1
        case hevc = 2
    }

    enum Rotation: UInt8 {
        case deg0 = 0
        case deg90 = 1
        case deg180 = 2
        case deg270 = 3
    }

    struct ConfigUpdate {
        var videoCodec: VideoCodec
        var targetFps: UInt8
        var bitrateBps: UInt32
        var maxLongEdge: UInt32

        static func decode(from data: Data) -> ConfigUpdate? {
            guard data.count >= 16 else { return nil }
            return data.withUnsafeBytes { raw -> ConfigUpdate? in
                guard let base = raw.baseAddress else { return nil }
                let codecByte = base.load(fromByteOffset: 0, as: UInt8.self)
                guard let codec = VideoCodec(rawValue: codecByte) else { return nil }
                let fps = base.load(fromByteOffset: 1, as: UInt8.self)
                let bitrate = UInt32(littleEndian: base.loadUnaligned(fromByteOffset: 4, as: UInt32.self))
                let maxEdge = UInt32(littleEndian: base.loadUnaligned(fromByteOffset: 8, as: UInt32.self))
                return ConfigUpdate(
                    videoCodec: codec,
                    targetFps: fps == 0 ? 60 : fps,
                    bitrateBps: bitrate == 0 ? 25_000_000 : bitrate,
                    maxLongEdge: maxEdge
                )
            }
        }
    }

    static func encodeHeader(
        msgType: MsgType,
        flags: UInt8,
        ptsUs: UInt64,
        payloadLen: UInt32
    ) -> Data {
        var header = Data(count: headerSize)
        header.withUnsafeMutableBytes { raw in
            guard let base = raw.baseAddress else { return }
            base.storeBytes(of: magic[0], toByteOffset: 0, as: UInt8.self)
            base.storeBytes(of: magic[1], toByteOffset: 1, as: UInt8.self)
            base.storeBytes(of: magic[2], toByteOffset: 2, as: UInt8.self)
            base.storeBytes(of: magic[3], toByteOffset: 3, as: UInt8.self)
            base.storeBytes(of: msgType.rawValue, toByteOffset: 4, as: UInt8.self)
            base.storeBytes(of: flags, toByteOffset: 5, as: UInt8.self)
            base.storeBytes(of: UInt16(0), toByteOffset: 6, as: UInt16.self)
            base.storeBytes(of: ptsUs.littleEndian, toByteOffset: 8, as: UInt64.self)
            base.storeBytes(of: payloadLen.littleEndian, toByteOffset: 16, as: UInt32.self)
        }
        return header
    }

    static func encodeHello(
        codec: VideoCodec,
        width: UInt32,
        height: UInt32,
        sampleRate: UInt32 = 48000,
        channels: UInt8 = 2,
        bits: UInt8 = 16
    ) -> Data {
        var payload = Data(count: 16)
        payload.withUnsafeMutableBytes { raw in
            guard let base = raw.baseAddress else { return }
            base.storeBytes(of: codec.rawValue, toByteOffset: 0, as: UInt8.self)
            base.storeBytes(of: channels, toByteOffset: 1, as: UInt8.self)
            base.storeBytes(of: bits, toByteOffset: 2, as: UInt8.self)
            base.storeBytes(of: UInt8(0), toByteOffset: 3, as: UInt8.self)
            base.storeBytes(of: width.littleEndian, toByteOffset: 4, as: UInt32.self)
            base.storeBytes(of: height.littleEndian, toByteOffset: 8, as: UInt32.self)
            base.storeBytes(of: sampleRate.littleEndian, toByteOffset: 12, as: UInt32.self)
        }
        return payload
    }

    static func makeVideoFlags(isKeyframe: Bool, rotation: Rotation) -> UInt8 {
        let kf: UInt8 = isKeyframe ? 0x01 : 0x00
        return kf | ((rotation.rawValue & 0x03) << 1)
    }
}
