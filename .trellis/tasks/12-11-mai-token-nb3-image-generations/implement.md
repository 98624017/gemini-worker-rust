# Worker 实施与验证

1. **建立渠道分流。** 复用 `src/provider.rs` 的精确主机匹配，在 `src/http/router.rs` 的 Gemini 提交处分辨普通生图、原生 `UPSCALE` 和 `SVG_LAYERING`。沿用配置的 8K 拦截。基于 `src/http/router/image_tasks_tests.rs` 的本地上游夹具捕获真实路径、请求次数及正文。对应 AC1、AC3。
2. **实现普通图片映射。** 将 MaiToken NB3 的 Gemini → Images 转换集中在渠道模块。覆盖文生图、URL 和内联参考图、双图圈选顺序、14/15 张边界、4K 透明 PNG 和 8K 透明组合的付费前拒绝。参数化测试比较默认、`HIGH`、`MINIMAL` 和带拆层措辞的请求，检查单次上游 POST 的 JSON。对应 AC2、AC3。
3. **接通原生超分。** 在该模型的 `UPSCALE` 转发处按序提取图片并组装纯图请求。按 AC5 用相同图片对照纯图、自动占位、手写指令和多段混合文本，覆盖系统提示、零图片输入和普通图生图。捕获实际 MIME、图片顺序、目标档和最终查询串，并模拟上游拒绝小图 8K 的结果。
4. **验收结果和费用边界。** 复用 `src/response_rewrite.rs`、已有 OpenAI 图片解析器和 Worker 上传器。覆盖 URL / Base64、带 Alpha 的 PNG、8K 大图 URL、两图超分、上传失败、空结果、429 和 524。核对日志脱敏，并计数确认每个本地请求发出至多一次计费 POST。对应 AC3、AC4、AC5。
5. **更新渠道说明与复核。** 在 Worker 的渠道说明中记录分流条件、思考强度采用渠道默认的语义、参考图边界和 SVG 能力。使用下列仓内检查。上线前按 PRD 的实图用例核对 Worker 路由和最终文件，现有直连记录作为对照。

## 本地验证命令

从 Worker 仓库执行，新增的渠道用例统一使用 `mai_token_nb3` 作为可筛选名称。

```sh
cargo fmt --check
timeout 300s cargo test mai_token_nb3
timeout 300s cargo test --test provider_test --test mai_token_test --test http_forwarding_test
timeout 300s cargo test --test response_rewrite_test --test openai_base64_validation_test
```

共用的高风险位置是 Gemini 的分流顺序，以及 URL 上传失败时的交付语义。复核相似主机、同域其他模型、8K 禁用主机的既有测试。所有协议验收均可使用本地上游完成。真实计费用例单独标明候选版本、请求档位、实际像素、MIME 和 Alpha。
