# capOS

capOS 是用 Rust 寫的能力式沙箱（capability-based sandbox），用來執行 AI 助理、命令列工具和 WebAssembly 元件。你可以指定程式能讀哪些目錄、能向哪些端點發送請求，以及哪些修改要先經過審閱才能寫回專案。

| 想做的事 | 入口 | 執行環境 |
| --- | --- | --- |
| 檢查 Wasm 元件匯入哪些主機函式，並限制實際操作 | `capos inspect`、`capos run` | Wasmtime，無需 VM |
| 離線跑指令、開啟終端或測試建置 | [`capos exec`](docs/general-purpose-execution.md#離線執行) | Linux microVM，主機需有 KVM 或使用 Apple Silicon |
| 在專案副本中使用 AI 助理 | [`capos codex`](docs/codex.md)、[`capos claude`](docs/claude-code.md) | Apple Silicon 上的 macOS 原生沙箱，Claude Code 另支援 Linux microVM |

## 快速開始

準備好支援 flakes 的 Nix，在專案根目錄執行以下指令。這個範例不需要 direnv、AI 帳號或私人設定。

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

本專案的 [capos.toml](capos.toml) 在 Apple Silicon 上請求兩個原生 profile。

```toml
codex = ["review"]
claude = ["read"]
```

這些名稱由你在專案外的 `~/.config/capos/catalog.toml` 定義。依照[範例設定](docs/codex.md#用-profile-直接啟動)，Codex 可以在副本中修改程式碼，結束後由你審閱是否寫回。Claude Code 預設只能搜尋和讀取檔案。

**連線推論時，助理讀得到的內容都可能傳給模型服務。** 請只開放可以分享的資料。若資料必須留在本機，可使用[離線執行](docs/general-purpose-execution.md#離線執行)。

用來核准專案的 `capos` 執行檔必須位於專案外。確認信任這份原始碼後，可在 `nix develop` 中從專案根目錄安裝。

```sh
cargo install --locked --path crates/host --root "$HOME/.local"
export PATH="$HOME/.local/bin:$PATH"
mkdir -p "$HOME/.config/capos"
chmod 700 "$HOME/.config/capos"
```

依照[範例](docs/codex.md#用-profile-直接啟動)建立私人 catalog，填入兩個 CLI 的可信絕對路徑。接著在專案根目錄執行 `capos plan`，確認專案路徑、指令、登入方式和連線目的地。將下方的 `FINGERPRINT` 換成該計畫的完整指紋，再核准並離線測試。

```sh
capos approve --fingerprint FINGERPRINT
capos codex --profile review --check
capos claude --profile read --check
```

移除 `--check` 即可啟動對應的助理。專案請求或私人設定變更後，請重新檢查計畫並核准。執行 `capos revoke` 可撤銷本專案的授權。

### 用 direnv 自動切換指令

將 [capos.sh](integrations/direnv/capos.sh) 安裝到 `~/.config/direnv/lib/capos.sh`，並使用支援 `require_allowed` 的 direnv。本專案的 [.envrc](.envrc) 只需要兩行。

```sh
use flake
use capos
```

`use flake` 載入開發環境，`use capos` 讀取已核准的 `capos.toml`，將對應指令加入 `PATH`。進入目錄時不會啟動助理。

完成 capOS 授權後，檢查 `.envrc` 並執行 `direnv allow`。若 direnv 提示要核准 `capos.toml`，請檢查後再次執行。用 `command -v codex` 和 `command -v claude` 確認兩者都指向 `~/.config/capos/` 下的啟用目錄，再直接使用這些指令。舊版 direnv 的相容寫法見 [direnv 與 Home Manager](docs/general-purpose-execution.md#direnv-與-home-manager)。

## 開發與測試

在 `nix develop` 環境中執行下列指令。

| 指令 | 用途 |
| --- | --- |
| `cargo build` | 建置主機端 CLI 和腳本解析器 |
| `just guests` | 將 Wasm 元件建置到 `target/guests/` |
| `just test` | 執行 Rust 測試 |
| `just check` | 檢查格式，並對工作區和 Wasm 元件執行 Clippy |

主機與元件的介面定義在 [wit/capos.wit](wit/capos.wit)。[腳本解析器](crates/script/) 也用於預測腳本會要求哪些能力，實際權限由[主機端處理器](crates/host/src/handlers/) 在每次操作時檢查。

Linux 上可用 `cargo test -p capos --test vm -- --nocapture` 查看 VM 測試是否因缺少 KVM、libkrun 或根檔案系統而跳過。Apple Silicon 上請先[準備 Homebrew 和 libkrun](probes/macos/README.md)，再用 `just macos-vm-test` 建置並測試 VM。另見 [VM 效能測量](docs/vm-benchmarks.md)。

## 授權條款

[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)
