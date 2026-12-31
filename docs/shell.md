# 用 zsh 或 fish 自動進入沙箱

在 Apple Silicon 的 macOS 上，`capos shell` 會啟動受 Seatbelt 限制的互動式 shell。從這個 shell 啟動的程式也受限制，包含透過絕對路徑、管線和腳本執行的指令。預設離線，使用獨立的終端、臨時 HOME 和過濾過的專案副本。主機的 shell 設定、環境變數、AI 助理的代理與憑證都不會帶入。

**自動進入會用 `exec` 替換目前的 shell。** 建議先在新的終端分頁測試。離開沙箱時這個 shell 會結束，`cd ..` 只會在沙箱內切換目錄。若需保留外層 shell，可省略 hook，手動執行 `capos shell zsh` 或 `capos shell fish`。

## 1. 準備主機與專案設定

依照 [README](../README.md#在專案中啟用-codex-和-claude-code) 將新版 capos 安裝到專案外的 `~/.local/bin/capos`，並將 `~/.config/capos` 設為 0700。使用 shell 不需要 AI 帳號。

zsh 使用系統的 `/bin/zsh`。fish 使用私人 catalog 核准的 Nix 工具包裡的 `bin/fish`。在可信任的 capOS 原始碼目錄執行 `nix develop -c just macos-codex-prepare` 可準備含 fish 的工具包和本專案的離線 Cargo 相依套件。舊的工具包需要重建。

在主機的 `~/.config/capos/catalog.toml` 加入下列設定，並將 USER 換成你的帳號。只使用系統 zsh 且不需要開發工具時，可省略整段 `[shell.development.tools]` 和下一步的 `tools = true`。不需要離線 Cargo 來源時可單獨省略 `vendor`。

```toml
[shell.development]
auto_enter = true
idle_timeout = 3600

[shell.development.tools]
bundle = "/Users/USER/.config/capos/codex-tools"
vendor = "/Users/USER/.config/capos/codex-vendor"
```

在要使用沙箱的專案根目錄，將下列設定加入 `capos.toml`。專案省略的兩項權限都預設關閉，請求超過私人 catalog 的上限時會拒絕整份計畫。

```toml
[shell]
profile = "development"
auto_enter = true
tools = true
```

先在主機專案根目錄執行 `capos plan`。核對路徑、工具、`auto_enter=true` 和其餘權限。使用 fish 時也要確認計畫列出 `fish=true`。執行 `capos approve`，檢查計畫後輸入 `y`。此時可以先手動執行 `capos shell fish` 或 `capos shell zsh`。

## 2. 安裝 direnv 和 shell hook

只在信任的專案使用 direnv。**direnv、整份 `.envrc` 和其中的 `use flake` 都在主機執行**。如果只需要核准過的工具包，`.envrc` 一行 `use capos` 就夠了。現有的 `use flake` 和 `use capos` 也可以保留。

從 capOS 原始碼目錄安裝下列檔案。使用 [Home Manager 模組](general-purpose-execution.md#direnv-與-home-manager) 時已包含這些檔案。若已設定 `programs.capos.enableZshIntegration` 或 `programs.capos.enableFishIntegration`，可跳過對應的手動載入步驟，直接檢查 `.envrc`。

```sh
mkdir -p ~/.config/direnv/lib ~/.config/capos-hooks
cp integrations/direnv/capos.sh ~/.config/direnv/lib/
cp integrations/capos.zsh integrations/capos.fish ~/.config/capos-hooks/
```

在 `~/.zshrc` 加入以下兩行。如果已啟用 direnv，只需要在它之後加入第二行。

```zsh
eval "$(direnv hook zsh)"
source ~/.config/capos-hooks/capos.zsh
```

fish 在 `~/.config/fish/config.fish` 的互動式區塊加入以下設定。若已啟用 direnv，保留原有設定並在其後載入 capOS hook。

```fish
if status is-interactive
    direnv hook fish | source
    source ~/.config/capos-hooks/capos.fish
end
```

在主機檢查專案的 `.envrc` 後執行 `direnv allow`。如果 direnv 提示還要核准 `capos.toml`，檢查後再執行一次。開新終端進入專案或其子目錄，等待 capOS 的啟動訊息和 `[capOS]` 提示符，再輸入指令。

## 3. 操作與審閱

- **分開輸入 `cd` 和下一條指令。** hook 成功替換 shell 時，同一行剩下的指令會被捨棄。未安裝 hook、direnv 載入或授權失敗、非互動式 shell 等情況下，主機仍可能繼續執行指令。需要確定隔離時請直接使用 `capos shell`。hook 不會隔離本來就在執行的主機程序。
- 副本沿用 [Codex 的過濾規則](codex.md)。有工具包時會建立本機 Git 快照，方便用 `git diff` 檢查修改。原始 Git 歷史、主機的 PATH wrapper 和私人目錄不會帶入。若切入的子目錄被排除，啟動會失敗。
- `exit` 保存檔案變更供審閱，Git 提交歷史不會匯出。預設終端閒置 3600 秒後停止，輸入或輸出都會重新計時。非零退出或逾時會嘗試保留未完成的修改。按 Ctrl-] 直接放棄副本。離開程序群組的子程序可能繼續受原本的沙箱規則限制並存活。
- 在另一個主機終端執行 `capos list`，再用 `capos diff ID` 和 `capos apply ID` 審閱、套用變更。使用 ID 可在專案外完成這些步驟。變更保留 24 小時，撤權、重新核准或主機檔案變動會使原有審閱無法套用。
- 要停用自動進入，可從專案外執行 `capos revoke --project /absolute/project`，移除專案的 `auto_enter` 後重新檢查與核准。撤權會阻止後續啟動，現有工作階段要另外退出。

在已準備新版工具包的主機上，可從 capOS 原始碼目錄執行 `nix develop -c just macos-shell`，測試兩種 hook 和實際的 Seatbelt 終端工作階段。
