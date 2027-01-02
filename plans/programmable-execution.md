# 第二階段：程式化執行（M5–M8）

[回到路線圖](README.md) · 提案，尚未定案的介面不構成相容性承諾。

第一個使用情境是外部腳本先跑 `cargo check`，讀取結果後才決定是否跑測試。腳本負責決策，capOS 不解讀編譯錯誤、不重試，也不需要知道呼叫端是否為 agent。

## M5　結構化執行結果

先支援單次、非互動的 `capos exec`，不先做 SDK 或常駐服務。現有[管線模式](../docs/general-purpose-execution.md#非互動管線)保留原始位元組，stderr 還含主機紀錄，不能拿最後一行當可信狀態。

建議由呼叫端提供獨立的結果通道，只由主機寫入一份有版本的 JSON。至少包含結果類別、命令退出碼（若已知）、穩定的錯誤代碼及耗時。區分命令已結束、主機拒絕、逾時與執行環境故障。文字診斷不作為程式判斷依據。先定義 CLI 本身的退出狀態與結果缺失時的處理，再定欄位名稱。

- [x] 用同一支腳本測試成功、命令退出 1、命令自行退出 124、真正逾時、拒絕啟動與 helper 異常。未取得退出碼時不得填成 0。
- [x] 程式在兩條輸出流寫入假成功 JSON、非 UTF-8 及大量資料，不能覆蓋主機結果。結果截斷、缺失或版本不相容時，範例呼叫端不得判為成功。
- [x] 保留未選用新介面時的 CLI 行為。以固定範例測試序列化與相容性，另以實機驗證退出狀態和輸出順序。

首版在 `capos exec --result PATH` 提供直接 `exec` 的單次非互動結果，欄位、退出狀態與缺失處理見[通用執行環境](../docs/general-purpose-execution.md#結構化結果)，範例呼叫端為 [probes/exec-result.py](../probes/exec-result.py)。`--app`、`--tty` 與需要終端互動的 `--review` 不在首版內，會以結構化的 `denied` 拒絕。

## M6　環境生命週期

依 [M4 決策](vm-reuse-evaluation.md)選擇最小實作。先定義建立、檢視、執行、銷毀的語意，列出工作區、HOME、快取及程序各自的存活範圍。

- **維持一次性 VM：** 環境只記錄已核准的執行設定與輸入身分，每次啟動新的 VM。需要延續的修改透過明確匯出再交接，不承諾背景程序存活。
- **進入重用原型：** 先限單一擁有者和離線工作。明訂閒置回收、資源上限與異常清理，再評估跨終端接入。

- [x] 兩個環境使用相同路徑名稱，彼此看不到對方的暫存檔。第二步只能看到文件明列會保留的狀態。
- [x] 每次送件重查身分與核准。更換專案、撤權或重新核准均不能沿用舊授權下的可寫狀態。
- [x] 驗證重複銷毀、擁有者中斷及異常退出。未確認回收時列出殘留，不回報清理成功。

[首版 `capos env`](../docs/general-purpose-execution.md#一次性-vm-環境)採一次性 VM，不預設 M4 結論。2027-01-01 Apple Silicon macOS arm64：`just check` 通過，`profile environment_` 2 通過（含模擬異常殘留、重複銷毀、輸入與核准失效），`CAPOS_REQUIRE_VM=1` 的 `vm environment::` 2 通過、0 跳過（跨環境及跨次隔離、明確匯出、執行中銷毀遭拒及 SIGTERM 回收）。2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。

## M7　程序控制

以 M5 的結果格式與既有管線、PTY 為起點，先讓擁有者在同一連線內啟動、讀寫、等待及取消命令。跨命令操作須有 M6 可存活的環境。程序代號綁定環境與本次執行，不接受任意主機 PID。

- [x] 測試雙向大量輸出、stdin EOF、下游提早關閉與終端大小變更。標明 PTY 與分離輸出流的差異。
- [x] 同時取消與自然退出只產生一個最終結果；測試子程序回收、過期代號及跨環境取消遭拒。

[首版 `capos env run --control-fd`](../docs/general-purpose-execution.md#同連線程序控制)只控制本次一次性 VM。啟動時傳入專用 Unix socket，標準串流沿用管線或 PTY；控制通道回傳版本 3 的結果，取消不冒充命令退出碼。不支援跨命令重新接入。

2027-01-01，Apple Silicon macOS arm64：`just check` 通過，`--lib exec_result` 3 通過、`--bin capos profile::environment` 2 通過（含分段訊息、非專用通道拒絕及回收失敗優先於取消）。`target/with-vm env CAPOS_REQUIRE_VM=1 cargo test -p capos --test vm -- --test-threads=1` 58 通過、0 跳過，其中 7 項 M7 實機案例驗證 5 MiB 二進位雙向傳輸與 EOF、偽造事件、下游和擁有者斷線、stderr 塞滿仍可取消、PTY 合流與尺寸變更及還原、取消與退出競爭、子程序與 helper 回收、PID／舊代號／跨環境取消遭拒、逾時與輸入變更。

同日 `just host-test` 331 通過、0 失敗、28 略過（既有選用測試，需額外 CLI、登入、Nix 工具包或 npm 映像）。文件的 Python 範例已在新建的離線環境驗證正常完成和取消。2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。

## M8　資源計量與配額

從[現有 VM 限制](../docs/general-purpose-execution.md#暫存工作區和資源限制)建立各後端的支援表。區分配置上限、取樣觀測與強制配額。先回報單次執行的時間、CPU 配置、記憶體及控制目錄用量，再評估程序數、磁碟與網路流量。M6 若重用環境，另計閒置與累計用量。

- [x] 每項數字附單位、計量範圍與缺測表示。取樣峰值不得標為硬上限；未支援的必要配額在啟動前拒絕。
- [x] 逐項測試接近及超過限制，檢查 M5 能指出觸發原因，且中止後不留下程序或不完整的匯出。

2027-01-01 Apple Silicon macOS arm64：[首版資源報告與支援表](../docs/general-purpose-execution.md#單次資源報告)已實作。`just check`、`cargo test -p capos --test exec_result`（10 通過，含超範圍配置及必要配額）和 `target/with-vm env CAPOS_REQUIRE_VM=1 cargo test -p capos --test vm metered_execution`（1 通過、0 跳過）驗證近上限、超限、逾時及無殘留匯出。2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。

## M5 開發驗證紀錄

2027-01-01，Apple Silicon macOS 26.7.2 arm64，Rust 1.101.0。真實 microVM 使用 `target/with-vm` 的 libkrun 與標準 rootfs。

| 檢查 | 結果 |
| --- | --- |
| `just check` | 格式、工作區與 Wasm guest Clippy 通過 |
| `cargo test -p capos --lib exec_result` | 3 通過：固定 JSON 範例序列化與版本／欄位相容性 |
| `cargo test -p capos --test exec_result` | 8 通過（不開 VM）：拒絕啟動、缺少 VM 設定、helper 故障、結果路徑限制，以及範例呼叫端拒絕缺失／截斷／版本不符 |
| `target/with-vm env CAPOS_REQUIRE_VM=1 cargo test --locked --no-fail-fast -- --test-threads=1` | 307 通過、0 失敗、28 略過（皆為需額外 CLI、Nix bundle 或 npm 映像的既有選用測試）。其中 `vm` 45 通過（含 4 項 M5 實機測試）、`exec_result` 8 通過 |

M5 實機案例涵蓋同一支 `probes/exec-result.py` 的成功、命令退出 1、命令自行退出 124、真正逾時、拒絕啟動與 helper 異常；兩條輸出流寫入假成功 JSON、非 UTF-8 與超過 4 MiB 的資料不影響結果；未使用 `--result` 與使用時的退出碼、stdout 與 stderr 位元組及順序相同。`exec_result` 已加入 `probes/check-linux-vm.sh` 的無 VM 組；2027-01-02 完成 Linux KVM 驗收（見 [M1 驗收紀錄](linux-kvm-validation.md#linux-kvm-驗收紀錄)）。
