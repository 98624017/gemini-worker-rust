# Research: 外层 Gemini 字段传递与用量占位

- 核对 AIwork 的背景配置、超分任务和桌面文本占位如何到达 Worker，以及外层如何识别结果地址。
- Scope: internal（本地源码、项目文档与任务 PRD）
- Date: 2026-12-11

## Findings

- **外层请求。** AIwork 向异步地址提交 Gemini 请求并轮询 `/v1/tasks/batch-get`。本地项目文档将任务受理和转发交给 `gemini-worker-go/async-gateway`，将鉴权和账务交给 New API。Rust 对接文档将自身列为可配置的后端渠道。[客户端提交](/root/projects/AIwork_Personal/src/main/services/xinbao-api.ts:1904) · [职责分工](/root/projects/gemini-worker-go/README.md:13) · [Rust 对接说明](/root/projects/gemini-worker-rust/docs/mai-token-seedream55.md:18)
- **异步网关保留完整正文。** 它将正文解析为 `map[string]any`，校验后重新序列化，保存并 POST 整份 JSON。`generationConfig.imageConfig.background` 和 `contents[].parts[].text` 随之转发。这个入口要求输出 URL，参考图限 8 个 HTTP(S) URL，解压后正文限 2 MiB。14 张参考图和 Base64 输入应在直连 Rust 入口验收。[解析与校验](/root/projects/gemini-worker-go/async-gateway/internal/validation/gemini_request.go:79) · [重新序列化](/root/projects/gemini-worker-go/async-gateway/internal/validation/gemini_request.go:103) · [存储](/root/projects/gemini-worker-go/async-gateway/internal/httpapi/submit_handler.go:95) · [转发](/root/projects/gemini-worker-go/async-gateway/internal/worker/forwarder.go:92) · [入口限制](/root/projects/gemini-worker-go/async-gateway/README.md:132)
- **New API 的适用条件。** 本地原生 Gemini 渠道使用 `json.RawMessage` 持有整个 `imageConfig`，适配器返回同一份结构。启用原文透传时直接发送正文。非透传路径允许配置参数覆盖，其他协议适配器有独立的转换逻辑。Rust 入口用 `serde_json::Value` 读取完整正文。具体字段的官方含义见 [Google Gemini API 定义](https://generativelanguage.googleapis.com/$discovery/rest?version=v1beta)。[Gemini DTO](/root/projects/new-api/dto/gemini.go:349) · [原生适配器](/root/projects/new-api/relay/channel/gemini/adaptor.go:26) · [透传与参数覆盖](/root/projects/new-api/relay/gemini_handler.go:139) · [Rust 入口](/root/projects/gemini-worker-rust/src/http/router.rs:999)
- **超分文本。** 桌面当前在有图且提示词为空时补入「根据参考图片生成图片」。异步网关统计文本长度，本地 New API 原生适配器也保留文本 part。已有直连超分样本使用纯图正文。桌面文案是图文混合输入的一个实例，所有客户端的超分出站规则见 PRD R4。[桌面实例](/root/projects/AIwork_Personal/src/shared/xinbao-request-contract.test.ts:410) · [百宝箱规划](/root/projects/AIwork_Personal/.trellis/tasks/12-11-toolbox-nb3-upscale/prd.md:10) · [网关统计](/root/projects/gemini-worker-go/async-gateway/internal/validation/gemini_request.go:96) · [New API 适配器](/root/projects/new-api/relay/channel/gemini/adaptor.go:26)
- **结果地址。** 异步网关依序把各 candidate 中非空的 `inlineData.data` 加入 `ImageURLs`。它不会替 Worker 上传内联图片。Worker 的标准上传流程在失败时可能恢复原 Base64，桌面 URL 联调需要验收实际可访问的图片链接。[异步结果摘要](/root/projects/gemini-worker-go/async-gateway/internal/worker/summary.go:80) · [Worker 通用上传回退](/root/projects/gemini-worker-rust/src/response_materialize.rs:119)
- **用量与层数。** Rust 为 aiapidev 固定返回 `promptTokenCount=1024`、`candidatesTokenCount=1024`、`totalTokenCount=2048`，用于部分网关的按次计费兼容。Grsai 对应三项为 `1/1/2`。本地 New API 原生 Gemini 优先读取有效用量，缺失时有估算分支。MaiToken 的 1K 探针对应一笔按 3 层预扣、按 2 层实收的账单；用户据此排除付费拆层转发。[占位用途](/root/projects/gemini-worker-rust/README.md:460) · [Grsai](/root/projects/gemini-worker-rust/src/http/router.rs:1618) · [New API 用量读取](/root/projects/new-api/relay/channel/gemini/relay-gemini.go:79) · [渠道计费依据](../prd.md#已确认的依据)

## Caveats / Not Found

生产所用版本、渠道映射和参数覆盖值需在接入时核对。联调用例选透明单图和带占位的超分请求，检查上游出站、图片顺序与最终交付的 URL。Google 的分层提示词作为普通单图请求的回归样本，核对 Images 出站省略所有计费分层字段。[转发测试](/root/projects/gemini-worker-go/async-gateway/internal/worker/forwarder_test.go:67) · [Google 位图分层示例](https://aistudio.google.com/docs/image-generation?generate-content=true#decompose-poster-layers)
