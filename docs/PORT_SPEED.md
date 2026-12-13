# 移植提效规则

目标：把“每次只补一个语义点”改成“按上游文件整批移植”，在不降低 1:1 验收标准的前提下提高吞吐。

## 批次

1. 一批 = 一个上游文件及其直接依赖，目标单批 Rust 净增 ≥ 800 行。
2. 批次内先读完整上游文件，再一次性落 Rust；不在两个引擎之间来回切换。
3. 上游测试优先改成差分用例；没有测试的模块才手写边界用例。
4. 一个引擎的 HTTP 核心收口后再开下一个，保持上下文连续。

## 验证

1. 批次内本地 `cargo fmt` + `cargo test`，不每个小改动都推送。
2. 2–3 个批次合并一次 push，CI 失败只修当前批次，不顺手重构。
3. `python3 scripts/port_audit.py` 作为唯一进度口径：上游行数/函数数、
   Rust 行数/函数数四项一起看，禁止只报总行数。

## 顺序

- 先收口已开工引擎：Gopeed 剩余状态机 → AB `HttpDownloadJob`/`HttpPartDownloader`。
- 再按 Rust 上游优先：MDM / DLMan / Risuko / FluxDown（同语言移植成本最低）。
- 最后 Kotlin/Java 大件：XDM、JDownloader。
- IDM 兼容层放到 HTTP 核心全部收口之后，避免反复改队列/分类模型。
