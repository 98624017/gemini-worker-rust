# Worker 图片桥接证据

核对基线为 `gemini-worker-rust` 的 `15dc794`。本次记录静态代码和现有测试。

| 规划边界 | 已有实现与验收入口 |
| --- | --- |
| 命中哪次请求 | `src/provider.rs:48` 和 `tests/provider_test.rs:57` 以解析后的主机精确识别 MaiToken。`src/upstream.rs:234` 先选上游，`src/http/router.rs:1062` 再处理按主机配置的 8K 限制。部署若在 `GEMINI_8K_BLOCKED_UPSTREAM_HOSTS` 中配置该域名，8K 仍先得到 503。现有配置默认留空。 |
| 提交哪种请求 | `src/http/router.rs:1244` 是 Gemini 参考图物化前的入口。`src/http/router.rs:3533` 能从解析出的 base URL 设置上游绝对路径。`src/http/router/image_tasks.rs:194` 是单次计费 POST 的参考。既有 MAI Seedream 使用单独的协议和轮询流程。`src/config.rs:10` 定义的默认上游预算为 600 s，渠道文档对 8K 建议至少 240 s。 |
| 原生超分 | 当前 MaiToken Gemini 走通用转发。`src/request_scan.rs:4` 对需要下载的 URL 限 10 项，`src/image_io.rs:22` 定义请求侧大小限制；通用扫描不负责验证超分文本。`src/request_encode.rs:268` 清除正文的私有输出选项，`src/http/router.rs:3533` 过滤查询串的 `output`。`tests/http_forwarding_test.rs:979` 覆盖主机级 8K 拦截。 |
| 参考图与日志 | `src/grsai.rs:63` 有按顺序抽取 Gemini 文本的范例。它的参考图逻辑在 `src/grsai.rs:240`，需要额外区分 URL 和真正的 Base64。`src/admin.rs:1506` 对已知内联结构脱敏，构造 `images[]` 后也须避免把整个 data URI 写入诊断。 |
| 返回的数据形状 | `src/http/router.rs:3501` 解析调用者的 `output`，默认 Base64。`src/http/router.rs:3577` 可按序读取 OpenAI 图片结果，`src/http/router.rs:2451` 对一批 Base64 先做完整校验。`src/response_rewrite.rs:95` 有单 candidate 多个正式图片 part 的现有交付参照。 |
| 大图与 Alpha | `src/image_io.rs:113` 对 CDN 下载按单图 35 MiB 限制；URL 模式可直接交付链接。需要 Base64 时，渠道指南提供 `response_format: "b64_json"`，可避免先取 URL 再下载超过此限的大图。`src/image_io.rs:383` 的现有压缩检查会保护带透明像素的图片。`src/http/router.rs:611` 构造独立图片客户端。 |
| 局部测试 | `src/http/router/image_tasks_tests.rs:110` 可用本地 mock 接收配置主机和相似主机的请求。`tests/openai_base64_validation_test.rs:80` 覆盖一批图片中第二张损坏的情况。`tests/response_rewrite_test.rs:199` 及 `:278` 分别覆盖 URL 包装和 Base64 交付。新的渠道测试需要从真实的 Gemini HTTP 入口穿过分流、请求映射和响应映射。 |

客户端合同锚点均在相邻的 `AIwork_Personal` 仓库。`src/main/services/xinbao-api.test.ts:3824` 包含 NB3 的 8K 无参考图、双 URL 参考图请求。`src/main/services/toolbox-nb3-submit.ts:143` 给出了圈选抠图两张图片的语义顺序。`src/main/services/generation-poller-runtime.test.ts:1406` 覆盖多图交付。Worker 应接收上游支持的最多 14 张参考图，桌面快捷生成面板已有自己的 6 张选择限制。
