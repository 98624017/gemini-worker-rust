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
- 已实现 Markdown 图片结果归一化
- 已实现请求侧内存缓存、磁盘缓存与后台桥接下载
- 已有 Rust 集成测试
- 已有可选的 Go/Rust 对照脚本
- 支持 OpenAI 兼容的图片生成接口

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

首次运行时，将配置模板复制到用户主目录。已有配置文件会保留。

```bash
cp -n .env.example "$HOME/.rust-sync-proxy.env"
```

编辑 `~/.rust-sync-proxy.env`，填入实际配置并替换占位值。使用 Bash 在子 Shell 中加载配置并启动服务。

```bash
(
  set -a
  source "$HOME/.rust-sync-proxy.env" && ~/.cargo/bin/cargo run
)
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
- `MALLOC_CONF`
  `jemalloc` 运行时参数；镜像默认
  `background_thread:true,dirty_decay_ms:500,muzzy_decay_ms:500`

### 图片代理

- `ALLOWED_PROXY_DOMAINS`
  逗号分隔；显式设置后会覆盖默认列表
- `PUBLIC_BASE_URL`
  兼容旧版容器；若 `EXTERNAL_IMAGE_PROXY_PREFIX` 为空，则自动回退为
  `${PUBLIC_BASE_URL}/proxy/image?url=`
- `EXTERNAL_IMAGE_PROXY_PREFIX`
  非空时优先使用；把图片 URL 包装为
  `${EXTERNAL_IMAGE_PROXY_PREFIX}<escaped-url>`
- `PROXY_STANDARD_OUTPUT_URLS`
  默认开启，控制原有图床上传结果是否包装代理前缀，也适用于转存失败后回退到原有图床的结果。
- `PROXY_BUCKET_OUTPUT_URLS`
  用 `1` 为转存桶 URL 包装代理前缀，用 `0` 关闭。适用于标准链路和 `POST /v1/images/generations`。
  未设置时读取旧变量 `PROXY_R2_OUTPUT_URLS`。两个变量均未设置时，存在代理前缀且
  `PROXY_STANDARD_OUTPUT_URLS` 开启才默认开启。
- `SLOW_LOG_THRESHOLD_MS`
  默认 `100000`；`0` 表示关闭慢请求日志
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
- `YOUZAN_IMAGE_TRANSFER_TIMEOUT_MS`
  有米成图下载、校验和 R2 上传共用的总时限，默认跟随 `IMAGE_FETCH_TIMEOUT_MS`。超时后 URL 模式返回有米原链接，Base64 模式返回错误。
- `IMAGE_TLS_HANDSHAKE_TIMEOUT_MS`
  默认 `15000`
- `IMAGE_FETCH_INSECURE_SKIP_VERIFY`
  默认关闭；仅用于对齐 Go 原版 TLS 配置
- `IMAGE_FETCH_EXTERNAL_PROXY_DOMAINS`
  命中时改走外部代理抓图
  响应侧按 URL 拉图转 base64 时，单张图片默认最大 `35MiB`
- `ENABLE_REQUEST_IMAGE_WEBP_OPTIMIZATION`
  默认关闭；开启后，标准链路请求侧按 URL 拉图时，单张图片默认最大 `20MiB`；
  若抓到的 PNG 大于 `10MiB`，会先尝试无损转成 `image/webp`，并将转换结果写入请求侧缓存。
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
部分图片处理模式需要将成品写入转存桶，请提前配置桶和写入权限。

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
- `POST /v1/images/generations` 的图片地址可从响应的 `data[].url` 读取。
- 标准 `output=url` 链路在上传失败时保留原始 base64。

## 示例

### OpenAI 兼容图片生成

将 `demo` 替换为部署环境中可用的模型名。文生图可以省略参考图。

```bash
curl --fail-with-body --silent --show-error \
  -H 'Content-Type: application/json' \
  -d '{"model":"demo","prompt":"自然光下的一束白色郁金香","n":1,"response_format":"url"}' \
  'http://127.0.0.1:8787/v1/images/generations'
```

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

## 错误返回与排障

### 请求被拦截

内容策略拦截会返回 HTTP `451`。代理默认缓存明确的拦截结果 5 分钟。请检查请求内容后再试。

### 错误信息

先查看 HTTP 状态码和 `error.message`。如果响应还包含 `error.source`、`error.stage` 和 `error.kind`，可用这些字段定位失败阶段和原因。

- **Gemini 和 OpenAI 图片编辑请求中的参考图下载失败**

  代理下载请求中的 HTTP(S) 参考图时，失败响应保留 HTTP `502`，
  并设置 `error.source = proxy` 和 `error.stage = fetch_request_image`。
  `error.message` 可以直接展示给用户，例如「第 2 张参考图不存在或链接已失效（HTTP 404），请重新上传图片后再试」。
  Gemini 按 `inlineData` 中的图片顺序从 1 开始编号，包含标注为 `image/*` 的 Base64 图片，跳过标注为音频等其他类型的文件。
  未标注类型的 HTTP(S) 链接按图片处理。重复链接只下载一次，报错指向首次出现的位置。
  OpenAI 图片编辑请求按 `image`、`images`、`reference_images` 的顺序合并数组，从 1 开始编号。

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

### 管理日志

启用管理功能后，可在 `/admin/logs` 查看请求详情，或通过 `/admin/api/logs` 读取日志。
排障时可查看 `errorSource`、`errorStage`、`errorKind` 和 `errorMessage`。`errorDetail` 仅供内部诊断。

## 验证

跑 Rust 测试：

```bash
~/.cargo/bin/cargo test --tests -- --nocapture
```

看 blob runtime 的基准与调参记录：

```bash
sed -n '1,240p' docs/plans/2026-04-09-generate-content-memory-redesign-benchmark-notes.md
```

### Docker 压测

先按 [Docker](#docker) 一节构建镜像。在 [scripts](scripts/) 目录下运行 Docker 压测脚本，使用 `--image rust-sync-proxy:local` 指定镜像，传入三个 `--image-url` 参数。
例如，设置 `--concurrency 2 --total-requests 4 --cooldown-seconds 30`，以并发数 2 发送 4 个请求，结束后再采样 30 秒。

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
- 本地模拟服务默认每次返回 1 张约 `20 MiB` 的 base64 图片
- `output=url` 上传继续走真实图床链路

压测结果会落到 `benchmark-output/<timestamp>/`，包含：

- `summary.json`
- `rss-samples.csv`
- `stats-samples.csv`
- `requests.csv`

如果整轮没有采集到 RSS，脚本会向标准错误输出警告，将 `peakRssKb` 记为 `null`，并保留其余压测结果。

其中 benchmark 现在会顺序跑两轮同样的请求：

- `direct`：直接请求本地模拟服务
- `proxy`：经过 `rust-sync-proxy`

`summary.json` 会额外给出这三个对照字段：

- `direct_total_ms`
  - 直连模拟服务时成功请求的平均总耗时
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

按[快速开始](#快速开始)准备配置文件后运行容器。

```bash
docker run --rm -p 8787:8787 \
  --env-file "$HOME/.rust-sync-proxy.env" \
  rust-sync-proxy:local
```

如果要覆盖默认 `jemalloc` 参数：

```bash
docker run --rm -p 8787:8787 \
  --env-file "$HOME/.rust-sync-proxy.env" \
  -e MALLOC_CONF="background_thread:true,dirty_decay_ms:100,muzzy_decay_ms:100" \
  rust-sync-proxy:local
```

如果要跑 `output=url + r2`，继续补上：

```bash
docker run --rm -p 8787:8787 \
  --env-file "$HOME/.rust-sync-proxy.env" \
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
