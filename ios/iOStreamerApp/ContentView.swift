import ReplayKit
import SwiftUI

struct BroadcastPickerView: UIViewRepresentable {
    func makeUIView(context: Context) -> RPSystemBroadcastPickerView {
        let picker = RPSystemBroadcastPickerView(frame: CGRect(x: 0, y: 0, width: 72, height: 72))
        // Compute dynamically so free-Apple-ID sideloading with rewritten bundle prefixes still matches
        let mainId = Bundle.main.bundleIdentifier ?? "com.iostreamer.app"
        picker.preferredExtension = "\(mainId).BroadcastUpload"
        picker.showsMicrophoneButton = false
        for subview in picker.subviews {
            if let button = subview as? UIButton {
                button.imageView?.tintColor = .white
            }
        }
        return picker
    }

    func updateUIView(_ uiView: RPSystemBroadcastPickerView, context: Context) {}
}

struct ContentView: View {
    var body: some View {
        ZStack {
            LinearGradient(
                colors: [Color(red: 0.07, green: 0.09, blue: 0.14), Color(red: 0.12, green: 0.16, blue: 0.24)],
                startPoint: .topLeading,
                endPoint: .bottomTrailing
            )
            .ignoresSafeArea()

            VStack(spacing: 24) {
                VStack(spacing: 8) {
                    Text("iOStreamer")
                        .font(.system(size: 34, weight: .bold, design: .rounded))
                        .foregroundColor(.white)
                    Text("有線 USB 視訊 + 無損 48kHz PCM 音訊")
                        .font(.subheadline)
                        .foregroundColor(.white.opacity(0.75))
                }

                VStack(spacing: 14) {
                    ZStack {
                        Circle()
                            .fill(Color.blue.opacity(0.28))
                            .frame(width: 112, height: 112)
                        Circle()
                            .stroke(Color.cyan.opacity(0.75), lineWidth: 2)
                            .frame(width: 112, height: 112)
                        BroadcastPickerView()
                            .frame(width: 72, height: 72)
                    }
                    Text("點擊上方圖示，選擇「iOStreamer」並開始直播")
                        .font(.headline)
                        .foregroundColor(.white)
                        .multilineTextAlignment(.center)
                }
                .padding(.vertical, 12)

                VStack(alignment: .leading, spacing: 10) {
                    StepRow(number: "1", text: "用 USB 線連接 Windows 電腦，並點選「信任此電腦」")
                    StepRow(number: "2", text: "開啟 Windows 端 iOStreamer（自動偵測 USB 連接埠 48260）")
                    StepRow(number: "3", text: "音訊與視訊全程走 USB 有線通道，零藍牙爆音")
                    StepRow(number: "4", text: "如需滑鼠鍵盤回控，請在「設定 > 藍牙」配對您的電腦")
                }
                .padding(18)
                .background(Color.white.opacity(0.08))
                .cornerRadius(16)
                .padding(.horizontal, 20)

                Text("畫質、FPS 與編碼格式（H.264 / HEVC）可直接在電腦端即時調整")
                    .font(.footnote)
                    .foregroundColor(.white.opacity(0.6))
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 24)
            }
            .padding(.vertical, 24)
        }
    }
}

private struct StepRow: View {
    let number: String
    let text: String

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Text(number)
                .font(.caption.bold())
                .foregroundColor(.black)
                .frame(width: 22, height: 22)
                .background(Color.cyan)
                .clipShape(Circle())
            Text(text)
                .font(.subheadline)
                .foregroundColor(.white.opacity(0.9))
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}
