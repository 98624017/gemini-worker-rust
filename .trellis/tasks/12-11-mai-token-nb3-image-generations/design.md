# MaiToken NB3 转发设计

## 路由位置

在 `forward_gemini_request` 取得已选上游和调用方输出模式之后、物化 Gemini 参考图之前分流。匹配现有的 `ProviderKind::MaiToken` 和完整的 `gemini-nano-banana-3:generateContent` 模型路径。上游选择与配置的 8K 主机检查继续在此处之前执行。判定依据见 [PRD 的路由表](prd.md#要求) 和 [Worker 路由记录](research/worker-bridge.md)。

普通生图进入独立的 MaiToken Images 请求映射。显式 `UPSCALE` 进入原生图片转发。显式 `SVG_LAYERING` 在提交前返回渠道能力错误，可复用现有渠道不可用的 503 错误结构，由外层按现有策略处理。其他显式任务继续原有的 Gemini 路径。调用方的 `imageSize` 只表示档位。

## Images 的请求和响应

8K 显式要求透明底时，在读取参考图和付费提交前返回可重试的 HTTP 503。8K 原生超分还需检查实际提交的 PNG/WebP 像素。只要任一输入含透明像素，就使用同一能力错误。New API 按 HTTP 状态码重派整份请求。[渠道重试合同](../../../docs/mai-token-nb3.md#new-api-渠道重试)

- 依据 PRD R2 的字段表构造 JSON，统一使用同步 `/v1/images/generations` 和已选渠道的 Bearer 密钥。先按顺序收集普通文本和参考图，再验证提示词及最多 14 张参考图的上限。公网 URL 原样进入 `images[]`，内联图片用带 MIME 的 data URI。该分支可以直接发送 URL，原生 Gemini 下载 URL 的数量限制不适用于这一步。
- 出站只组装普通单图字段，固定 `n=1`。调用方的 `HIGH`、`MINIMAL`、`includeThoughts` 都落入渠道默认思考行为，普通提示词保持原意。按层收费的 `layer` 和 `layer_max_count` 不在出站字段表中。
- URL 调用方请求 `response_format: "url"`，将供应商成品链接依照现有代理前缀策略放入 Gemini `inlineData.data`。Base64 调用方请求 `b64_json`，校验并按实际 MIME 交付，避免 8K 成品必须经过有大小限制的 CDN 回读。确需读取 CDN 时复用独立的图片客户端及其大小和网络访问限制。
- 沿用现有 Gemini 结果、错误和用量兼容约定。真实上游用量与兼容占位分别处理。别把兼容值当作渠道账单。诊断记录可以包含操作、阶段、状态码及图片数量，内联字节、data URI 和密钥使用已有脱敏机制。

## 原生超分

Worker 以 `imageConfig.task: "UPSCALE"` 识别超分，目标档由 `imageSize` 指定。异步网关读取 `output: "url"` 并保存整包 JSON，本地 New API 的 Gemini 适配器会保留文本。Worker 在最终转发边界为所有客户端统一构造纯图请求。[桌面请求示例](/root/projects/AIwork_Personal/.trellis/tasks/12-11-toolbox-nb3-upscale/prd.md:10) · [网关核对](research/gateway-contract.md)

在原生超分分支，按顺序遍历所有 `contents[].parts[]`，用其中的图片重新构造出站 `contents`。任何位置的文本 part 和请求级 `systemInstruction` 都省略。只要有有效图片，就按所选档位放大。提取到零张图片时按 R4 在付费前返回 400。URL 参考图复用现有下载、MIME 识别及编码。`generationConfig` 使用 `responseModalities: ["IMAGE"]` 和包含 `task`、`imageSize` 的 `imageConfig`。现有编码与 URL 构造负责清理正文和查询串里的私有 `output`。

保留原生响应的正式图片顺序、MIME 和用量信息。原生返回内联字节时，Base64 模式直接交付，URL 模式走 Worker 配置的图床或存储桶。既有通用上传器失败时可能返回原 Base64，而外层会把每个非空 `data` 记作地址。本适配的 URL 成功结果需要可用链接，上传失败在该渠道报告交付错误。透明图用解码后的 Alpha 验收。8K 输入尺寸与画幅准备归百宝箱，上游拒绝时结束本次请求。

## 接入与回退

每条路径每次受理最多提交一个计费 POST。超时或响应中断时报告失败阶段。8K 的可用性受选定主机及部署配置约束。上线前核对主机配置和 New API 的重试预算与备用渠道优先级。回退时可独立撤下 NB3 的渠道适配。
