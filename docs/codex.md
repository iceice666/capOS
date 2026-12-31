# 在 macOS 沙箱裡執行 Codex CLI

`capos codex --native` 支援 Apple Silicon。請使用可信的原生 Codex 執行檔。預設從 PATH 的絕對目錄尋找 `codex`，若找到 npm 的 `bin/codex.js`，會直接啟動套件內的 arm64 執行檔。也可用 `--binary PATH` 明確指定。

部分模型（例如 `gpt-6.3-astra`）透過 Code Mode 執行終端命令。請保留原生 `codex` 同目錄的 `codex-code-mode-host`。capOS 只為這個輔助程式增加讀取與執行權限，要求它是與 CLI 同一擁有者的可執行一般檔案，不能是符號連結，也不能讓群組或其他人寫入。輔助程式與命令都受同一個沙箱限制。

## 使用 ChatGPT 訂閱

先在可信主機上執行官方 `codex login`，選擇使用 ChatGPT 登入。若已有有效的檔案式登入，可直接執行下列命令。送出訊息會使用帳號的 Codex 額度。

```sh
target/debug/capos codex --native --subscription --project . --review --tty
```

也可以先不提供專案，用一個簡短提示測試正式連線。

```sh
target/debug/capos codex --native --subscription --max-requests 1 -- '只回覆 OK'
```

- `--subscription` 只使用主機上 `$CODEX_HOME/auth.json` 的 ChatGPT 登入，未設定時使用 `~/.codex/auth.json`。主機代理負責加入存取權杖和帳號 ID。沙箱使用空白的臨時登入目錄，沒有真實登入檔、存取權杖或更新權杖。即使同時設定了 `OPENAI_API_KEY`，訂閱模式也不會改用 API 金鑰。
- `CODEX_HOME` 須為專案外的絕對路徑，兩個目錄不能互相包含。登入檔須為本人擁有的私人一般檔案，例如 0600，不能是符號連結或硬連結。請勿把登入檔複製到專案。
- capOS 不會啟動登入流程、更新權杖或修改登入檔。若憑證失效，請在主機上重新執行 `codex login`。僅存於系統鑰匙圈的登入目前無法使用。儲存方式見 [Codex 登入快取](https://developers.openai.com/codex/auth/#login-caching)。

## 沿用主機的 Codex 偏好

加上 `--inherit-config`，就能在臨時工作區沿用模型、推理強度和狀態列等設定。

```sh
target/debug/capos codex --native --subscription --inherit-config --project . --review --tty
```

- 預設不讀主機設定。啟用後讀取 `$CODEX_HOME/config.toml`，未設定 `CODEX_HOME` 時讀取 `~/.codex/config.toml`。全域 `--config-dir` 只控制 capOS 自己的設定目錄。沙箱內的偏好變更不會寫回主機。
- 模型依序採用 `--model`、設定檔頂層的 `model`、預設的 `gpt-5.5`。也會沿用推理強度與摘要、計畫模式推理強度、回答詳略、個性，以及部分介面偏好，例如狀態列、側欄寬度、主題、終端標題和動畫。
- 只匯入列入清單的欄位。專案信任、遠端主機、設定組合（profiles）、自訂指令、供應商、憑證、權限、外掛、代理、MCP 和 hooks 都不會從設定檔匯入。登入方式仍由 `--subscription` 決定，`--check --inherit-config` 可以離線驗證偏好。
- Codex 設定目錄與專案不能互相包含。設定檔上限 1 MiB，須為本人擁有、群組及其他人不可寫入的一般檔案，不能是符號連結或多重硬連結。指定匯入後，若檔案不存在、無法安全讀取、TOML 語法錯誤或偏好型別不符，capOS 會在啟動 Codex 前停止。

## 用 profile 直接啟動

專案的 `capos.toml` 選擇 profile 並列出要用的額外權限。私人 `~/.config/capos/catalog.toml` 決定每個 profile 使用的執行檔、登入方式和權限上限。只需使用基本 Codex 功能的專案可以這樣寫。

```toml
# 專案的 capos.toml
[codex]
profile = "review"
```

即使私人 catalog 提供工具包或允許測試，這份請求也只會取得 `review` 的基本設定。若要沿用主機的 Codex 偏好，請在專案的 `[codex]` 和私人的 `[codex.review]` 各加上 `inherit_config = true`。專案省略的額外權限預設關閉，要求超出私人設定的權限時，`capos plan` 會回報錯誤並拒絕整份請求。

**從舊設定升級時**，`codex = ["review"]` 和 `claude = ["read"]` 仍可選用基本 profile。若原本依賴私人 catalog 自動帶入的工具、偏好、提交匯出或測試權限，請將對應陣列改成表格，逐項列出需要的功能。先處理舊核准下待審閱的變更集，再更新設定並重新核准。

本專案的 [capos.toml](../capos.toml) 選用 Codex 的 `review` 和 Claude 的 `read`，並為 Codex 請求開發工具、偏好、提交匯出及逐次核准的測試。請先[準備工具包](#在-codex-使用-flake-的開發工具)，再將以下設定加入專案外的私人 catalog。把兩個 `binary` 和工具包路徑改成可信的絕對路徑。請在離開專案後用 `command -v codex` 和 `command -v claude` 查詢原本的啟動程式。原生 profile 不需要 VM 映像、helper 或 libkrun。如果使用本專案完整的 `capos.toml`，還需要加入 [shell 的私人設定](shell.md#1-準備主機與專案設定)。

```toml
[codex.review]
command = "codex"
binary = "/opt/homebrew/bin/codex"
subscription = true
inherit_config = true
inherit_git_config = true
export_commits = true
pty_tests = true
socket_tests = true
review = true
tty = true
idle_timeout = 3600

[codex.review.tools]
bundle = "/Users/USER/.config/capos/codex-tools"
vendor = "/Users/USER/.config/capos/codex-vendor"

[claude.read]
command = "claude"
binary = "/opt/homebrew/bin/claude"
tty = true
```

這份私人設定讓 Codex 使用 ChatGPT 訂閱，在專案副本工作，結束後由你審閱修改。可在 `[codex.review]` 加上 `model` 和 `max_requests`，預設不限制請求次數。[Claude 原生 profile](claude-code.md#從專案直接執行-claude) 使用鑰匙圈登入，提供唯讀工具。

若只要跑 PTY 測試，可以從專案的 `[codex.tests]` 刪除 `socket = "ask"`，其他專案仍可依各自需求請求 socket。若要對所有選用 `review` 的專案關閉這項權限，請一併移除私人 `[codex.review]` 的 `socket_tests = true`。原先請求這項權限的專案須先調整設定才能重新核准。

互動式 Codex 預設連續閒置 3600 秒後停止。`idle_timeout` 只適用於 `tty = true`，單位為秒，必須是正整數。終端輸入、輸出及自動畫面更新都會重新計時，因此有持續輸出的程式可以一直執行。若需要固定總時限，可改用 `timeout`（1 到 600 秒），兩者不能並用。已明列 `timeout` 的 profile 保留原本的總時限。非互動模式和 profile 的 `--check` 預設執行上限仍為 600 秒。

請用專案外安裝的 capos，例如 `~/.local/bin/capos`，執行以下命令。私人設定目錄須為 0700。可用 `capos plan` 預覽。執行 `capos approve` 時，請檢查列出的所有指令、專案路徑、登入方式和連線目的地，再輸入 `y` 核准。

```sh
capos approve
capos codex --profile review --check
capos codex --profile review
```

搭配 [direnv 整合](general-purpose-execution.md#direnv-與-home-manager)，在可信專案執行 `direnv allow`，若提示 `capos.toml` 需要核准，請檢查後再次執行。之後進入專案只會將指令加入 PATH，手動執行才會啟動 Codex。

```sh
command -v codex
command -v claude
codex --check
claude --check
codex
claude '檢查最近改動'
```

請確認兩個指令都指向 `~/.config/capos/` 下的啟用目錄。只有在 direnv 成功載入、且 shell 沒有同名別名或函式攔截時，直接執行才會套用規則。離開專案後會恢復原本的指令。需要明確指定沙箱時，可直接使用 `capos codex --profile review` 或 `capos claude --profile read`。

專案內的同名指令接受零個參數、一個不以 `-` 開頭的提示，或單獨的 `--check`。離線檢查會跳過互動模式。其他旗標會被拒絕。從子目錄啟動仍使用核准的專案根目錄。

專案請求、私人 catalog、capOS 或 Codex 執行檔變更後，請重新檢查計畫並核准。`capos revoke` 會讓舊快捷指令和未套用的 profile 變更集失效，仍可用 `capos discard ID` 清除。

### 在 Codex 使用 flake 的開發工具

在可信的 Apple Silicon 主機專案根目錄執行一次。這會建置 `.#codex-tools`，並用 `cargo vendor --locked` 準備本專案的 crates.io 相依套件。主機缺少快取時會下載套件。兩個輸出由 `~/.config/capos/` 下的連結保留，避免 Nix 清除。

```sh
nix develop -c just macos-codex-prepare
```

在[私人 catalog 範例](#用-profile-直接啟動)的 `[codex.review.tools]` 指定 `bundle` 和 `vendor` 的絕對路徑，再於專案的 `[codex]` 設定 `tools = true`。執行 `capos plan` 檢查工具包和原始碼的 Nix store 路徑，確認後用 `capos approve` 核准，再用 `direnv reload` 載入。

- 工具包從預設 devShell 的 `nativeBuildInputs`（含 `packages`）和 `buildInputs` 取得執行檔，另補 Git、Nix、編譯工具和 SDK。沙箱不會執行主機的 `shellHook`、匯入 direnv 環境變數或繼承主機 PATH。工具若依賴額外服務或 shell 設定，仍可能受限。
- 在 Codex 直接跑 `just check`、`just guests` 或 `cargo test --locked -p capos-script`。Cargo 使用臨時 HOME 和獨立的 `CARGO_TARGET_DIR`，只能離線解析相依套件。沙箱可執行暫存建置產物。Nix 可執行 `nix-instantiate --parse flake.nix` 或 `nix eval --offline --expr '1+1'`，無法連線主機 daemon 或啟動 `nix develop`。
- Git 的初始提交只包含開啟工作階段時已過濾的副本。`git diff HEAD` 可檢查尚未提交的修改。主機歷史和遠端設定不會帶入。預設只匯出檔案變更，可依下方說明啟用提交歷史。
- 修改 devShell、`flake.lock` 或 `Cargo.lock` 後，在主機重跑準備指令。輸出路徑改變時需重新檢查計畫並核准。請先處理舊核准下待審閱的變更集。進入目錄不會自動建置或核准新工具。

### 逐次核准需要 PTY 或 socket 的測試

Apple Silicon 原生 profile 可用 capOS 的 MCP 工具 `cargo_test` 請求執行測試。先準備上面的工具包和離線相依套件，再於私人 catalog 的 `[codex.review]` 允許需要的測試類型，並在專案的 `[codex.tests]` 逐項填入 `"ask"`。省略的類型預設關閉。工具包可單獨提供給測試沙箱，專案可以省略 `[codex]` 的 `tools = true`，讓 Codex 的 shell 只使用基本工具。[Claude Code](claude-code.md#從專案直接執行-claude) 有獨立設定。

| 私人 `[codex.review]` | 專案 `[codex.tests]` | `cargo_test` 請求 | 這次測試能做的事 |
| --- | --- | --- | --- |
| `pty_tests = true` | `pty = "ask"` | 指定 `"pty": true` | 用 `openpty` 建立並操作自己的虛擬終端，不提供 socket |
| `socket_tests = true` | `socket = "ask"` | 省略 `pty` 或指定 `false` | 使用暫存目錄的 Unix socket 和本機 TCP，不開放 PTY |

檢查 `capos plan`，重新核准並啟動新的工作階段。即使兩項都啟用，每次請求也只選一種權限。`tty = true` 控制助理的互動介面，測試要建立自己的終端仍須另外請求 PTY。

例如，可以請 Codex「用 capos 的 cargo_test 跑 prune 的 PTY 互動測試」。`args` 是接在 `cargo test` 後面的參數。

```json
{"args":["-p","capos","--test","prune","pty_"],"pty":true}
```

需要本機 socket 的 `proxy` 和 `sandbox` 測試則使用另一個請求。

```json
{"args":["-p","capos","--test","proxy","--test","sandbox","--","--test-threads=1"]}
```

- 原本的 shell 權限不變。主機只接受測試目標、套件、測試名稱和少數測試選項，固定執行工具包裡的 `cargo test --offline --locked`。不能指定 shell、替換執行檔或傳入其他 Cargo 設定。
- 主機先將沙箱中目前的專案另存成唯讀副本，包含通過過濾的未提交修改。macOS 對話框列出專案、命令和本次請求的權限。只有選 **Allow Once** 才會執行，按 Enter、取消、60 秒未回答或無法開啟對話框都會拒絕。拒絕後 60 秒內不再提示。每次執行前會再檢查專案核准。離線檢查模式 `--check` 會拒絕所有測試請求。
- 測試有個別的暫存 HOME、建置目錄和暫存目錄，使用核准的工具包和相依套件。測試不繼承推論代理環境、登入資料、主機 Git 目錄或 Claude 的鑰匙圈權限。測試檔案和建置產物會丟棄，標準輸出與錯誤合計超過 64 KiB 會停止，輸出可能傳給模型。
- **只核准你信任的程式碼**。建置腳本、相依套件和測試都會在另一個 Seatbelt 沙箱內執行，享有本次核准的權限。PTY 模式使用 macOS 配發的 PTY 授權，沒有開放主機上其他終端。socket 模式可以透過 TCP 存取這台 Mac 上其他 localhost 服務，包括本機代理。macOS 的 localhost 規則可能允許監聽所有網路介面。執行結束、工作階段停止或滿 300 秒時，capOS 會終止測試程序群組。刻意離開該群組的子程序仍可能存活並保有權限。

準備好本機工具包後，開發者可用 `nix develop -c just macos-socket-tests` 離線測試。這會用測試程式模擬核准與拒絕，並實際在測試沙箱執行本專案的 `prune` PTY 測試，以及 `proxy` 和 `sandbox` 的 socket 測試。

### 沿用 Git 作者身分和偏好

在私人 catalog 的 `[codex.review]` 和專案的 `[codex]` 都加上 `inherit_git_config = true`。專案還須請求 `tools = true`，私人設定須提供 `[codex.review.tools]`。檢查 `capos plan` 並重新核准。這個選項預設關閉，和匯入 Codex 偏好的 `inherit_config` 分開。啟用後，Codex 能讀到你的姓名和 email，推論時可能將它們傳給 OpenAI。

每次啟動時，capOS 依序讀取 `$XDG_CONFIG_HOME/git/config`（預設 `~/.config/git/config`）和 `~/.gitconfig`，相同欄位以後者為準。支援 Home Manager 指向 Nix store 的設定檔連結。只將 `user.name`、`user.email`、`init.defaultBranch`、`pull.rebase` 寫入暫存 HOME，不展開 `include` 或 `includeIf`。專案的 `.git/config`、alias、hooks、憑證、簽章金鑰和外部程式設定都不會匯入。

初始快照固定使用 `capOS <capos@localhost>` 和 `main`。後續 `git commit` 使用匯入的身分，`init.defaultBranch` 只影響新建的儲存庫。

### 一起匯出 Git 提交歷史

在私人 catalog 的 `[codex.review]` 和專案的 `[codex]` 都加入 `export_commits = true`。私人設定須有 `review = true` 和 `[codex.review.tools]`，專案須請求 `tools = true`。先處理舊變更集，再檢查 `capos plan`、重新核准並啟動新的 Codex。此選項與 `inherit_git_config` 獨立。

在沙箱內使用 `git commit` 拆分修改，保留最初的快照，完成後用 `/exit` 離開。回到主機執行以下命令。

```sh
capos list          # 顯示提交數量、有效時間和目標路徑
capos diff latest   # 逐筆檢查作者、訊息、差異及最後的工作區內容
capos apply latest  # 確認後重建提交並套用其餘修改
```

- 變更集有歷史時，`apply` 預設整組套用。提交依序接到工作階段開始時的主機分支，保留作者、作者時間、訊息、內容和執行權限。初始快照不匯出。新提交的 committer 是 `capOS <capos@localhost>`，提交 ID 會改變。主機端不執行 Git hooks、不簽章、不推送。最後未提交的檔案修改留在工作區，沙箱的暫存區狀態不會搬到主機。
- `capos apply latest --commits` 要求變更集必須有提交，適合避免意外只套用檔案。`capos apply latest --files-only` 只審閱和套用最終檔案差異，可以挑選檔案。完成後會消耗整份變更集，包含略過的歷史。若沒有淨檔案差異，請選擇套用歷史或用完整 ID 放棄。拒絕確認時會保留變更集。
- 主機需為已有提交且使用一般 `.git` 目錄的 SHA-1 儲存庫。若分支、HEAD 或專案快照有變動，暫存區有變更，或提交碰到主機原先未提交的內容，會拒絕重建歷史。其他未提交的檔案會保留。請避免同時對主機工作區寫入。不同檔案的變更會逐一生效，其他程序可能看到中間狀態。
- 只匯出從初始快照到沙箱 HEAD 的單一路徑，最多 64 個提交、512 筆檔案編輯、編輯前後合計 16 MiB。支援一般檔案和二進位資料，檔名和提交資訊需為 UTF-8。合併、改寫初始快照、額外簽章標頭、連結或子模組變更、受排除的中間版本等情況會略過歷史並警告，仍嘗試保存可匯出的最終檔案差異。
- **中間版本也會保存**，包括之後才移除的內容。請勿將憑證寫進提交訊息或專案檔案。提交身分與訊息由沙箱提供，請逐筆審閱。大型檔案、二進位檔案和過長的差異只有摘要或部分預覽。

#### 排查提交衝突

`capos diff latest` 會以唯讀方式預查提交能否重建。若有衝突，會先列出路徑和原因，再照常顯示提交及最終檔案差異。例如，工作階段開始時主機已修改 `notes`，並有未追蹤的 `draft.txt`，沙箱又提交了這兩個檔案，就會看到以下警告。

```text
Warning: Git commit replay blocked by conflicts:
  draft.txt: untracked host file in the session snapshot
  notes: tracked host file has uncommitted content changes
```

同一路徑只列一次，以第一筆編輯前的版本比對主機索引。即使後來還原該檔案，中間的提交仍可能帶入主機修改。執行權限不同、快照中缺少已追蹤的檔案、新路徑與已追蹤的檔案或目錄重疊，也會阻止重建。任何已暫存的變更都會阻止整組提交。

預查不會鎖定索引或寫入 Git 物件。`apply` 仍會在確認後鎖定索引並重新檢查。遇到上述衝突時會保留變更集，不會更新分支、索引或工作區。若工作區快照已改變，`diff` 和 `apply` 會先拒絕開啟變更集。

- 先在主機執行 `git status`、`git diff` 和 `git diff --cached`。若只有暫存區阻擋重建，先另存只存在暫存區的修改，再取消暫存並保持工作區內容不變，用 `capos diff <ID>` 重新檢查。
- 若只需要最終檔案差異，可用 `capos apply <ID> --files-only` 逐檔審閱，略過要保留主機版本的路徑。完成後整份變更集和提交歷史都會移除。沒有淨檔案差異時無法使用此選項。
- 若初始快照已包含衝突的主機修改，先保存需要的工作，再從乾淨的工作區啟動新工作階段。直接提交或 stash 主機修改會改變 HEAD 或工作區快照，舊變更集可能無法再使用。

#### 寫入失敗與重試

套用提交歷史時，capOS 先在 `.git` 下的私人暫存目錄準備所有檔案，再鎖定分支、重新檢查授權和工作區。替換檔案時保留原檔，安裝新索引後才請 Git 更新分支。這個流程需要工作區和 Git 目錄位於同一個支援交換檔案的檔案系統。純檔案模式（`--files-only`）仍依逐檔審閱結果回寫。

- 若寫檔、替換索引或更新分支失敗，capOS 會嘗試復原工作區與索引，保留變更集。先用 `git status` 和 `capos diff <ID>` 檢查結果，排除失敗原因後再執行 `capos apply <ID>`。若修正權限改變了快照，須先讓內容和權限符合原始快照，才能重新審閱。
- 若無法確認分支狀態、復原時遇到新的主機修改或檔案系統拒絕操作，錯誤會列出 `Recovery files` 路徑。請保留該目錄，先比對 `git log -1`、`git diff` 和 `git diff --cached`。目錄內的 `paths.json` 依序列出從 0 開始的編號所對應的路徑。編號檔案可能是原件或待套用的版本，請先核對。若有 `original-index`，它保留了原索引。
- 強制終止 capOS（SIGKILL）、斷電或同時寫入仍可能留下部分變更、Git 鎖和 `.git/capos-apply-*` 目錄。先確認沒有進行中的操作，再檢查檔案與 Git 狀態。

## 離線驗證

```sh
nix develop -c just macos-codex-native
nix develop -c just macos-codex-tools
```

第一條指令建置 capOS、用暫存 HOME 啟動已安裝的 Codex，分別測試 API 金鑰與訂閱模式的路由。兩者都由本機代理回覆 `capos-inference-ok`。接著會用 `gpt-6.3-astra` 的工具介面執行 `/bin/cat check.txt`，確認 Codex 能將檔案內容傳回本機代理。第二條指令驗證 Git 快照，並透過 Codex 的終端工具執行 devShell 指令和離線 Rust 測試。

`--check` 本身只測文字回覆，不讀取登入檔或 API 金鑰，也無法確認訂閱是否有效。下列命令可在本機驗證互動介面、專案複製與終端還原。送出一則訊息，收到模擬回應後用 `/exit` 離開。

```sh
target/debug/capos codex --native --subscription --check --project . --review --tty
```

若詢問是否升級模型，可選 **Use existing model**。預設使用 `gpt-5.5`，可用 `--model` 指定其他模型。不同版本或模型產生的工具和請求欄位可能被拒絕。測試環境為 Apple Silicon 與 Codex CLI 0.180.0，已驗證本機回應和工具呼叫，未驗證正式帳號的上游相容性與計費。

## 使用與審閱

省略 `--subscription` 時，正式執行需要在可信主機上設定 `OPENAI_API_KEY`，會產生 API 用量。下列範例也可加上 `--subscription` 使用訂閱。兩種模式都只應提供適合送到 OpenAI 的專案和輸入。

```sh
target/debug/capos codex --native --project . --review --tty
target/debug/capos codex --native --project . --max-requests 8 -- '檢查測試覆蓋範圍'
printf '%s\n' '說明如何測試這個函式' | target/debug/capos codex --native --pipe
```

- 未指定專案時工作區為空。單次提示須放在 `--` 後，以一個參數傳入。管線與互動模式互斥。
- 子程序可以用系統 shell 和工具讀寫副本。可用 `sh tests.sh` 跑只依賴系統工具的測試。`--tty` 提供 Codex 互動介面。模型執行的命令使用管線，無法另開虛擬終端。主機的 Cargo、套件快取及完整開發環境不會自動掛入。
- 用 `/exit` 正常結束。Ctrl-C 交給 Codex，**Ctrl-] 會強制停止並丟棄這次修改**。直接啟動時可指定 `--tty --idle-timeout 3600`，或用 `--timeout` 設定固定總時限。副本、工具設定和對話都會清除，請忽略 Codex 的 resume 提示。
- 使用上述 `review` profile 或 `--project PATH --review`，有檔案變更時會印出 `saved change set` 和 ID。逾時、程式異常退出或終端斷線時，capOS 會嘗試保存已寫入副本的修改，標記為 `incomplete` 並保留失敗狀態。請特別檢查未寫完的檔案。強制殺掉 capOS 本身、斷電或磁碟寫入失敗都可能無法保存。離線 `--check` 只在成功結束並通過本機推論驗證時保存。未啟用審閱時一律丟棄修改。

回到主機的專案目錄或子目錄後，先查看變更集，再於終端確認套用。

```sh
capos list
capos diff latest
capos apply latest
```

`list` 列出私人目錄中的變更集，`latest` 依目前所在專案選取。每次呼叫都會重新查找，若同時有多個工作階段，建議用 `capos diff ID` 和 `capos apply ID` 指定同一份變更。這兩個指令都接受 `capos list` 顯示的 12 碼短 ID。若有多筆符合，請用 `capos list --full` 取得更長的 ID。放棄單筆修改時，`capos discard ID` 仍須使用完整的 64 碼 ID。

變更集保存在專案外的私人目錄。第一次審閱會建立 `~/.config/capos`，既有目錄需屬於自己且權限為 0700。可用全域 `--config-dir` 指定既有的私人絕對路徑，後續動作須用同一目錄。變更集 24 小時內有效，過期後仍需主動丟棄。套用時會在終端審閱，純檔案模式可排除部分檔案。若可見的原始內容已變更，capOS 會拒絕套用。

### 清理過期的修改與提交歷史

保存的 Git 提交可能包含最後一版已刪除的資料。以下指令涵蓋所選 `--config-dir` 內**所有專案**建立滿 24 小時的變更集，包括標為 `incomplete` 的工作。

```sh
capos prune --expired             # 只預覽，核對目標、提交數與大小
capos prune --expired --confirm   # 在主機終端重新列出本批完整 ID 並詢問
```

輸入 `y` 或 `yes` 並按 Enter 會一併移除所列變更集與其中的歷史。直接按 Enter 會取消。清理不會改動專案，也無法保證清除備份或磁碟上的其他副本。

預覽成功、沒有候選或全部移除時回傳 0。取消、無法確認或指令錯誤時回傳 2。確認後有項目略過或失敗時回傳 3，已刪除的項目不會復原。可依[清理結果](general-purpose-execution.md#清理過期變更集)重新預覽剩餘項目。

## 隔離範圍

**不要把雲端憑證放進工作區、提示或工具輸出。** 能發送推論就能將讀到的內容放進請求。即使限制目的地，也無法保證提示裡沒有密鑰。

- 專案複製套用各層 `.gitignore`，固定略過 `.git`、`.codex`、`.claude`、`.aws`、`.ssh`、`.env`、`.env.*`、`.netrc`、`.npmrc`、`.kube`、`.docker`、`.gnupg`。檔名比對不分 ASCII 大小寫，不會掃描其他檔案的內容。包含 AGENTS.md 的專案指令仍可影響工具行為。
- 副本上限為 2 GiB、100,000 個項目，拒絕硬連結檔案。審閱會匯出一般檔案的新增、修改及個別項目的刪除，略過空目錄和被忽略的輸出。拒絕新增或修改符號連結、檔案類型替換，及會隱藏原有可見輸入的忽略規則變更。匯出封存檔上限為 256 MiB、10,000 筆。這些上限不限制執行期間的磁碟、CPU 或記憶體用量。
- capOS 透過 `sandbox-exec` 套用預設拒絕的 Seatbelt 規則，僅允許寫入工作副本、臨時 HOME、暫存目錄及必要裝置。為避免巢狀 Seatbelt 使工具失敗，Codex 本身會顯示 `danger-full-access`。外層規則仍套用至 CLI 和子程序。可使用系統工具、部分系統檔案和 Codex 管理偏好設定服務。若 CLI 位於 Nix store，也允許讀取及執行 `/nix/store` 的內容。沒有授予登入鑰匙圈權限。
- CLI 的 TCP 連線只可連到這次執行的本機代理。啟用 `socket_tests` 或 `pty_tests` 時，CLI 另可連到該次工作階段提出測試請求的 Unix socket。代理用隨機密碼驗證 CONNECT，在本機終止 TLS，檢查請求並由主機另建上游 TLS 連線。主機和代理必須受信任。不要公開子程序環境中的代理網址。主機重建認證標頭，拒絕重新導向。訂閱模式僅允許 `POST https://chatgpt.com/backend-api/codex/responses`，API 金鑰模式僅允許 `POST https://api.openai.com/v1/responses`。
- 只接受 32 MiB 以內未壓縮的串流推論 JSON，強制 `store=false`，拒絕服務端工具、遠端檔案、已儲存的對話參照及其他 API。模型清單、長對話壓縮及部分輔助功能可能失敗。`store=false` 無法保證供應商不保留任何資料。設定 `--max-requests` 可限制推論嘗試次數，包括工具後續推論、背景請求與重試，無法限制金額。
- 主機會記錄推論處理結果。CLI 本身的輸出仍可能包含提示或程式碼。高敏感度工作可使用[不授予網路的執行模式](general-purpose-execution.md#離線執行)。

設定依據可參考 [Codex 設定欄位](https://developers.openai.com/codex/config-reference/) 和 [Responses 用戶端工具搜尋](https://developers.openai.com/api/docs/guides/tools-tool-search#client-executed-tool-search)。
