# M3　專案工具的 HTTPS 授權

**目標**是讓開發者用同一份 `capos plan` 核對工具可讀的目錄和可連線的服務。例如，查詢套件版本的 app 可向指定 registry 送出 GET，負責建置的 app 繼續離線。

[專案 app](../crates/host/src/profile.rs) 預設離線，核准後由主機限制 HTTPS 目的地。完整設定和操作步驟見[專案工具文件](../docs/general-purpose-execution.md#只讓指定-app-使用-https)。Apple Silicon 與 Linux KVM 實機驗收通過。

## 設定

以下片段加到已設定好 runtime、入口與工作區的 `lookup` app。私人 catalog 定義目的地上限，專案只可引用名稱、縮小方法集合與路徑範圍。

```toml
# 私人 catalog.toml
[apps.lookup.https]
name = "registry"
url = "https://packages.example.org/pkg"
methods = ["GET", "HEAD"]
```

```toml
# 專案 capos.toml
[apps.lookup.https]
name = "registry"
prefix = "/pkg/public"
methods = ["GET"]
```

計畫應列出 `lookup` 的工作區、`GET https://packages.example.org/pkg/public` 及其子路徑，並對其他 app 逐一標示離線。明示**程式可以把讀到的資料送往獲准服務**，包括透過 URL 和標頭傳送。請只掛載允許分享的輸入。

## 交付順序

1. **先解析與揭露權限**。在 `Tool` 和 `Request` 加入可省略的 HTTPS 設定。專案未要求時維持離線。要求未知名稱、HTTP、額外方法或越界前綴時，在 `plan` 就報錯。首版每個 app 限一個 HTTPS 目的地，只支援 GET、HEAD 與唯讀工作區。
2. **讓計畫與執行共用同一個目的地**。由私人 URL 建立 [Scope](../crates/host/src/handlers/net.rs)，再用 [Destination::restrict](../crates/host/src/handlers/mod.rs) 套用專案限制。以縮小後的 handler 產生計畫並交給 VM。保留整份設定的指紋檢查，改動任一端後都需重新核准。
3. **接入單次執行與 wrapper**。只在 `exec --app` 的已核准呼叫加入目的地。更新 [CLI 說明與分派](../crates/host/src/main.rs)，讓 `batch` 在任何連網 app 上都於開機前失敗，包括只有一個步驟的情況。直接 `exec`、其他 app 與下一次離線 VM 都不取得這項授權。
4. **驗證實際請求**。沿用 [主機代理](../crates/host/src/handlers/proxy.rs) 對每個請求執行檢查。重新導向後的請求也要通過相同檢查。沿用主機執行紀錄，測試診斷避免輸出完整查詢字串、標頭和本文。工具自行印出的內容可能含敏感資料。

## 驗收

在 [profile 測試](../crates/host/tests/profile.rs) 驗證設定與舊 wrapper 失效。在 VM 測試使用 [本機 HTTPS 服務](../crates/host/tests/common/mod.rs) 和測試專用信任根，逐筆檢查服務實際收到的請求。測試信任根只注入測試用 handler，專案無法指定 CA。

| 情境 | 預期結果 |
| --- | --- |
| 只有 catalog 設定，或兩邊都未設定 | 計畫顯示離線，guest 沒有代理與代理 CA。 |
| 套用上例的授權 | GET 可達前綴本身和子路徑。HEAD、POST、相鄰的 `/pkg/publicity` 及另一個 origin 均無上游請求。 |
| 將測試前綴設為 `/pkg`，請求 `/pkg/redirect` | 本機服務只收到第一個請求，重新導向的 `/secret` 被拒絕。 |
| 撤權、替換 catalog 或改變專案要求 | 新呼叫與舊 wrapper 拒絕啟動。已送出的請求無法撤回，已啟動的 VM 仍沿用該次授權直到結束。 |
| 同一專案交替執行連網與離線 app | 每次開機都重新組合授權。離線 app 無法沿用前一次的連線或代理設定。 |

完成前在 [M1](linux-kvm-validation.md) 的 Linux 驗收入口及 Apple Silicon 的 `just macos-vm-test` 都跑過實機案例，更新 [專案工具文件](../docs/general-purpose-execution.md#專案工具與授權)。首版不新增憑證注入、任意 TCP、逐次互動核准或連網回寫，也不改變既有 AI 客戶端和 npm 的權限。

## 驗收紀錄

2026-12-31 在 Apple Silicon macOS 的 capOS 沙箱使用 Rust 1.101.0。測試用臨時專案和本機 HTTPS 服務，全程未連外。

| 檢查 | 結果 |
| --- | --- |
| `just check` | 格式、工作區及 Wasm guest 的 Clippy 通過 |
| `cargo test -p capos --lib handlers::net::tests` | 6 項通過，涵蓋來源、方法與前綴限制 |
| `cargo test -p capos --bin capos app_https` | 1 項通過，主機診斷省略查詢字串與錯誤細節 |
| [profile](../crates/host/tests/profile.rs) | 一般沙箱 8 項通過，涵蓋設定、核准、撤權及單步和多步批次拒絕。獨立 socket 沙箱另有 1 項通過，模擬 helper 驗證單次呼叫、wrapper 與離線 app 取得的代理及 CA。未執行既有的 2 項 PTY 審閱測試 |
| `cargo test -p capos --test proxy -- --test-threads=1` | 獨立 socket 沙箱 17 項通過。測試服務收到前綴與子路徑的 GET，拒絕的請求及重新導向後的越界請求均未到達 |
| `cargo test -p capos --test vm app_https -- --nocapture` | 1 項跳過，缺少 `CAPOS_LIBKRUN`，沒有啟動 VM |

同日在 Apple Silicon 主機上補跑 `76d6b44` 的測試。11 項 profile 測試（含 2 項 PTY 審閱）和 17 項 proxy 測試通過。`just macos-vm-test` 通過 39 項 VM 測試及 CLI 檢查，沒有跳過。可用[主機驗收指令](../README.md#在主機驗收已套用的修改)重跑 Rust 測試。

其中 `app_https_checks_each_request_and_drops_the_proxy_on_the_next_boot` 透過 libkrun 啟動三次 Linux VM。第一次只有核准路徑的 GET 送達本機服務，第二次離線開機未沿用代理或 CA，第三次重新導向到範圍外的請求收到 403。CLI 授權傳遞由 profile 測試的模擬 helper 驗證。2027-01-02 在 x86_64 Linux 的 GitHub-hosted runner 通過 `just linux-vm-test`，其中 `vm` 的 `app_https_checks_each_request_and_drops_the_proxy_on_the_next_boot` 以 libkrun 啟動 Linux VM 檢查請求與重新導向，詳見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)。
