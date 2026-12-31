# 下一個里程碑：Linux KVM 實機驗收

提案日期 2026-12-31 · 已加入 VM 測試嚴格模式，待 Linux KVM 驗收

**目標**是讓維護者在一台 x86_64 Linux 主機上，用 `just linux-vm-test` 確認 capOS 真的啟動了 VM、拒絕未授權的操作，且只把核准的修改寫回主機。再用同一台主機量出單次執行、快取與批次執行的成本，供開發者選擇工作流程。

## 為什麼先做這一步

[通用執行環境提案](../docs/general-purpose-execution.md) 已列出持久化前要驗證的問題。[現有量測](../docs/vm-benchmarks.md) 顯示，Apple Silicon 上的合成 Cargo 專案在快取命中時，建置時間中位數從 574.1 ms 降至 342.5 ms。Linux 尚無對應結果，而且 Linux 透過目錄描述符分享工作區，與 macOS 建立副本的方式不同。

一般 [VM 測試](../crates/host/tests/vm.rs) 在無法開啟 `/dev/kvm` 或缺少設定時會印出 `skipped` 並提早返回。目前可用跨平台的 [`just host-test`](../README.md#在主機驗收已套用的修改) 暫時驗收。它會確認 guest 開機並設置 `CAPOS_REQUIRE_VM=1`，讓缺少執行條件的 VM 測試失敗。Apple Silicon 已驗證缺少 `CAPOS_LIBKRUN` 或 `CAPOS_ROOTFS` 時的行為。

## 交付順序

### 1. 新增 Linux 專用的驗收指令

- [ ] 在 [justfile](../justfile) 加入 `linux-vm-test`，沿用 [Linux devShell](../flake.nix) 提供的 `CAPOS_LIBKRUN` 和 `CAPOS_ROOTFS`。先用 `capos exec -- uname -s` 確認 guest 回傳 `Linux`，再以單執行緒跑完整的 `vm` 整合測試。
- [x] 在 `executor_with_timeout` 加入測試專用的 `CAPOS_REQUIRE_VM=1`。驗收指令開啟此模式，原本會跳過的分支一律報錯並說明原因。一般 `cargo test` 保留既有行為。
- [ ] 分開列出實機測試、模擬 helper 測試與跳過項目。
- [ ] 缺少任一必要環境變數或無權開啟 KVM 時，驗收指令須以非零狀態結束，一般測試仍回報跳過。設定齊全但映像開機失敗時，兩種模式都須報錯。

### 2. 在同一入口驗證工作區與撤權

先跑既有案例，再補上跨程序撤權的實機測試。沿用 [profile 測試](../crates/host/tests/profile.rs) 的終端同步方式，但換成真正的 Linux helper 和 guest。所有案例都用臨時專案、私人設定目錄與本機測試服務。

| 情境 | 驗收條件 |
| --- | --- |
| 唯讀、scratch 與 review | 唯讀輸入無法修改，scratch 重開後不留檔案。成功的 review 只寫回選取項目，非零退出、逾時或基準衝突時保留主機原檔。 |
| 即時與延後審閱 | 終端 A 停在確認提示，程序 B 撤權，分別測試維持撤權及重新核准相同設定。A 回答同意後仍無法寫回。延後審閱的舊變更集保留，可用完整 ID 丟棄。另跑未撤權的成功對照。 |
| 網路與憑證 | 沿用 [本機上游服務](../crates/host/tests/common/mod.rs) 驗證指定請求可達、未授權請求未送達，測試憑證只由主機加入。 |
| 離線 Cargo | 用 Cargo 映像跑 [建置](../probes/check-cargo.sh) 與 [快取](../probes/check-cargo-cache.sh) 探測。主機專案不留下建置產物。開啟私人快取後重跑可命中，修改來源或重新核准後首次執行必須未命中。 |

驗收入口須將一般映像與 Cargo 映像分開指定。讓探測腳本接收這次建置的 CLI 路徑，涵蓋自訂 `CARGO_TARGET_DIR`，避免誤用 `target/debug/capos` 的舊檔。

### 3. 發布可重跑的 Linux 基準

前兩步通過後，在同一台具備 KVM 與映像建置環境的主機執行。先各試跑一輪確認輸出，再正式量測。

```sh
just linux-bench 30
just linux-profile-bench 30
```

- [ ] 以 [現有探測程式](../probes/bench-vm.py) 取得兩份 CSV。檢查 `bench-vm.csv` 的 5 組共 150 筆，以及 `bench-profiles.csv` 的 4 組共 120 筆。每組須有 30 筆，保留慢樣本，缺漏或快取結果不符就查明原因後重跑。
- [ ] 在 [VM 效能量測](../docs/vm-benchmarks.md) 記錄版本、CPU、核心版本、libkrun、映像、建置模式與 VM 配額。列出總耗時 p50、p95、峰值 RSS 中位數及批次實際重編次數。註明 `tmp_mib` 只反映命令結束時的 guest 用量。
- [ ] 用正式 profile 的結果回答兩個問題。相同輸入要再命中幾次才能抵銷首次發布成本？五步批次比五次獨立冷建置節省多少時間？用單次中位數乘五推估時標明估算，若命中沒有節省時間就明列結果。

## 完成條件與範圍

合併前須通過 `just check`，並在 [README](../README.md) 補上驗收入口、必要環境及如何辨識跳過。驗收紀錄須包含測試版本、實機通過與跳過數、負向案例結果及上述量測表。必要案例有任何跳過，里程碑就維持待驗收。

本輪只對受測的 x86_64 Linux 環境下結論。維持一次性 VM 與現有授權語意，撤權後拒絕後續寫回，已啟動的 VM 仍可繼續執行。持久 session、`caposd`、ARM Linux 與正式 AI 帳號連線另案評估。若量測顯示批次仍無法滿足具體工作流程，再安排長駐 VM 的閒置資源、撤權及崩潰恢復實驗。
