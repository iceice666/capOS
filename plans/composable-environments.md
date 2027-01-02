# 第三階段：組合執行環境（M9–M12）

[回到路線圖](README.md) · M9–M12 首版已在 Apple Silicon 與 Linux KVM 通過驗收。驗收情境是從同一份專案分出兩個實驗，分別建置、取回測試報表，最後只審閱選中的修改。由呼叫端比較結果。

## M9　工作區快照與分支

先凍結一次核准範圍內的檔案輸入，從同一份唯讀基底建立兩份獨立的可寫工作區。還原只改變沙箱副本，不回滾主機、不保存程序記憶體，也不複製憑證或授權。先以完整複製驗證語意，再比較寫入時複製的建立耗時和空間成本。

- [x] 建立快照後修改主機檔案，兩個分支仍從同一版本開始。分別新增、覆寫、刪除同名檔，再還原其中一支，另一支和主機不受影響。
- [x] 分支沿用既有[變更集審閱](../docs/general-purpose-execution.md#延後審查)的衝突檢查。主機已變更時不得靜默覆寫；撤權後不可再從舊快照建立分支。
- [x] 刪除分支不得破壞其他分支。記錄最後一個引用釋放後的基底清理結果。

2027-01-01 Apple Silicon macOS arm64：[完整複製版](../docs/general-purpose-execution.md#工作區快照與分支)通過 `just check`、`profile` 的 `snapshot_requires_review` 與 `CAPOS_REQUIRE_VM=1` 的 `vm snapshot_branches`（無跳過）。實機驗證兩分支、復原、失敗不發布、衝突與撤權，先釋放快照後基底保留，最後刪除分支後確認基底已移除。2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。

同機 `target/` 內另用 64 個各 1 MiB 隨機檔，交替跑 7 輪 Python 32 KiB 緩衝完整複製和 macOS `clonefile` 目錄複製。建立中位數 27.07 / 0.66 ms，磁碟可用空間減量中位數約 64.02 / 0.02 MiB。每輪另驗證改寫副本不影響來源。這是複製原語比較，非 CLI 或 VM 端到端數據；可用空間受背景活動干擾（個別負值），不是精確分攤量。跨平台首版保留逐檔檢查與完整複製。

## M10　產物匯出

允許擁有者在執行前指定要保留的報表或檔案。先支援專用輸出目錄中的普通檔案，主機驗證後放入私人暫存區，列出來源、大小與摘要。取回產物不套用變更集，也不把現有 scratch 掛載改成可回寫。

- [x] 同次執行產生報表、原始碼修改和中間檔。只取回報表後丟棄變更集，主機專案保持原樣。報表視為不可信內容，不自動開啟或執行。
- [x] 測試路徑越界、連結、特殊檔、超量與傳輸中斷。拒絕整批不合格輸出，不覆寫既有目的檔；驗證過期清理。

2027-01-01 Apple Silicon macOS arm64：[產物匯出](../docs/general-purpose-execution.md#產物匯出)已支援直接 `exec` 和 `snapshot run`。重建標準 rootfs 後，`just host-test`（含 `just check`、Linux guest 開機檢查及 `CAPOS_REQUIRE_VM=1`）318 通過、0 失敗、28 項既有選用測試略過（額外 CLI、Keychain、Nix 工具包或 npm 映像）。其中 `vm` 49 通過、0 跳過，含 M8 近上限與中止、M9 兩分支各自產出報表，以及 M10 獨立取回、丟棄變更集、超量與非法輸出。另以單元測試驗證破損封包、中斷與過期清理。2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。

## M11　本機服務與連接埠轉送

先在單次離線執行中讓測試程式連到同一沙箱內的 HTTP 服務。再評估由擁有者明確開啟、僅綁定主機 loopback 的單向轉送。持續轉送須具備 M6、M7 的生命週期和回收能力。主機上的其他程序也可能連入，不能把 loopback 視為身分驗證。

- [x] 沙箱內的測試可連線，未授權的主機服務、其他沙箱、區網及外網仍不可達。未轉送前主機看不到服務。
- [x] 轉送只到核准的環境及連接埠。測試綁定衝突、服務退出、撤權及擁有者斷線，確認關閉監聽與既有連線。

2027-01-01 Apple Silicon macOS arm64：[單次離線轉送](../docs/general-purpose-execution.md#本機服務與連接埠轉送)由 `env run --control-fd FD --forward HOST:GUEST` 明確授予，不支援跨次常駐。`just check` 通過。重建簽署的 helper 與標準 rootfs 後，`target/with-vm env CAPOS_REQUIRE_VM=1 cargo test -p capos --test vm environment:: -- --test-threads=1` 14 通過、0 跳過。M11 含 1 項參數拒絕和 4 項 VM 測試：私人 HTTP 與網路隔離、核准埠及跨環境綁定衝突、重複請求與服務退出、撤權和擁有者斷線時既有連線與監聽一併回收。2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。

## M12　依賴下載與離線建置

以[現有 npm 兩階段流程](../docs/general-purpose-execution.md#npm-受限下載與離線建置)為基準，抽出下載、驗證、移交與離線使用的共同規則。以第二種套件格式驗證能否共用；不自行實作套件解析器。只有下載端可使用 M3 限定的來源，建置端執行不可信安裝腳本時維持離線。

- [x] 兩階段使用同一版本的清單與鎖檔。若來源在交接期間變動，必須使用凍結版本或停止，不能混用。
- [x] 驗證來源越界、重新導向、摘要不符與快取不完整皆無法進入建置。建置端看不到下載憑證或代理設定。
- [x] 用乾淨環境重跑離線建置。若引入跨次快取，另驗證不同來源與授權範圍不會混用私人套件。

[首版依賴流程](../docs/general-purpose-execution.md#依賴下載與離線建置)將 npm 和 Python wheel 的來源授權、輸入凍結、移交檢查與離線使用整合在 `dependencies.rs`。兩個權限階段共三次開機：只讓下載 VM 取得 registry，另開離線 VM 用原生套件工具驗證完整性，最後才把凍結專案交給離線建置 VM。無跨次套件快取。

2027-01-01，Apple Silicon macOS arm64：`just check` 和 `cargo test -p capos --bin capos dependencies::`（4 通過）驗證格式、鎖檔限制、清單連結及移交目錄。重建 `guest-rootfs-npm` 與 `guest-rootfs-pip`，以 `target/with-vm` 設定個別 `CAPOS_ROOTFS`，執行 `cargo test -p capos --test <npm 或 pip> -- --ignored --test-threads=1`：

- npm 4 通過、0 跳過。含同範圍及越界重新導向、未授權來源、錯誤 CA、損毀封包、只在離線安裝時執行腳本，以及下載途中改寫兩份清單和專案腳本仍使用原副本。
- pip 4 通過、0 跳過。含兩次乾淨建置、來源或路徑越界、SHA-256 不符、下載成功但缺少間接依賴時止於離線驗證。兩組都驗證憑證僅由主機加入、建置沒有代理與憑證、原專案未被建置改寫。
- `just host-test` 340 通過、0 失敗、33 略過（含上述另跑的 8 項，另 25 項需選用 CLI、登入或 Nix 工具包）。標準 `vm` 組 63 通過、0 跳過。2027-01-02 在 x86_64 Linux 的 GitHub-hosted Ubuntu 24.04 runner（KVM API 12、libkrun 1.19.8、Rust 1.101.0）重建 `guest-rootfs-npm` 與 `guest-rootfs-pip`，以各自的 `CAPOS_ROOTFS` 執行 `cargo test -p capos --test <npm 或 pip> -- --ignored --test-threads=1`：npm 4 通過、pip 4 通過、0 失敗、0 跳過。這次執行使用 `10c1b34`。
