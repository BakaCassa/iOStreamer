import Darwin
import Foundation

final class UsbStreamServer {
    struct OutgoingPacket {
        let msgType: IOSTProtocol.MsgType
        let flags: UInt8
        let ptsUs: UInt64
        let payload: Data
        let isKeyframe: Bool
    }

    var onConfigUpdate: ((IOSTProtocol.ConfigUpdate) -> Void)?
    var onRequestKeyframe: (() -> Void)?

    private let port: UInt16
    private var listenFd: Int32 = -1
    private var clientFd: Int32 = -1
    private let fdLock = NSLock()
    private var running = false

    private let queueLock = NSLock()
    private let queueSem = DispatchSemaphore(value: 0)
    private var controlQueue = [OutgoingPacket]()
    private var videoQueue = [OutgoingPacket]()
    private var audioQueue = [OutgoingPacket]()

    private var currentCodec: IOSTProtocol.VideoCodec = .h264
    private var currentWidth: UInt32 = 1280
    private var currentHeight: UInt32 = 720

    init(port: UInt16 = IOSTProtocol.defaultPort) {
        self.port = port
    }

    deinit {
        stop()
    }

    func updateVideoMeta(codec: IOSTProtocol.VideoCodec, width: UInt32, height: UInt32) {
        queueLock.lock()
        currentCodec = codec
        currentWidth = width
        currentHeight = height
        queueLock.unlock()
    }

    func start() {
        fdLock.lock()
        guard !running else {
            fdLock.unlock()
            return
        }
        running = true

        let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        if fd < 0 {
            running = false
            fdLock.unlock()
            return
        }

        var yes: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr = in_addr(s_addr: INADDR_ANY.bigEndian)

        let bindRes = withUnsafePointer(to: &addr) { ptr -> Int32 in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { saPtr in
                Darwin.bind(fd, saPtr, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        if bindRes != 0 || Darwin.listen(fd, 4) != 0 {
            Darwin.close(fd)
            running = false
            fdLock.unlock()
            return
        }
        listenFd = fd
        fdLock.unlock()

        Thread.detachNewThread { [weak self] in
            self?.acceptLoop()
        }
        Thread.detachNewThread { [weak self] in
            self?.sendLoop()
        }
    }

    func stop() {
        fdLock.lock()
        running = false
        if clientFd >= 0 {
            Darwin.shutdown(clientFd, SHUT_RDWR)
            Darwin.close(clientFd)
            clientFd = -1
        }
        if listenFd >= 0 {
            Darwin.shutdown(listenFd, SHUT_RDWR)
            Darwin.close(listenFd)
            listenFd = -1
        }
        fdLock.unlock()
        queueSem.signal()
    }

    func enqueueVideo(data: Data, ptsUs: UInt64, isKeyframe: Bool, rotation: IOSTProtocol.Rotation) {
        guard hasClient() else { return }
        let pkt = OutgoingPacket(
            msgType: .videoAccessUnit,
            flags: IOSTProtocol.makeVideoFlags(isKeyframe: isKeyframe, rotation: rotation),
            ptsUs: ptsUs,
            payload: data,
            isKeyframe: isKeyframe
        )
        queueLock.lock()
        // Keep queue strictly bounded (<4 frames) so extension RAM stays well below 50MB Jetsam cap
        if videoQueue.count >= 4 {
            if !isKeyframe {
                queueLock.unlock()
                return
            }
            videoQueue.removeAll(keepingCapacity: true)
        }
        videoQueue.append(pkt)
        queueLock.unlock()
        queueSem.signal()
    }

    func enqueueAudio(data: Data, ptsUs: UInt64) {
        guard hasClient() else { return }
        let pkt = OutgoingPacket(
            msgType: .audioPcm,
            flags: 0,
            ptsUs: ptsUs,
            payload: data,
            isKeyframe: false
        )
        queueLock.lock()
        if audioQueue.count >= 24 {
            audioQueue.removeFirst(audioQueue.count - 12)
        }
        audioQueue.append(pkt)
        queueLock.unlock()
        queueSem.signal()
    }

    func enqueuePing(payload: Data) {
        guard hasClient() else { return }
        let pkt = OutgoingPacket(
            msgType: .ping,
            flags: 0,
            ptsUs: 0,
            payload: payload,
            isKeyframe: false
        )
        queueLock.lock()
        if controlQueue.count < 8 {
            controlQueue.append(pkt)
        }
        queueLock.unlock()
        queueSem.signal()
    }

    private func hasClient() -> Bool {
        fdLock.lock()
        let active = clientFd >= 0
        fdLock.unlock()
        return active
    }

    private func acceptLoop() {
        while true {
            fdLock.lock()
            let isRunning = running
            let lfd = listenFd
            fdLock.unlock()
            if !isRunning || lfd < 0 { break }

            var clientAddr = sockaddr_in()
            var len = socklen_t(MemoryLayout<sockaddr_in>.size)
            let cfd = withUnsafeMutablePointer(to: &clientAddr) { ptr -> Int32 in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { saPtr in
                    Darwin.accept(lfd, saPtr, &len)
                }
            }
            if cfd < 0 {
                if errno == EINTR { continue }
                break
            }

            var yes: Int32 = 1
            setsockopt(cfd, IPPROTO_TCP, TCP_NODELAY, &yes, socklen_t(MemoryLayout<Int32>.size))
            setsockopt(cfd, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size))

            queueLock.lock()
            controlQueue.removeAll(keepingCapacity: true)
            videoQueue.removeAll(keepingCapacity: true)
            audioQueue.removeAll(keepingCapacity: true)
            let hello = IOSTProtocol.encodeHello(
                codec: currentCodec,
                width: currentWidth,
                height: currentHeight
            )
            controlQueue.append(OutgoingPacket(
                msgType: .hello,
                flags: 0,
                ptsUs: 0,
                payload: hello,
                isKeyframe: false
            ))
            queueLock.unlock()

            fdLock.lock()
            if clientFd >= 0 {
                Darwin.shutdown(clientFd, SHUT_RDWR)
                Darwin.close(clientFd)
            }
            clientFd = cfd
            fdLock.unlock()

            queueSem.signal()
            onRequestKeyframe?()

            Thread.detachNewThread { [weak self] in
                self?.recvLoop(fd: cfd)
            }
        }
    }

    private func recvLoop(fd: Int32) {
        var hdr = Data(count: IOSTProtocol.headerSize)
        while true {
            if !readExact(fd: fd, into: &hdr, count: IOSTProtocol.headerSize) {
                break
            }
            let validMagic = hdr[0] == IOSTProtocol.magic[0]
                && hdr[1] == IOSTProtocol.magic[1]
                && hdr[2] == IOSTProtocol.magic[2]
                && hdr[3] == IOSTProtocol.magic[3]
            guard validMagic else { break }

            let msgTypeRaw = hdr[4]
            let payloadLen = hdr.withUnsafeBytes { raw -> UInt32 in
                UInt32(littleEndian: raw.baseAddress!.loadUnaligned(fromByteOffset: 16, as: UInt32.self))
            }
            if payloadLen > 1024 * 1024 { break }

            var payload = Data(count: Int(payloadLen))
            if payloadLen > 0 && !readExact(fd: fd, into: &payload, count: Int(payloadLen)) {
                break
            }

            if msgTypeRaw == IOSTProtocol.MsgType.configUpdate.rawValue,
               let cfg = IOSTProtocol.ConfigUpdate.decode(from: payload) {
                queueLock.lock()
                currentCodec = cfg.videoCodec
                let updatedHello = IOSTProtocol.encodeHello(
                    codec: currentCodec,
                    width: currentWidth,
                    height: currentHeight
                )
                controlQueue.append(OutgoingPacket(
                    msgType: .hello,
                    flags: 0,
                    ptsUs: 0,
                    payload: updatedHello,
                    isKeyframe: false
                ))
                queueLock.unlock()
                queueSem.signal()
                onConfigUpdate?(cfg)
            } else if msgTypeRaw == IOSTProtocol.MsgType.requestKeyframe.rawValue {
                onRequestKeyframe?()
            }
        }

        fdLock.lock()
        if clientFd == fd {
            Darwin.close(fd)
            clientFd = -1
        }
        fdLock.unlock()
    }

    private func sendLoop() {
        while true {
            queueSem.wait()
            fdLock.lock()
            let isRunning = running
            let cfd = clientFd
            fdLock.unlock()
            if !isRunning { break }
            if cfd < 0 { continue }

            while true {
                queueLock.lock()
                let nextPkt: OutgoingPacket?
                if !controlQueue.isEmpty {
                    nextPkt = controlQueue.removeFirst()
                } else if !audioQueue.isEmpty {
                    nextPkt = audioQueue.removeFirst()
                } else if !videoQueue.isEmpty {
                    nextPkt = videoQueue.removeFirst()
                } else {
                    nextPkt = nil
                }
                queueLock.unlock()

                guard let pkt = nextPkt else { break }
                if !sendPacketSync(
                    fd: cfd,
                    msgType: pkt.msgType,
                    flags: pkt.flags,
                    ptsUs: pkt.ptsUs,
                    payload: pkt.payload
                ) {
                    fdLock.lock()
                    if clientFd == cfd {
                        Darwin.close(cfd)
                        clientFd = -1
                    }
                    fdLock.unlock()
                    break
                }
            }
        }
    }

    private func sendPacketSync(
        fd: Int32,
        msgType: IOSTProtocol.MsgType,
        flags: UInt8,
        ptsUs: UInt64,
        payload: Data
    ) -> Bool {
        let header = IOSTProtocol.encodeHeader(
            msgType: msgType,
            flags: flags,
            ptsUs: ptsUs,
            payloadLen: UInt32(payload.count)
        )
        if !writeAll(fd: fd, data: header) { return false }
        if !payload.isEmpty && !writeAll(fd: fd, data: payload) { return false }
        return true
    }

    private func writeAll(fd: Int32, data: Data) -> Bool {
        data.withUnsafeBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return true }
            var sent = 0
            while sent < data.count {
                let n = Darwin.send(fd, base.advanced(by: sent), data.count - sent, 0)
                if n <= 0 {
                    if errno == EINTR { continue }
                    return false
                }
                sent += n
            }
            return true
        }
    }

    private func readExact(fd: Int32, into buffer: inout Data, count: Int) -> Bool {
        buffer.withUnsafeMutableBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return false }
            var got = 0
            while got < count {
                let n = Darwin.recv(fd, base.advanced(by: got), count - got, 0)
                if n <= 0 {
                    if n < 0 && errno == EINTR { continue }
                    return false
                }
                got += n
            }
            return true
        }
    }
}
