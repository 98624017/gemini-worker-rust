# MaiToken Nano Banana 3

调用方使用 Worker 的 `POST /v1beta/models/gemini-nano-banana-3:generateContent`。当选定的上游主机为 `api.mai-token.com` 时，Worker 根据 `generationConfig.imageConfig` 分流。每次生成只向渠道提交一次，同步返回 Gemini 格式的正式图片。

| 请求 | 发往 MaiToken 的接口与参数 |
| --- | --- |
| 普通文生图、参考图编辑 | `/v1/images/generations`。提示词进入 `prompt`，参考图按序进入 `images`，请求 `n: 1`。支持 1K、2K、4K、8K，最多 14 张参考图。 |
| 1K、2K、4K 透明生图、透明素材改款或圈选抠图 | 同一 Images 接口。`background: "TRANSPARENT"` 映射为 `background: "transparent"`、`output_format: "png"`，保留透明通道。 |
| 8K 透明图片 | Worker 在生成前返回 HTTP 503，供 New API 选择支持该组合的渠道。普通生图和编辑以显式背景参数为准。高清放大还检查 PNG/WebP 原图是否含透明或半透明像素。 |
| 高清放大 `task: "UPSCALE"` | 原生 `:generateContent`。URL 和 Base64 图片合计最多 10 张，按输入顺序提交。目标档位为 2K、4K 或 8K，结果沿用原图画幅。Worker 省略所有提示词和系统提示。 |
| 可编辑 SVG `task: "SVG_LAYERING"` | 本渠道返回 503，供外层按既有策略选择渠道。 |

以下请求生成一张 4K 透明图片。编辑已有素材时，再依次加入参考图的 `inlineData` part。

```json
{
  "contents": [{ "role": "user", "parts": [{ "text": "红色陶瓷茶壶产品图，保留把手内侧镂空" }] }],
  "generationConfig": {
    "responseModalities": ["IMAGE"],
    "imageConfig": { "background": "TRANSPARENT", "imageSize": "4K", "aspectRatio": "1:1", "output": "url" }
  }
}
```

Images 使用渠道默认思考强度。显式传入 `HIGH`、`MINIMAL` 或在提示词中描述分层，仍按普通单图提交。Worker 省略按层计费的 `layer` 和 `layer_max_count`。

结果位于 `candidates[].content.parts[].inlineData`。URL 模式返回图片链接，默认 Base64 模式返回图片字节的编码及 MIME。2K 和 4K 超分支持透明 PNG，Worker 保留上游交付的 Alpha。8K 同时受源图条件（超分）和主机级 `GEMINI_8K_BLOCKED_UPSTREAM_HOSTS` 配置约束。任务受理和轮询由前置异步网关提供。

## 输入校验与错误

普通生图最多接受 14 张参考图。高清放大需要 1 至 10 张图片，超限时在下载原图前返回 HTTP 400。Worker 在提交高清放大前解码检查 PNG、JPEG、WebP 和 GIF。无法解码时返回 HTTP 400、`invalid_image`，不提交生成请求。

分辨率字段 `imageSize` 和 `image_size` 忽略大小写及首尾空格。普通生图或高清放大请求中的档位互相冲突时返回 HTTP 400。主机级 8K 禁用配置优先，任一字段指定 8K 即返回 HTTP 503、`upstream_8k_blocked`。

| 失败情形 | HTTP 状态 | `error.stage` | `error.kind` |
| --- | --- | --- | --- |
| 高清放大参考图下载失败 | 502 | `fetch_request_image` | `image_download_failed` |
| 上游已发响应头，读取正文超时 | 502 | `read_upstream_body` | `upstream_timeout` |
| 上游响应正文意外中断 | 502 | `read_upstream_body` | `body_truncated` |

## New API 渠道重试

组合拦截使用 HTTP 503，错误体包含 `error.source="proxy"`、`stage="select_upstream"` 和 `kind="upstream_8k_transparent_unsupported"`。显式请求透明底时立即返回。8K 超分使用 URL 原图时，Worker 复用已下载的图片检查 Alpha，命中后向 MaiToken 提交零次生成请求。

New API 默认将 503 列为可重试状态。启用换渠道时，将 `RetryTimes` 设为至少 1，把支持 8K 透明图的备用渠道配在同模型、同分组的下一档优先级，并让 503 保留为可重试状态。固定渠道、要求失败后停止重试的亲和规则会阻止此次切换。同一优先级按权重选择，可能再次选中原渠道。

渠道的实际出图尺寸、透明像素和 8K 超时记录见[本地 Worker 联调结果](validation/2026-12-12-mai-token-nb3.md)。
