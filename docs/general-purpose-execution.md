# capOS 作為通用執行環境

研究提案 · 2026-12-30 · 已實作離線 `exec`、管線、互動式終端、暫存工作區、單一工作區的即時與延後審閱回寫、離線 Cargo 建置、npm 和 pip 的受限下載與離線建置、單次 `exec` 的結構化結果與資源報告、一次性 VM 環境與程序控制、工作區分支及獨立產物匯出。專案 app 預設離線，可逐一核准受限的 HTTPS 目的地，持久 session 仍是提案。

若要在隔離環境使用 Claude Code，請參考[只開放 Messages 推論](claude-code.md)。可先用 `target/capos claude --check` 進行離線驗證。

AI CLI 的使用與權限範圍見 [Codex 原生沙箱與審閱](codex.md) 和 [Claude Code 原生與 VM 模式](claude-code.md)。

## 離線執行

在 Apple Silicon 執行 `nix develop -c just macos` 後，可從 repo 根目錄執行以下指令。Linux 在 Nix 開發環境中用 `cargo run -p capos --` 取代 `target/capos`，需要 KVM。

```sh
target/capos exec -- uname -sm
target/capos exec --workspace src=crates/script/src -- sed -n 1,5p src/lib.rs
```

每次呼叫都建立新的 Linux VM，從 `/work` 啟動。預設不掛載專案，也不提供網路代理或憑證。每個 `--workspace NAME=PATH` 都會把整棵目錄唯讀掛載到 `/work/NAME`，請只選可供程式讀取的資料。只有明確指定 `--review` 的工作區可匯出修改。CLI 將 guest 的退出碼傳回 shell，執行紀錄送到 stderr。預設在 VM 結束後讀回 stdout 和 stderr 的原始位元組，每個串流最多 4 MiB，截斷時在 stderr 顯示提示。stderr 也包含主機紀錄。Wasm 介面仍使用文字。

可選的 `guest-rootfs-rustfmt` 映像包含 Linux rustfmt。Apple Silicon 可用 `nix develop -c just macos-rustfmt` 建置並驗證直接執行與 Wasm 委派，再指定映像檢查其他目錄。

```sh
target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-rustfmt" target/debug/capos exec \
  --workspace src=crates/script/src -- rustfmt --edition 2024 --check src/lib.rs
```

### 互動式終端

在終端機執行以下指令可開啟 Linux Bash。第二個例子將指定目錄掛到 `/work/src`，可在 shell 中執行 `cd src` 編輯暫存副本。離開 VM 時丟棄修改。已經建置過舊映像的 Apple Silicon 使用者須先重跑 `nix develop -c just macos`。

```sh
target/capos exec --tty -- bash -i
target/capos exec -t --scratch src=./sample --timeout 300 -- bash -i
```

`--tty` 需要 stdin 和 stdout 都接到終端機。VM 內的程式取得 Linux PTY，stdout 和 stderr 合併，終端大小跟隨主機視窗。無法取得非零尺寸時預設 24 行、80 欄。guest 使用固定的 `TERM=xterm-256color`。整次執行仍受 `--timeout` 限制，預設 600 秒，鍵盤活動不會延長期限。

| 按鍵 | 作用 |
| --- | --- |
| Ctrl-C | 交給 guest PTY，通常中斷前景程式 |
| Ctrl-D | 交給 guest PTY，在 Bash 空白命令列通常會退出 |
| Ctrl-] | 由 host 攔截，停止本次 VM，CLI 回傳 2 |

主機在互動期間使用 raw mode，正常退出、逾時或收到 SIGTERM 後還原終端設定。SIGKILL 等無法攔截的情況不保證還原。終端所顯示的文字和控制序列來自 guest，請勿將其中的提示當成 capOS 授權請求。`exec --tty` 不開放網路，不能搭配 `--pipe` 或 `--review`。如需分開 stdout 和 stderr，請使用下方的管線模式。

若逾時、控制檔超額或管線中斷，主機會嘗試終止 VM helper。若無法在 250 毫秒內確認 helper 已退出，capOS 會回報 `exit unconfirmed`、PID 和暫存路徑，並嘗試在背景等待退出後清理。此時 helper 可能仍在執行。若 capOS 先退出，請確認該 helper 已結束，再清理訊息中列出的暫存目錄。

### 非互動管線

```sh
printf 'one\ntwo\n' | target/capos exec --pipe -- sed 's/^/guest: /'
target/capos exec --pipe -- head -c 5242880 /dev/zero </dev/null | wc -c
```

`--pipe` 將標準輸入交給命令，分開即時轉送 stdout 和 stderr 的位元組。第二個例子應輸出 5242880。使用管線或檔案提供 stdin，不需輸入時使用 `</dev/null`。這個模式不提供終端模擬，不與 `--review` 共用。可搭配唯讀和 scratch 工作區。程式的原始輸出可能含終端控制字元，處理不可信輸出時請將 stdout 和 stderr 導向檔案。stderr 仍含 host 的執行紀錄。

管線模式的 `/ctl` 唯讀，guest 經由四個明確映射的 vsock 連接埠分別傳送 stdin、stdout、stderr 和退出碼。host 只在兩條輸出管線都結束後接受完成狀態。資料不經過一般的輸出暫存檔，也沒有 4 MiB 讀回上限。若下游提前關閉造成寫入失敗，host 會停止 helper。若呼叫方保持 stdin 開啟，等待 EOF 的程式仍受 `--timeout` 限制。

### 結構化結果

```sh
target/capos exec --result /tmp/capos-result.json --timeout 30 \
  -- sh -ec 'exit 7'
printf 'CLI exit: %s\n' "$?"
cat /tmp/capos-result.json
```

`--result PATH` 讓主機把單次、非互動直接 `exec` 的結果寫入獨立檔案，不與 stdout 或 stderr 混合。程式在兩條輸出流寫出的任何位元組，包括偽造的 JSON、非 UTF-8 或大量資料，都不會進入這個檔案。`PATH` 必須位於所有授予的工作區之外，不能是目錄、符號連結或其他非一般檔案；主機在執行開始前建立或截斷檔案，結束後只由主機寫入一份 JSON。請每次使用新路徑，並把缺失、空白、截斷、非 UTF-8、版本不符或欄位矛盾的檔案都視為失敗，不要因 CLI 退出 0 就當成成功。

```json
{"version":1,"outcome":"completed","exit_code":0,"error_code":null,"duration_ms":812}
```

| 欄位 | 內容 |
| --- | --- |
| `version` | 預設為 `1`，明確指定 `--resources` 才用 `2`（見下節）。其他版本不相容，呼叫端必須視為失敗。 |
| `outcome` | `completed` 表示命令已結束且退出碼已知；`denied` 表示主機拒絕啟動；`timed_out` 表示 `--timeout` 到期；`environment_error` 表示執行環境或 helper 故障，未取得命令結果。 |
| `exit_code` | 命令的退出碼（0–255）。命令未結束或未取得退出碼時為 `null`，不以 0 佔位。命令自行呼叫 `exit 124` 時是 `completed`、`exit_code: 124`；真正逾時則是 `timed_out`、`exit_code: null`。 |
| `error_code` | 成功完成時為 `null`；其他情況為穩定的字串 `denied`、`timeout`、`environment_failed` 或 `export_incomplete`。`export_incomplete` 配搭 `completed` 與 `exit_code: 0`，代表命令成功但匯出未完整保留，CLI 仍回傳 3。 |
| `duration_ms` | 主機單調計時量得的毫秒數，含啟動與執行；供觀察，不保證固定精度。 |

CLI 本身的退出狀態維持既有規則：命令完成時回傳命令的退出碼；命令退出 0 但匯出不完整時回傳 3；主機拒絕、逾時、環境故障、參數錯誤或結果檔無法寫入時回傳 2。結果檔無法寫入時，CLI 以 2 失敗，即使命令本身成功；檔案可能缺失、空白或截斷，呼叫端不得判為成功。未指定 `--result` 時，CLI 的退出狀態、stdout 與 stderr 位元組及主機紀錄順序都不變。

`--result` 目前支援直接 `exec` 的單次非互動模式，包括預設讀回、`--pipe`、`--workspace`、`--scratch` 與 `--review ... --defer` 的延後審閱。`--app`、`--tty` 與需要終端互動的 `--review` 會以 `denied` 拒絕。文字診斷仍只供人閱讀；程式判斷請使用結果檔。

[probes/exec-result.py](../probes/exec-result.py) 是只依結果檔判斷成敗的範例呼叫端。它會拒絕缺失、截斷、欄位矛盾或版本不符的結果，並以 2 表示失敗。包裝模式會自行建立暫存結果檔；設定 `CAPOS_EXEC_RESULT` 可保留檔案供後續檢查。

```sh
python3 probes/exec-result.py target/debug/capos --timeout 30 -- sh -c 'exit 1'
# 已有結果檔時可單獨驗證；第二個參數是 CLI 的退出狀態。
# 驗證成功會回傳對應的退出碼（此例為 7）
python3 probes/exec-result.py --validate /tmp/capos-result.json 7
```

### 暫存工作區和資源限制

```sh
target/capos exec --scratch ws=./sample --cpus 1 --ram-mib 512 --timeout 30 \
  -- sh -ec 'cd ws && echo local > generated && cat generated'
```

`--scratch NAME=PATH` 讓 VM 在唯讀輸入上建立可寫的 OverlayFS，關機後丟棄整個上層。它不產生匯出封包，host 也不接受這個掛載的回寫。可與 `--workspace`、`--review` 同時使用，各掛載名稱須不同。這些掛載對同一個程式可見，因此程式仍可把資料複製到另一個允許審閱的工作區。

| 選項 | 可用範圍 | 預設 |
| --- | --- | --- |
| `--cpus` | 1–2 個虛擬 CPU | 2 |
| `--ram-mib` | 128–4096 MiB | 4096 MiB |
| `--timeout` | 1–600 秒 | 600 秒 |
| `--control-mib` | 1–512 MiB | 512 MiB |

逾時從 helper 啟動後計算，包含開機、命令執行和打包，不含主機準備輸入或人工審閱。每次開機都重新建立 `HOME=/tmp/home`、`TMPDIR=/tmp/tmp` 和 `CARGO_TARGET_DIR=/tmp/target`，共用上限為 VM 記憶體一半的 tmpfs。

`exec`、`npm-build` 和 `pip-build` 的 `--control-mib` 限制每次開機時 helper 建立的單檔大小。Host 約每 20 ms 和 helper 結束後檢查控制目錄與 helper 日誌的合計邏輯大小，超限就停止且不匯出。合計檢查有時間差，無法計入已刪除但仍開啟的檔案。工作區副本、跨階段依賴暫存區、呼叫方的輸出檔和既有 Wasm 委派不在此限制內。

### 單次資源報告

```sh
target/capos exec --result /tmp/build.json --resources --cpus 1 --ram-mib 512 \
  --require-quota guest-ram --timeout 30 -- sh -c 'echo ok'
```

`--resources` 選用結果格式 2；保留格式 1 欄位，新增 `resources`。Rust 的 `ExecOutcome::parse` 支援兩版；只接受第 1 版的 `probes/exec-result.py` 不要加此旗標。以下數字只涵蓋這次請求，尚未取得的樣本為 `null`。即使啟動遭拒仍列出**請求配置**，不表示已建立 VM。

| resources 欄位 | Linux KVM / Apple Silicon microVM | 其他後端（Wasm、原生程序） |
| --- | --- | --- |
| `vcpus`、`guest_ram_mib` | VM 配置的虛擬 CPU 個數與 RAM MiB，不是 CPU 時間或 host RSS 限額 | 不支援此介面 |
| `timeout_seconds`、`helper_elapsed_ms` | 主機截止秒數、從 helper 啟動到偵測退出或決定停止的毫秒數；外層 `duration_ms` 另含準備及收尾 | 同上 |
| `helper_sampled_peak_rss_bytes` | helper 常駐記憶體取樣峰值（bytes，約 20 ms 一次），不是 guest 用量或硬上限 | 同上 |
| `control_limit_mib`、`control_sampled_peak_bytes` | helper 單檔上限 MiB（受繼承的更低上限約束），以及上述控制目錄與日誌合計邏輯大小的取樣峰值（bytes） | 同上 |
| `control_exceeded` | 主機偵測到合計超限或 helper 收到 SIGXFSZ；停止且不匯出，`environment_error` 搭配 `control_limit`，CLI 退出 2 | 同上 |

`--require-quota` 可重複指定 `vcpus`、`guest-ram`、`timeout`、`control-file`。要求合計硬限額 `control-total`、主機記憶體、程序數、磁碟或網路等未支援項目，啟動前即 `denied`。逾時仍是 `timed_out` / `timeout`，不能由 guest 退出碼推斷 OOM 或其他限制。取樣可能漏掉短暫峰值。

### 離線 Cargo 建置

Apple Silicon 可執行以下命令建置獨立的 Linux 工具鏈映像，並用[測試專案](../probes/check-cargo.sh)驗證 `build.rs` 產生的檔案能在 VM 內使用，結束後主機目錄仍保持原狀。第二個命令適用於不需外部依賴的本機專案。

```sh
nix develop -c just macos-cargo
target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-cargo" target/debug/capos exec \
  --scratch project=./sample -- sh -ec 'cd project && cargo build --offline'
```

Linux 可在開發環境中執行 `nix build .#guest-rootfs-cargo --out-link target/guest-rootfs-cargo` 和 `cargo build -p capos`，再用 `CAPOS_ROOTFS="$PWD/target/guest-rootfs-cargo" sh probes/check-cargo.sh "${CARGO_TARGET_DIR:-target}/debug/capos"` 驗證。一般映像不包含 Cargo。上述測試不會下載 registry 套件，也不會沿用 host 的 Cargo 快取。

### 依賴下載與離線建置

`npm-build` 和 `pip-build` 分成**受限下載、離線使用**兩個權限階段。先凍結一次完整專案，從副本取出清單及鎖檔（須為普通檔案，每份上限 16 MiB）。下載開始後即使主機改了檔案，後續也只使用本次副本。每次呼叫有獨立的私人暫存目錄，不讀寫主機套件快取，不跨次共享依賴。

| 開機 | 可見資料與權限 | 通過條件 |
| --- | --- | --- |
| 1. 下載 | 只有清單、鎖檔及空的移交目錄。Host 限制 GET、HEAD 到 `--registry` 指定的單一 HTTPS origin 與路徑前綴，重新導向仍要逐次授權 | 套件工具驗證下載；匯出須完整，封包上限 256 MiB。主機只接收 npm 的 `_cacache` 目錄樹或 pip 的單層 `.whl` 普通檔，不收連結 |
| 2. 離線驗證 | 清單、鎖檔和剛移交的依賴副本，沒有專案原始碼、網路目的地、代理 CA 或注入的憑證 | 由 npm 或 pip 在全新環境實際離線安裝，缺少必要依賴或驗證失敗時不啟動建置 VM |
| 3. 離線建置 | 凍結的完整專案與同一批依賴，各用新的暫存掛載；不繼承驗證 VM 的修改或下載 VM 的網路權限 | 重新離線安裝，再執行專案腳本。回傳輸出和退出碼，丟棄建置產物，不寫回主機 |

三次開機各自套用 CPU、記憶體、控制目錄與逾時限制。私有來源可加 `--registry-ca /path/to/ca.pem` 和 `--credential bearer@env:PACKAGE_TOKEN`。主機只在授權範圍內注入憑證；`@file:` 指定的憑證須為專案外、無其他硬連結的普通檔。**建置腳本能讀取整個專案，包括 `.npmrc` 等檔案**，不要在其中放密鑰。下載 VM 能看到清單內容；依賴和輸出都視為不可信資料。

### npm 受限下載與離線建置

單一專案須有 `package.json`、`package-lock.json` 和 `build` 腳本。鎖檔版本限 2 或 3；每個套件的 `resolved` 必須落在授予的 HTTPS 前綴內，且有一筆 SHA-256、SHA-384 或 SHA-512 的 `integrity`。不接受另一份 `npm-shrinkwrap.json`、工作區連結、Git 或本地套件。下載與驗證使用 `npm ci --ignore-scripts`，驗證另加 `--offline`。只有建置 VM 執行含安裝腳本的 `npm ci --offline` 和 `npm run build`。

```sh
nix develop -c just macos-npm
target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-npm" target/debug/capos \
  npm-build ./sample --registry https://registry.npmjs.org/
```

### pip 受限下載與離線建置

`pip-build` 讀取 `requirements.lock` 和 `build.sh`。清單與鎖檔合一，所有直接和間接依賴都要列出。每個非空行只接受 `名稱==版本 --hash=sha256:摘要`（ASCII、64 個十六進位字元、每個版本一個 wheel 摘要），不接受註解、選項、其他來源、檔案引用或環境變數。請填入與目標 Linux 架構和 Python 版本相容的 wheel 實際摘要。下面的範例網址須替換成可信的 Simple index，索引與 wheel 檔都必須位於同一個核准前綴內，不能另外使用其他下載網域。

```sh
nix develop -c just macos-pip
target/with-vm env CAPOS_ROOTFS="$PWD/target/guest-rootfs-pip" target/debug/capos \
  pip-build ./sample --registry https://packages.example.org/simple/
```

`pip download --require-hashes --only-binary=:all: --no-deps` 只下載鎖定的 wheel，不建置原始碼套件。兩次離線安裝都用 `pip install --no-index --find-links=/work/cache --require-hashes --only-binary=:all:`，讓 pip 檢查完整依賴關係，不沿用映像中已安裝的套件。最後在 `/work/project` 執行 `sh build.sh`，`PYTHONPATH` 指向 `/tmp/site`，`PATH` 先找 `/tmp/site/bin`。

Apple Silicon 的 `just macos-npm`、`just macos-pip` 會建置各自映像，使用本機 HTTPS 測試來源，不向公開套件 registry 下載測試依賴。Linux 在 Nix 開發環境執行下列命令。這兩組測試需要額外映像，一般 `cargo test` 預設略過。

```sh
for kind in npm pip; do
  nix build ".#guest-rootfs-$kind" --out-link "target/guest-rootfs-$kind" || exit 1
  CAPOS_ROOTFS="$PWD/target/guest-rootfs-$kind" \
    cargo test -p capos --test "$kind" -- --ignored --test-threads=1 || exit 1
done
```

### 審閱後回寫

```sh
target/capos exec --review ws=./sample -- sed -i 's/old/new/g' ws/message.txt
```

`--review NAME=PATH` 每次限一個目錄，可搭配其他唯讀工作區。stdin 和 stderr 都須連接終端。命令結束後先審閱，再顯示 guest 輸出。按 `y` 採納全部、`p` 指定排除項目、`N` 拒絕，遇到需特別注意的檔案時也可用 `s` 排除它們。核准後仍須通過 host 的路徑和檔案檢查。

Host 用私有副本提供 VM 輸入和 diff 基準。上限是 2 GiB、100,000 個項目、128 層目錄。核准後重新檢查整棵授權目錄的檔案內容、權限、連結目標和目錄身分。即使只有無關檔案變動也會停止整批回寫。複製和重新檢查均非原子操作，請使用小目錄並避免其他程式同時寫入。開始套用後若部分項目遭拒，已寫入的檔案不會回滾。

逾時、helper 失敗、guest 回報非零退出或缺少打包成功標記時不回寫。審閱用的 tar 上限為 256 MiB、10,000 個標頭，需含完整結尾。這項檢查在讀取時執行，另有前述控制目錄限制。guest 回報和打包標記由 VM 提供，無法獨立證明不可信程式的執行結果。審閱仍須人工核准。

CLI 保留 guest 的非零退出碼。guest 成功但匯出遭拒、部分採納、發生衝突或封包不完整時，CLI 回傳 3 並在 stderr 說明原因。CLI 本身的錯誤回傳 2。既有 Wasm 委派沿用原本的非零退出匯出規則。

## 產品切入點

> A capability-based execution environment for untrusted applications, tools, and AI agents.

建議先服務一類使用者：需要在本機專案上執行第三方 CLI，又想控制程式能讀到哪些資料、能把資料送到哪裡、能留下哪些修改的開發者。第一版支援非互動 Linux CLI 和既有 capOS Wasm component。暫不承諾任意 WASI、GUI、任意 TCP 或跨平台相同行為。

用同一個專案示範三種工作。先讓離線 formatter 產生可挑選的修改，再讓測試讀取這些輸入且所有建置產物都留在 VM，最後讓 AI CLI 使用一個指定 API。每一步都能說明新增了什麼權力。第一步就能驗證核心價值，無須帳號、代理伺服器或 daemon。

| 參考設計 | 可借用的部分 | capOS 應驗證的差異 |
| --- | --- | --- |
| [Docker Sandboxes](https://docs.docker.com/sandboxes/architecture/) 的本機 VM、代理與憑證替換 | 憑證留在 host，讓既有工具照常送出請求 | 同一目的地能否套用 method、path、逐次核准，並與檔案審閱共用執行紀錄 |
| [Anthropic sandbox-runtime](https://github.com/anthropics/sandbox-runtime) 的任意指令介面、Linux bubblewrap 和 macOS sandbox-exec | 使用者先選程式和參數，平台差異留給後端 | 後端無法保證唯讀分享或審閱後回寫時，啟動前明確拒絕 |
| [Flatpak portals](https://docs.flatpak.org/en/latest/sandbox-permissions.html#portals) 的資源選擇 | 由使用者在受信任介面授予具體資源 | 核准一次匯出不應讓下次執行取得直接寫入權 |

差異要用實際操作展示。使用者能在啟動前看到權限上限，在執行中決定是否送出一個請求，結束後只採納部分修改。已送出的 HTTP 請求無法隨檔案一起撤回。

## 初始實作的邊界（`0c1a2af`）

| 觀察 | 對設計的影響 |
| --- | --- |
| [CLI](../crates/host/src/main.rs) 的頂層入口是 component，分派前建立 Wasmtime engine。[VM](../crates/host/src/handlers/vm.rs) 已能直接接受 argv 和 HandlerSet，拒絕巢狀 executor | 先加薄的 native 入口，延後建立 Wasmtime。保留 Wasm 委派子程式的 WIT |
| [runtime](../crates/host/src/runtime.rs) 在 Wasm 呼叫 executor 時包上 Recorded 和 RecordedWorkspace | 直接呼叫 VmExecutor 會漏掉這層。抽出共用的紀錄包裝，在每次委派套用一次，用 parent ID 關聯，測試零遺漏和零重複 |
| [Workspace](../crates/host/src/handlers/mod.rs) 交出開啟的目錄描述符。[init](../guest/init.sh) 以唯讀分享作為下層，另用 tmpfs 接收寫入 | VM 內讀檔不經 Workspace::read。只在 read 過濾檔案的 wrapper 無法限制整棵掛載樹。任何過濾都要在提供給 VM 的樹上實現 |
| [Held](../crates/host/src/handlers/hold.rs) 可逐次核准 Wasm 寫入與 HTTP，VM 則每個 workspace 審閱一次 export | 核准粒度應顯示在計畫中。現有 Wasm 寫入可能立即生效，無法承諾整次執行回滾 |
| VM 讀到有效 exit 檔後就走 export，包含非零退出。逾時會終止 helper 並提前返回。拒絕項目另存於 refused | 新入口須獨立回報程式結果、匯出結果和基礎設施錯誤。避免改變既有 Wasm 子呼叫語意 |
| [helper](../crates/host/src/vm_helper.rs) 設 HOME=/root，rootfs 唯讀。[init](../guest/init.sh) 從 /work 啟動，輸出先落在 /ctl。host 每個輸出只讀 4 MiB 並有損轉成 UTF-8 | 先提供可寫且用後即棄的 HOME、TMPDIR 和明確 cwd。4 MiB 是讀回上限，仍需限制 host 暫存空間。管線需要原始 bytes 和明確截斷訊號 |

## 專案工具與授權

使用者在可信環境維護 `~/.config/capos/catalog.toml`，目錄須由本人擁有且權限為 700。也可用全域選項 `--config-dir /absolute/path` 指定私人目錄。catalog、capos 本身、helper、動態函式庫和映像須放在專案之外。請使用自己管理的可信安裝與固定映像，避免從待執行的專案載入 runtime。

同一份 `capos.toml` 可以同時請求 VM 工具和 Apple Silicon 的原生助理。專案選擇 profile，明列需要的額外權限，私人 catalog 設定上限。例如，只有專案在 `[codex.tests]` 請求 `pty = "ask"`，而對應的私人 profile 也允許 `pty_tests = true` 並提供工具包時，Codex 才能提出 PTY 測試請求。每次執行仍須由你核准。設定與升級步驟見[原生 profile](codex.md#用-profile-直接啟動)。

以下使用 Apple Silicon 的範例路徑。先在可信的 capOS checkout 執行 `nix develop -c just macos-rustfmt`。將範例中的路徑替換成實際絕對路徑。helper、libkrun 的位置見 `target/with-vm`。下文的 `capos` 指 `target/debug/capos`。

```toml
# ~/.config/capos/catalog.toml
helper = "/opt/capos/target/macos-helper"
libkrun = "/opt/capos/target/macos-libs/libkrun.1.dylib"

[apps.fmt]
command = "project-fmt"
rootfs = "/opt/capos/target/guest-rootfs-rustfmt"
entry = "/bin/rustfmt"
workspace = "src"
access = "review"
arguments = "paths"
environment = ["LANG"]
```

專案只能引用工具，不能指派 host runtime。每個 app 掛載一個專案根目錄下的直接子目錄，拒絕符號連結。該目錄也是 guest 的工作目錄。以下範例將 `main.rs` 解讀為 host 專案的 `src/main.rs`。

```toml
# 專案的 capos.toml
[apps.fmt]
cwd = "src"
environment = ["LANG"]

[apps.fmt.workspace]
src = "review"
```

`access` 上限由低到高是 `ro`、`scratch`、`review`。審閱回寫仍需另外在終端核准。參數模式 `none`（預設）拒絕所有參數，`paths` 僅允許不以短橫線開頭且不含上層目錄的相對路徑，`any` 逐項轉送任意參數。參數檢查不限制工具在 VM 中啟動子程序。環境變數目前只支援雙方明列的 `LANG`。工具名稱、命令名稱及目錄名稱須以小寫英文字母開頭，最多 64 個字元，另可使用數字、點、底線與短橫線。

### 只讓指定 app 使用 HTTPS

每個 VM app 預設離線。若要讓 `lookup` 查詢套件版本，先在私人 catalog 選定包含 `/bin/curl` 的可信映像，並設定一個 HTTPS 目的地。請換成實際的映像路徑和服務網址。保留前例的 `helper` 與 `libkrun`。

```toml
# 加入私人 catalog.toml
[apps.lookup]
command = "project-lookup"
rootfs = "/opt/capos/target/guest-rootfs"
entry = "/bin/curl"
workspace = "public"
access = "ro"
arguments = "any"

[apps.lookup.https]
name = "registry"
url = "https://packages.example.org/pkg"
methods = ["GET", "HEAD"]
```

在專案根目錄建立 `public/`，只放可以分享的檔案。專案可以引用同名目的地，並將方法和路徑縮小到實際需要的範圍。

```toml
# 加入專案 capos.toml
[apps.lookup]
cwd = "public"
workspace = { public = "ro" }

[apps.lookup.https]
name = "registry"
prefix = "/pkg/public"
methods = ["GET"]
```

執行 `capos plan`。在 `lookup` 下核對唯讀工作區、`registry` 的網址與 `[GET]`，其他未請求 HTTPS 的 VM app 會各自顯示 `offline`。按[手動啟用](#手動啟用)核准整份計畫後，可執行下列命令。啟用 wrapper 後也可用 `project-lookup` 傳入相同參數。

```sh
capos exec --app lookup -- --fail https://packages.example.org/pkg/public/demo
```

**程式及其子程序能把讀到的資料送往獲准服務，即使只允許 GET，也能透過 URL 和標頭傳送。** 範例允許任意 curl 參數，請一併審查輸入目錄與服務。主機執行紀錄只顯示目的地範圍及請求結果類別，工具自行輸出的內容仍可能含敏感資料。

- 每個 app 限一個 HTTPS 目的地，只支援 `GET`、`HEAD` 和 `ro` 工作區。目的地名稱沿用工具名稱規則，須與工作區名稱不同。專案不能設定服務網址、CA 或主機憑證。
- URL 和前綴使用 ASCII，不含查詢字串或片段。`prefix` 從 `/` 開始，按完整路徑段比對。上例允許 `/pkg/public` 本身和子路徑，拒絕 `/pkg/publicity`、其他來源、`HEAD` 和 `POST`。重新導向後的每個請求都須重新通過主機代理檢查。
- 只有私人 catalog 設定 HTTPS 時，app 仍離線。未使用 `--app` 的直接 `exec` 也維持離線。`batch` 只接受離線 app，即使只有一步也一樣。
- 變更任一份設定後須重新核准。撤權會阻止後續啟動，已啟動的 VM 保留當次授權直到結束，已送出的請求無法撤回。

### 同一個 app 的批次執行

`capos batch` 讓已核准的同一個 app 在一次開機內依序執行。每個 `--step` 是一個 JSON 字串陣列，只包含該次呼叫的參數。空陣列 `[]` 表示無參數。以本頁的 `fmt` 和下節的 `build` 設定為例，先核准對應專案再執行。

```sh
capos batch --app fmt --defer \
  --step '["main.rs"]' --step '["lib.rs"]'

capos batch --app build \
  --step '["build","--offline"]' --step '["test","--offline"]'
```

主機先按 catalog 逐步檢查全部參數。任一步不符合權限，整批都不啟動。參數按原值傳入，保留空字串和空格。每步都使用同一個 entry、cwd 與環境授權。全部步驟共用工作區、HOME、暫存檔、程序環境和 VM 資源上限，前一步留下的檔案或背景程序可能影響後續步驟。只把信任範圍一致的工作放在一起。批次中途撤權和單次呼叫一樣，不會中止已啟動的 VM。

遇到非零退出碼就停止並回傳該退出碼。各步輸出按串流合併，整批共用逾時和輸出上限。`review` 在全部成功後只審查一次合併差異，搭配 `--defer` 只保留一個變更集。開啟 Cargo 快取時，所有步驟的參數、順序和分組都納入快取鍵，整批成功才會嘗試發布。

### 離線 Cargo 短期快取

預設關閉。只有私人 catalog 和專案都明列 `cargo_cache = true`，且使用 `/bin/cargo` 與 `scratch` 時才會啟用。請保留工作區名稱 `capos-cache` 給快取掛載。Apple Silicon 可執行 `nix develop -c just macos-cargo` 建立映像並測試。Linux 可在前述 Cargo 開發環境執行 `CAPOS_ROOTFS="$PWD/target/guest-rootfs-cargo" bash probes/check-cargo-cache.sh "${CARGO_TARGET_DIR:-target}/debug/capos"`。也可以用 [`just linux-vm-test`](../README.md#linux-kvm-專項驗收) 一併執行兩項探測。

```toml
# 加入私人 catalog.toml
[apps.build]
command = "project-cargo"
rootfs = "/opt/capos/target/guest-rootfs-cargo"
entry = "/bin/cargo"
workspace = "crate"
access = "scratch"
arguments = "any"
cargo_cache = true
```

```toml
# 專案 capos.toml，Cargo.toml 位於 crate/ 內
[apps.build]
cwd = "crate"
cargo_cache = true
[apps.build.workspace]
crate = "scratch"
```

執行 `capos plan` 時會顯示快取的範圍與上限。依下節核准後，可連續執行兩次 `capos exec --app build -- build --offline`。CLI 在 stderr 顯示 `Cargo cache miss` 或 `Cargo cache hit`。命中表示主機交付了驗證過摘要的封包，Cargo 仍會自行判斷是否重建。

- 每次都從新的 VM 和工作區副本開始。快取綁定專案、app、同一次核准、工具鏈身分、整棵工作區的基準摘要、參數、獲准的 LANG、CPU 與記憶體。即使只改一個檔案也會重新建置。工具鏈沿用 profile 的可信映像假設，另檢查 `/bin/rustc` 所指檔案的身分。
- 每個專案的每個 app 在私人設定目錄只有一個 `cargo-<專案摘要>-<app>` 檔案。未命中時，成功的建置才會嘗試儲存 `CARGO_TARGET_DIR`，發布前重查核准並以原子更名替換。快取封包最多 64 MiB，有效期一小時，讀取不續期。過期檔案在下次成功替換或 `capos revoke` 時清除。撤權不會中斷已啟動的 VM。
- **快取可能含可執行檔和機密資料。** Guest 內的建置腳本可影響封包內容。主機只轉存封包，在下一次符合條件的 guest 內解包。還原時調整建置產物時間以補償主機與 guest 時差，保留原始碼時間。專案目錄、HOME 和 registry 快取都不會回寫。若建置依賴即時外部狀態或非確定性輸出，請保持關閉。

若同一組輸入只執行一次，可保持快取關閉，省去打包和儲存成本。[不同封包大小的量測](vm-benchmarks.md#不同-cargo-快取大小的成本) 顯示，在這個測試專案中，約 61 MiB 的快取需要再命中兩次才能抵銷第一次發布的額外時間。

### 手動啟用

對不信任的 repo，從可信 shell 明確指定 `--project`，不要執行該 repo 的 `.envrc` 或 flake。先檢查計畫列出的所有 app、路徑和權限。即使提供 `--app` 驗證參數，核准範圍仍包含整份專案請求。`capos approve` 會在終端顯示整份計畫，輸入 `y` 或 `yes` 才會核准。若等待確認時設定變動，指紋比對失敗就會停止。

```sh
capos plan --project ./sample --app fmt -- main.rs
capos approve --project ./sample
capos exec --project ./sample --app fmt -- main.rs
```

`capos plan` 在終端顯示 12 碼計畫 ID 和目前核准狀態。`capos plan --full` 或將輸出導向檔案時，最後一行會列出完整指紋。非互動核准請用 `capos approve --project ./sample --fingerprint "$REVIEWED_FINGERPRINT"`，只傳入已審閱的完整指紋。請勿自動核准新計畫。

在可信專案目錄中，也能用下列指令使用 wrapper。若 PATH 中已有同名命令，請在 catalog 調整 `command` 再重新核准。

```sh
bin="$(capos activate)" && PATH="$bin:$PATH"
project-fmt main.rs
capos revoke
```

`activate` 只將私人 wrapper 目錄印到 stdout。wrapper 綁定核准時的專案路徑和目錄身分、工作區身分、兩份設定內容、CLI、helper、libkrun、映像與入口。每次執行都重新檢查。離開專案樹、替換工作區、更新 policy 或撤銷後，舊 wrapper 會拒絕啟動。重新核准會發出新識別碼，舊 shell 的 wrapper 不會重新生效。撤銷不會中止執行中的 VM。映像與 runtime 採用解析後的路徑和檔案系統身分比對，沒有逐檔驗證整棵映像的內容。請將它們視為可信且不可變的相依項。

即時審閱與延後套用都會在終端確認後重查原核准。若在等待確認時從另一個終端撤權，即使再核准相同設定，舊程序也無法寫回。延後審閱的變更集仍會保留，但失去原核准後無法再預覽或套用。

使用 `exec --app` 時不能另外傳入工作區、管線、互動式終端或網路授權。可用 `exec` 的資源選項進一步縮小預設上限。下表保留後續設計方向。

| 維度 | 合併規則 |
| --- | --- |
| 身分 | 固定 image、入口與 backend 必須匹配。專案不能指定 host 路徑、動態函式庫、Nix expression 或憑證來源。需留意目前 VmConfig::from_env 接受 CAPOS_LIBKRUN 和 CAPOS_ROOTFS，正式 profile 應由可信設定解析 |
| 工作區 | 依使用者授予的目錄 handle 取得子目錄，拒絕越界與重疊別名。cwd 只解析到已授予的 guest 目錄。第一版採單一 workspace |
| 寫入 | 分開表示可讀範圍、guest 可寫層、允許匯出範圍及核准義務。ro 無可寫層，scratch 用後丟棄，review 需核准。任何要求核准的層都保留，首版不開直接回寫 |
| 網路 | 引用使用者命名的 destination。依 [Scope](../crates/host/src/handlers/net.rs) 比對完整 origin、方法子集與有路徑段邊界的前綴。請求超出 catalog 上限時拒絕整份計畫。VM app 不提供主機憑證注入 |
| 環境及資源 | 僅傳遞明列且獲准的變數，保留 PATH、HOME、代理、CA 與 loader 設定給 runtime 管理。記憶體、時間、輸出和暫存配額取最小上限 |

明確要求卻無法提供的能力在啟動前報錯，列出是哪一層限制。即使 plan 通過，實際效果仍須經 handler 或由後端強制限制。原生程式可在 VM 內啟動其他程式，應假設整棵程序樹都能使用已授予的能力。

**讀取與外送要一起審。** 即使 review 拒絕所有寫入，掛載的 .env、.git 或金鑰仍可能已被讀取。允許 GET 也能透過 URL 傳資料。預設只分享明選的輸入，對「可讀原始碼且可連外」特別提示。現有 Held 顯示 method、path 和 body 大小，不能據此聲稱使用者確認過內容。憑證注入能隱藏 token，仍授予代用該帳號的權力。

## 執行與回寫

1. 先解析純資料的請求，再由 host 取得具體 handles，產生一次性的啟動計畫。Wasm 分支沿用 runtime::run，native 分支交給 VmExecutor。兩者共用授權、紀錄與結果格式。入口建立 VM 的權力不轉交給 guest。
2. 第一版 review 對明選的小目錄建立獨立輸入副本，記錄基準內容、類型、連結和可執行位元。複製不得跟隨指向外部的連結，不用可變檔案的 hard link。設定檔數和總量上限。一般逐檔複製無法保證整棵樹同一時間點的一致性。
3. VM 讀取固定副本，修改進 overlay。結束後沿用 [Changes](../crates/host/src/handlers/changes.rs) 解析不可信 archive，限制總量與項目數。沒有可信完成狀態、逾時、非零退出或封包不完整時，新入口預設不套用。這需要在 VM 呼叫 export **之前** 決定，等 ExecResult 回來才判斷已太晚。
4. 以基準產生 diff，顯示刪除、目錄替換、連結、模式變更及無法完整預覽的內容。核准後再次核對 host 目標和祖先，目錄替換也要檢查新增的後代。衝突就保留 host 內容並回報。沿用既有敏感檔案與路徑檢查。檢查後再寫入仍有競態，首版限單一寫入者，不宣稱多檔原子更新。
5. 分別記錄 guest exit、執行中斷原因、實際採納、拒絕和衝突。無可信核准介面時拒絕需要核准的效果。CLI 對未完成匯出給出可供 CI 辨識的失敗結果，保留原始 guest 狀態。

### 延後審查

`--defer` 可搭配一個 `--review` 或已核准且具 review 權限的 `--app`。先準備專案外、由目前使用者持有且權限為 0700 的 `~/.config/capos`，也可用全域 `--config-dir` 指向其他私人目錄。成功且有修改時，主機在 guest 輸出後將變更集 ID 印至 stderr。

```sh
capos exec --review src=./src --defer -- sed -i 's/old/new/g' src/example.txt
capos list
capos diff "$id"
capos apply "$id"       # 需要互動終端
# 或放棄這組修改
capos list --full
capos discard "$full_id"
```

把 `id` 設為收據或 `capos list` 中的變更集 ID。終端預設顯示 12 碼，重新導向時保留完整 64 碼。`diff` 和 `apply` 接受至少 12 碼的小寫十六進位前綴，必須在整個私人目錄中唯一。若有重複，請用 `capos list --full` 查看完整 ID。也可以進入目標工作區，在上例中為 `./src`，執行 `capos diff latest` 和 `capos apply latest`。`discard` 只接受完整 ID。

私人目錄中的 `changes-<id>` 包含目標、基準摘要和完整匯出檔，可能含敏感內容。主機會驗證整份檔案的 SHA-256，重新解析匯出檔，並比對整棵工作區。專案工具還需保有同一次核准，撤銷後重新核准也不能沿用舊結果。終端確認後再查一次授權及工作區。

拒絕或衝突會保留變更集。完成套用後刪除，包括只採納部分檔案的情況，未完整套用時回傳 3。變更集建立滿 24 小時就無法再用 `diff` 或 `apply`，檔案仍占用磁碟。

### 一次性 VM 環境

`capos env` 在私人設定目錄記錄已核准的離線 app、專案、核准世代摘要和輸入指紋，不儲存 VM 或可重用的授權。以下假設已核准 `edit`，入口是 `/bin/sh`，參數政策允許這些命令。建立和執行預設從目前目錄找專案，也可指定 `--project PATH`。

```sh
id=$(capos env create --app edit)
capos env inspect "$id"                    # JSON
capos env run "$id" --timeout 30 -- -ec 'pwd; ls'
capos env run "$id" --artifact report -- -ec 'ls > /work/artifacts/report'
capos env destroy "$id"                    # 可重複執行
```

每次 `run` 重查專案、核准、映像、參數政策與工作區指紋，再把這次檢查的副本交給新 VM。工作區內容改變時須建立新環境；撤權後重新核准也不能沿用原 ID。首版不接受 HTTPS 或跨次 Cargo 快取。每個環境一次只允許一個執行，其他環境可並行。

| 狀態 | 存活範圍 |
| --- | --- |
| 工作區 | `ro` 維持唯讀；`scratch`、`review` 都是本次可寫、結束丟棄，不回寫主機 |
| HOME、TMPDIR、Cargo target、程序 | 每次重新建立；停止 VM 後不保留背景程序或快取 |
| 產物 | 只有明列的 `--artifact` 可獨立保存，依[產物匯出](#產物匯出)取回，不自動掛至下一次執行 |
| 環境資料 | 保留到 `destroy`；要在多步之間延續修改請用[工作區快照與分支](#工作區快照與分支) |

`inspect` 回報 `ready`、`busy`、`stale` 或 `cleanup_unconfirmed`。執行中拒絕銷毀。主機收到中斷訊號或發現父程序退出時會停止 helper 並等待回收。若主機程式被強制終止或回收未確認，`run`、`destroy` 都拒絕操作；請檢查 `residue` 所列目錄、helper 及暫存位置，確認原程序已結束再人工清理殘留。不要只依紀錄中的 PID 發送訊號，PID 可能已被重用。

### 同連線程序控制

`capos env run ID --control-fd FD [--tty] -- ...` 每次只啟動一個已核准的離線 app，沿用上節的檢查、時限與回收規則。呼叫端建立專用的 Unix stream socket pair，把其中一端作為 `FD`（大於 2，不能與標準串流共用）傳給 CLI，自己保留另一端。此通道不交給 helper 或 guest。沒有背景服務、重新連線或跨次操作；不能同時要求 `--artifact`。

- **預設管線**：stdin 必須重新導向，關閉寫端送 EOF。stdout、stderr 分開傳送 guest 原始位元組，請同步排空兩者。不同於 `exec --pipe`，主機紀錄與診斷放在控制通道的最終事件中，不會占用 stderr。下游提早關閉造成寫入失敗時會停止 VM。
- **`--tty`**：stdin、stdout 都須接終端。guest PTY 合併兩條輸出流，經 stdout 送出，大小跟隨主機視窗。按鍵、Ctrl-D、Ctrl-] 和終端還原規則同 `exec --tty`；Ctrl-C 中斷 guest 前景程序，不等同取消整台 VM。

控制通道雙向使用 UTF-8 JSON，每行一筆，以 LF 結尾。等待就是持續讀取事件，直至 `finished`，並等待 CLI 退出。不要關閉控制通道來表示 stdin EOF。

| 方向 | 訊息與語意 |
| --- | --- |
| 主機 → 呼叫端 | `{"event":"started","process":"…"}`：已啟動 helper，不保證 guest 已就緒。`process` 綁定環境與本次隨機值，請原樣傳回，不能用 PID 代替。 |
| 呼叫端 → 主機 | `{"cancel":"…"}`：只接受本連線的 `process`。停止整個 VM（含子程序）並等待回收。每行最多 256 bytes，不含 LF。 |
| 主機 → 呼叫端 | `{"event":"rejected"}`：格式或代號不符，包括過期或其他環境的代號。拒絕此要求，原程序繼續。 |
| 主機 → 呼叫端 | `{"event":"finished","process":"…","result":{…},"audit":[…],"diagnostic":null}`：唯一最終事件。啟動前遭拒或失敗時可直接收到此事件，`process` 為 `null`。紀錄和診斷只供人閱讀，可能含不可信文字。 |

`result` 沿用[結構化結果](#結構化結果)的欄位，這個介面固定使用 `version: 3`，無 `resources` 或匯出。明確取消且確認回收時，`outcome` 和 `error_code` 都是 `cancelled`，`exit_code` 為 `null`；若主機先觀察到自然退出，則回報命令結果。回收未確認時回報 `environment_error`，請再用 `env inspect` 檢查。CLI 在 `completed` 時回傳命令退出碼，其他情況回傳 2。控制通道斷線、要求超長或無法送出事件時會中止執行；結果缺失、截斷、重複、代號或版本不符都不能判為成功。

以下 Python 範例以已核准的 `/bin/sh` app 執行 `cat`，將環境 ID 作為腳本第一個參數傳入。指定第二個參數 `cancel` 可改測取消。

```python
import json, socket, subprocess, sys

client, child = socket.socketpair()
fd = child.fileno()
cmd = ["capos", "env", "run", sys.argv[1], "--control-fd", str(fd), "--", "-c", "cat"]
with client, client.makefile("rb") as events, subprocess.Popen(
    cmd, pass_fds=(fd,), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE
) as proc:
    child.close()
    first = json.loads(events.readline())
    if first["event"] != "started":
        raise SystemExit(str(first))
    token = first["process"]
    if sys.argv[2:] == ["cancel"]:
        client.sendall(json.dumps({"cancel": token}).encode() + b"\n")
    out, err = proc.communicate(b"hello\n")  # 同時寫入、關閉 stdin 並排空兩條輸出流
    last = json.loads(events.readline())
    result = last["result"]
    if (last["event"] != "finished" or last["process"] != token or events.read()
            or result["version"] != 3 or result["outcome"] != "completed"
            or result["error_code"] is not None or result["exit_code"] != 0 or proc.returncode != 0):
        raise SystemExit(str(last))
    print(out, err)
```

### 本機服務與連接埠轉送

離線 VM 內有私人 loopback，不必轉送就能在同一次執行中測試服務。以下例子只在 VM 內提供測試頁：

```sh
capos exec -- sh -ec 'mkdir /tmp/site; echo ready >/tmp/site/index.html
  httpd -p 127.0.0.1:8080 -h /tmp/site
  curl -fsS http://127.0.0.1:8080/'
```

需要主機預覽時，只有擁有者能在[同連線程序控制](#同連線程序控制)的啟動參數加上 `--forward HOST:GUEST`。例如把上節 Python 的 `cmd` 改為：

```python
cmd = ["capos", "env", "run", sys.argv[1], "--control-fd", str(fd),
       "--forward", "0:8080", "--timeout", "60", "--", "-ec",
       "mkdir /tmp/site; echo preview >/tmp/site/index.html; exec httpd -f -p 127.0.0.1:8080 -h /tmp/site"]
```

在 `started` 後再讀一行事件，確認是 `{"event":"forwarded","process":"…","host":49152,"guest":8080}` 且代號相符，才向 `http://127.0.0.1:49152/` 發出請求（以實際 `host` 為準）。預覽完送出 `cancel` 並等候 `finished`，預期結果為 `cancelled`。若未偵測到服務，可能只有 `finished`，沒有 `forwarded`。指定主機埠 `0` 由系統選埠；指定非零埠若衝突則中止本次 VM，不改用其他埠。

一次只轉送一個 IPv4 TCP 埠，方向是主機 `127.0.0.1:HOST` 到本次 VM 的 `127.0.0.1:GUEST`，最多四條同時傳輸的連線。沒有主機對外監聽、反向撥號、其他 VM 或 LAN 路由。控制目錄唯讀，兩個額外 vsock 埠只對應本次執行的資料與服務狀態。guest 約每 50 ms 檢查原監聽 socket，消失後主機關閉轉送及現有連線，不跟隨下一個服務。服務狀態是 guest 提示，不是身分證明。主機在轉送期間持續檢查核准世代；撤權、取消、控制連線斷開、逾時或程序結束都會關閉監聽和既有連線，不支援背景轉送。

**主機上的其他程序也可連入。** loopback 不驗證身分；服務須自行認證，請勿開放敏感內容。VM 內的程式可控制回應，勿將預覽當成可信網站。

### 工作區快照與分支

使用已核准且離線的 `review` app。以下假設 `edit` 的入口是 `/bin/sh` 且允許這些參數。`run` 沿用該 app 的映像、入口、參數限制、工作目錄及環境設定，不能另選命令或追加主機掛載。

```sh
base=$(capos snapshot create --app edit)
a=$(capos snapshot fork "$base")
b=$(capos snapshot fork "$base")
capos snapshot run "$a" -- -ec 'echo first > result'
capos snapshot run "$b" -- -ec 'echo second > result'
capos snapshot restore "$a"      # 只重置 a，不回滾主機
set_id=$(capos snapshot review "$b")
capos diff "$set_id"           # 仍須 capos apply 並在終端核准才回寫
capos snapshot drop "$base"     # 停止建立新分支；既有分支仍可還原
capos snapshot drop "$a"
capos snapshot drop "$b"        # 最後一個引用釋放後刪除基底
```

基底只供讀取，分支與每次執行都完整複製（每次輸入最多 100,000 項、2 GiB），存於私人設定目錄。凍結時沿用原生審閱的過濾規則，略過 `.git`、`.gitignore` 規則排除的檔案和 `.env`、`.ssh` 等已知憑證路徑，拒絕硬連結；一般檔案內容仍可能含秘密。核准檔、VM 記憶體、程序和 HOME 不會複製到分支。建立時請避免同時修改來源；逐檔複製不是檔案系統的原子快照。

不同分支可平行執行，同一分支忙碌時拒絕競爭操作。只有成功且完整匯出並重查核准後才替換分支。`review` 比對原始主機指紋，保存累計的可見檔案差異，沿用[延後審查](#延後審查)的 24 小時期限與衝突檢查。不匯出新增連結、類型變更或被排除的內容。撤權或重新核准後，舊快照與分支只能 `drop`，不會自動清除；請保存完整 ID 並明確釋放。已保存的變更集獨立存放，仍受原核准約束。

### 產物匯出

先準備與所有輸入分開的[私人目錄](#延後審查)，並使用含新版 `guest/init.sh` 的映像。Apple Silicon 可用 `just macos` 重建；Linux 請重新進入 `nix develop`。舊映像不支援輸出掛載，不會改用主機目錄。

```sh
capos exec --review src=./src --defer --scratch obj=./build \
  --artifact report.txt -- sh -ec '
    echo edit > src/example.txt
    echo intermediate > obj/cache
    echo passed > /work/artifacts/report.txt
  '
capos artifact list              # 每行一批 JSON，核對來源、路徑、大小、SHA-256
capos list --full                # 變更集有獨立的 ID
# 將兩個變數設為上述清單的完整 ID，選擇不存在的目的檔：
capos artifact get "$batch_id" report.txt ./downloaded-report.txt
capos discard "$change_set_id"   # 不套用原始碼修改，報表仍在
capos artifact discard "$batch_id"
capos artifact prune --expired   # 直接移除所有已過期的產物批次，不處理變更集
```

`--artifact PATH` 可重複指定，支援非串流的直接 `exec`（可搭配 `--result`，使用 `--review` 時須加 `--defer`），以及非串流的 `capos env run` 和 `capos snapshot run "$branch" --artifact report.txt -- ...`。指定後保留掛載名 `artifacts`，在 guest 建立獨立的 `/work/artifacts`，不擴大既有工作區或 scratch 權限。只允許相對路徑及其必要的父目錄，每個路徑最多 512 bytes、每批最多 64 個普通檔案、資料合計 64 MiB。封包仍受單次 VM 控制目錄配額限制。缺檔、額外輸出、連結、特殊檔案、超量及封包不完整都會拒絕整批。命令退出 0 但匯出失敗時，直接 `exec` 回傳 3（`export_incomplete`）。

產物只有在執行成功後才保存。`artifact list` 從私人目錄驗證批次，`manifest.source` 指出來自直接執行或哪個分支，`created` 為 Unix 秒數。不要從混有 guest 輸出的 stderr 自動擷取 ID。批次由擁有者保管，獨立於快照、變更集與後續撤權；保存滿 24 小時就不能再取回，仍須清理。`get` 會驗證批次及檔案摘要，使用新檔、不保留執行權限，不覆寫既有檔案或連結。**內容仍不可信**，請存到安全位置，不要當成腳本、啟動設定或工具會自動讀取的檔案。

### 清理過期變更集

在主機上執行以下指令。範圍涵蓋所選私人目錄內的**所有專案**。若使用自訂目錄，每次都加上同一個 `--config-dir`。

```sh
capos list
capos prune --expired             # 只預覽候選項目與邏輯位元組總數
capos prune --expired --confirm   # 重新列出候選項目，等待終端確認
```

期限依已驗證標頭的建立時間計算，清單以 UTC 顯示到期時間。專案搬走或撤權後仍可清理，撤權不會縮短期限。建立時間在未來、檔案損壞或有符號連結、硬連結時，清理會顯示警告並保留檔案。

核對這次列出的完整 ID 後，輸入 `y` 或 `yes` 並按 Enter 才會刪除。直接按 Enter、遇到 EOF 或缺少互動終端都會取消。有其他程序鎖定、替換或更動檔案時會略過該筆。等待期間才到期的檔案留到下次。刪除檔名無法保證清除備份或磁碟上的其他副本。

| `prune` 退出碼 | 結果 |
| --- | --- |
| 0 | 預覽成功、沒有候選項目或已全部移除 |
| 2 | 取消、無法確認或指令錯誤 |
| 3 | 確認後有項目略過或移除失敗。已移除的項目不會復原，請依列出的 ID 和原因重新預覽 |

後續再分別衡量快取、長駐程序、持久磁碟的需求。同一專案之後縮小網路權限時，舊 VM 可能仍保有連線或已讀取的資料，不能直接重用。不同信任域也不能共享可執行的建置快取。

## 整合順序與驗收

| 階段 | 交付與通過條件 |
| --- | --- |
| 1. 離線 CLI | 從 [guestRootfs](../flake.nix) 抽出接受 Linux packages 的 builder，固定 init 和必要工具。先用現有 sed 做 smoke test，再加入 rustfmt。直接 exec 與 Wasm 委派各跑一次，驗證相同的網路拒絕、匯出審閱與事件紀錄。測試拒絕、部分採納、非零退出、並行修改和逾時 |
| 2. 開發工具 | 支援 scratch、暫存 HOME、原始位元組串流和資源限制。用無外部依賴的 Cargo 專案驗證 build.rs 只能改 guest，target 不匯出。再用本機測試 registry 驗證 npm、CA 信任、重導及拒絕未授權目的地 |
| 3. 互動 | 先測管線和 EOF，再用 guest PTY、控制通道和 host 終端還原機制測 Ctrl-C、resize、終止及斷線。以獨立可信介面處理即時核准，避免 guest 輸出偽裝提示或 stdin 被當成同意。沒有獨立介面時僅在程式退出後審閱檔案。互動逾時需明訂，保留強制停止 |
| 4. 透明啟動 | 在可信設定已生效後加入 activate、direnv 和 Home Manager。兩個 terminal 使用不同版本設定，舊 wrapper 在 policy 撤銷後必須被拒絕。驗證專案改名、替換、離開目錄、惡意 app 名稱和 PATH 衝突 |
| 5. 持久化 | 分別比較冷啟動、保留快取、重用 VM 的延遲和記憶體。只有需要共享程序狀態或量測收益足夠時才加入 caposd。測試多終端隔離、閒置清理、撤權及崩潰恢復 |

[Cargo 會執行 build.rs](https://doc.rust-lang.org/cargo/reference/build-scripts.html)，[npm ci 的 ignore-scripts](https://docs.npmjs.com/cli/v11/commands/npm-ci/#ignore-scripts) 可限制安裝期腳本，但明確執行 npm run 仍會跑指定腳本。可先測受限連網下載，再用全新離線 VM 執行建置。下載結果視為不可信輸入，第二階段不得繼承第一階段的憑證或連線。正式支援 AI CLI 前，分別測試登入、串流回應、重連與協定需求。現有 HTTP handler 會移除 Upgrade 標頭，不能假設 WebSocket 已可用。

### direnv 與 Home Manager

預設只會把已核准的指令加入 `PATH`。在 Apple Silicon 上可另外啟用 [zsh 和 fish 自動進入沙箱](shell.md)，讓整個互動式 shell 在離線專案副本中執行。

[Home Manager 模組](../integrations/module.nix) 預設安裝目前平台的 `packages.capos`，也就是 `nix build` 和 `nix run .` 使用的主機 CLI。若以 `inputs.capos` 引入 capOS flake，並透過 Home Manager 的 `extraSpecialArgs` 傳入 `inputs`，可以這樣設定。

```nix
{ inputs, ... }:
{
  imports = [ inputs.capos.homeManagerModules.default ];
  programs.capos = {
    enable = true;
    # enableZshIntegration = true;
    # enableFishIntegration = true;
  };
}
```

套用 Home Manager 設定後，開新終端執行 `capos --help`。模組會將 CLI 加入 `home.packages`、啟用 direnv、安裝 `use capos` 和兩個 shell hook。這些 hook 固定呼叫 `~/.local/bin/capos`，模組也會在這裡建立指向同一份 CLI 的連結。若該位置已有手動安裝的執行檔，請先備份或移到其他可信路徑，避免連結衝突。

| 安裝方式 | Home Manager 設定 |
| --- | --- |
| 使用 flake 內建版本 | 只設定 `programs.capos.enable = true;` |
| 使用自訂 Nix 套件 | 另設 `programs.capos.package = pkgs.myCapos;`，套件須提供 `bin/capos` |
| 沿用手動安裝的 CLI | 另設 `programs.capos.binary = "/opt/capos/bin/capos";`，會優先使用此路徑並略過套件安裝 |

私人 catalog 和核准紀錄由你在 Nix store 外管理。首次使用請[建立權限為 0700 的目錄](../README.md#在專案中啟用-codex-和-claude-code)，依需要準備工具包或 VM 映像，設定 `~/.config/capos/catalog.toml`，再到專案執行 `capos approve`。升級前請先處理待審變更集。若 CLI 的 store 路徑改變，請重新檢查計畫、核准並執行 `direnv reload`。

兩個 shell 選項預設關閉。若已由 Home Manager 管理對應的 shell 並啟用其 direnv 整合，可取消相應的註解，在 direnv 之後載入 hook。**自動進入會替換目前的 shell**，還需私人 catalog 和專案都允許 `auto_enter`，並由你核准計畫。詳見[設定步驟](shell.md)。

既有的 `(import /path/to/capOS/integrations/home-manager.nix { caposBin = "/opt/capos/bin/capos"; })` 仍可繼續使用。手動安裝時，將可信的 capos 執行檔連結至 `~/.local/bin/capos`，再將 [capos.sh](../integrations/direnv/capos.sh) 安裝到 `~/.config/direnv/lib/capos.sh`。

在可信專案的 `.envrc` 加入 `use capos`。先完成 capOS 的 plan 和 approve，再依 direnv 的提示分別核准 `.envrc` 與 `capos.toml`。整合使用 [require_allowed](https://direnv.net/man/direnv-stdlib.1.html) 追蹤相對路徑 `capos.toml`。缺少這個函式的舊版 direnv 只接受明列完整檔案內容的寫法。假設專案只選用基本 Codex profile，對應的 `.envrc` 如下。

```sh
use capos '[codex]
profile = "review"'
```

引號內文字加上一個換行必須與 `capos.toml` 逐位元組相符。兩種方式都需要 capOS 授權。

如果載入時看到 `approval is stale`，表示先前核准的計畫已變更。`use capos` 會警告你指令可能直接在主機執行，並停止啟用 capOS。請先在專案根目錄執行 `capos plan` 檢查變更，確認權限符合預期後再執行 `capos approve` 和 `direnv reload`。

Apple Silicon 可執行 `nix develop -c just macos-profile` 測試離線 VM，或用 `nix develop -c just macos-codex-native` 測試 [Codex profile](codex.md#用-profile-直接啟動)。兩者使用獨立的 HOME。若專案本身就是 capOS，請在專案外安裝一份可信的 capos 執行檔，指向專案內 `target` 的符號連結無法通過檢查。

### Apple Silicon 實測與第一階段整合

在 macOS 26.7.2 arm64 上，[獨立探測程式](../probes/macos/README.md) 已透過 Hypervisor.framework 和 libkrun 1.19.8 啟動兩次 Linux arm64 Guest。兩次都使用臨時簽署的 helper、1 vCPU 和 512 MiB 記憶體。Guest 由本機交叉編譯，毋須先建置 Nix rootfs。

| 實測項目 | 結果 |
| --- | --- |
| VirtIO-FS | 無法在根目錄建立檔案。可讀取唯讀分享的檔案，開啟寫入與新增檔案均失敗。獨立的控制目錄可寫 |
| OverlayFS | 修改後的內容出現在 tmpfs 上層，host 原檔保持不變 |
| vsock | 停用隱含裝置時，連接埠 1024 和 1025 都無法連線。明確映射 1024 後可與本機 Unix socket 雙向通訊，1025 仍無法連線 |
| 目錄描述符 | 透過 `/proc/self/fd` 和 `/dev/fd` 都無法解析已開啟目錄下的檔案，現有 Linux helper 的分享方式無法直接沿用 |

Apple Silicon 上的 `--vm` 已接入實驗性 Darwin 後端。Host 從授權的目錄描述符逐層建立私有副本，保留符號連結本身，並拒絕特殊檔案。每個工作區最多複製 2 GiB、100,000 個項目和 128 層目錄（含根目錄）。複製期間的來源變動可能影響結果，副本不保證對應同一時間點。簽署後的 Rust helper 只將副本以唯讀方式分享給 VM，寫入仍走 OverlayFS 和原有的匯出審閱流程。

Rust helper 已用精簡 guest 重跑上表的掛載和 vsock 測試，步驟見[探測說明](../probes/macos/README.md)。停用 vsock 時出現時間同步 socket 綁定錯誤，測試仍完成。測試只涵蓋兩個連接埠，尚未驗證完整網路隔離。

在 Apple Silicon 上執行 `nix develop -c just macos`，即可用 Nix 快取中的 Linux arm64 套件組裝完整 rootfs，接著直接使用 `target/capos run`。建置時優先使用已安裝的 Homebrew libkrun@1 和 libkrunfw@5，找不到時從指定版本的快取解壓縮到 `target/`。執行 `just macos-vm-test` 可驗證相同的執行環境。此路徑已透過 [guest/init.sh](../guest/init.sh) 跑完 22 項 [VM 整合測試](../crates/host/tests/vm.rs)，涵蓋 tar 匯出、審閱回寫、HTTP 代理和憑證注入。

### 如何判斷值得繼續

[VM 效能量測](vm-benchmarks.md) 已在 Apple Silicon 對空命令、rustfmt、Cargo 完整建置、還原快取與同一次開機連跑五次各測量 30 輪。合成 Cargo 專案還原快取後，總時間中位數從 636 ms 降至 408 ms。另以正式專案流程量測，包含快照與驗證成本時，單次建置中位耗時為關閉快取 562 ms、未命中 639 ms、命中 343 ms。修正 guest 開機時差後，連建五次合計中位數為 711 ms，30 輪都只編譯一次。正式執行路徑仍使用一次性 VM。

Linux KVM 已於 2027-01-02 通過 [M1 驗收](../plans/linux-kvm-validation.md#linux-kvm-驗收紀錄)，量測見 [Linux KVM 實測](vm-benchmarks.md#linux-kvm-實測)。執行 VM 測試時，將跳過和通過分開。後續需補測主機與 guest 暫存空間的峰值、閒置資源及跨終端撤權。現有結果無法推論其他 CLI 的相容性或跨平台隔離保證。
