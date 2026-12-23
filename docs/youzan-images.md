# 有米 Seedream 5.5 和全能图片 3

New API 的渠道地址填 Worker 地址，密钥按现有格式填 `https://api.youzan666.vip|YOUR_API_KEY`。也可在 Worker 设置 `UPSTREAM_BASE_URL=https://api.youzan666.vip` 后只传密钥。保留下表的客户端模型 ID，让 Worker 选择有米模型。Office、自定义尺寸版和 VIP 不匹配这两条改写。

| 客户端模型 | Worker 入口 | 有米模型 | 档位 | 参考图上限 |
| --- | --- | --- | --- | --- |
| `seedream-5.5` | OpenAI `POST /v1/images/generations` | [o-seedream-5.5](https://api.youzan666.vip/docs/#image-o-seedream-5-5) | 1K、2K，默认 2K | 10 张 |
| `gemini-nano-banana-3` | Gemini `POST /v1beta/models/gemini-nano-banana-3:generateContent` | [o-nano-banana-3](https://api.youzan666.vip/docs/#image-o-nano-banana-3) | 1K、2K、4K，省略时按渠道默认 4K | 14 张 |

两个入口都向有米 `POST /v1/images/generations` 提交一次 JSON，固定 `n=1`、`response_format=url`。文生图省略 `referenceUrls`。图生图保留参考图顺序和链接签名，不下载参考图。每条参考图必须是互不重复的公网 HTTPS 直链，最多 2048 个字符。提示词最多 20000 个字符。

两条渠道都使用完整的有米成品地址下载图片，校验格式后把原图写入 R2。URL 模式优先返回 R2 地址，并按 `PROXY_BUCKET_OUTPUT_URLS` 处理代理前缀。缺少 R2 配置、下载或转存失败及超时时，返回有米的原始签名链接。Base64 模式要求下载和转存都成功，缺少 R2 配置时在生成前返回 503 / `r2_not_configured`。[R2 配置](../README.md#cloudflare-r2)

`YOUZAN_IMAGE_TRANSFER_TIMEOUT_MS` 限制从开始下载到 R2 上传完成的总耗时，包括下载重试等待、图片校验和 Base64 编码。默认跟随 `IMAGE_FETCH_TIMEOUT_MS`（50000 毫秒）。超过总时限时，URL 模式直接返回原链接，Base64 模式返回 502 / `image_transfer_timeout`。

## 请求与响应

Seedream 的 `n` 和 Gemini 的 `generationConfig.candidateCount`（含 `candidate_count`）都接受 `1` 或 `"1"`。Worker 只向有米发送数字 `n: 1`。Seedream 的 `watermark` 和 `stream` 为 `false`、`"false"`、`0` 或 `"0"` 时直接省略。请求多张、开启水印或流式输出仍返回 503。

Seedream 5.5 使用 AI Work 的普通版请求。Worker 保留提示词原文，将 `size`、`aspect_ratio` 改为 `quality`、`aspectRatio`，按 `reference_images`、`images`、`image` 顺序合并为 `referenceUrls`。客户端从 `data[0].url` 读取成品，沿用 OpenAI 兼容用量。

```json
{
  "model": "seedream-5.5",
  "prompt": "蓝色陶瓷杯，浅橙色背景，产品摄影,3:4",
  "size": "2K",
  "aspect_ratio": "3:4",
  "n": 1,
  "watermark": false,
  "response_format": "url"
}
```

全能图片 3 使用原生 Gemini 渠道。Worker 将用户文本按顺序换行拼接，读取 `inlineData.data` 或 `fileData.fileUri` 中的参考图链接，将 `imageSize`、`aspectRatio` 转为上游档位和画幅。AI Work 使用 `output=url`，从 `candidates[0].content.parts[0].inlineData.data` 读取成品链接。省略输出模式时仍会转存，并在同一字段返回 Base64。

仅包含 `thinkingLevel` 或 `thinking_level` 的 `thinkingConfig`（也可写成 `thinking_config`）会在转发时省略。

```json
{
  "contents": [{"role": "user", "parts": [
    {"text": "保留杯子的外形，换成浅绿色背景"},
    {"inlineData": {"mimeType": "image/png", "data": "https://images.example/cup.png"}}
  ]}],
  "generationConfig": {
    "responseModalities": ["IMAGE"],
    "imageConfig": {"imageSize": "4K", "aspectRatio": "16:9", "output": "url"}
  }
}
```

两者默认画幅均为 `1:1`，共有画幅为 `1:1`、`4:3`、`3:4`、`16:9`、`9:16`、`3:2`、`2:3`、`21:9`。全能图片 3 还支持 `4:5`、`5:4`、`4:1`、`1:4`、`8:1`、`1:8`。

## New API 重试

不支持的档位、画幅、参考图、透明背景、高清放大、SVG 分层、其他思考选项或多张输出等请求，在提交生成前返回 HTTP 503。错误包含 `error.code=503`、`source=proxy`、`stage=select_upstream`、`kind=unsupported_image_request` 和具体原因。主机级 8K 禁用名单仍优先返回 `upstream_8k_blocked`。缺少提示词、错误的字段类型或相互冲突的别名返回 400。

New API 需保留 503 为可重试状态、设置 `RetryTimes >= 1`，并在同模型同分组的下一档优先级配置支持该请求的备用渠道。固定渠道、重试次数耗尽或亲和策略禁止重试时不会切换。同优先级按权重选择，可能再次选中原渠道。

## 2026-12-20 验证

本地 Worker 使用 AI Work 请求格式调用有米，四次均返回 HTTP 200。无密钥下载成品并解码后得到下列 PNG 尺寸。两次编辑依次使用上一次生成的图片作为参考图。

| 请求 | 画幅 | 实际像素 |
| --- | --- | --- |
| 全能图片 3 1K 文生图 | 1:1 | 1024×1024 |
| Seedream 5.5 2K 参考图编辑 | 3:4 | 1776×2368 |
| 全能图片 3 2K 参考图编辑 | 16:9 | 2720×1530 |
| 全能图片 3 4K 文生图 | 1:1 | 4096×4096 |

本地 New API 以 `RelayErrorHandler` 和 `shouldRetry` 处理 Worker 对 Seedream 4K、全能图片 3 8K 的真实 HTTP 响应。剩余一次重试时两者均可重试，固定渠道或剩余零次时均停止。此验证未变更线上渠道配置。
