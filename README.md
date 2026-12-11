# iOStreamer

專為 **iPhone / iPad（支援 iPhone 14 Lightning 與 iPad mini 6 USB-C）** 打造的 Windows 低延遲影音串流與鍵鼠回控工具：
- **視訊與音訊雙雙走有線 USB**：透過 iOS `ReplayKit` + `VideoToolbox` 硬體編碼（H.264 / HEVC）+ **無損 48kHz Stereo PCM 數位音訊**，經由 `usbmuxd` (`Apple Mobile Device Service`) 直連電腦，徹底根除 Wormhole 藍牙音訊的爆音、壓縮劣化與斷線問題。
- **零額外硬體的 Windows 原生藍牙鍵鼠回控**：Windows 端直接以 WinRT BLE HID (`HOGP 0x1812`) 模擬標準藍牙鍵盤、滑鼠與 Home 多媒體鍵；藍牙通道完全不傳輸音訊，連線穩定、不佔用音訊頻寬。
- **預留擷取卡雙模輸入架構**：除純 USB 單線模式外，介面已預留 UVC/UAC 擷取卡輸入源（供 iPad mini 6 未來搭配 USB-C/HDMI 擷取卡切換使用）。

---

## 系統需求

### Windows 端
- Windows 10 / Windows 11（已驗證 Windows 11 Build 26200 + Intel BLE 介面卡）
- 安裝 **Apple Devices** 或 **iTunes**（提供 `Apple Mobile Device Service` / `usbmuxd`）
- （選用）若需使用 **HEVC** 解碼，請確認 Microsoft Store 已安裝免費/系統內建的「HEVC 視訊延伸模組」（預設 H.264 無需額外安裝）

### iOS / iPadOS 端
- iPhone 14 / iPad mini 6（iOS / iPadOS 16+，支援 iOS 27.2.1）
- 無需越獄，也**不需要自備 Mac**（透過 GitHub Actions 雲端編譯 `.ipa`）

---

## 快速開始

### 步驟 1：編譯與安裝 iOS 端 App（免 Mac）

1. 將本專案推送至你的 GitHub Repository。
2. 進入 GitHub Repository → **Actions** → 選擇 **Build Unsigned iOS IPA** → 點選 **Run workflow**。
3. 等待約 2–3 分鐘建置完成後，下載 Artifact **`iOStreamer-unsigned-ipa`**，解壓取得 `iOStreamer-unsigned.ipa`。
4. 在 Windows 下載並開啟 **Sideloadly**（或使用 SideStore）：
   - 用 USB 線連接 iPhone 14 / iPad mini 6。
   - 將 `iOStreamer-unsigned.ipa` 拖入 Sideloadly，輸入 Apple ID 簽名安裝。
   - **重要**：免費 Apple ID 上限為 3 個啟用 App ID，本 App（主程式 + `BroadcastUpload` 擴充）共佔用 **2 個名額**，且每 7 天需重新簽名一次。
5. 在 iOS 裝置上完成信任與開發者模式：
   - **設定 → 一般 → VPN 與裝置管理** → 信任你的 Apple ID 開發者憑證。
   - **設定 → 隱私權與安全性 → 開發者模式** → 開啟並重新開機。

### 步驟 2：啟動 Windows 接收端

在 `windows/` 目錄執行：

```powershell
cargo run --release
```

若想先在沒有接手機的情況下測試畫質與無損音訊管線，可開啟兩個終端機執行本機 Demo：

```powershell
# 終端機 1：以 TCP 監聽模式啟動接收端
cargo run --release -- --tcp-listen

# 終端機 2：用 ffmpeg 產生即時 720p H.264 + 48kHz PCM 測試串流
cargo run --release --bin demo_sender
```

### 步驟 3：開始有線串流

1. 用 USB 線連接 iPhone 14 或 iPad mini 6 與電腦，在手機上點選「**信任此電腦**」。
2. 在手機開啟 **iOStreamer** App，點擊中間的螢幕錄製圖示，選擇 **iOStreamer** 並按下「**開始直播**」。
3. Windows 端會自動透過 `usbmuxd` 偵測裝置並顯示畫面與播放無損音訊。
4. 可直接在 Windows 上方工具列即時切換 **H.264 / HEVC**、碼率（**10–45 Mbps**）、幀率（**30 / 60 fps**）與音量。

---

## 藍牙鍵鼠回控設定（純 HID，絕不走藍牙音訊）

1. 在 Windows 端上方工具列點擊 **「啟動鍵鼠HID」**。
2. 在 iPhone / iPad 進入 **設定 → 藍牙**，尋找你的電腦名稱並配對。
3. **裝置差異說明**：
   - **iPad mini 6**：配對完成後原生立即顯示滑鼠游標並支援鍵盤輸入。
   - **iPhone 14**：iOS 需開啟「**輔助觸控**」（設定 → 輔助使用 → 觸控 → 輔助觸控）才會顯示滑鼠游標。
     - 💡 **推薦自動化技巧**：在 iPhone「捷徑」App 建立自動化：*當藍牙連線到你的電腦 → 開啟輔助觸控*；*當斷開藍牙連線 → 關閉輔助觸控*，即可無感切換！
4. 在 Windows 畫面中點擊左鍵（或按工具列「**回控**」）進入游標鎖定模式：
   - 支援 **劇情模式（「空白鍵=點擊」）**：看手遊劇情時直接按電腦空白鍵即可模擬左鍵推進對話。
   - 按 **`Right Alt`** 或 **`Esc`** 立即釋放滑鼠游標回 Windows。

---

## 快捷鍵一覽

| 快捷鍵 | 功能 |
| :--- | :--- |
| 點擊串流畫面 / 「回控」鈕 | 鎖定滑鼠與鍵盤回控 iOS（需先啟動鍵鼠 HID） |
| `Right Alt` 或 `Esc` | 釋放滑鼠與鍵盤回 Windows |
| `Space`（開啟「空白鍵=點擊」時） | 回控狀態下模擬滑鼠左鍵點擊 |
| `F11` | 切換無邊框全螢幕劇院模式 |
| `F12` | 儲存目前畫面的無損 PNG 截圖至 `screenshots/` |
