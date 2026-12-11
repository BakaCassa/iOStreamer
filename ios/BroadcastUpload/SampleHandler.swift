import CoreMedia
import Foundation
import ReplayKit

class SampleHandler: RPBroadcastSampleHandler {
    private var server: UsbStreamServer?
    private var encoder: VideoEncoder?
    private let audioProcessor = AudioProcessor()

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        let srv = UsbStreamServer(port: IOSTProtocol.defaultPort)
        let enc = VideoEncoder { [weak srv] annexB, ptsUs, isKeyframe, rotation in
            srv?.enqueueVideo(data: annexB, ptsUs: ptsUs, isKeyframe: isKeyframe, rotation: rotation)
        }

        srv.onConfigUpdate = { [weak enc, weak srv] cfg in
            srv?.updateVideoMeta(codec: cfg.videoCodec, width: 1280, height: 720)
            enc?.updateConfig(cfg)
        }
        srv.onRequestKeyframe = { [weak enc] in
            enc?.requestKeyframe()
        }

        srv.start()
        self.encoder = enc
        self.server = srv
    }

    override func broadcastPaused() {
        // Keep USB TCP socket alive while ReplayKit pauses
    }

    override func broadcastResumed() {
        encoder?.requestKeyframe()
    }

    override func broadcastFinished() {
        encoder?.stop()
        encoder = nil
        server?.stop()
        server = nil
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        switch sampleBufferType {
        case .video:
            encoder?.encode(sampleBuffer: sampleBuffer)
        case .audioApp:
            if let (pcmData, ptsUs) = audioProcessor.process(sampleBuffer: sampleBuffer),
               !pcmData.isEmpty {
                server?.enqueueAudio(data: pcmData, ptsUs: ptsUs)
            }
        case .audioMic:
            break
        @unknown default:
            break
        }
    }
}
