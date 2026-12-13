# iOStreamer

專為 **iPhone / iPad（支援 iPhone 14 Lightning 與 iPad mini 6 USB-C）** 打造的 Windows 低延遲有線影音串流與藍牙鍵鼠回控工具，徹底解決傳統投屏軟體採用藍牙音訊所導致的雜音與斷音問題。

---

## 核心特色

- **視訊與音訊雙走有線 USB**：
  - iOS 端使用 `ReplayKit` + `VideoToolbox` 硬體編碼（**H.264 / HEVC**）並擷取系統內錄音訊，轉為 **無損 48kHz 16-bit 立體聲 PCM**，經 `usbmuxd` (`Apple Mobile Device Service`, port `48260`) 透過 USB 線直傳 Windows 電腦。
  - 藍牙完全不傳輸音訊，徹底告別藍牙音訊壓縮、雜音與斷線問題。
- **獨立 Windows 桌面程式（DX12 硬體加速、免開 CMD）**：
  - 深色繁體中文儀表板 UI、可收合側邊欄、內建一鍵 **本機測試畫面（Demo）**、自動記憶畫質／音量／裝置設定（`%APPDATA%\iOStreamer\settings.json`）。
  - 支援 **WASAPI 輸出裝置即時切換**、**一鍵測試音效**、即時音訊電平條、已收封包數與 iOS 音訊診斷回報。
  - 支援 ReplayKit 自動直橫方向修正與頂部 **`⟳ 旋轉`** 手動微調，以及 **`F12` 無損 PNG 截圖**。
- **精簡 1:1 模式（`F10`，專為 Magpie / MagpieEX 設計）**：
  - 一鍵切換為 **無邊框、無標題列、零 UI 疊層** 的 1:1 原生像素視窗，自動隨手機直橫向貼合串流解析度。
  - 亮度通道（Y）採用 **`Nearest` 最近鄰取樣（不經過任何前置縮放與模糊）**，色度通道（UV）平滑升頻，讓 **Magpie / MagpieEX** 的神經網路放大演算法直接取得純淨的原始像素。
- **原生 Windows 藍牙鍵鼠回控（純 BLE HID）**：
  - 直接透過 Windows 內建 WinRT `GattServiceProvider` 實作標準 **HOGP (`0x1812`)** 複合藍牙周邊（鍵盤＋16-bit 精度滑鼠＋Home/返回/音量多媒體鍵），免購置額外硬體。
  - 滑鼠移動自動合併為約 **15 ms 節流** 傳送，並支援 **劇情模式（「空白鍵 = 左鍵點擊」）**。
- **預留擷取卡雙模輸入架構**：
  - 側邊欄已預留 **UVC / UAC 擷取卡** 分頁，方便未來為 iPad mini 6 等 USB-C 裝置擴充 HDMI 擷取卡輸入源。

---

## 系統需求

### Windows 端
- **Windows 10（2004+）/ Windows 11**（已實測 Windows 11 Build 26200 + Intel AX210 BLE + DX12 + WASAPI）
- 安裝 **Apple Devices** 或 **iTunes**（提供 `Apple Mobile Device Service` / `usbmuxd`）
- （選用）若需使用 **HEVC** 解碼，請確認系統已安裝 Microsoft Store 的「HEVC 視訊延伸模組」（多數 Win11 品牌機或顯示卡已預載；H.264 免額外安裝）
- （若從原始碼編譯）Rust 工具鏈（MSVC）

### iOS / iPadOS 端
- **iPhone 14（Lightning）/ iPad mini 6（USB-C）** 等 iOS / iPadOS 16.0 以上裝置（已實測 **iOS 27.2.1**）
- **無需越獄、無需自備 Mac**（透過 GitHub Actions `macos-latest` 雲端編譯 `.ipa`）

---

## 快速開始

### 步驟 1：取得並安裝 iOS App（免 Mac）

1. 本專案已在 [`.github/workflows/build-ios.yml`](.github/workflows/build-ios.yml) 設定自動建置流程。進入 GitHub Repo → **Actions** → 選擇最新一次成功的 **Build Unsigned iOS IPA** → 下載 Artifact **`iOStreamer-unsigned-ipa`**，解壓取得 `iOStreamer-unsigned.ipa`。
   - 若僅有 Windows 端更新，**不需要重新安裝手機端 App**；僅在 `ios/` 程式碼有異動時才需重抓新版 `.ipa`。
2. 在 Windows 開啟 **Sideloadly**，USB 連接 iPhone / iPad，將 `iOStreamer-unsigned.ipa` 拖入並使用 Apple ID 簽名安裝。
   - **免費 Apple ID 提醒**：免費帳號限制最多 3 個啟用 App ID，本 App（主程式 + `BroadcastUpload` 擴充）共佔用 **2 個名額**，每 7 天需續簽一次。
3. 在手機完成信任設定：
   - **設定 → 一般 → VPN 與裝置管理** → 信任您的開發者憑證。
   - **設定 → 隱私權與安全性 → 開發者模式** → 開啟並依指示重新開機（首次安裝需執行）。

### 步驟 2：打包並啟動 Windows 接收端（免開 CMD）

在專案根目錄執行發布腳本即可產出獨立視窗執行檔 [`dist\iOStreamer.exe`](dist/iOStreamer.exe)：

```powershell
powershell -ExecutionPolicy Bypass -File .\build-release.ps1
```

之後**直接雙擊 `dist\iOStreamer.exe`** 即可啟動（純 GUI 視窗，不彈出黑底命令列視窗）。
- 不接手機即可在歡迎畫面點選 **「▶ 沒有手機？點此跑本機測試畫面」**（或左側 `TCP / Demo` → `▶ 啟動本機測試畫面 (Demo)`），測試 720p H.264 視訊與 48kHz 立體聲音效。

### 步驟 3：開始有線串流與推薦畫質設定

1. 用 USB 線連接手機與電腦，在手機上點選 **「信任此電腦」**（可先在左側「畫質與無損音訊」按 **`🔊 測試音效`** 確認電腦輸出裝置有聲）。
2. 在手機開啟 **iOStreamer** App，點擊畫面中央的錄製按鈕，選擇 **iOStreamer** 並按下 **「開始直播」**。
3. Windows 端會自動透過 `usbmuxd` 連線並顯示畫面與無損音訊。

#### 推薦串流參數
| 使用情境 | 視訊編碼 | 位元速率 | 目標幀率 | 解析度上限 | 說明 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **看手遊劇情／大螢幕主力（最推）** | **HEVC** | **35 Mbps** | 60 fps | 原機 | 對應左側預設「劇情極致」，文字與立繪極為銳利且不給手機過高負擔 |
| **長時間掛機／省電低溫** | HEVC | 20–25 Mbps | 60 fps（純劇情可 30 fps） | 原機 | 畫質依然優秀，手機較不易發熱 |
| **動作手遊／偏重極低延遲** | H.264 | 25–35 Mbps | 60 fps | 原機 | 編解碼延遲略低，同畫質需比 HEVC 多約一檔碼率 |

---

## 精簡 1:1 模式（搭配 Magpie / MagpieEX 神經網路放大）

為了避免普通全螢幕縮放影響細節，並讓 **Magpie / MagpieEX** 吃到未經任何縮放的原始畫面：

1. 在串流畫面開啟後，點擊右上角 **`⊡ 精簡 1:1 (F10)`**（或按鍵盤 **`F10`**）。
2. 視窗會隱藏所有側欄、狀態列與 Windows 外框，自動鎖定為 **1:1 串流原生解析度**（例如橫屏 `1920x888`），亮度採像素對齊 `Nearest` 取樣。
   - 若需移動無邊框視窗位置，按住 **`Alt + 滑鼠左鍵拖曳`** 即可（未開啟藍牙回控時可直接左鍵拖曳）。
3. 啟動 **Magpie / MagpieEX** 的放大熱鍵（預設多為 `Win + Shift + A`）進行神經網路放大。
4. 按 **`F10`** 或 **`Esc`** 即可隨時退出精簡模式回到完整控制介面。
   - 若同時開啟了滑鼠鍵盤回控，請先按 **`Right Alt` 或 `Esc`** 釋放滑鼠，再按 **`F10` / `Esc`** 返回介面。

---

## 藍牙鍵鼠回控設定（純 HID）

1. 在 Windows 端左側「藍牙鍵鼠回控（純 HID）」點擊 **「啟動藍牙鍵鼠廣播」**（可勾選「啟動程式時自動開啟藍牙鍵鼠」）。
2. 在手機進入 **設定 → 藍牙** 配對此電腦；配對並訂閱成功後，Windows 端會顯示 **`已連 1 台`**，此時即可點擊串流畫面或按 **`🖱 回控 (已連 1 台)`** 進入游標鎖定模式。
   - **曾經與同一台電腦配對過（例如曾用過 Wormhole）的裝置請注意**：iOS 會快取舊的藍牙 GATT 服務清單，導致沒有訂閱 HID 鍵鼠（顯示 `已連 0 台`）。請先在 **iPhone「設定 → 藍牙」→「忘記此裝置設定」** 並於 **Windows「設定 → 藍牙與裝置」移除該手機**，接著重新配對一次即可生效。
3. **iPhone 與 iPad 差異**：
   - **iPad mini 6**：配對成功即自動顯示游標與支援鍵盤。
   - **iPhone 14**：iOS 必須開啟 **設定 → 輔助使用 → 觸控 → 輔助觸控（AssistiveTouch）** 才會顯示滑鼠游標（鍵盤則免開即可輸入）。
   - 💡 **小技巧**：可在 iPhone「捷徑」App 設定自動化——*當連線到電腦藍牙時自動開啟輔助觸控，斷開時自動關閉*。
4. 在畫面左側可開啟 **「劇情模式：空白鍵 = 點擊左鍵」**，看劇情時按空白鍵即可前進對話；需要回到 Windows 時按 **`Right Alt` 或 `Esc`**。

---

## 快捷鍵一覽

| 快捷鍵 / 操作 | 狀態 | 功能 |
| :--- | :---: | :--- |
| **`F10`** | 未鎖定滑鼠 | 切換 **精簡 1:1 無縮放模式（Magpie 模式）** |
| **`Esc`** | 精簡 1:1 模式（未鎖定滑鼠） | 退出精簡 1:1 模式回到完整介面 |
| **`Alt + 左鍵拖曳`** | 精簡 1:1 模式（未鎖定滑鼠） | 移動無邊框視窗位置 |
| **`F11`** | 未鎖定滑鼠 | 切換無邊框全螢幕劇院模式 |
| **`F12`** | 未鎖定滑鼠 | 儲存目前畫面（套用旋轉方向）為無損 PNG 至 `screenshots/` |
| **點擊串流畫面 /「回控」鈕** | 已連至少 1 台藍牙裝置 | 鎖定本機滑鼠鍵盤，轉送 BLE HID 操作手機 |
| **`Right Alt` 或 `Esc`** | 鍵鼠回控鎖定中 | 釋放滑鼠與鍵盤控制權回 Windows |
| **`Space`**（開啟劇情模式時） | 鍵鼠回控鎖定中 | 模擬滑鼠左鍵點擊 |

---

## 常見問題排解（Troubleshooting）

- **Sideloadly 找不到已插線的 iPhone / iPad**
  - 若電腦曾安裝過 Wormhole 或類似軟體附帶的 `libusb-win32` USB 驅動，可能覆蓋 Apple Composite Parent 驅動（`VID_05AC&PID_12A8`），導致 `usbmuxd` 與 Sideloadly 看不到裝置。請到 Windows 裝置管理員移除第三方 `libusb-win32` Apple 驅動並重新插拔 USB 線，恢復 Apple 原廠驅動後即可正常辨識。
- **有串流畫面但沒有聲音（`已收 0 封包` / `音訊緩衝 0 ms`）**
  - 先按左側 **「🔊 測試音效」** 確認 Windows 端 WASAPI 輸出裝置選擇正確且 DAC／喇叭正常出聲。
  - 確認 iPhone **側邊靜音開關未切為靜音**、媒體音量大於 0，且正在播放**非 DRM 版權保護**的遊戲／App 聲音（系統桌面本身無音訊，受 DRM 保護之影音平台會被 ReplayKit 靜音）。
  - 左側卡片底部會顯示即時的 `audio_cb / ok / err / sr / peak` 診斷資訊可供確認 iOS 是否已送出聲音。
- **藍牙鍵鼠沒反應 / 上方顯示 `已連 0 台`**
  - 依「藍牙鍵鼠回控設定」第 2 點清除雙邊舊的藍牙配對快取並重新配對；若使用 iPhone 移動不到指標，請確認已開啟「輔助觸控（AssistiveTouch）」。
- **畫面方向轉錯（上下顛倒或旋轉 90°）**
  - 程式已修正 ReplayKit `.left` / `.right` 與標準 EXIF 的方向定義差異；若個別遊戲鎖定特殊方向，可點擊頂部 **`⟳ 旋轉`** 鈕手動循環 `+90° / +180° / +270°`（設定會自動記憶）。
- **日誌與設定檔位置**
  - 設定檔：`%APPDATA%\iOStreamer\settings.json`
  - 執行日誌：`%APPDATA%\iOStreamer\iostreamer.log`

---

## 專案結構與開發測試

```text
iOStreamer/
├── build-release.ps1                  # 一鍵建置 Release GUI (dist/iOStreamer.exe + dist/demo_sender.exe)
├── .github/workflows/build-ios.yml    # GitHub Actions 雲端建置免越獄 iOStreamer-unsigned.ipa
├── ios/
│   ├── project.yml                    # XcodeGen 專案設定（雙 Target、不佔用 App Group）
│   ├── iOStreamerApp/                 # iOS 主 App（RPSystemBroadcastPickerView 與操作指引）
│   └── BroadcastUpload/               # ReplayKit 擴充（VideoToolbox 硬編、AudioProcessor、USB TCP Server）
└── windows/
    ├── Cargo.toml / build.rs / assets/# Rust GUI 設定與應用程式圖示資源
    ├── src/
    │   ├── app.rs                     # egui 介面、精簡 1:1 模式、鍵鼠回控事件處理
    │   ├── audio.rs                   # WASAPI (cpal) 低延遲輸出、重取樣、裝置切換與測試音
    │   ├── hid/                       # WinRT BLE HOGP (0x1812 + 0x180F)、HID Report Map、鍵碼對照
    │   ├── protocol.rs                # 20-byte IOST 二進位有線通訊協定與方向轉換
    │   ├── render/                    # wgpu BT.709 NV12→RGB shader 與 1:1 / 等比視口渲染
    │   ├── source/                    # usbmuxd (127.0.0.1:27015)、TCP 與預留擷取卡輸入源
    │   └── video/mf_decoder.rs        # Windows Media Foundation H.264 / HEVC 解碼器
    └── tests/e2e_loopback.rs          # 端對端音視訊迴路整合測試
```

執行單元測試與整合測試（需有可用音效輸出、藍牙 LE Peripheral 與 Media Foundation 環境）：

```powershell
cd windows
cargo test
```
