# rust-sync-proxy

一个独立的 Rust 同步 Gemini 兼容代理实现。

目标：

- 可单独构建、运行、测试和容器化
- 优先对齐既有 Go 同步代理的主链路行为
- 方便直接拆分为单独公开仓库

当前状态：

- 已实现同步 `generateContent` 转发
- 已实现请求侧 `inlineData.data=http(s)://...` 拉图转 base64
- 已实现响应侧 `thoughtSignature` 移除
- 已实现响应侧过滤 `thought: true` 思考草稿图，保留同一 candidate 中的多张正式成图
- 已实现 `output=url`。支持原有图床，也可转存到 Cloudflare R2 或阿里云 OSS
- 已实现 Go 风格 `admin` 路由与 Basic Auth
- 已实现特殊上游 Markdown 图片结果归一化
- 已实现请求侧内存缓存、磁盘缓存与后台桥接下载
- 已有 Rust 集成测试
- 已有可选的 Go/Rust 对照脚本
- Magic FAST OpenAI 文生图调用说明见 [docs/magic-fast-openai.md](docs/magic-fast-openai.md)
- MAI Seedream 5.5 调用说明见 [docs/mai-token-seedream55.md](docs/mai-token-seedream55.md)
- MAI Nano Banana 3 的透明生图与高清放大见 [NB3 调用说明](docs/mai-token-nb3.md)

## 支持的上游 Provider

请求会先根据解析出的 `UPSTREAM_BASE_URL` 或请求头覆盖地址选择 provider：

| Provider | 匹配域名 | 行为 |
| --- | --- | --- |
| `grsai` | `grsai.com`、`*.grsai.com` | 同步单次请求到 `/v1/draw/nano-banana` |
| `aiapidev` | `www.aiapipro.vip` | 创建任务并轮询结果 |
| `mai-token` | 精确匹配 `api.mai-token.com` | Gemini NB3 的生成和编辑走同步 Images，高清放大走原生 Gemini。OpenAI 的 Seedream 任务按模型选择 MAI 图片或视频兼容接口并等待结果 |
| [有米](docs/youzan-images.md) | 精确匹配 `api.youzan666.vip` | Seedream 5.5 和全能图片 3 转为同步 Images。超出渠道能力时先返回 503，供 New API 换渠道 |
| `mikoto` | 精确匹配 `api.mikoto.vip`，模型为 `seedream-5.5` 或其连字符后缀别名，保留 `seedream-5.5-office` 原路由 | 原样发送 NewAPI 选择的模型名，按 2K 固定比例或自定义像素异步生图 |
| `doudou` | 精确匹配 `dou.7887.mom`，模型为 `seedream-5.5` | 提交图片请求并处理异步结果 |
| `transparent` | 其他上游 | 保持现有 Gemini/OpenAI 透明转发 |

Seedream 5.5 Office 使用同一个 `POST /v1/images/generations` 入口，按渠道与请求模型分流。
固定比例预设向 MAI 发送 `seedream-5.5-office`、`size=1K/2K/3K` 和 `aspect_ratio`。
手填宽高使用 `seedream-5.5-office-size` 和 `size=宽x高`。NewAPI 可将它和普通版 `seedream-5.5` 映射到同一个 Mikoto 模型，也可分别映射。详见 [渠道配置](docs/mai-token-seedream55.md#office-接口请求)。

使用 MAI Seedream 兼容接口的调用方通过 `POST /v1/images/generations` 传入
`size`、`aspect_ratio` 和 `image` 数组等字段。内部固定使用 `/v1/videos` 兼容图片任务接口，
映射为 `quality=1440p`、`aspect_ratio`、`image_urls` 和可选 `seed`。
代理在同一 HTTP 请求内等待任务完成，读取 `metadata.url`，
统一返回 `created`、`data[].url` 和兼容 `usage`。本分支固定生成 `2K`，
兼容 `size=1K`，拒绝 `4K`，参考图合计最多 10 张。
完整参数、超时及任务错误字段见 [MAI Seedream 5.5 调用说明](docs/mai-token-seedream55.md)。

`grsai` 支持 Gemini `generateContent` 和 OpenAI `/v1/images/generations`。
Gemini 模型映射：

| Gemini 模型名 | grsai 模型名 |
| --- | --- |
| `gemini-3-pro-image-preview` | `nano-banana-pro` |
| `gemini-2.5-flash-image` | `nano-banana-fast` |
| `gemini-3.1-flash-image-preview` | `nano-banana-2` |

## 路由

- `POST /v1/images/generations`
- `POST /v1beta/models/{model}:generateContent`
- `GET /admin`
- `GET /admin/logs`
- `GET /admin/api/logs`
- `GET /admin/api/stats`

只有 `:generateContent` 会被转发；其余模型路由返回 `404`。

## 快速开始

如果 `cargo` 不在 PATH，可直接使用 `~/.cargo/bin/cargo`。

先复制一份环境变量模板：

```bash
cp .env.example .env
```

```bash
export PORT=8787
export UPSTREAM_BASE_URL="https://magic666.top"
export UPSTREAM_API_KEY="your-upstream-key"

~/.cargo/bin/cargo run
```

本地构建：

```bash
~/.cargo/bin/cargo build
```

发布模式构建：

```bash
~/.cargo/bin/cargo build --release --locked
```

## 默认 allocator

- `Linux + GNU libc` 构建默认使用 `jemalloc`
- 其他平台默认回退系统 allocator
- 当前镜像默认注入：

```bash
MALLOC_CONF=background_thread:true,dirty_decay_ms:500,muzzy_decay_ms:500
```

这组参数的目的，是在保留一小段短时页复用窗口的同时，让大流量突刺后的 RSS
更积极回落。

如果你想覆盖默认值，可以在运行前自行导出：

```bash
export MALLOC_CONF="background_thread:true,dirty_decay_ms:100,muzzy_decay_ms:100"
```

## 常用环境变量

### 核心

- `PORT`
  默认 `8787`
- `UPSTREAM_BASE_URL`
  默认 `https://magic666.top`
- `UPSTREAM_API_KEY`
  必填；为空时请求返回 `401`
- `GEMINI_8K_BLOCKED_UPSTREAM_HOSTS`
  默认留空。填逗号分隔的上游主机名或 IP，例如 `api-a.example.com,api-b.example.com`。
  当本次选定的上游 host 精确命中列表，且 Gemini 请求的 `generationConfig.imageConfig.imageSize` 为 `8K`（大小写均可），代理直接返回 HTTP `503`。
  MaiToken NB3 自带 8K 透明图的组合拦截。要保留该渠道的普通 8K，请将其主机留在此全量禁用名单之外。详见 [NB3 渠道重试](docs/mai-token-nb3.md#new-api-渠道重试)。
  对接 New API 时，将重试次数设为至少 `1`，并将 `503` 保留在重试状态码范围内。要让首次重试切到可生成 8K 的渠道，将可用渠道配置在同一模型和分组的下一档优先级。
- `UPSTREAM_TIMEOUT_MS`
  上游请求总超时，默认 `600000`。MAI、Mikoto 和 DouDou Seedream 5.5 的请求体读取、任务提交与轮询共享此预算
- `UPSTREAM_CONNECT_TIMEOUT_MS`
  连接上游阶段超时；默认 `30000`
- `UPSTREAM_INSECURE_SKIP_VERIFY`
  默认关闭；设为 `true`/`1` 时，上游请求跳过 TLS 证书校验。只建议在确认上游
  证书链异常且能接受中间人风险时临时开启
- `MALLOC_CONF`
  `jemalloc` 运行时参数；镜像默认
  `background_thread:true,dirty_decay_ms:500,muzzy_decay_ms:500`

### 上游覆盖

每个请求都可以通过 Header 覆盖上游：

- `x-goog-api-key: <apiKey>`
- `x-goog-api-key: <baseUrl>|<apiKey>`
- `Authorization: Bearer <apiKey>`
- `Authorization: Bearer <baseUrl>|<apiKey>`
- `x-goog-api-key: <baseUrl1>|<apiKey1>,<baseUrl2>|<apiKey2>`
- `Authorization: Bearer <baseUrl1>|<apiKey1>,<baseUrl2>|<apiKey2>`

双上游仅支持**请求头覆盖**，不支持通过环境变量配置双 key。

行为规则：

- 默认使用第 1 组 `baseUrl1/apiKey1`
- 仅当请求体 `generationConfig.imageConfig.imageSize` 为 `4k` 或 `4K` 时，切到第 2 组 `baseUrl2/apiKey2`
- token 含逗号但不能解析成两组合法 `<baseUrl>|<apiKey>` 时，请求返回 `400`

### 图片代理

- `ALLOWED_PROXY_DOMAINS`
  逗号分隔；显式设置后会覆盖默认列表
- `PUBLIC_BASE_URL`
  兼容旧版容器；若 `EXTERNAL_IMAGE_PROXY_PREFIX` 为空，则自动回退为
  `${PUBLIC_BASE_URL}/proxy/image?url=`
- `EXTERNAL_IMAGE_PROXY_PREFIX`
  非空时优先使用；把图片 URL 包装为
  `${EXTERNAL_IMAGE_PROXY_PREFIX}<escaped-url>`
- `OPENAI_IMAGE_UPSTREAM_URL_PROXY_PREFIX`
  仅影响 `POST /v1/images/generations` 成功响应里的 `data[].url`
  直链；默认关闭。非空时，会把上游直链包装为
  `${OPENAI_IMAGE_UPSTREAM_URL_PROXY_PREFIX}<escaped-url>`
- `PROXY_STANDARD_OUTPUT_URLS`
  默认开启，控制原有图床上传结果是否包装代理前缀，也适用于转存失败后回退到原有图床的结果。
- `PROXY_BUCKET_OUTPUT_URLS`
  用 `1` 为转存桶 URL 包装代理前缀，用 `0` 关闭。适用于标准链路和 `POST /v1/images/generations`。
  未设置时读取旧变量 `PROXY_R2_OUTPUT_URLS`。两个变量均未设置时，存在代理前缀且
  `PROXY_STANDARD_OUTPUT_URLS` 开启才默认开启。
- `SLOW_LOG_THRESHOLD_MS`
  默认 `100000`；`0` 表示关闭慢请求日志
- `PROXY_SPECIAL_UPSTREAM_URLS`
  默认开启；影响 Markdown / `aiapidev` 特殊上游结果，以及 OpenAI 图片结果中
  `tianyue.xyz` 及其子域的 URL 是否包装公共代理前缀
- `ENABLE_IMAGE_COMPRESSION`
  默认关闭；开启后，响应侧 PNG 图片超过 `15MiB` 时会尝试转成
  `4:4:4 / quality=97` 的 JPEG，以降低上传图片或返回 base64 的体积。
  含透明像素的 PNG 保留原始图片。
- `IMAGE_COMPRESSION_JPEG_QUALITY`
  默认 `97`；仅在 `ENABLE_IMAGE_COMPRESSION=true` 时生效，范围 `1-100`。
  数值越大，压缩越轻，生成的 JPEG 一般越大；想把 `4.xMB` 往 `7MB+`
  调，建议先试 `100`
- `ADMIN_PASSWORD`
  非空时启用 admin 路由并要求 Basic Auth
- `IMAGE_FETCH_TIMEOUT_MS`
  请求侧图片抓取超时；默认 `50000`
- `IMAGE_TLS_HANDSHAKE_TIMEOUT_MS`
  默认 `15000`
- `IMAGE_FETCH_INSECURE_SKIP_VERIFY`
  默认关闭；仅用于对齐 Go 原版 TLS 配置
- `IMAGE_FETCH_EXTERNAL_PROXY_DOMAINS`
  命中时改走外部代理抓图
  响应侧按 URL 拉图转 base64 时，单张图片默认最大 `35MiB`
- `OPENAI_IMAGE_B64_JSON_UPSTREAM_DOMAINS`
  逗号分隔；仅 `POST /v1/images/generations` 使用。默认不改写
  `response_format`，保持原请求；只有当上游 `baseUrl` host 命中该列表时，才会把
  `response_format=url` 强制改写成 `b64_json`
  - 普通值按 host 精确匹配，例如 `api.example.com`
  - 前导点值按子域后缀匹配，例如 `.example.com` 只匹配
    `a.example.com`，不匹配根域 `example.com`
- `OPENAI_IMAGE_EDITS_UPSTREAM_DOMAINS`
  逗号分隔；仅 `POST /v1/images/generations` 使用。默认
  `happyapi.org,www.happyapi.org,sub1.yfeng.wang`。当上游 `baseUrl` host 命中该列表，且请求体包含
  `image`、`images` 或 `reference_images` 参考图数组时，代理会把上游请求改发到
  `/v1/images/edits`，并以 multipart/form-data 发送图片
  - 普通值按 host 精确匹配，例如 `api.example.com`
  - 前导点值按子域后缀匹配，例如 `.example.com` 只匹配
    `a.example.com`，不匹配根域 `example.com`
- `ENABLE_REQUEST_IMAGE_WEBP_OPTIMIZATION`
  默认关闭；开启后，标准链路请求侧按 URL 拉图时，单张图片默认最大 `20MiB`；
  若抓到的 PNG 大于 `10MiB`，会先尝试无损转成 `image/webp` 再发往真实上游，
  并把这版字节写入请求侧缓存
- `INLINE_DATA_URL_CACHE_DIR`
  非空时启用请求侧磁盘缓存
- `INLINE_DATA_URL_CACHE_TTL_MS`
  默认 `3600000`
- `INLINE_DATA_URL_CACHE_MAX_BYTES`
  默认 `1073741824`
- `INLINE_DATA_URL_MEMORY_CACHE_MAX_BYTES`
  默认 `104857600`；设为 `off/0/false/disable/none` 可关闭
- `INLINE_DATA_URL_BACKGROUND_FETCH_WAIT_TIMEOUT_MS`
  默认跟随 `IMAGE_FETCH_TIMEOUT_MS`
- `INLINE_DATA_URL_BACKGROUND_FETCH_TOTAL_TIMEOUT_MS`
  默认 `90000`
- `INLINE_DATA_URL_BACKGROUND_FETCH_MAX_INFLIGHT`
  默认 `128`

默认 allowlist：

- `ai.kefan.cn`
- `uguu.se`
- `.uguu.se`
- `.aitohumanize.com`

### `output=url`

- `IMAGE_HOST_MODE`
  - `legacy`（默认）使用原有图床。
  - `bucket` 使用配置的转存桶。旧值 `r2` 是此模式的别名。
  - `bucket_then_legacy` 先使用转存桶，上传失败时回退到原有图床。旧值 `r2_then_legacy` 是此模式的别名。
- `UPLOAD_TIMEOUT_MS`
  默认 `20000`
- `UPLOAD_TLS_HANDSHAKE_TIMEOUT_MS`
  默认 `10000`
- `UPLOAD_INSECURE_SKIP_VERIFY`
  默认关闭；仅用于对齐 Go 原版 TLS 配置

### BlobRuntime 预算

- `INSTANCE_MEMORY_BYTES`
  用于推导 blob 默认预算；默认 `2147483648`
- `BLOB_INLINE_MAX_BYTES`
  单个 blob 保持内存直通的上限
- `BLOB_REQUEST_HOT_BUDGET_BYTES`
  单请求可占用的热内存预算
- `BLOB_GLOBAL_HOT_BUDGET_BYTES`
  进程级热内存总预算
- `BLOB_SPILL_DIR`
  spill 文件目录；默认 `/tmp/rust-sync-proxy-blobs`

按 `INSTANCE_MEMORY_BYTES` 推导出的默认值：

- `2GiB`: `inline=8MiB`，`request_hot=24MiB`，`global_hot=384MiB`
- `4GiB`: `inline=12MiB`，`request_hot=40MiB`，`global_hot=768MiB`
- `8GiB`: `inline=16MiB`，`request_hot=64MiB`，`global_hot=1536MiB`

### 转存桶

`OBJECT_STORAGE_PROVIDER` 为所有转存桶上传选择供应商。默认 `r2`，也可以设置为 `oss`。
DouDou 和 AI666 的固定比例 2K 图片，以及 Mikoto `seedream-5.5` 指定 `size` 的图片，在所有 `IMAGE_HOST_MODE` 模式下都上传到所选的桶。

#### Cloudflare R2

- `R2_ENDPOINT`
- `R2_BUCKET`
- `R2_ACCESS_KEY_ID`
- `R2_SECRET_ACCESS_KEY`
- `R2_PUBLIC_BASE_URL`
- `R2_OBJECT_PREFIX`
  可选，默认 `images`。

#### 阿里云 OSS

- `OSS_ENDPOINT` 填地域 endpoint，例如 `https://oss-cn-hangzhou.aliyuncs.com`。也可以使用同地域的内网 endpoint。
- `OSS_BUCKET` 填桶名，`OSS_REGION` 填实际地域 ID，例如 `cn-hangzhou`。
- `OSS_ACCESS_KEY_ID` 和 `OSS_ACCESS_KEY_SECRET` 是有写入权限的 AccessKey。
- `OSS_PUBLIC_BASE_URL` 填调用方或图片代理可读取的地址，例如已配置的桶域名或 CDN 域名。
- `OSS_OBJECT_PREFIX` 可选，默认 `images`。

代理将桶名加到 `OSS_ENDPOINT` 的域名前，并使用 OSS 原生 V4 签名上传。
对象地址使用 `OSS_PUBLIC_BASE_URL/<objectKey>`，对应的 R2 地址使用 `R2_PUBLIC_BASE_URL/<objectKey>`。

### 图片交付规则

- 代理前缀解析优先级：
  `EXTERNAL_IMAGE_PROXY_PREFIX` > `${PUBLIC_BASE_URL}/proxy/image?url=`
- `POST /v1/images/generations` 成功响应兼容两类上游返回：
  - `data[].b64_json`：代理会解码并上传，再返回最终 URL
  - `data[].url`：代理默认直接复用该 URL；仅当
    `OPENAI_IMAGE_UPSTREAM_URL_PROXY_PREFIX` 非空时，才会包装专用代理前缀；
    该专用前缀为空时，`tianyue.xyz` 及其子域的 URL 在
    `PROXY_SPECIAL_UPSTREAM_URLS=true` 时使用公共代理前缀，目标 URL 会编码
- `POST /v1/images/generations` 请求默认保留原始 `response_format`
  - 未命中 `OPENAI_IMAGE_B64_JSON_UPSTREAM_DOMAINS` 时，`url` 会原样发给上游
  - 命中后，代理才会把 `url` 改写为 `b64_json`
  - `sub1.yfeng.wang` 的 GPT Image 文生图请求以 JSON 发往 `/v1/images/generations`，省略 `response_format`
- 上游 host 为 `api.tianyue.xyz` 时，`POST /v1/images/generations` 将
  `seedream-5-pro` 按 `size=1K/2K`（大小写均可）改写为
  `seedream-5-pro-1K/2K`；缺失或其他 `size` 保持模型不变。
  `seedream-5.5` 固定改写为 `seedream-5.5-2K`，不依赖 `size`；已有上游模型名保持不变。
  参考图字段 `image`、`images`、`reference_images` 合并后统一发送为 `images`，
  未传参考图时不添加该字段。本层默认最多接受 10 张参考图。
- 上游 host 为 `api.mikoto.vip` 时，[Mikoto Seedream 5.5](docs/mai-token-seedream55.md#mikoto-普通版与自定义尺寸)
  将 `size=2K` 和 `aspect_ratio` 按下方共享尺寸表转为像素，手填宽高按原尺寸提交。两种请求均支持最多 6 张参考图。
  若 NewAPI 映射后的模型为 `seedream-5.5`，代理从 `oss.mikoto.vip` 下载原图，按请求尺寸居中裁切、等比缩放后转存为 PNG。
  `seedream-5.5-b` 等后缀模型沿用上游链接。未传 `size` 的原生请求继续直通。
- 上游 host 为 `us.ai666.live` 且模型以 `seedream-` 或 `doubao-seedream-` 开头时，
  以 JSON 发送到 `/v1/images/generations`，`response_format` 为 `url`。
  此规则优先于 `OPENAI_IMAGE_EDITS_UPSTREAM_DOMAINS` 和 `OPENAI_IMAGE_B64_JSON_UPSTREAM_DOMAINS`。
- 上游 host 为 `us.ai666.live` 且模型为 `seedream-5.5` 时，复用同步图片接口：
  `size=1K/2K` 改为上游 `resolution`，参考图合并为 `images`，最多 10 张。
  2K 固定比例按下方共享尺寸表发送像素 `size`，出图后校准为对应的 PNG 尺寸并上传转存桶。
- 上游 host 为 `888api.xin` 且模型为 `seedream-5.5` 时，文生图和参考图均同步提交到 JSON
  `/v1/images/generations`。代理将 `aspect_ratio` 换算为 2K 像素尺寸，最多接受 10 张 HTTPS 参考图。
- 上游 host 为 `api.youzan666.vip` 时，[有米图片适配](docs/youzan-images.md)将普通版 `seedream-5.5` 和 Gemini `gemini-nano-banana-3` 的档位、比例和参考图转为 `quality`、`aspectRatio` 和 `referenceUrls`，固定向 Images 请求单张 URL。
- 上游 host 为 `dou.7887.mom` 且模型为 `seedream-5.5` 时，提交 JSON 到
  `/v1/images/generations`，固定请求 `quality=2K`，传递 `aspect_ratio`，最多接受 10 张参考图并统一为 `images`。
  异步任务通过 `GET /v1/images/{id}` 等待完成。对下方 888API 尺寸表涵盖的八个固定比例，
  代理按表等比缩放并居中裁切成 PNG，直接上传转存桶，再通过 `data[].url` 返回成品地址。
  这些比例在提交任务前校验转存桶配置。表外比例直接返回上游图片地址。
- 其余 `POST /v1/images/generations` 请求包含参考图时，若上游 host 命中
  `OPENAI_IMAGE_EDITS_UPSTREAM_DOMAINS`，上游路径会改为 `/v1/images/edits`
  并转为 multipart；参考图字段兼容 `image`、`images`、`reference_images`
  - `sub1.yfeng.wang` 的编辑表单省略 `response_format`，单张图用 `image`，多张图各用一个 `image[]`
- `aiapidev` / Markdown 特殊上游结果受 `PROXY_SPECIAL_UPSTREAM_URLS` 控制
- 标准 `output=url` 链路在上传失败时保留原始 base64。

## 示例

### AI666 Seedream 5.5

按请求选择渠道，使用现有的 `baseUrl|apiKey` 请求头格式：

```bash
curl --fail-with-body --silent --show-error \
  -H 'Authorization: Bearer https://us.ai666.live|YOUR_API_KEY' \
  -H 'Content-Type: application/json' \
  -d '{"model":"seedream-5.5","prompt":"同一主体，明亮的自然光","size":"2K","aspect_ratio":"3:2","n":1,"image":["https://images.example/reference.png"],"response_format":"url"}' \
  'http://127.0.0.1:8787/v1/images/generations'
```

也可用 `UPSTREAM_BASE_URL=https://us.ai666.live` 和 `UPSTREAM_API_KEY` 设置默认上游。
文生图可省略参考图或传空数组；`image`、`images`、`reference_images` 只接受 HTTP(S) URL 数组。
清晰度优先级依次为 `resolution`、`size=1K/2K`、`output_resolution`。传入的像素或比例格式 `size` 原样保留。
未提供原生 `size` 的 2K 请求按 `aspect_ratio` 查共享尺寸表，缺省比例取 `1:1`。
该模型只支持 1K、2K，且每次只返回一张图。`seed`、`watermark` 等未在 [上游图片文档](https://us.ai666.live/docs#image)承诺的字段不保证生效。
成功时返回 `created`、`data[].url` 和固定兼容 `usage`。
匹配共享尺寸表的 2K 请求在提交前校验转存桶配置，`data[].url` 返回对齐后的成品地址。1K 和表外尺寸沿用原有交付规则。

### 888API Seedream 5.5

按请求选择 888API 时，使用现有的 `baseUrl|apiKey` 格式。

```bash
curl --fail-with-body --silent --show-error \
  -H 'Authorization: Bearer https://888api.xin|YOUR_API_KEY' \
  -H 'Content-Type: application/json' \
  -d '{"model":"seedream-5.5","prompt":"同一主体，明亮的自然光","size":"2K","aspect_ratio":"3:2","n":1,"image":["https://images.example/reference.png"],"watermark":false,"response_format":"url"}' \
  'http://127.0.0.1:8787/v1/images/generations'
```

也可用 `UPSTREAM_BASE_URL=https://888api.xin` 和 `UPSTREAM_API_KEY` 设置默认上游。
`size=1K/2K` 均输出 2K，省略 `size` 和 `aspect_ratio` 时输出 `2048x2048`。也可直接传表中的 `size`，同时提供的 `aspect_ratio` 须与之对应。

| `aspect_ratio` | 上游 `size` |
| --- | --- |
| `1:1` | `2048x2048` |
| `3:4` | `1728x2304` |
| `16:9` | `2560x1440` |
| `4:3` | `2304x1728` |
| `9:16` | `1440x2560` |
| `2:3` | `1664x2496` |
| `3:2` | `2496x1664` |
| `21:9` | `3024x1296` |

代理会合并 `reference_images`、`images` 和 `image` 中的 HTTPS URL，最多 10 张。文生图可省略参考图或传空数组。
每次生成一张，兼容客户端的 `watermark:false` 和 `resolution`、`output_resolution` 的 `1K/2K` 档位写法。
`background` 和 `output_format` 原样转发，成功响应沿用 `created`、`data[].url` 和兼容 `usage`。[888API 渠道文档](https://888api.xin/docs#seedream-5.5)

### base64 模式

```bash
curl -sS \
  -H 'Content-Type: application/json' \
  -d '{"contents":[{"parts":[{"text":"hello"}]}]}' \
  'http://127.0.0.1:8787/v1beta/models/demo:generateContent'
```

### `output=url` + legacy

```bash
export EXTERNAL_IMAGE_PROXY_PREFIX="https://proxy.example.com/fetch?url="
export IMAGE_HOST_MODE="legacy"

curl -sS \
  -H 'Content-Type: application/json' \
  -d '{"output":"url","contents":[{"parts":[{"text":"hello"}]}]}' \
  'http://127.0.0.1:8787/v1beta/models/demo:generateContent'
```

### `output=url` + R2

```bash
export IMAGE_HOST_MODE="r2"
export R2_ENDPOINT="https://<accountid>.r2.cloudflarestorage.com"
export R2_BUCKET="images"
export R2_ACCESS_KEY_ID="key"
export R2_SECRET_ACCESS_KEY="secret"
export R2_PUBLIC_BASE_URL="https://img.example.com"
export PROXY_R2_OUTPUT_URLS="1"

curl -sS \
  -H 'Content-Type: application/json' \
  -d '{"output":"url","contents":[{"parts":[{"text":"hello"}]}]}' \
  'http://127.0.0.1:8787/v1beta/models/demo:generateContent'
```

### 使用阿里云 OSS 转存

按桶所在地域替换示例值，再用这些环境变量启动代理。普通上传需要失败回退时，设 `IMAGE_HOST_MODE=bucket_then_legacy`。

```bash
export IMAGE_HOST_MODE="bucket"
export OBJECT_STORAGE_PROVIDER="oss"
export OSS_ENDPOINT="https://oss-cn-hangzhou.aliyuncs.com"
export OSS_BUCKET="my-image-bucket"
export OSS_REGION="cn-hangzhou"
export OSS_ACCESS_KEY_ID="replace-me"
export OSS_ACCESS_KEY_SECRET="replace-me"
export OSS_PUBLIC_BASE_URL="https://img.example.com"
```

### `aiapidev` 特殊兼容

- 当请求头里的上游地址是 `https://www.aiapipro.vip` 时，代理会走专用分支：
  - `gemini-3-pro-image-preview -> nanobananapro-qyj`
  - `gemini-3.1-flash-image-preview -> nano-banana-2-1-25`
  - `gemini-3-pro-image-preview-as -> nanobananapro-qyj`
  - `gemini-3.1-flash-image-preview-as -> nano-banana-2-1-25`
  - `gemini-nano-banana-2.1 -> nano-banana-2-1-25`
  - 请求体里的图片 URL 会从 `inlineData` 改写成 `file_data.file_uri`
  - 创建任务后会同步轮询 `/v1beta/tasks/{requestId}`，直到成功、失败或总超时（当前硬编码 `450s`）
  - 轮询遇到网络错误或 `408/425/429/500/502/503/504` 会按 1 秒间隔重试；连续失败 5 次会提前返回最后一次错误
- 成功结果会统一改写回 Gemini 风格响应。
- 若 `output=url` 开启，返回 URL 风格 `inlineData.data`；否则会下载结果图并转成 base64。
- 该上游不提供真实 token 统计，但部分下游网关依赖 `usageMetadata` 触发按次计费，因此这里会返回**稳定占位值**：
  - `promptTokenCount = 1024`
  - `candidatesTokenCount = 1024`
  - `totalTokenCount = 2048`
- 这组值**不是上游真实计费数据**，只用于兼容下游按次计费触发逻辑，不能拿来做 token 对账。

## 错误返回与排障

### 上游违规错误短期拦截缓存

代理会短期缓存明确的上游违规错误，避免下游重试机制反复请求同一违规内容。

默认行为：

- `UPSTREAM_BLOCK_CACHE_TTL_MS=300000`，即 5 分钟。
- `UPSTREAM_BLOCK_CACHE_MAX_ENTRIES=1024`。
- 设置任一值为 `0` 会关闭缓存，首次命中违规规则时仍返回 HTTP `451`。
- 缓存 key 为请求路径、上游 base URL 和规范化请求体摘要，不包含 API key。
- 上游错误状态为 `400`、`500` 或 `502` 时，代理会识别以下违规提示并返回 HTTP `451`。
  - `content blocked`
  - `image_unsafe`
  - `Upstream moderation triggered`
  - `请求无法用于生成图像`、`不符合安全策略`
  - 版权拒绝，例如「素材版权违规」「侵犯他人版权」或「可能涉及受版权保护的形象」。代理按错误消息中的短语匹配，支持不同的报错前缀和结尾建议。

缓存命中时，代理返回首次错误的 status、content-type 和 body，不再请求上游。
admin 日志的 `errorDetail` 会包含 `upstream_block_cache_hit:<reason>`。

- **标准链路的上游 JSON 错误会补齐元信息**
  - 对**标准链路**（非 `aiapidev` 分支），如果上游返回非 `2xx` 且响应体是 JSON，
    并且包含 `error` 对象，代理会尽量保留上游 `error.message` 等原始语义。
  - 同时会补齐稳定元信息：
    - `error.code`
    - `error.source = upstream`
    - `error.stage = upstream_response`
    - `error.kind = upstream_error`
  - 如果上游返回的不是 JSON，当前仍按原始响应体透传，不强行改写。
  - `aiapidev` 目前**不承诺**这一组元信息总是存在：create 非 `2xx`、轮询非重试型
    非 `2xx`、以及连续重试后返回的最后一次 poll 错误，当前仍按原始上游响应透传。

- **代理本层错误以结构化 JSON 为主，但 `aiapidev` 仍有例外**
  - 下述结构化格式当前已用于标准链路，以及部分 `aiapidev` 代理侧错误：

```json
{
  "error": {
    "code": 502,
    "message": "failed to read upstream response body",
    "source": "proxy",
    "stage": "read_upstream_body",
    "kind": "body_truncated"
  }
}
```

  - 当前已覆盖的典型本层错误包括：
    - 标准链路上的请求 JSON 非法
    - 标准链路读取上游响应体失败
    - `aiapidev` create / poll 响应 JSON 解析失败
    - `aiapidev` 轮询总超时
  - `aiapidev` 目前仍有一批代理侧失败只返回 `error.code` 和 `error.message`，
    例如：
    - `aiapidev` 分支上的请求 JSON 非法
    - `build_upstream_url` 失败
    - create 成功后响应缺少 `requestId`
    - 轮询阶段连续传输失败后直接返回最后一次错误
    - task 终态失败、结果归一化失败、最终编码失败等 `502`

- **Gemini 和 OpenAI 图片编辑请求中的参考图下载失败**

  代理下载请求中的 HTTP(S) 参考图时，失败响应保留 HTTP `502`，
  并设置 `error.source = proxy` 和 `error.stage = fetch_request_image`。
  `error.message` 可以直接展示给用户，例如「第 2 张参考图不存在或链接已失效（HTTP 404），请重新上传图片后再试」。
  Gemini 按 `inlineData` 中的图片顺序从 1 开始编号，包含标注为 `image/*` 的 Base64 图片，跳过标注为音频等其他类型的文件。
  未标注类型的 HTTP(S) 链接按图片处理。重复链接只下载一次，报错指向首次出现的位置。
  OpenAI 请求转为 `/v1/images/edits` 时，按 `image`、`images`、`reference_images` 的顺序合并数组，从 1 开始编号。

  | `error.kind` | 原因 | 建议操作 |
  | --- | --- | --- |
  | `image_not_found` | 图床返回 404 或 410 | 重新上传图片 |
  | `image_access_denied` | 图床返回 401 或 403 | 检查访问权限或重新上传 |
  | `image_url_invalid` | 链接无效或目标地址受限 | 换用公网可访问的图片直链 |
  | `image_too_large` | 图片超过 20 MiB | 压缩后重新上传 |
  | `image_download_timeout` | 下载超时 | 稍后重试 |
  | `image_rate_limited` | 图床限流 | 稍后重试 |
  | `image_service_unavailable` | 图床暂时不可用 | 稍后重试 |
  | `image_download_failed` | 其他下载错误 | 根据提示检查链接或重试 |

  Mai Token NB3 高清放大保留原有的 `image_download_failed` 类型，具体原因和操作见 `error.message`。

- **admin 日志会补充诊断字段**
  - `/admin/api/logs` 中每条日志现在会额外记录：
    - `errorSource`
    - `errorStage`
    - `errorKind`
    - `errorMessage`
    - `errorDetail`
    - `upstreamStatusCode`
    - `upstreamErrorBody`
  - 其中：
    - `errorDetail` 主要用于记录代理内部原始错误细节，便于排障，不承诺对下游稳定。
    - `upstreamStatusCode` 和 `upstreamErrorBody` 只会在 `source=upstream` 时填充。
    - 因此这两个字段在**标准链路**的结构化上游错误里最稳定；`aiapidev` 原样透传
      或只返回 `{code,message}` 的场景下，当前不能保证一定可用。
  - `/admin/logs` 详情页也会显示这些字段，便于区分到底是上游业务错误，还是代理链路自己的错误。

## 验证

跑 Rust 测试：

```bash
~/.cargo/bin/cargo test --tests -- --nocapture
```

看 blob runtime 的基准与调参记录：

```bash
sed -n '1,240p' docs/plans/2026-04-09-generate-content-memory-redesign-benchmark-notes.md
```

跑 Docker 压测脚本：

```bash
python3 scripts/benchmark_docker_mock_upstream.py \
  --image rust-sync-proxy:jemalloc-test \
  --output-mode url \
  --image-url "https://example.com/7mb-a.png" \
  --image-url "https://example.com/7mb-b.png" \
  --image-url "https://example.com/7mb-c.png" \
  --concurrency 2 \
  --total-requests 4 \
  --cooldown-seconds 30
```

四组图片重路径样本可以直接用这两个开关组合：

- `--output-mode base64` + 不带 `--warm-cache`
  - `miss/base64`
- `--output-mode base64 --warm-cache`
  - `hit/base64`
- `--output-mode url` + 不带 `--warm-cache`
  - `miss/url`
- `--output-mode url --warm-cache`
  - `hit/url`

这条脚本的边界是：

- Docker 里跑 `rust-sync-proxy`
- 通过宿主机的 `docker top` 采集 `rust-sync-proxy` 进程的 RSS，单位为 KiB
- 请求侧使用 3 个真实图片 URL
- 上游使用本地 mock
- mock 上游每次返回 1 张约 `20MB` 的 base64 图片
- `output=url` 上传继续走真实图床链路

压测结果会落到 `benchmark-output/<timestamp>/`，包含：

- `summary.json`
- `rss-samples.csv`
- `stats-samples.csv`
- `requests.csv`

如果整轮没有采集到 RSS，脚本会向标准错误输出警告，将 `peakRssKb` 记为 `null`，并保留其余压测结果。

其中 benchmark 现在会顺序跑两轮同样的请求：

- `direct`：直打本地 mock upstream
- `proxy`：经过 `rust-sync-proxy`

`summary.json` 会额外给出这三个对照字段：

- `direct_total_ms`
  - 直连上游成功请求的平均总耗时
- `proxy_total_ms`
  - 经过代理成功请求的平均总耗时
- `proxy_overhead_ms`
  - `proxy_total_ms - direct_total_ms`

正式跑基线时，还可以直接看这些分位统计：

- `direct_p50_ms`
- `proxy_p50_ms`
- `proxy_overhead_p50_ms`
- `direct_p95_ms`
- `proxy_p95_ms`
- `proxy_overhead_p95_ms`

同时也会标明当前这次 run 属于哪个样本：

- `scenario`
- `cacheState`
- `outputMode`

`requests.csv` 现在会多一个 `target` 列，用来区分这条记录属于 `direct` 还是 `proxy`。

跑 Go/Rust 对照：

```bash
GO_IMPL_ROOT=/path/to/go-implementation \
  bash ./scripts/compare_with_go.sh
```

当前对照脚本会验证：

- 非流式 base64 输出
- 非流式 `output=url + r2`
- Markdown 图片归一化
- `admin/api/stats` 可访问且输出一致

当前 `/admin/api/stats` 还会额外输出：

- `spillCount`
- `spillBytesTotal`

## Docker

本地构建和 CI 发布都使用 `gcr.io/distroless/cc-debian13:nonroot` 运行镜像，
以 `10001:999`（UID:GID）运行。挂载缓存或临时目录时，请确保该用户有写入权限。
镜像不含 shell 和 `cat`，可在宿主机使用 `docker logs` 和 `docker top` 排查问题。

构建镜像：

```bash
docker build -t rust-sync-proxy:local .
```

一条命令跑 Docker 回归：

```bash
export AIAPIDEV_TEST_KEY="sk_xxx"
python3 scripts/docker_aiapidev_regression.py --image rust-sync-proxy:local
```

这条脚本会依次验证：

- 标准 `output=url` 容器链路
- `aiapidev + output=url`
- `aiapidev + base64`
- `aiapidev` 坏图源失败场景

运行容器：

```bash
docker run --rm -p 8787:8787 \
  -e UPSTREAM_BASE_URL="https://magic666.top" \
  -e UPSTREAM_API_KEY="your-upstream-key" \
  rust-sync-proxy:local
```

如果要覆盖默认 `jemalloc` 参数：

```bash
docker run --rm -p 8787:8787 \
  -e UPSTREAM_BASE_URL="https://magic666.top" \
  -e UPSTREAM_API_KEY="your-upstream-key" \
  -e MALLOC_CONF="background_thread:true,dirty_decay_ms:100,muzzy_decay_ms:100" \
  rust-sync-proxy:local
```

如果要跑 `output=url + r2`，继续补上：

```bash
docker run --rm -p 8787:8787 \
  -e UPSTREAM_BASE_URL="https://magic666.top" \
  -e UPSTREAM_API_KEY="your-upstream-key" \
  -e IMAGE_HOST_MODE="r2" \
  -e R2_ENDPOINT="https://<accountid>.r2.cloudflarestorage.com" \
  -e R2_BUCKET="images" \
  -e R2_ACCESS_KEY_ID="key" \
  -e R2_SECRET_ACCESS_KEY="secret" \
  -e R2_PUBLIC_BASE_URL="https://img.example.com" \
  -e PROXY_R2_OUTPUT_URLS="1" \
  rust-sync-proxy:local
```

## 当前实现边界

当前仍有少量细节与 Go 版存在实现差异，尤其是更细的预热、慢日志和部分网络细节。
但主链路、admin、Markdown 图片归一化和请求侧缓存/后台桥接已经进入 Rust 版。
