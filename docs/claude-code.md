# 在 capOS 裡只開放 Claude Code 推論

`capos claude` 每次啟動一台新的 Linux microVM。預設只提供 Linux 版 Claude Code 和空白的暫存 HOME，不掛載目前目錄、主機的 Claude 設定或登入狀態。加上 `--subscription` 才會提供訂閱登入資料。這項限制只適用於從這個入口啟動的程式。直接在主機執行 `claude` 不受影響。

**只給 VM 可以傳給 Anthropic 的檔案。** 即使封鎖所有其他端點，推論仍會傳送提示、系統指令、工具定義及結果。程式可以把任何讀得到的內容放進這些欄位，也可以另發一個符合格式的推論請求。capOS 無法從格式判斷用途，也無法控制服務端收到資料後如何處理。若資料完全不能外傳，請用[離線執行](general-purpose-execution.md#離線執行)。

## 離線驗證

在 repo 根目錄準備與 VM 架構相符的 Linux glibc 執行檔。可用 `CAPOS_CLAUDE_BIN` 指向現有檔案，或明確執行以下安裝命令。安裝腳本會從 npm 官方 registry 下載固定版本 2.1.355，以程式內的 SHA-512 驗證後只取出執行檔，不執行套件安裝腳本。已有對應的 npm 壓縮包時可加上 `--archive /path/to/package.tgz`。

```sh
nix develop -c python3 probes/prepare-claude.py
```

在 Apple Silicon 上建置專用映像、簽署 helper，再用真正的 CLI 和本機模擬回應測試。Nix 首次建置可能需要下載依賴。

```sh
nix develop -c just macos-claude
target/capos claude --check --max-requests 1
target/capos claude --subscription --check --max-requests 1
```

Linux 需有 KVM，從 `nix develop` 環境執行以下命令。後續範例中的 `target/capos` 在 Linux 請換成 `target/debug/capos`。

```sh
just linux-claude
export CAPOS_CLAUDE_ROOTFS="$PWD/target/guest-rootfs-claude"
export CAPOS_CLAUDE_BIN="${CAPOS_CLAUDE_BIN:-$PWD/target/claude-code/claude}"
target/debug/capos claude --check
```

`--check` 不讀取金鑰，也不建立連往 Anthropic 的 HTTP client。主機經過相同的路徑、標頭及 JSON 檢查後，就地回傳固定的 JSON 或 SSE 串流。應看到 `capos-inference-ok`。若程式成功退出卻沒有任何合規的推論請求，capOS 會回報錯誤。

Apple Silicon 實測 2.1.355 的單次命令、管線與互動終端均可取得模擬回應。即使關閉非必要流量，仍觀察到查詢 `/api/claude_code/settings` 和 `/api/claude_code/policy_limits`，兩者皆在主機被拒絕。這也表示不能仰賴遠端設定或組織政策由這些端點下發。訂閱模式的測試使用合成登入資料，互動式 CLI 顯示 `Claude subscription`，收到本機回應，另外兩次輔助或未知類別的請求被拒絕。尚未用正式訂閱或 API 金鑰驗證上游相容性與計費，Linux KVM 亦待實測。

## 使用個人訂閱

`--subscription` 讓 VM 裡的原版 Claude Code 使用自己的登入流程發出 Messages 請求。即使主機已設定 `ANTHROPIC_API_KEY`，這個模式也不提供該金鑰。登入失效、額度不足或服務拒絕時不會改走 API Key。實際額度和額外用量計費依帳號設定與上游回覆而定。

**只有在信任 Linux 執行檔和要執行的程式碼時才使用。** VM 內的 CLI 和其他程式可能讀取訂閱 access token，亦可能將它放入推論內容、終端輸出或變更集。精簡登入檔中的 scopes 不會縮減 token 本身在服務端持有的權限。處理不可信的專案時，主機保管金鑰的 API 模式可避免把登入憑證交給 VM。

### 已有檔案式登入

先在主機使用官方 Claude Code 登入。若 `CLAUDE_CONFIG_DIR` 未設定，預設從 `$HOME/.claude` 讀取。只支援屬於目前使用者且群組和其他使用者均無權限的 `.credentials.json`，例如 0600。設定目錄必須是絕對路徑，不能和專案目錄重疊。

```sh
CLAUDE_CONFIG_DIR="$HOME/.claude" target/capos claude --subscription --max-requests 1 -- '只回覆 OK'
target/capos claude --subscription --tty --project ./sample/src
```

主機只讀取 `.credentials.json`。它會檢查既有登入是否包含 `user:inference`，若有到期時間也會檢查是否已過期。VM 的 `CLAUDE_CONFIG_DIR` 指向自己的暫存目錄，只放入 access token 和推論 scope。refresh token、其他帳號、對話歷史、設定、外掛及 hooks 不會跟著匯入。所有 guest 設定變動都隨 VM 丟棄。代理不開放登入和 token 更新端點，過期時請在主機重新登入。

### macOS 鑰匙圈或沒有登入檔

[官方驗證文件](https://code.claude.com/docs/en/authentication)說明，macOS 通常使用鑰匙圈，因此只指定資料夾可能找不到登入檔。capOS 不讀取鑰匙圈。可在可信任的主機終端執行官方 `claude setup-token`，透過瀏覽器完成授權，再用密鑰管理工具提供 `CLAUDE_CODE_OAUTH_TOKEN`。勿將長效 token 貼到聊天、專案或命令列參數。以下範例在 zsh 的子 shell 內隱藏輸入，退出後不在父 shell 留下環境變數。

```zsh
(
  read -rs 'CLAUDE_CODE_OAUTH_TOKEN?Claude setup token: ' || exit 1
  print
  export CLAUDE_CODE_OAUTH_TOKEN
  target/capos claude --subscription --tty
)
```

這個變數優先於檔案登入。要指定另一個目錄的帳號，請先取消該變數。兩條路徑都只經由單次 vsock 1029 傳送登入資料，不將 token 寫入主機暫存檔、VM 啟動腳本或命令列。`--check --subscription` 只使用合成登入檔，不驗證主機上的真實登入。

## API 金鑰與執行選項

未加 `--subscription` 時，正式推論仍需主機環境中的 `ANTHROPIC_API_KEY`，可能產生 API 費用。請透過主機的密鑰管理工具提供，避免寫入命令列、專案或 guest。

```sh
target/capos claude --max-requests 1 -- '只回覆 OK'
printf '%s\n' '說明 Rust 的所有權' | target/capos claude --pipe
target/capos claude --project ./sample/src -- '解釋這個目錄裡的程式'
target/capos claude --tty --project ./sample/src
```

- `--max-requests N` 限制整次 VM 能送出的合規請求次數。所有連線、重試和背景推論共用額度，送出後失敗也會計入。預設不限次數。單次提示可能觸發多次推論，限制為一次可能中斷工具呼叫。它不限制單次 token 或費用。
- `--project PATH` 讓 VM 讀取整個目錄，包含隱藏及被 Git 忽略的檔案。請選乾淨的子目錄，排除憑證、.env、金鑰和私人紀錄。變更只留在 VM。未指定時不開放任何專案。
- `--pipe` 和 `--tty` 即時傳遞位元組，終端控制序列也來自 guest。互動時若提示選擇 API key，畫面中的 `capos-placeholder` 是佔位值，請勿在 VM 輸入真實金鑰。預設與最長執行時間均為 600 秒，Ctrl-] 可終止 VM。
- `--review PATH` 改用專案快照，成功後只儲存待審的變更集。它和 `--project`、`--pipe`、`--tty` 互斥。先準備由自己擁有、權限 0700 的 `~/.config/capos`。請審閱後再採納，丟棄修改無法撤回已送出的請求。

```sh
target/capos claude --review ./sample/src -- --permission-mode acceptEdits '修正說明文字中的錯字'
target/capos diff "$id"
target/capos apply "$id"
```

其中 `id` 取自執行結束時的 `saved change set` 訊息。也可用 `target/capos discard "$id"` 丟棄。

## 網路邊界

- VM 沒有外部網卡，helper 關閉隱含 vsock。只有迴圈介面上的代理經由 vsock 1024 連到主機。管線或終端另開 1025–1028，僅連到該次執行的標準串流、視窗尺寸和退出狀態。
- 主機只允許 HTTPS CONNECT 到 `api.anthropic.com:443`，終止 TLS 後逐筆檢查，只接受 `POST /v1/messages` 或 `POST /v1/messages?beta=true`。不跟隨重導，不採用主機 HTTP 代理設定。計算 token、其他路徑、其他查詢參數、任意 TCP 與其他網域都沒有授權。
- 主機重建 JSON 標頭，移除 Cookie、工作階段標頭與頂層 `metadata`、`diagnostics`。API 金鑰模式使用固定版本與 beta 清單，以主機金鑰替換 guest 認證。訂閱模式只轉送 CLI 原生的 Bearer、API 版本和含 OAuth 功能的 beta 標頭，拒絕混用 API 金鑰。每次最多接受 32 MiB 未壓縮 JSON。未識別的頂層欄位、遠端媒體來源、服務端工具和 MCP 連接設定都會被拒絕。新版本 CLI 可能需要更新允許清單。
- API 金鑰模式使用 `--bare`。訂閱模式改用 `--safe-mode`、空白設定來源與 `--strict-mcp-config`，停用自動記憶及 CLAUDE.md，並用 `IS_DEMO=1` 隱藏帳戶資訊及跳過首次啟動導覽。兩者皆停用 WebSearch 和 WebFetch，並設定 `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` 等選項來減少背景流量。即使程式忽略這些設定，主機仍執行上述檢查。
- 訂閱模式請 CLI 加上 gateway 分類提示。主機拒絕明示為 `auxiliary`、重複或未知分類的請求，再移除分類標頭。這些請求不計入 `--max-requests`。缺少分類的請求仍可通過其他檢查。程式可以自行決定標記，因此不能保證擋下所有背景推論。
- stderr 在執行結束後列出到達推論處理器的請求結果。未獲授權的 CONNECT 在更早的代理層被拒絕，不會列在這份紀錄中。`ok` 表示處理器已回傳 HTTP 回應，上游仍可能回傳錯誤狀態。CLI 自身的輸出可能包含敏感資料。

協定與選項依據包括 Anthropic 的 [gateway 相容性說明](https://code.claude.com/docs/en/llm-gateway-protocol)、[網路設定](https://code.claude.com/docs/en/network-config)、[CLI 參考](https://code.claude.com/docs/en/cli-reference)和[環境變數](https://code.claude.com/docs/en/env-vars)。實作見[主機端推論處理器](../crates/host/src/handlers/net/claude.rs)和[啟動流程](../crates/host/src/claude.rs)。
