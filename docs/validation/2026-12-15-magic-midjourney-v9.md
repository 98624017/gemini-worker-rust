# Magic Midjourney V9 文生图实测

2026-12-15（Asia/Shanghai），使用 [MJ 测试脚本](../../scripts/midjourney_smoke.py) 直连 `https://magic666.top`。本次 Key 对应的 FAST 和 RELAX 线路均拒绝 `--v 9`，没有生成图片。

| 请求模式 | 提交路径 | 任务 ID | 查询终态 | 观察耗时 |
| --- | --- | --- | --- | --- |
| FAST | `POST /mj/submit/imagine` | `1797267591636274` | `FAILURE` | 54.8 秒 |
| RELAX | `POST /mj-relax/mj/submit/imagine` | `1797267815206844` | `FAILURE` | 96.5 秒 |

`GET /v1/models` 列出了 `mj_fast_imagine` 和 `mj_relax_imagine`。两次提交均返回 `code=1` 和相同的 `discordInstanceId`。耗时从提交开始算到脚本轮询 `GET /mj/task/{taskId}/fetch` 首次观察到失败。

## 请求与失败原因

沿用 [V8.2 实测](2026-10-22-magic-midjourney-v82.md) 的中文提示词。FAST 请求如下，RELAX 请求将 `mode` 改为 `RELAX`，并将末尾的 `--fast` 换为 `--relax`。

```json
{
  "mode": "FAST",
  "prompt": "一只橙色陶瓷狐狸，戴着蓝色针织围巾，端坐在原木桌面上，奶油色背景，温暖柔和的摄影棚灯光，主体完整入镜，无文字，无水印 --ar 1:1 --v 9 --fast"
}
```

两条任务的原始 `prompt` 都保留了 `--v 9`。最终 `progress` 为 `100%`，`properties.finalPrompt` 和 `imageUrl` 为空，没有候选图。两次 `failReason` 的共同部分如下，已省略各自的追踪标识。

```text
参数的值无效: ``--version``: `9`
```

[Midjourney 官方版本页](https://docs.midjourney.com/hc/en-us/articles/32199405667853) 记载 V9 于 2026-12-09 成为默认版本，支持 FAST 和 RELAX，不支持 TURBO。本次只验证了该 Key 在 Magic 上显式指定 V9 的两条请求，未验证其他实例、省略版本时的默认模型或当前 V8.2 可用性。
