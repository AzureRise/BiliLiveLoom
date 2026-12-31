# BiliLiveLoom

BiliLiveLoom 是一款 Windows 桌面录播工具。它可以监看多个 B 站直播间，按场次整理视频、弹幕和封面。录完后，你可以直接剪出片段、制作带弹幕的成片，或让不同房间各自按预设流程处理。

**[下载 Windows x64 便携版](https://github.com/AzureRise/BiliLiveLoom/releases/download/0.1.0-Beta-0101/BiliLiveLoom-0.1.0-Beta-0101-win-x64.zip)** · [0.1.0-Beta-0101 发布说明](https://github.com/AzureRise/BiliLiveLoom/releases/tag/0.1.0-Beta-0101) · [SHA-256 校验文件](https://github.com/AzureRise/BiliLiveLoom/releases/download/0.1.0-Beta-0101/BiliLiveLoom-0.1.0-Beta-0101-win-x64.zip.sha256) · [更新记录](CHANGELOG.md)

> **从旧版升级**　此 Beta 版不自动迁移旧配置、房间、录制历史或自动化规则。请解压到新的可写目录，保留旧目录和原始录像。重要场次建议先试录并检查文件。

![直播录制页，四个示例房间分别展示未开播、自动录制、等待手动录制和手动录制状态](docs/screenshots/beta-0101/recording.png)

## 录下第一场直播

1. 完整解压便携包，运行 `BiliLiveLoom.exe`。保留同目录下的 `tools/`。GitHub 的 **Source code** 压缩包只提供源码。
2. 打开「设置 → 直播录制 → 基础」，选择保存目录、分段方式和需要的弹幕内容。**五类弹幕默认全部关闭**，要保留聊天记录，请打开「普通弹幕」。直播间封面也需要单独开启。
3. 打开「直播录制 → 添加直播间」，输入房间号或短号。可以开启「自动录制」，也可以在开播后用卡片上的「录制」开关手动开始。
4. 录制时，卡片显示时长、近期码率和已录体积。结束后进入「直播记录」查看分段和配套文件。启用弹幕后，每个有效视频分段对应一个同名 XML。

默认匿名录制。需要登录时，先在「账户」添加并扫码，再到「设置 → 直播录制 → B站」选择录制账户。视频取流和弹幕采集共用本场身份，实际画质取决于直播源和账户权限。

## 录完以后

| 想做什么 | 从哪里开始 |
| --- | --- |
| 制作弹幕版视频 | 将视频和 XML 一起拖到「工作台」。只放 XML 可生成 ASS 字幕，只放视频可转码或重新封装 |
| 剪出多个片段 | 在「媒体处理 → 切片」标记起止点、调整顺序，选择快切或精确切片。可导入 LosslessCut 的 `.llc` 工程，内置导出无需安装外部编辑器 |
| 修复或整理素材 | 在「媒体处理」中修复 FLV、合并视频、提取音频或生成高能进度图 |
| 准备 B 站投稿 | 在「下载与投稿 → B站投稿」选择文件和账户，对照右侧预览检查封面、稿件名和各分 P，再预检并提交。投稿记录也在这里 |
| 保存其他视频 | 在「下载与投稿」中下载视频，或创建订阅并定期检查更新 |
| 归档到其他位置 | 在侧栏「文件同步」新建本地或 WebDAV 同步器，选择要同步的文件或目录 |

录制命名和投稿模板使用不同的变量。例如，录制命名可写 `{owner}/{year}-{month}-{date} {title}`。投稿时可用 `{{user}}` 引用主播，用 `{{stem}}` 引用不含扩展名的文件名。把鼠标放到变量上可查看含义。整稿信息取第一个视频，分 P 按各自视频取值。没有关联直播场次的文件可直接使用文件名和序号。

## 让同一场录制触发多条流程

例如，每段结束后提取音频并归档，整场结束后再将修复过的视频与弹幕字幕合成。两条流程可以绑定同一个房间，分别运行和重试。

1. 在「文件同步」保存一个本地同步器，指定归档目录。
2. 进入「自动化 → 从示例创建」，打开「提取音频并归档」。选择一个或多个房间，指定按分段或整场触发。
3. 在左侧选择步骤，在右侧配置输入、参数和输出。同步步骤选择刚保存的同步器，还能带上原片、弹幕 XML 或直播封面。
4. 先「模拟」检查匹配和输出，再「发布并启用」。编辑中的草稿自动保存，已经开始的任务继续使用原配置。在「运行记录」查看结果或重试失败步骤。

![自动化编辑器，弹幕压制步骤同时接收 FLV 修复后的视频和弹幕转换生成的字幕](docs/screenshots/beta-0101/automation.png)

**可自动执行**的步骤包括本地媒体处理、本地同步和应用内收件箱通知。含视频下载、B 站投稿、WebDAV 或外部通知的流程当前仅支持配置和模拟。手动下载、投稿和同步可从各自页面发起。

除本应用的房间外，还可按来源和房间号接收录播姬、blrec、DDTV、oneLiveRec 或自定义 Webhook。接收器只监听本机，默认端口为 `23572`。外部流程使用的文件须位于允许的录制目录内。详见 [Webhook 接入说明](docs/webhook-ingress.md)。

## 录制、队列和存储

- **房间设置**　软件设置和单房间设置自动保存。房间可逐项或全部恢复全局值，批量修改先预览差异。录制账户、引擎和弹幕内容在新场次生效。
- **录制引擎**　默认使用 FFmpeg，也可按房间选择内嵌录播姬或实验性的 mesio。支持按时间、大小或两者分段。分段位置受关键帧影响，文件可能略大于目标值。
- **并发**　房间检查默认同时查询 3 个房间。程序不限制同时录制的路数，实际容量取决于带宽和磁盘。录制不占后台队列名额。「设置 → 性能」里总并发默认 `-1`，即不设总上限。压制与编码、同步、上传、下载、其他处理的默认上限依次为 1、1、1、2、2。
- **磁盘空间**　在「设置 → 通知」设置剩余空间阈值，默认关闭。启用后，空间过低或无法读取时暂缓新录制，正在录制的场次继续，原文件保留。
- **数据目录**　便携版将设置、任务、流程和历史保存在程序目录，视频默认写入 `recordings/`。同一数据目录一次只运行一个实例。选择后台运行后，可从系统托盘还原或退出。

## 构建与测试

项目使用 Rust 和 CPUI，当前提供 Windows 10/11 x64 便携包。安装 Rust 稳定工具链后，在仓库根目录运行以下命令。

```powershell
cargo test --workspace --locked
cargo build --release --locked -p bililiveloom-desktop --bin BiliLiveLoom
```

完整便携包还需要 FFmpeg、FFprobe、DanmakuFactory、biliup、mesio 和内嵌录播姬引擎。将前五项及运行库准备到 `tools/`，使用 .NET 10 SDK 构建内嵌引擎，然后打包并验证。

```powershell
pwsh -File native/scripts/build-engine.ps1 -Mode Auto
pwsh -File scripts/package.ps1 -ToolsDir tools
pwsh -File scripts/test-portable.ps1 -Archive dist/BiliLiveLoom-0.1.0-Beta-0101-win-x64.zip -RunLocalFlows
pwsh -File scripts/test-window-close.ps1 -Archive dist/BiliLiveLoom-0.1.0-Beta-0101-win-x64.zip
```

验收脚本会在独立目录启动程序，仅对可信的本机构建运行。上面的界面截图使用示例房间和本地模拟数据。真实账户登录、线上投稿和远端 WebDAV 尚未完成本版端到端验收。

## 文档与反馈

- [文档索引](docs/README.md) · [录制引擎](docs/engine-runtime.md) · [贡献指南](CONTRIBUTING.md)
- [提交问题](https://github.com/AzureRise/BiliLiveLoom/issues)时请附上版本、Windows 版本、复现步骤和脱敏后的诊断信息。请勿公开账户文件、Cookie、通知密钥或完整数据目录。漏洞请按[安全策略](SECURITY.md)私下报告。
- 项目采用 [GPL-3.0-or-later](LICENSE)。功能设计参考 BiliLive-Tools，随包组件的来源和许可见[第三方说明](docs/THIRD_PARTY.md)。
