# MaiToken 的 Nano Banana 3 图片协议适配

## 目标

AIwork 继续用统一的 Gemini 请求生成、编辑或放大图片。Worker 在选中 `api.mai-token.com` 的 `gemini-nano-banana-3` 时，把普通生图和透明图送到 Images 接口，把百宝箱的高清放大送到 Gemini 原生超分接口。调用方按原合同取得成品。

## 已确认的依据

- Worker 在 `src/provider.rs:48` 精确匹配 MaiToken。`src/http/router.rs:944` 接收 `:generateContent`，`:1062` 执行配置的 8K 主机拦截，`:1244` 所在的现有分支会先为 Gemini 透传物化参考图。外层服务持有任务 ID 和 `/v1/tasks/batch-get`，见 `docs/mai-token-seedream55.md:18`。
- 客户端 `AIwork_Personal/src/shared/xinbao-request-contract.ts:387` 把文本放在首个 part，再按顺序写 `inlineData.data = 图片 URL`，并在 `generationConfig.imageConfig` 写入 `output: "url"`、分辨率、画幅和可选背景。透明出图、透明改款及双参考圈选抠图复用该合同。`AIwork_Personal/src/shared/xinbao-request-contract.ts:463` 按顺序读取成功结果中的正式图片，跳过思考 part。
- 客户端二期位图分层规划中的 `AUTO`、`HIGH` 和自然语言提示词也适用于普通生图。用户已决定基于价格排除 MaiToken 的位图分层改写。1K 实测中，`default` 分组按 3 层预扣 ¥0.195，实交 2 层、实扣 ¥0.130。该记录是这一笔上游结算，价格随渠道而定。[客户端二期规划](/root/projects/AIwork_Personal/.trellis/tasks/12-09-nb3-alpha-cutout-layer-decompose/prd.md:97) · [计费探针](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/billing-layers-SXevZM/report.json)
- 截至 2026-12-11，Google `v1beta` 的 `ImageConfig` 列出 `aspectRatio`、`imageSize`、`background`、`task` 四个字段。NB3 的 `:generateContent` 官方位图分层示例在 `contents[].parts[].text` 中要求拆成四层并逐层描述，附上原图，匹配画幅。可以省略 `background` 或使用 `AUTO`。示例使用 `HIGH` 帮助空间对齐。`task: "SVG_LAYERING"` 用于生成可编辑 SVG 和扁平 PNG 预览。[Google REST Discovery](https://generativelanguage.googleapis.com/$discovery/rest?version=v1beta) · [Google 位图分层 REST 示例](https://aistudio.google.com/docs/image-generation?generate-content=true#decompose-poster-layers) · [Google 对两种分层的定义](https://docs.cloud.google.com/gemini/platform/models/capabilities/transparent-images#compare-raster-and-svg)
- 渠道依据是用户提供的 2026-12-10 版 NB3 指南。Images 接口列出 1K、2K、4K、8K，15 种画幅、最多 14 张参考图及透明底。8K 透明图走原生 Gemini 的同步探针遇到 524，流式探针遇到流内 429。Images 接口显式指定 SVG 得到 400，提示词要求 SVG 的两层样本交付 PNG。原生 SVG 探针遇到 524 或 429。产品上将 MaiToken 的可编辑 SVG 能力标为不可用。[Images 产物对照](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/svg-layer-probe-2BGPxC/openai-layers-comparison.json) · [原生 SVG 探针](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/svg-layer-probe-2BGPxC/report.json)
- 原生超分直测覆盖 2K、4K、符合输入条件的 8K、双图顺序和透明 PNG。3072×2048 输入选 8K 实得 9984×6656，768×512 输入直接选 8K 得到 451。相同协议的纯图请求走 Images 得到 400 `prompt is required`。[超分实测](/root/.gemini/antigravity-cli/brain/8095a585-9d86-4e2c-8b67-0ee865dc81d1/scratch/live-mai-token/nb3-upscale-HbEznK/summary.json) · [百宝箱入站合同](/root/projects/AIwork_Personal/.trellis/tasks/12-11-toolbox-nb3-upscale/prd.md:10)

## 要求

**R1 渠道与提交。** 分流适用于精确主机、精确模型的同步 `:generateContent` 入口。沿用已选上游和主机级 8K 禁用配置。按显式的 `generationConfig.imageConfig.task` 选择处理方式。

| 调用方请求 | Worker 的处理 |
| --- | --- |
| 普通文生图、图生图、透明改款或圈选抠图，包括普通 8K | 同步 `POST /v1/images/generations`，按 R2 映射。 |
| `task: "UPSCALE"`，包括不透明素材的 8K 超分 | 同步 `POST /v1beta/models/gemini-nano-banana-3:generateContent`，按 R4 交付原生超分。 |
| 生图或超分的 8K＋显式透明底，或将有透明像素的 PNG/WebP 放大至 8K | 在生成前返回 HTTP 503、`upstream_8k_transparent_unsupported`，交由 New API 选择备用渠道。 |
| `task: "SVG_LAYERING"` | 在调用 MaiToken 前返回可识别的渠道能力错误「当前渠道不支持可编辑 SVG 分层」。 |
| 其他显式任务、其他主机或模型 | 保留对应的既有路由。同域 Seedream 继续使用其独立入口。 |

**R2 请求字段。** 下表中 `imageConfig` 均指 `generationConfig.imageConfig`。AIwork 的 `output` 属于已有的网关扩展。发往渠道的 JSON 采用用户提供的 MaiToken 文档字段。

| Gemini 输入 | 发往 MaiToken 的 JSON | 验收条件 |
| --- | --- | --- |
| 路径模型、用户 `parts[].text` | `model`、`prompt`、`n: 1` | 保留原始文本顺序和客户端添加的透明指令。 |
| `imageConfig.imageSize`、`aspectRatio` | `resolution`、`size` | 例如 `8K`、`16:9` 变成 `"8k"`、`"16:9"`。比例缺省时采用 `auto` 语义。 |
| `imageConfig.background` | `background` | `TRANSPARENT` → `transparent` 并指定 `output_format: "png"`。`OPAQUE`、`AUTO` 分别映射为 `opaque`、`auto`。未设置背景时沿用上游默认。 |
| 普通请求中的 `thinkingConfig`，包括显式 `HIGH` 或 `MINIMAL` | 出站省略 `thinkingConfig` 及其子字段，使用渠道默认思考强度 | 每个合法请求照常生成，不承诺指定强度或提供思考过程。 |
| 提示词提到拆层，或同时带 `background: "AUTO"`、`thinkingLevel: "HIGH"` | 文本原样进入普通单图 `prompt` | 出站始终省略 `layer` 和 `layer_max_count`。 |
| 按顺序的参考图 part | `images[]` | 保留原始公网图片 URL。真正的 Gemini 内联字节按声明 MIME 组成 `data:image/…;base64,…`。文生图可省略 `images`，单图、多图、14 张上限均可验证。 |
| 原有 `output` 选择 | `response_format` 与交付类型 | AIwork 的 `imageConfig.output: "url"` 请求 CDN URL。默认 Base64 调用方按 Worker 原合同收取图片字节。 |

**R3 交付与失败。** 将 Images 的正式图片包装为 Gemini candidate 的 `inlineData` part，保留结果顺序、MIME 和 Alpha。原生超分复用 Worker 的 Gemini 交付链路。URL 调用方收到可用的图片地址，Base64 调用方收到可解码的图片。采用已有 URL 包装与用量合同，供应商密钥只发往 API。上游拒绝、空结果、超时、下载或转存失败可区分，Worker 对每个已受理请求最多发一次计费 POST。

**R4 原生高清放大。** 命中 R1 的 `UPSCALE` 时，Worker 对所有客户端统一移除全部提示词，包括自动占位、手写指令和系统提示。按原顺序从 `contents[].parts[]` 提取图片，图文混合与纯图输入均继续放大。清理后缺少图片时，在调用上游前返回 HTTP 400「高清放大需要至少一张图片」。原生出站仅含实际 MIME 的 Base64 图片、`responseModalities: ["IMAGE"]`、`imageConfig.task: "UPSCALE"` 和目标 `imageSize`（2K / 4K / 8K）。画幅由原图决定，`output: "url"` 由 Worker 用于结果交付。遇到 8K 输入限制时交付对应错误，由调用方决定是否重新提交。

## 验收

- [x] **AC1 → R1** 本地上游捕获普通 8K 和 8K 超分各自的路径与调用次数。命中配置的 8K 禁用主机时返回既有 503，两种请求的上游调用数都是零。回归相似主机、相似模型、同域 Seedream。
- [x] **AC2 → R2** 用客户端形状覆盖普通 8K、4K 透明图、单图改款和双图圈选。分别核对目标档位、透明 PNG、参考图顺序和真实 Base64 输入。直连 Worker 接受 14 张参考图，15 张在付费前报错。外层联调按其 URL 输入限制验收。
- [x] **AC3 → R1/R2** 分别传 `HIGH`、`MINIMAL` 和省略思考配置，均成功走单图 Images。含「拆成四层」的提示词和 `AUTO + HIGH` 照常作为普通单图处理。捕获的 JSON 中没有思考、分层或层数参数。显式 `SVG_LAYERING` 返回渠道能力错误，计费请求为零。
- [x] **AC4 → R3** URL 模式交付实际可用的结果链接，包括 8K CDN 大图。Base64 输出能解码，透明 PNG 可检出透明像素。429、524、空 `data[]`、畸形结果及下载或转存失败提供可定位的错误，日志和 CDN 请求不泄露密钥或内联图片。
- [x] **AC5 → R1/R3/R4** 原生 2K、4K、8K（合格输入）覆盖纯图和图文混合输入。对同一组图片分别加入自动占位、任意客户端的手写指令、跨多段与图片交错的文本及系统提示，断言均发送一次与纯图对照相同的上游正文，保留图片顺序和目标档，省略 `aspectRatio` 和 `output`。纯文本输入返回 400，上游调用数为零。普通图生图使用同一句手写指令时，Images 出站 `prompt` 保留原文。超分结果按输入顺序交付，8K 输入被上游拒绝时仅发这一次原生请求。
- [x] **渠道实图与换路验收 → R1/R2/R3/R4** 已解码 1K 透明生图及其 2K 超分成品，核对尺寸与 Alpha。原 8K 透明组合的超时记录作为渠道限制依据。本地 New API 原生 Gemini 入口已验证首选 Worker 针对此组合在计费前拒绝、同模型备用测试渠道成功交付。

## 范围

1K 透明生图和 2K 透明超分已验证实际成品。8K 透明请求按渠道能力在提交前返回可重试错误，普通 8K 可继续走当前渠道。[验证记录](../../../docs/validation/2026-12-12-mai-token-nb3.md)

本任务交付 Rust Worker 的适配、测试及渠道文档。MaiToken 的按层计费转发和可编辑 SVG 交付在本期范围外。AIwork 的双模型选择、输入适配和原版 `gqfd` 由百宝箱任务管理。任务受理、轮询、生产路由和下游定价归各自既有服务。生产渠道映射与参数覆盖在接入时核对。[网关与计费证据](research/gateway-contract.md) · [Worker 改写与交付证据](research/worker-bridge.md)
