# 上游 base64 与 R2 分片上传的延迟实测

小于等于 5 MiB 的图片继续单 PUT。十几 MiB 的单图在上游传输和上传各需约一秒的线路上适合边收边传。12 MiB、两片在途的原型较同解码器单 PUT 省 525 ms（25.8%）。同一张图改走快速上游和较高 R2 往返延迟时，多花 70 ms（5.6%）。

## 测量结果

单位为毫秒，单元格为中位数（最小值–最大值）。线路数字依次为上游 JSON 的 MiB/s、上传图片的 MiB/s 和 R2 每次请求的 RTT 毫秒。分片列的箭头前是已解码字节的触发阈值，箭头后是最大在途片数。

| 图片与线路 | 当前路由 | 同解码器单 PUT | 5 MiB → 1 片 | 5 MiB → 2 片 | 8 MiB → 1 片 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 4 MiB，16 / 12 / 25 | 714（707–727） | 701（700–704） | 700（699–702） | 702（700–715） | 701（698–706） |
| 5.25 MiB，16 / 12 / 25 | 931（929–938） | 912（907–918） | 982（978–988） | 947（946–951） | 909（907–918） |
| 12 MiB，16 / 12 / 25 | 2104（2089–2108） | 2038（2036–2094） | 1573（1573–1582） | 1513（1512–1517） | 1823（1820–1834） |
| 12 MiB，96 / 12 / 80 | 1316（1313–1318） | 1259（1259–1274） | 1501（1498–1507） | 1329（1328–1335） | 1540（1538–1541） |

- 4 MiB 的所有方案均只发一次 PUT。几个共用解码器的方案在同一波动范围内。5.25 MiB 在触发 5 MiB 门槛后只剩 0.25 MiB，首片实际抵达存储端时上游已发完约 28 ms。即使允许两片在途，也比单 PUT 慢 36 ms。
- 对 12 MiB 的 16 / 12 / 25 线路，单 PUT 的理论数据传输时间约为 16/16 + 12/12 = 2 秒，实测 2.038 秒。分片让存储端在上游发出最后一块之前 533 ms 就收到数据，耗时降至 1.513 秒。这台机器上真实路由的调用侧耗时为 2.133 秒，原型调用侧为 1.514 秒。两者还包含不同的解析和响应处理，所以分片收益取与同解码器单 PUT 的差值。
- 将门槛推迟到 8 MiB 能让 5.25 MiB 继续单 PUT。在 12 MiB 均衡线路上，同样限制一片在途时，首片领先上游尾块的时间从 532 ms 减至 285 ms，总耗时从 1.573 秒增至 1.823 秒。
- 对 12 MiB 的 96 / 12 / 80 线路，上游发送 16 MiB 仅需约 167 ms，两片在途时首批上传数据在上游发完后 32 ms 到达。升级并发把 1.501 秒缩短到 1.329 秒，单 PUT 仍然只需 1.259 秒。

100 个计时请求均通过接收端的长度、内容和 SHA-256 校验。分片完成请求还校验了有序分片号和 ETag。边界覆盖 5 MiB 减一字节、恰好 5 MiB、5 MiB 加一字节，以及刚好两个完整分片的 10 MiB。故障覆盖坏 base64、缺 JSON 尾、HTTP 响应短于声明长度、首片或尾片上传失败。大图的失败均观察到 Abort 且没有发布对象，小图坏尾零上传。[逐轮数据](2026-11-29-r2-streaming-samples.csv)

## 实验口径

基线使用 `b4207e9` 的 Gemini `generateContent` 路由，发送单图 `output=url` 请求，启用纯 R2 上传和原图输出。测试通过 HTTP 环回地址连接模拟上游与模拟 R2。样本是固定种子的高熵 PNG，生成后按像素验证，再包进 JSON。尺寸指解码后的文件，12 MiB 对应 16 MiB base64。

所有方案使用相同文件、上下行限速和 R2 每次请求的往返时间（RTT）。上游按累计字节分块发出 JSON，所有在途分片共享一条限速上传通道。每个场景一次只处理一张图，每种方案预热一次，再轮换顺序各测五次。主要指标从模拟上游开始发响应计到存储端发出对象成功确认。模型生成等待、TLS 握手和真实 R2 的服务时间需要在线路实测时另计。

测量机可用 4 核，开始前一分钟负载为 1.44。单独复跑 12 MiB 均衡线路做 CPU 诊断，包含生成样本及五个方案各两轮，合计墙钟 18.38 秒，用户态 0.76 秒，内核态 0.94 秒。进程包含客户端及两个模拟端，平均占用约 0.09 个 CPU 核，本场景的大部分时间耗在受控带宽和往返等待。

- **当前路由**走完整 JSON 解析、选图、上传和 URL 回填。测试要求真实路由返回正确的 R2 URL。
- **同解码器单 PUT**在接收过程中解码，等完整 JSON 验证通过后一次上传。它和分片原型都识别固定的单图 JSON，使用相同的解码器、内容长度和实际 SHA-256。两者的差值可以用于判断分片对传输阶段的影响。
- **分片**在已解码字节数严格超过指定阈值时创建上传。分片固定为 5 MiB，最后一片可以更小。分别测试 5 MiB 触发、最多 1 或 2 片在途，以及 8 MiB 触发、最多 1 片在途。单 PUT 和分片均等待存储端确认。

## 与现网行为的衔接

每个 12 MiB 对象拆成 5 + 5 + 2 MiB，要执行一次 Create、三次 UploadPart 和一次 Complete，共五次 Class A 操作。普通 PUT 计一次。原型用每个请求的实际负载哈希，实验仅覆盖本地传输，生产接入还需验证 R2 的 SigV4 查询签名、ETag、Complete 响应和取消清理。R2 默认在发起七天后清理未完成的上传。[R2 分片规则](https://developers.cloudflare.com/r2/objects/upload-objects/#part-size-limits) · [R2 请求计费](https://developers.cloudflare.com/r2/pricing/#class-a-operations)

官方 Java SDK 文档要求关闭该 SDK 的 chunked 编码，JavaScript 示例演示的是使用 `UNSIGNED-PAYLOAD` 的预签名 URL。当前项目用 Authorization 请求头手签，测试成功的是逐请求提供已知长度和实际 SHA-256 的路径。真实 R2 对其他签名或未知长度请求体的兼容性需要分别验证。[Java SDK 配置](https://developers.cloudflare.com/r2/examples/aws/aws-sdk-java/) · [预签名 PUT](https://developers.cloudflare.com/r2/examples/aws/aws-sdk-js-v3/#generate-presigned-urls)

Gemini 会为每个 candidate 留下 base64 字符串最长的图片，上传失败时保留原 base64。开启响应压缩还会尝试重编码超过 15 MiB 的 PNG。第一批适合试跑的是上游保证单图、原图直传、`IMAGE_HOST_MODE=r2` 的 URL 请求。实现要等整份 JSON 验证并确定选图后再发布对象，并保留失败回填所需的数据。多图、压缩和 `r2_then_legacy` 需要沿用或恢复现有回退路径。[Gemini 响应](../../src/http/router.rs) · [选图](../../src/response_rewrite.rs) · [上传回填](../../src/response_materialize.rs)

另用真实 OpenAI `/v1/images/generations` 路由核对了返回行为。4 MiB 和 12 MiB 的 `b64_json` 均一次 PUT 并返回 URL。把 12 MiB 图片的最后一个 base64 字符损坏后，路由返回 502 `invalid_base64`，存储端收到零次上传请求。边收边传会在发现这种坏尾之前就向 R2 发送部分数据，Abort 能阻止发布对象，已发出的分片请求仍会发生。接入该路由需兼顾这个差异。[现有回归测试](../../tests/openai_base64_validation_test.rs)

在实际部署区域复测时，按图片大小和上游记录响应体首尾字节间隔、首片抵达时间、R2 确认时间及整请求耗时。当前 `responseProcessMs` 同时计入读响应体和 JSON 处理。混合流量的总体收益取决于大图占比和这几段在线上所占的时间。

## 复现

下述命令直接链接当前工作树的 `build_router`，用于对当前代码运行对比基准；若要按上表口径复现 `b4207e9` 的历史基线，需先在临时 worktree 检出 `b4207e9` 并拷入 `tests/r2_streaming_bench.rs` 与 `tests/r2_streaming_bench/`（这两个基准文件未提交在 `b4207e9` 中）后再执行同一命令：

```sh
# 对比当前工作树路由与流式原型
cargo test --release --locked --test r2_streaming_bench -- --ignored --nocapture --test-threads=1

# 如需复现报告中 b4207e9 基线（在临时 worktree 中执行）
git worktree add --detach /tmp/r2-bench-b4207e9 b4207e9
cp -r tests/r2_streaming_bench.rs tests/r2_streaming_bench /tmp/r2-bench-b4207e9/tests/
(cd /tmp/r2-bench-b4207e9 && cargo test --release --locked --test r2_streaming_bench -- --ignored --nocapture --test-threads=1)
git worktree remove --force /tmp/r2-bench-b4207e9
```

使用 `R2_BENCH_CASE=balanced-12` 可单跑一种线路，用 `R2_BENCH_ROUNDS` 调整测量轮数。`sample` 行依次给出场景、方案、轮次、传输耗时、调用侧总耗时、首批上传数据比上游尾块提早的时间，以及存储端观察到的最大同时在途分片数。时间单位为毫秒。调用侧总耗时从进入当前路由或调用原型开始，一直计到 URL 回读或上传确认返回。[测试入口](../../tests/r2_streaming_bench.rs)
