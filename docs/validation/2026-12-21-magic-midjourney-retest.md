# Magic Midjourney 复测记录（2026-12-21）

测试日期：2026-12-21（Asia/Shanghai）。沿用 [V9 实测](2026-12-15-magic-midjourney-v9.md) 与 [V8.2 高清对照](2026-10-29-magic-midjourney-v82-hd.md) 的中文提示词，对 `https://magic666.top` 的直连原生 `/mj/*` 接口及本地 OpenAI 同步代理 `POST /v1/images/generations` 一并复测。未修改产品代码，凭据仅通过环境变量传入，未写入仓库或日志。

`GET /v1/models` 返回包含 `mj_fast_imagine`、`mj_relax_imagine`、`mj_turbo_imagine` 等 47 个 `mj_*` 模型。

## 结果汇总

| 路径 | 场景 | 任务 ID | 实例 ID | 状态 | 观察耗时 | 实际 `finalPrompt` 版本/模式 | 候选单图 | 四宫格主图 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 直连 `POST /mj/submit/imagine` | V9 FAST | `1797850918537393` | `6e23d0cae2054ac0baa585320cdc3f40` | `FAILURE` | 23.6 秒 | 空（失败） | 无 | 无 |
| 直连 `POST /mj-relax/mj/submit/imagine` | V9 RELAX | `1797850923492293` | `039aae8fe2554147be47b7dcf40096e2` | `FAILURE` | 74.6 秒 | 空（失败） | 无 | 无 |
| 直连 `POST /mj/submit/imagine` | 省略 `--v` 默认 FAST | `1797850938324673` | `6e23d0cae2054ac0baa585320cdc3f40` | `SUCCESS` | 46.17 秒 | `--v 7 --stylize 100 --fast` | 4 × 1024×1024 PNG | 2048×2048 PNG |
| 直连 `POST /mj/submit/imagine` | V8.2 FAST `--sd` | `1797850928319987` | `6e23d0cae2054ac0baa585320cdc3f40` | `SUCCESS` | 77.9 秒 | `--sd --ar 1:1 --v 8.2 --seed 246810 --stylize 100 --fast` | 4 × 1024×1024 PNG | 2048×2048 PNG |
| 直连 `POST /mj/submit/imagine` | V8.2 FAST `--hd` | `1797850933521775` | `a2bd230ef4c8465488cc1dee889df00a` | `SUCCESS` | 171.43 秒 | `--ar 1:1 --v 8.2 --hd --seed 246810 --stylize 100 --fast` | 4 × 2048×2048 PNG | 2048×2048 PNG |
| 本地代理 `/v1/images/generations` | `mj_fast_imagine` V8.2 | `1797850967579678` | 未返回 | HTTP 200 / `SUCCESS` | 103.48 秒 | `--ar 1:1 --v 8.2 --stylize 100 --fast` | 4 × 1024×1024 PNG | 未下载（已验候选） |
| 本地代理 `/v1/images/generations` | `mj_relax_imagine` V8.2 | `1797850972410069` | 未返回 | HTTP 200 / `SUCCESS` | 166.98 秒 | `--ar 1:1 --v 8.2 --stylize 100 --relax` | 4 × 1024×1024 PNG | 未下载（已验候选） |

注：直连成功任务耗时来自 [midjourney_smoke.py](../../scripts/midjourney_smoke.py)，包含轮询与四宫格主图下载，不包含后续候选单图下载。失败任务耗时从提交算到首次观察到 `FAILURE`。本地代理耗时为客户端 HTTP 请求总耗时（`admin` 日志记录 `elapsedMs` 分别为 `103463` 与 `166982`）。代理两项的 `instance` 列对应上游任务 `properties.discordInstanceId` 为 `null`（提交响应未经过脚本落盘）。

## 关键发现

1. **V9 仍不可用**：不同 `discordInstanceId` 的 FAST 和 RELAX 实例均拒绝 `--v 9`，最终 `progress=100%`、`properties.finalPrompt` 与 `imageUrl` 均为空，`failReason` 共同部分仍为（省略各自追踪标识）：

   ```text
   参数的值无效: ``--version``: `9`
   ```

2. **省略 `--v` 默认落到 V7**：不传版本号时，上游 `properties.finalPrompt` 自动补全为 `--ar 1:1 --v 7 --stylize 100 --fast`，并非 V8.2 或 V9。
3. **V8.2 标准与高清均正常**：`--sd` 四张候选单图均为 1024×1024（1,201,236–1,320,926 字节）；`--hd` 四张候选单图均为 2048×2048（4,400,767–5,764,374 字节），四宫格主图仍为 2048×2048。
4. **本地 OpenAI 同步代理 FAST / RELAX 均已实测打通**：补齐了此前 [FAST 验收](2026-10-22-magic-fast-openai.md) 与 [RELAX 验收](2026-10-22-magic-relax-openai.md) 缺少真实凭据的空白。使用 `target/debug/rust-sync-proxy` 在隔离端口 `18787` 启动（`UPSTREAM_BASE_URL=https://magic666.top`），两条请求均返回 HTTP 200、4 个可完整解码的 `1024×1024` PNG 候选 URL 和兼容 `usage` 字段。
   - `/admin/api/logs`（Basic Auth）核对结果：
     - `mj_fast_imagine`：`upstreamMode=FAST`、`upstreamTaskId=1797850967579678`、`upstreamStage=magic_complete`、上游 `prompt` 结尾为 `--ar 1:1 --v 8.2 --fast`；
     - `mj_relax_imagine`：`upstreamMode=RELAX`、`upstreamTaskId=1797850972410069`、`upstreamStage=magic_complete`、上游 `prompt` 结尾为 `--ar 1:1 --v 8.2 --relax`；
     - 日志响应中未出现 API Key 明文。

## 样本与复核链接

- 默认 V7 候选 1：[20551060-efaa-4312-b564-917b56dc7fea_0_0.png](https://imagine-cdn.youchuan.cn/20551060-efaa-4312-b564-917b56dc7fea_0_0.png)
- V8.2 `--sd` 候选 1：[f3480a2f-2337-4dd0-ae39-fd5e8b10c964_0_0.png](https://imagine-cdn.youchuan.cn/f3480a2f-2337-4dd0-ae39-fd5e8b10c964_0_0.png)
- V8.2 `--hd` 候选 1：[20ca3b91-6b4b-497d-9826-007cf4b53fe9_0_0.png](https://imagine-cdn.youchuan.cn/20ca3b91-6b4b-497d-9826-007cf4b53fe9_0_0.png)
- 代理 FAST V8.2 候选 1：[9b258242-f6d0-40ab-a5b5-6fef0d991fd1_0_0.png](https://imagine-cdn.youchuan.cn/9b258242-f6d0-40ab-a5b5-6fef0d991fd1_0_0.png)
- 代理 RELAX V8.2 候选 1：[e526e1fc-a18e-452d-8e65-86dc197b92fe_0_0.png](https://imagine-cdn.youchuan.cn/e526e1fc-a18e-452d-8e65-86dc197b92fe_0_0.png)

本机原始证据目录：`/tmp/mj-retest-20261221/`（含请求、提交响应、最终任务记录、`admin_logs.json`、四宫格与首张候选图）。所有成功任务的四张候选单图均已下载并用 Pillow 完整解码校验；`proxy-relax-v82` 第 3 张候选首次下载遇到一次 `IncompleteRead`，重试后成功。

## 仍未覆盖项

- 参考图（单图 / 多图 Base64）、RELAX `--hd`、其他宽高比、Niji V7、Upscale/Blend 本次未重测。
- 本地代理使用的是 `target/debug/rust-sync-proxy`（相对于当前工作区仅有 `youzan.rs` 改动更新于该二进制之后）。
