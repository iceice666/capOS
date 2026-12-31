# M3　專案工具的 HTTPS 授權

**目標**是讓開發者用同一份 `capos plan` 核對工具可讀的目錄和可連線的服務。例如，查詢套件版本的 app 可向指定 registry 送出 GET，負責建置的 app 繼續離線。

目前 [專案 app](../crates/host/src/profile.rs) 固定離線。[npm-build](../crates/host/src/npm.rs) 已示範由主機限制 registry 的做法。這一輪把同一套目的地檢查用在已核准的 VM app，保留既有專案的離線預設。

## 提議的設定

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
