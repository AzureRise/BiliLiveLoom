# BiliLiveLoom 文档索引

| 想了解什么 | 入口 |
| --- | --- |
| 使用、编译与打包 | [项目说明](../README.md) · [贡献指南](../CONTRIBUTING.md) · [第三方工具与许可](THIRD_PARTY.md) |
| 下一步做什么 | [当前执行计划](plans/desktop-v3-next.md) |
| 已交付功能、测试范围和本地完整包 | [实施进度](plans/desktop-v3-progress.md) |
| 产品和界面设计背景 | [产品](PRODUCT.md) · [界面](DESIGN.md) · [历史截图](screenshots/) |
| 录制与弹幕 | [引擎运行环境](engine-runtime.md) · [分段](plans/size-segmentation.md) · [弹幕账户](plans/danmaku-account-bridge.md) · [早期验证](phase0-danmaku-binding.md) |
| 观看、投稿与自动化 | [监控室播放器](plans/monitor-player.md) · [投稿通道能力](plans/upload-capabilities.md) · [WebHook](webhook-ingress.md) |
| 历史发行 | [1229](releases/v0.1.0-alpha-1229.md) · [1227](releases/v0.1.0-alpha-1227.md) · [1226](releases/v0.1.0-alpha-1226.md) |

## 方案沿革

[第一版摘要](plans/desktop-v1-review.md)记录最初的可靠性目标和工作范围。[第二版](plans/desktop-v2-review.md)和[第三版](plans/desktop-v3-review.md)记录交互调整。[第三版核对表](plans/desktop-v3-audit.md)是第一批交付前的快照。旧稿、旧截图中的开关、导航和投稿布局以当前执行计划中的决定为准。

## 仓库分工

- `apps/desktop/` 放桌面页面与交互，`crates/` 放业务、录制、弹幕和工具适配，`native/` 放内嵌引擎及其测试程序。
- `scripts/` 放验证和打包脚本。构建缓存、测试日志、临时素材放在本地 `target/`，便携包与校验文件放在本地 `dist/`。清理旧包前先检查解压目录，便携模式可能将用户数据保存在程序旁。
- 新变更更新执行计划和实施进度。验收记录注明版本、环境、是否联网、使用模拟还是真实账户、结果和遗留项。旧评审稿保留原始取舍。
