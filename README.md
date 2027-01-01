# capOS

capOS 是用 Rust 寫的能力式沙箱（capability-based sandbox），用來執行 AI 助理、命令列工具和 WebAssembly 元件。你可以指定程式能讀哪些目錄、能向哪些端點發送請求，以及哪些修改要先經過審閱才能寫回專案。

| 想做的事 | 入口 | 執行環境 |
| --- | --- | --- |
| 檢查 Wasm 元件匯入哪些主機函式，並限制實際操作 | `capos inspect`、`capos run` | Wasmtime，無需 VM |
| 離線跑指令、開啟終端或測試建置 | [`capos exec`](docs/general-purpose-execution.md#離線執行) | Linux microVM，主機需有 KVM 或使用 Apple Silicon |
| 查看單次 VM 配置、取樣用量與超限原因 | [`capos exec --resources --result PATH`](docs/general-purpose-execution.md#單次資源報告) | Linux microVM |
| 綁定工具和工作區輸入，每次在新 VM 執行 | [`capos env`](docs/general-purpose-execution.md#一次性-vm-環境) | 已核准且不使用共享快取的離線 app |
| 串流讀寫、等待或取消這次 VM 執行 | [`capos env run --control-fd FD`](docs/general-purpose-execution.md#同連線程序控制) | 一次性離線環境，支援管線與 PTY |
| 在主機預覽 VM 的網站 | [`capos env run --control-fd FD --forward 0:8080`](docs/general-purpose-execution.md#本機服務與連接埠轉送) | 僅主機 IPv4 loopback，限本次執行 |
| 從單一 HTTPS 來源下載依賴，驗證後離線建置 | [`capos npm-build`、`capos pip-build`](docs/general-purpose-execution.md#依賴下載與離線建置) | 需對應的 npm 或 pip guest 映像 |
| 分支實驗並單獨取回報表 | [`capos snapshot`](docs/general-purpose-execution.md#工作區快照與分支)、[`capos artifact`](docs/general-purpose-execution.md#產物匯出) | 離線 review app 分支；直接 `exec` 也能匯出產物 |
| 進入專案後自動在離線副本執行 zsh 或 fish | [`capos shell` 和 direnv hook](docs/shell.md) | Apple Silicon 上的 macOS 原生沙箱 |
| 在專案副本中使用 AI 助理 | [`capos codex`](docs/codex.md)、[`capos claude`](docs/claude-code.md) | Apple Silicon 上的 macOS 原生沙箱，Claude Code 另支援 Linux microVM |

[開發路線圖](plans/README.md) 列出各階段的驗收進度、下一步與尚未實作的提案。

## 快速開始

使用支援 flakes 的 Nix，在可信的 capOS 原始碼目錄就能執行 CLI。

```sh
nix run . -- --help
nix build .#capos
./result/bin/capos plan --help
```

`nix build` 和 `nix build .#capos` 會建置同一個 CLI。若要長期使用，可用 [Home Manager](docs/general-purpose-execution.md#direnv-與-home-manager) 匯入 `inputs.capos.homeManagerModules.default` 並設定 `programs.capos.enable = true;`，由模組安裝 CLI 和 direnv 整合。

以下範例另用開發環境建置 Wasm 元件，不需要 direnv、AI 帳號或私人設定。

```sh
nix develop
just inspect
```

`just inspect` 會建置兩個 Wasm 元件並列出它們匯入的主機函式。[reader](guests/reader/src/lib.rs) 只匯入 `workspace.read`，而 [probe](guests/probe/src/lib.rs) 可以執行包含讀寫、網路請求和命令的腳本。

在同一個開發環境中，建立一個暫存目錄，將它以唯讀權限交給 `probe`，再嘗試讀寫同一個檔案。

```sh
demo=$(mktemp -d)
printf 'hello\n' > "$demo/message.txt"
cargo run -q -- run target/guests/probe.wasm \
  --workspace "ws=$demo:ro" \
  --input 'read ws message.txt
write ws message.txt changed'
cat "$demo/message.txt"
```

除了 stderr 的操作紀錄，應該會看到以下輸出。

```text
1 ok hello
2 err denied: this workspace handle is read-only
hello
```

`probe` 能呼叫寫入函式，但主機會依據這次授予的 `ws` 權限拒絕寫入。最後一行是主機讀到的原始內容。`probe` 逐行回報結果，個別操作被拒絕時，整段腳本仍可能以狀態碼 0 結束。

## 在專案中啟用 Codex 和 Claude Code

在 Apple Silicon 上，專案用 [capos.toml](capos.toml) 選擇原生 profile，並列出需要的額外權限。本專案使用以下設定。

```toml
[codex]
profile = "review"
tools = true
inherit_config = true
inherit_git_config = true
export_commits = true

[codex.tests]
pty = "ask"
socket = "ask"

[claude]
profile = "read"

[shell]
profile = "development"
auto_enter = true
tools = true
```

你在專案外的 `~/.config/capos/catalog.toml` 定義每個 profile 的執行檔、登入方式和權限上限。**專案省略的額外權限預設關閉，請求超過上限時 `capos plan` 會拒絕整份計畫。** 其他專案只要基本功能時，寫 `[codex]` 和 `profile = "review"` 兩行即可。

這份設定讓 Codex 在副本中使用開發工具、沿用 Codex 和 Git 偏好，並匯出提交供你審閱。需要虛擬終端（PTY）或本機 socket 的 Cargo 測試，每次都要取得你的核准。Claude Code 只取得搜尋和讀取工具。

**連線推論時，助理讀得到的內容都可能傳給模型服務。** 請只開放可以分享的資料。若資料必須留在本機，可使用[離線執行](docs/general-purpose-execution.md#離線執行)。

用來核准專案的 `capos` 執行檔必須位於專案外。已用 Home Manager 安裝時，請跳過以下的 Cargo 安裝步驟。若要手動安裝，請先確認信任這份原始碼，再於 `nix develop` 中從專案根目錄執行下列指令。

```sh
cargo install --locked --path crates/host --root "$HOME/.local"
export PATH="$HOME/.local/bin:$PATH"
```

兩種方式都要準備私人的設定目錄。

```sh
mkdir -p "$HOME/.config/capos"
chmod 700 "$HOME/.config/capos"
```

在可信的 capOS 專案根目錄執行 `nix develop -c just macos-codex-prepare`，準備工具包和離線相依套件。依照[私人 catalog 範例](docs/codex.md#用-profile-直接啟動)填入兩個 CLI 和工具包的可信絕對路徑。本專案也請求了 `[shell]`，請一併設定 [`[shell.development]` 的權限和工具路徑](docs/shell.md#1-準備主機與專案設定)。若你的專案只需要兩個助理，可省略專案和私人設定中的 shell 區段。

執行 `capos plan` 可以先看核准狀態和各工具的權限。第一次設定時也可以直接執行 `capos approve`。它會列出整份計畫，請核對專案路徑、指令、檔案存取、登入方式和連線目的地，再輸入 `y` 核准。直接按 Enter 會取消。

```sh
capos approve
capos codex --profile review --check
capos claude --profile read --check
```

終端預設顯示 12 碼計畫 ID。若需非互動核准，請用 `capos plan --full` 檢查完整指紋，再將已核對的 64 碼指紋交給 `capos approve --fingerprint FINGERPRINT`。重新核准會讓舊的 wrapper 和待審變更集失效。

移除 `--check` 即可啟動對應的助理。專案請求或私人設定變更後，請重新檢查計畫並核准。執行 `capos revoke` 可撤銷本專案的授權。

### 用 direnv 自動切換指令

使用支援 `require_allowed` 的 direnv。Home Manager 模組會安裝 [capos.sh](integrations/direnv/capos.sh)，手動安裝時請放在 `~/.config/direnv/lib/capos.sh`。本專案的 [.envrc](.envrc) 只需要兩行。

```sh
use flake
use capos
```

`use flake` 載入開發環境，`use capos` 讀取已核准的 `capos.toml`，將對應指令加入 `PATH`。進入目錄時不會啟動助理。**只做這兩步時，直接輸入的 `cargo build`、`git` 等一般指令仍在主機執行。** 若希望整個互動式 shell 在沙箱裡執行，請另外設定 [zsh 或 fish 自動進入沙箱](docs/shell.md)。

完成 capOS 授權後，檢查 `.envrc` 並執行 `direnv allow`。若 direnv 提示要核准 `capos.toml`，請檢查後再次執行。用 `command -v codex` 和 `command -v claude` 確認兩者都指向 `~/.config/capos/` 下的啟用目錄，再直接使用這些指令。舊版 direnv 的相容寫法見 [direnv 與 Home Manager](docs/general-purpose-execution.md#direnv-與-home-manager)。

## 開發與測試

在 `nix develop` 環境中執行下列指令。

| 指令 | 用途 |
| --- | --- |
| `cargo build` | 建置主機端 CLI 和腳本解析器 |
| `just guests` | 將 Wasm 元件建置到 `target/guests/` |
| `just test` | 執行 Rust 測試 |
| `just check` | 檢查格式，並對工作區和 Wasm 元件執行 Clippy |
| `just host-test` | 在主機驗收已套用的修改，要求 Linux VM 實際開機 |
| `just linux-vm-test` | 在 x86_64 Linux 上驗收 KVM、撤權、HTTPS 與離線 Cargo 快取 |
| `just bench-report` | 離線檢查兩份 VM 量測 CSV，預設每組 30 筆 |

主機與元件的介面定義在 [wit/capos.wit](wit/capos.wit)。[腳本解析器](crates/script/) 也用於預測腳本會要求哪些能力，實際權限由[主機端處理器](crates/host/src/handlers/) 在每次操作時檢查。

### 在主機驗收已套用的修改

確認信任目前工作區的程式碼後，在 **capOS 沙箱外**的終端機，從專案根目錄執行下列指令。驗收期間請避免同時重建 `target/debug/capos`，以免執行檔變更導致核准指紋失效。

```sh
nix develop -c just host-test
```

Apple Silicon 需先[準備 Homebrew 和 libkrun](probes/macos/README.md)。Linux 需要能讀寫 `/dev/kvm`。指令會執行 `just check`、準備 VM、確認 guest 的 `uname -s` 回傳 `Linux`，再以單執行緒跑預設 Rust 測試。建置腳本和測試程式會直接在主機執行，無需修改 `capos.toml` 或授予助理額外權限。

驗收時設定 `CAPOS_REQUIRE_VM=1`，缺少 VM 執行條件就會失敗。標記為 `#[ignore]` 的選用測試仍會略過。一般 `just test` 保留原有的跳過行為，可用 `cargo test -p capos --test vm -- --nocapture` 查看原因。另見 [VM 效能測量](docs/vm-benchmarks.md)。

### Linux KVM 專項驗收

在沙箱外的 x86_64 Linux 主機上，確認目前帳號可讀寫 `/dev/kvm`，且可建立 PTY 和本機 socket。在專案的 Linux devShell 中執行以下指令。

```sh
just linux-vm-test
```

devShell 提供 `CAPOS_LIBKRUN` 和一般映像 `CAPOS_ROOTFS`。[驗收腳本](probes/check-linux-vm.sh) 先用本次建置的 CLI 確認 guest 回傳 `Linux`，再以單執行緒跑完整的 `vm` 與 `profile` 測試。離線 Cargo 探測另用 `nix build .#guest-rootfs-cargo` 建立映像。已有映像時可用 `CAPOS_CARGO_ROOTFS` 指定目錄。可自訂 `CARGO_TARGET_DIR`。

只有 `Real VM tests` 組的通過數計入實機測試。開機前拒絕、profile 政策與模擬 helper 另列。必要測試出現 `skipped:`、`ignored` 或零案例都會使驗收失敗。`Negative controls` 組會刻意移除設定或換成空映像，檢查一般模式與嚴格模式是否如預期跳過或失敗。最後兩個 Cargo 探測也通過才會印出 `Linux VM acceptance passed`。詳見 [M1 清單](plans/linux-kvm-validation.md) 和 [Linux 量測流程](docs/vm-benchmarks.md#linux-kvm-量測流程)。

## 授權條款

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)
