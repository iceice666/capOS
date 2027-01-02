# 下一個里程碑：Linux KVM 實機驗收

提案日期 2026-12-31 · 2027-01-02 完成 Linux KVM 驗收

**目標**是讓維護者在一台 x86_64 Linux 主機上，用 `just linux-vm-test` 確認 capOS 真的啟動了 VM、拒絕未授權的操作，且只把核准的修改寫回主機。再用同一台主機量出單次執行、快取與批次執行的成本，供開發者選擇工作流程。

## 為什麼先做這一步

[通用執行環境提案](../docs/general-purpose-execution.md) 已列出持久化前要驗證的問題。[現有量測](../docs/vm-benchmarks.md) 顯示，Apple Silicon 上的合成 Cargo 專案在快取命中時，建置時間中位數從 574.1 ms 降至 342.5 ms。Linux 尚無對應結果，而且 Linux 透過目錄描述符分享工作區，與 macOS 建立副本的方式不同。

一般 [VM 測試](../crates/host/tests/vm.rs) 在無法開啟 `/dev/kvm` 或缺少設定時會印出 `skipped` 並提早返回。使用 [`just linux-vm-test`](../README.md#linux-kvm-專項驗收) 進行專項驗收。它會確認 guest 開機並設置 `CAPOS_REQUIRE_VM=1`，讓缺少執行條件的 VM 測試失敗。Apple Silicon 已驗證缺少 `CAPOS_LIBKRUN` 或 `CAPOS_ROOTFS` 時的行為。

## 交付順序

### 1. 新增 Linux 專用的驗收指令

- [x] 在 [justfile](../justfile) 加入 `linux-vm-test`，沿用 [Linux devShell](../flake.nix) 提供的 `CAPOS_LIBKRUN` 和 `CAPOS_ROOTFS`。先用 `capos exec -- uname -s` 確認 guest 回傳 `Linux`，再以單執行緒跑完整的 `vm` 整合測試。
- [x] 在 `vm_config` 加入測試專用的 `CAPOS_REQUIRE_VM=1`。驗收指令開啟此模式，原本會跳過的分支一律報錯並說明原因。一般 `cargo test` 保留既有行為。
- [x] 分開列出實機測試、模擬 helper 測試與跳過項目。
- [x] 在 x86_64 Linux 驗證缺少任一必要環境變數或無權開啟 KVM 時，驗收指令須以非零狀態結束，一般測試仍回報跳過。設定齊全但映像開機失敗時，兩種模式都須報錯。

另在無法開啟 `/dev/kvm` 的 Linux 帳號下保留 devShell 的兩個變數，分別執行下列指令。第一個應印出 `skipped: cannot open /dev/kvm`，第二個應以 `VM required` 失敗，第三個應在開機前失敗。無需變更裝置權限。

```sh
case_name=a_command_runs_and_its_output_and_exit_code_come_back
CAPOS_REQUIRE_VM=0 cargo test -p capos --test vm "$case_name" -- --exact --nocapture
CAPOS_REQUIRE_VM=1 cargo test -p capos --test vm "$case_name" -- --exact --nocapture
just linux-vm-test
```

### 2. 在同一入口驗證工作區與撤權

[跨程序撤權案例](../crates/host/tests/common/review.rs) 共用相同的終端同步與斷言。`profile` 測試使用模擬 helper，`vm` 測試透過本次建置的 CLI 在 guest 內改寫檔案。所有案例都用臨時專案、私人設定目錄與本機測試服務。

| 情境 | 驗收條件 |
| --- | --- |
| 唯讀、scratch 與 review | 唯讀輸入無法修改，scratch 重開後不留檔案。成功的 review 只寫回選取項目，非零退出、逾時或基準衝突時保留主機原檔。 |
| 即時與延後審閱 | 終端 A 停在確認提示，程序 B 撤權，分別測試維持撤權及重新核准相同設定。A 回答同意後仍無法寫回。延後審閱的舊變更集保留，可用完整 ID 丟棄。另跑未撤權的成功對照。 |
| 網路與憑證 | 沿用 [本機上游服務](../crates/host/tests/common/mod.rs) 驗證指定請求可達、未授權請求未送達，測試憑證只由主機加入。 |
| 離線 Cargo | 用 Cargo 映像跑 [建置](../probes/check-cargo.sh) 與 [快取](../probes/check-cargo-cache.sh) 探測。主機專案不留下建置產物。開啟私人快取後重跑可命中，修改來源或重新核准後首次執行必須未命中。 |

[驗收入口](../probes/check-linux-vm.sh) 將一般映像與 Cargo 映像分開指定。兩項探測都接收本次建置的 CLI 路徑，支援自訂 `CARGO_TARGET_DIR`。

### 3. 發布可重跑的 Linux 基準

前兩步通過後，在同一台具備 KVM 與映像建置環境的主機執行。依 [Linux 量測流程](../docs/vm-benchmarks.md#linux-kvm-量測流程) 先各試跑一輪確認輸出，再正式量測。

```sh
just linux-bench 30
just linux-profile-bench 30
just bench-report 30
```

- [x] 以 [現有探測程式](../probes/bench-vm.py) 取得兩份 CSV。檢查 `bench-vm.csv` 的 5 組共 150 筆，以及 `bench-profiles.csv` 的 4 組共 120 筆。每組須有 30 筆，保留慢樣本，缺漏或快取結果不符就查明原因後重跑。
- [x] 在 [VM 效能量測](../docs/vm-benchmarks.md) 記錄版本、CPU、核心版本、libkrun、映像、建置模式與 VM 配額。列出總耗時 p50、p95、峰值 RSS 中位數及批次實際重編次數。註明 `tmp_mib` 只反映命令結束時的 guest 用量。
- [x] 用正式 profile 的結果回答兩個問題。相同輸入要再命中幾次才能抵銷首次發布成本？五步批次比五次獨立冷建置節省多少時間？用單次中位數乘五推估時標明估算，若命中沒有節省時間就明列結果。

## 完成條件與範圍

合併前須通過 `just check`，並在 [README](../README.md) 補上驗收入口、必要環境及如何辨識跳過。驗收紀錄須包含測試版本、實機通過與跳過數、負向案例結果及上述量測表。必要案例有任何跳過，里程碑就維持待驗收。

本輪只對受測的 x86_64 Linux 環境下結論。維持一次性 VM 與現有授權語意，撤權後拒絕後續寫回，已啟動的 VM 仍可繼續執行。持久 session、`caposd`、ARM Linux 與正式 AI 帳號連線另案評估。若量測顯示批次仍無法滿足具體工作流程，再安排長駐 VM 的閒置資源、撤權及崩潰恢復實驗。

## 開發驗證紀錄

2026-12-31，Apple Silicon macOS 的 capOS 沙箱，Rust 1.101.0、Python 3.14.11。

| 項目 | 結果 |
| --- | --- |
| `cargo build --locked -p capos`、`just check` | 主機建置、格式、工作區與 Wasm guest Clippy 通過 |
| `cargo test -p capos --test profile review -- --test-threads=1` | 離線 PTY 沙箱 2 項通過、0 項忽略。涵蓋即時、延後各 3 種核准狀態，使用模擬 helper。後續改由 PATH 定位 coreutils，另在空環境驗證 helper 匯出 |
| `python3 probes/test_bench_vm.py` | 4 項通過。使用合成資料驗證完整輪次、慢樣本、回本次數、無收益及異常輸入 |
| CLI 與腳本 | CLI 缺少任一必要變數或 libkrun 無法載入均以狀態碼 2 退出。驗收腳本通過 Bash 語法檢查，使用替身指令檢查分組及失敗處理。自訂 CLI 路徑含空格的探測通過 |

本次沒有啟動 VM。Linux 實機通過數及跳過數待記錄。尚待驗證 KVM 權限不足、空映像開機失敗、完整 `vm` 和 `profile` 測試、兩個 Cargo 探測及正式效能量測。實機驗收時請分別記錄三組測試摘要、負向案例、Cargo 探測結果及版本，並將量測表補入效能文件。

## Linux KVM 驗收紀錄

2027-01-02，GitHub-hosted Ubuntu 24.04 x86_64 runner：4 vCPU AMD EPYC 7763、16 GiB RAM、Linux 7.0.0-1020-azure。使用 Nix 2.36.0、Rust 1.101.0、guest Cargo 1.100.0、libkrun 1.19.8、debug CLI、預設 2 vCPU 與 4096 MiB guest RAM。映像為 nixpkgs 建置的標準、Cargo 與 rustfmt `capos-guest-rootfs`。runner 的 `/dev/kvm` 預設為 `root:kvm` 660，測試前以 `sudo chmod a+rw /dev/kvm` 開放。程式碼為 `09cfd78`，執行 `nix develop --command just linux-vm-test`。

| 檢查 | 結果 |
| --- | --- |
| `just check` | 格式、工作區與 Wasm guest 的 Clippy 通過 |
| `Real VM tests` | 61 通過、0 失敗、0 跳過（2 項開機前拒絕另列） |
| 開機前拒絕 | 2 通過 |
| Profile 政策與模擬 helper | 16 通過 |
| 結構化結果 | 10 通過 |
| Negative controls | 缺少 `CAPOS_LIBKRUN` 或 `CAPOS_ROOTFS` 時一般模式回報 `skipped`、嚴格模式失敗；空映像在兩種模式都失敗。無權讀寫 `/dev/kvm` 或缺少任一變數時，`probes/check-linux-vm.sh` 以狀態 1 結束 |
| 離線 Cargo 探測 | `probes/check-cargo.sh` 與 `probes/check-cargo-cache.sh` 通過，含快取隔離、失效、撤權與批次重用 |
| 量測 | 30 輪的 `bench-vm.csv`（150 筆）與 `bench-profiles.csv`（120 筆）通過 `just bench-report 30`，見 [Linux KVM 實測](../docs/vm-benchmarks.md#linux-kvm-實測) |

`just linux-vm-test` 在 GitHub Actions 的 `ubuntu-24.04` runner 執行。另以 `sudo chmod 600 /dev/kvm` 模擬無權讀寫，以及 `env -u CAPOS_LIBKRUN`、`env -u CAPOS_ROOTFS` 執行 `probes/check-linux-vm.sh`，三者皆以狀態 1 結束。Linux 的 Clippy 要求移除 `openpty` 的 `&mut`（`71c471b`）；符號連結的 `CAPOS_ROOTFS` 在 Linux 會找不到 `/init.krun`，已在 `09cfd78` 與 macOS 一樣先解析路徑。標記 `#[ignore]` 的 npm 與 pip 映像測試不在本次驗收範圍。
