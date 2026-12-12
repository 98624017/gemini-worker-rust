# MaiToken NB3 透明图与超分验证

2026-12-11 至 12-12（北京时间），通过本地构建的 Worker 和 `POST /v1beta/models/gemini-nano-banana-3:generateContent` 验证。渠道为 `api.mai-token.com`。以下四项是启用 8K 透明组合拦截前的真实渠道记录。

| 请求 | Worker 路由 | 实际交付 |
| --- | --- | --- |
| 1K、1:1 透明文生图，URL 交付 | 同步 Images，完成后从 CDN 下载 | 14.853 秒返回 URL，下载用时 4.340 秒。成品为 1024×1024 RGBA PNG，完全透明像素 802,654（76.55%），半透明像素 10,373（0.99%）。 |
| 上述 1024×1024 茶壶 PNG，带一条编辑文字，放大至 2K | 原生 `UPSCALE`，Base64 交付 | 26.178 秒返回 2048×2048 RGBA PNG。完全透明像素 3,231,539（77.05%），半透明像素 17,499（0.42%）。 |
| 8K、16:9 透明文生图，URL 交付 | 同步 Images，`background: "transparent"` 和 `output_format: "png"` | 125.1 秒后收到上游 HTTP 524。 |
| 2048×2048 RGBA 原图放大到 8K，Base64 交付 | Gemini 原生 `UPSCALE`，纯图片正文 | 125.1 秒后收到上游 HTTP 524。输入长宽各含 64 个 32×32 图块，共 4096 个，满足 8K 输入门槛。 |

四项各发一次。两次超时均归为 `source=upstream`、`kind=upstream_timeout`。1K 和 2K 的成品均经本地独立解码核对。[1K 透明 PNG](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/worker-nb3-verified-PXe35R/transparent-1k-result.png) · [2K 放大 PNG](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/worker-nb3-verified-PXe35R/upscale-2k-result.png) · [实测报告](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/worker-nb3-verified-PXe35R/report.json)

## 8K 透明请求的 New API 联调

通过本机 New API 的原生 Gemini 入口提交了一次 `8K`、`TRANSPARENT` 请求。首选渠道连接本地真实 Worker，备用渠道是同模型、同分组的 HTTP 测试服务。重试次数为 1，两个渠道使用相邻的优先级。

首选收到一次请求，Worker 在调用 MaiToken 前返回 HTTP 503，错误标识为 `upstream_8k_transparent_unsupported`。备用收到相同的请求体，客户端最终收到 HTTP 200 和可解码的 PNG。另有十项 New API 路由对照，覆盖指定渠道、重试次数、状态码映射、亲和规则和仅有一个候选的配置。[Worker 组合拦截用例](../../src/http/router/image_tasks_tests/mai_token_nb3/transparent_8k.rs) · [本地联调记录](/tmp/newapi-gemini-503-check.k5Wth3/results.json)

## 本地合同验证

`cargo test --locked --offline --lib --bins --tests` 通过 433 项，三个现有的本地基准用例默认忽略。最后调整透明背景与冲突档位的校验顺序后，`cargo test --locked --offline --lib mai_token_nb3` 通过 38 项。

- [HTTP 验收](../../src/http/router/image_tasks_tests/mai_token_nb3.rs) 捕获上游路径、正文、头和次数，覆盖普通生图 14 张参考图上限、透明生图及改款、双参考图抠图、SVG 能力错误和主机级 8K 拦截。透明 PNG 通过 URL 和 Base64 两种方式读取成品，解码检查全透明及半透明像素。
- [超分输入](../../src/http/router/image_tasks_tests/mai_token_nb3/input_validation.rs) 覆盖 URL 与 Base64 合计 10 张上限、分辨率冲突、实际 MIME 和损坏图片。在 8K 档使用两张不透明图片，分别为 3072×2048 和 2048×3072。纯图、自动占位、手写指令、跨消息文本及系统提示的对照请求均只提交一次，出站正文一致。
- [错误与日志](../../src/http/router/image_tasks_tests/mai_token_nb3/errors.rs) 覆盖有无缓存时的参考图 404、两种渠道接口读取正文超时，以及成功、代理错误和渠道拒绝时的 Admin 字段。

改动的 Rust 文件通过 rustfmt 检查。全仓 `cargo fmt --all --check` 在已有的 `tests/openai_base64_validation_test.rs:80` 和 `tests/response_materialize_test.rs:390` 报告格式差异。`cargo clippy --lib --bins --tests` 通过，并报告 `src/config.rs:66` 既有的 `large_enum_variant` 提示。
