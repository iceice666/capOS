# 在 capOS 裡只開放 Claude Code 推論

`capos claude` 預設每次啟動一台新的 Linux microVM，只提供 Linux 版 Claude Code 和空白的暫存 HOME，不掛載目前目錄、主機的 Claude 設定或登入狀態。加上 `--subscription` 才會提供 VM 訂閱登入資料。Apple Silicon 也可用 `--native` 或核准的 `--profile` 在 macOS 沙箱內沿用鑰匙圈登入。

**只開放可以傳給 Anthropic 的檔案。** 即使封鎖所有其他端點，推論仍會傳送提示、系統指令、工具定義及結果。程式可以把任何讀得到的內容放進這些欄位，也可以另發一個符合格式的推論請求。capOS 無法從格式判斷用途，也無法控制服務端收到資料後如何處理。若資料完全不能外傳，請用[離線執行](general-purpose-execution.md#離線執行)。

## 從專案直接執行 Claude

按照 [direnv 和私人 catalog 設定](codex.md#用-profile-直接啟動) 核准本專案後，確認 `command -v claude` 指向 capOS 私人啟用目錄。執行 `claude` 即使用 `capos claude --profile read`。原生 profile 將已套用 .gitignore 及[憑證排除清單](codex.md#隔離範圍)的專案副本提供給 Claude，預設僅開啟 Read、Glob、Grep，結束後丟棄變更。可在私人 catalog 中限制 `timeout` 和 `max_requests`。

正式執行會開放 macOS 登入鑰匙圈，提示與專案內容可能傳給 Anthropic。要離線測試可用 `capos claude --profile read --check`，不使用鑰匙圈。離開專案後，direnv 會還原 PATH。

本專案的 `[claude]` 只選用 `profile = "read"`。如要讓 Claude [逐次請求測試核准](codex.md#逐次核准需要-pty-或-socket-的測試)，請在私人 catalog 的 `[claude.read]` 允許需要的測試類型，並在 `[claude.read.tools]` 填入[工具包](codex.md#在-codex-使用-flake-的開發工具)的 `bundle` 和 `vendor` 絕對路徑。Claude 與 Codex 各自設定。

例如，私人設定允許 `pty_tests = true` 時，可在專案的 `capos.toml` 這樣請求 PTY 測試。

```toml
[claude]
profile = "read"

[claude.tests]
pty = "ask"
```

需要本機 socket 時，私人設定須允許 `socket_tests = true`，專案須在 `[claude.tests]` 加上 `socket = "ask"`。兩項都預設關閉，每次執行只能選一項。更改設定後，請檢查 `capos plan` 並重新核准。

Claude Code 的 `--safe-mode` 會停用 MCP。專案核准的計畫包含任一測試權限時，capOS 改用 `--restricted`、空白設定來源及 `--strict-mcp-config`，停用 hooks 與斜線指令，從副本排除 `CLAUDE.md`、`CLAUDE.local.md` 和 `.mcp.json`。Claude 另取得一個 `mcp__capos__cargo_test` 工具，主機仍會逐次詢問。只有獨立的測試沙箱可以使用指定的工具包。測試輸出可能傳給 Anthropic。

## 避免雲端憑證外流

capOS 只控制本機啟動的工作階段，無法改變 Claude Chat 雲端沙箱的代理設定。本機 capOS 代理也會終止 TLS，因此執行代理的主機能看到請求內容。別在不信任的沙箱內登入 AWS、貼入 token 或掛載登入快取。即使只允許推論，工具仍能把讀到的資料送到模型。

- 雲端沙箱若不需連網，請關閉網路出口，另外檢查連接器、MCP 和其他外傳管道。詳見 [Claude 網路存取設定](https://support.claude.com/en/articles/12111783-create-and-edit-files-with-claude)。
- 本機只需處理單一檔案時，優先用 `--pipe` 傳入已檢查的內容。Claude 原生模式要明列 `--exclude .aws --exclude .env --exclude .env.local` 等名稱，不能假設 `.gitignore` 涵蓋所有機密。VM 模式請提供事先整理過的目錄。[Codex 原生模式](codex.md) 有獨立的預設排除清單。
- 需要 AWS 資料時，在可信環境以[短期憑證與最小權限](https://docs.aws.amazon.com/IAM/latest/UserGuide/best-practices.html)執行限定的操作，只傳入經檢查的必要結果。capOS 的推論代理沒有提供 AWS 操作或憑證轉送。

## macOS 原生模式

在 Apple Silicon 上，`--native` 使用已安裝的 macOS Claude Code 和訂閱登入。先確認 `command -v claude` 指向可信任的官方執行檔。capOS 會搜尋 PATH 中的絕對目錄，也可用 `--binary` 明確指定。此模式不需要 VM 映像，會忽略指向 Linux 版的 `CAPOS_CLAUDE_BIN`。

下列命令會建置 capOS 並執行 `--native --check --max-requests 1`。它會使用臨時 HOME、假登入及本機回應，沒有鑰匙圈權限。預期輸出為 `capos-inference-ok`。

```sh
nix develop -c just macos-claude-native
```

以下兩個例子會**實際送出推論**，可能消耗訂閱額度。第二個例子只從本機讀取 LICENSE 作為標準輸入，無需授予整個專案。

```sh
target/debug/capos claude --native --max-requests 1 -- '只回覆 OK'
{ printf '%s\n' '請讀以下 LICENSE，用繁體中文解釋第 2(c) 條。'; cat LICENSE; } |
  target/debug/capos claude --native --pipe --max-requests 1
```

- 正式執行時，環境只保留登入所需的 HOME、USER 及選填的絕對路徑 `CLAUDE_CONFIG_DIR`。這個路徑可影響 CLI 選用的鑰匙圈項目，不會開放整個設定目錄。請使用登入時的設定。capOS 不匯入主機的 API 金鑰或 `CLAUDE_CODE_OAUTH_TOKEN`，也不提供登入、更新 token 或其他 API。若憑證失效，請在外部自行重新登入。
- **只使用可信任的執行檔。** 原生模式授權 CLI 使用 macOS SecurityServer、`/usr/bin/security` 及登入鑰匙圈檔案。capOS 無法把鑰匙圈權限限定到單一 Claude 項目。CLI 可讀取部分系統檔案，使用 Nix 安裝的 CLI 時也能讀取及執行 `/nix/store` 內容。如需隔離主機鑰匙圈，請使用下方 VM 模式。
- `sandbox-exec` 預設拒絕存取，僅開放這次本機代理的 TCP 連接埠。代理以每次重新產生的密碼驗證 CONNECT，套用與 VM 相同的 Messages 規則。代理網址包含該密碼，請勿公開子程序的環境。沙箱啟動失敗時直接停止。
- 支援單次提示、`--pipe`、`--tty`、`--timeout` 和 `--max-requests`。預設停用工具。`--project PATH` 會複製整個目錄到暫存工作區，包含隱藏檔，並啟用 Read、Glob 和 Grep。退出後丟棄修改。`--review` 和 VM 資源參數只適用於 VM。
- Apple Silicon 上已用 Claude Code 2.1.355 及現有鑰匙圈登入驗證本機 Messages 回應。若要重跑此測試，請執行 `nix develop -c cargo test -p capos --bin capos keychain_login_reaches_local_messages_only -- --ignored`。此項測試會使用真正的登入資料，但上游固定為本機模擬端點，無法驗證訂閱餘額或計費。

### 開啟原生互動介面

在終端機執行以下命令。加上 `--check` 會使用假登入和本機回應。進入 Claude Code 後送出一則訊息，應該會收到 `capos-inference-ok`。若沒有送出任何合規請求就離開，離線檢查會回報失敗。

```sh
target/debug/capos claude --native --tty --check
```

正式使用時移除 `--check`。以下命令會使用鑰匙圈登入，並讓 Claude Code 讀取目前專案的暫存副本。送出訊息可能消耗訂閱額度。

```sh
target/debug/capos claude --native --tty --project . --exclude-gitignore \
  --exclude .env --exclude .env.local
```

- `--tty`（簡寫 `-t`）需要標準輸入及輸出連到同一個終端機，不能和 `--pipe` 一起用。capOS 會將輸入、輸出和視窗大小轉送到獨立的虛擬終端。請只使用可信任的 CLI，因為終端機會解讀它送出的控制序列。
- 啟動時可能出現 `Trust this folder?`，路徑是此次執行的暫存副本。請確認信任專案內容後再選擇 `Yes, I trust this folder`。每次啟動都會建立新的副本。
- 用 `/exit` 正常退出。Ctrl-C 交給 Claude Code，Ctrl-] 由 capOS 強制結束工作階段。預設和最長執行時間為 600 秒。`--max-requests` 計算整個工作階段的推論請求，使用工具可能需要多次推論。
- 互動模式保留相同的網路限制，不開放主機上的對話紀錄或設定目錄寫入權限。可能看到遠端設定被拒絕（403）、跨工作階段通訊停用或無法儲存對話（EPERM）的警告。請勿依賴 `/resume`。若看到登入提示，請退出並在沙箱外確認官方 CLI 的訂閱登入狀態。
- 原生互動模式的訂閱請求可能包含 `safeguards`。代理只接受單一 `dangerous_tool_use` 項目，檢查 `classifier_context` 的第一層欄位及格式，遮蔽 `user_identity`、`home_dir` 和 Git 錯誤文字，拒絕含分支、狀態或遠端清單的 Git 資訊。工具安全規則、文字來源、暫存工作目錄和平台等資訊仍會隨推論傳送。此處的遮蔽不會清理提示或工具輸出中的相同資訊。

在 Apple Silicon 上以 Claude Code 2.1.355 及現有鑰匙圈登入測試過兩輪本機回應。要自行驗證，請在終端機執行下列測試，於 45 秒內送出一至兩則訊息後用 `/exit` 離開。它使用臨時測試專案和本機合成回應，無法驗證上游是否接受請求。

```sh
nix develop -c cargo test -p capos --bin capos keychain_tui_reaches_local_messages_only -- --ignored --nocapture
```

### 載入大型專案

原生模式預設最多複製 2 GiB（2048 MiB）的檔案內容及 100,000 個項目。檔案、目錄和符號連結各算一個項目。檔案大小按內容長度計算，稀疏檔也會按完整長度計入。超出上限時，capOS 會在啟動 Claude Code 前停止，並清理未完成的副本。

若專案已用 `.gitignore` 排除建置產物和相依套件，可加上 `--exclude-gitignore`，再用 `--exclude` 排除敏感檔案。先用 `--check` 在本機試跑。以下路徑請換成你的專案。

```sh
target/debug/capos claude --native --project /path/to/project \
  --exclude-gitignore --exclude .env --exclude .env.local --check
```

- `--exclude-gitignore` 會略過各層的 `.git`，並從 `--project` 指定的目錄開始，逐層套用 `.gitignore`。支援萬用字元、目錄規則和 `!` 例外。已排除的目錄不會再進入。沒有指定此選項時，兩者都照常複製。
- 規則只依專案內的路徑比對，已被 Git 追蹤的檔案也可能被排除。capOS 不讀取專案外的上層規則、全域 Git 設定或 `.git/info/exclude`。如果遇到符號連結形式的 `.gitignore`、無法解析的規則檔或單檔超過 1 MiB，會停止複製。
- `--exclude NAME` 優先於 `!` 例外。它在每一層比對完整名稱，區分大小寫，不支援路徑或萬用字元。排除 `.env` 仍會保留 `.env.local`，因此範例分別指定兩者。兩種排除方式都在複製及計算上限前生效。

如果必要檔案仍超出上限，可在同一條命令加上 `--project-mib 8192 --project-entries 300000`，讓這次複製最多使用 8 GiB 的檔案內容和 30 萬個項目。請先確認暫存磁碟有足夠空間。這些參數只適用於 `--native --project`，不會更改推論權限。確認範圍後，把 `--check` 換成 `-- '分析專案架構'` 即可送出正式推論。

## VM 離線驗證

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

## VM 使用個人訂閱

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

[官方驗證文件](https://code.claude.com/docs/en/authentication)說明，macOS 通常使用鑰匙圈，因此只指定資料夾可能找不到登入檔。如需直接使用鑰匙圈，請參考上方的原生模式。VM 不會掛載鑰匙圈，可在可信任的主機終端執行官方 `claude setup-token`，透過瀏覽器完成授權，再用密鑰管理工具提供 `CLAUDE_CODE_OAUTH_TOKEN`。勿將長效 token 貼到聊天、專案或命令列參數。以下範例在 zsh 的子 shell 內隱藏輸入，退出後不在父 shell 留下環境變數。

```zsh
(
  read -rs 'CLAUDE_CODE_OAUTH_TOKEN?Claude setup token: ' || exit 1
  print
  export CLAUDE_CODE_OAUTH_TOKEN
  target/capos claude --subscription --tty
)
```

這個變數優先於檔案登入。要指定另一個目錄的帳號，請先取消該變數。兩條路徑都只經由單次 vsock 1029 傳送登入資料，不將 token 寫入主機暫存檔、VM 啟動腳本或命令列。`--check --subscription` 只使用合成登入檔，不驗證主機上的真實登入。

## VM 的 API 金鑰與執行選項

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

其中 `id` 取自執行結束時的 `saved change set` 訊息。若要丟棄，請從 `target/capos list --full` 取得完整 ID，再執行 `target/capos discard "$full_id"`。

## 網路邊界

- VM 沒有外部網卡，helper 關閉隱含 vsock。只有迴圈介面上的代理經由 vsock 1024 連到主機。管線或終端另開 1025–1028，僅連到該次執行的標準串流、視窗尺寸和退出狀態。
- 主機只允許 HTTPS CONNECT 到 `api.anthropic.com:443`，終止 TLS 後逐筆檢查，只接受 `POST /v1/messages` 或 `POST /v1/messages?beta=true`。不跟隨重導，不採用主機 HTTP 代理設定。計算 token、其他路徑、其他查詢參數、任意 TCP 與其他網域都沒有授權。
- 主機重建 JSON 標頭，移除 Cookie、工作階段標頭與頂層 `metadata`、`diagnostics`。API 金鑰模式使用固定版本與 beta 清單，以主機金鑰替換 guest 認證。訂閱模式只轉送 CLI 原生的 Bearer、API 版本和含 OAuth 功能的 beta 標頭，拒絕混用 API 金鑰。每次最多接受 32 MiB 未壓縮 JSON。未識別的頂層欄位、遠端媒體來源、服務端工具和 MCP 連接設定都會被拒絕。新版本 CLI 可能需要更新允許清單。
- API 金鑰模式使用 `--bare`。訂閱模式改用 `--safe-mode`、空白設定來源與 `--strict-mcp-config`，停用自動記憶及 CLAUDE.md。VM 訂閱模式和原生互動模式另外用 `IS_DEMO=1` 隱藏帳戶資訊及跳過首次啟動導覽。兩者皆停用 WebSearch 和 WebFetch，並設定 `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` 等選項來減少背景流量。即使程式忽略這些設定，主機仍執行上述檢查。
- 訂閱模式請 CLI 加上 gateway 分類提示。主機拒絕明示為 `auxiliary`、重複或未知分類的請求，再移除分類標頭。這些請求不計入 `--max-requests`。缺少分類的請求仍可通過其他檢查。程式可以自行決定標記，因此不能保證擋下所有背景推論。
- stderr 在執行結束後列出到達推論處理器的請求結果。未獲授權的 CONNECT 在更早的代理層被拒絕，不會列在這份紀錄中。`ok` 表示處理器已回傳 HTTP 回應，上游仍可能回傳錯誤狀態。CLI 自身的輸出可能包含敏感資料。

協定與選項依據包括 Anthropic 的 [gateway 相容性說明](https://code.claude.com/docs/en/llm-gateway-protocol)、[網路設定](https://code.claude.com/docs/en/network-config)、[CLI 參考](https://code.claude.com/docs/en/cli-reference)和[環境變數](https://code.claude.com/docs/en/env-vars)。實作見[主機端推論處理器](../crates/host/src/handlers/net/claude.rs)和[啟動流程](../crates/host/src/claude.rs)。
