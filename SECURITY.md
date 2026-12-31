# 安全策略

## 支持范围

当前安全更新以最新发布的 Windows x64 测试版为准。报告问题时请附上完整版本号或提交编号。

## 私下报告

请不要在公开 Issue 中披露未修复漏洞、真实 B 站 Cookie、上传/通知 Token、WebDAV 密码或包含这些信息的日志/设置文件。

请通过 GitHub 仓库的 **Security → Report a vulnerability**（私密漏洞报告）提交，注明：

- 受影响版本/提交与 Windows 版本
- 复现步骤、影响、所需前置条件
- 如可能，提供一个最小化且已移除个人数据的样例

请在修复发布后再公开细节。

## 安全模型要点

- 应用是单用户本地桌面程序，监听地址仅 `127.0.0.1`，不提供公网服务。
- WebHook 接收器（`/webhook/bililiverecorder`、`/webhook/blrec`、`/webhook/custom`、`/webhook/ddtv`、`/webhook/oneliverec`）接受本地 JSON；`custom`/`blrec`/`ddtv`/`oneliverec` 引用录制目录之外的绝对路径默认被拒绝。请仅在信任本机来源时开启 `webhook_allow_external_files`。DDTV/oneLiveRec 入口只读取负载；为近似开始时间，仅对盘符开头的本地绝对路径（如 `C:\...`）做一次文件存在性/创建时间探测，UNC（`\\server`、`//server`）、根相对（`/server`、`\server`）、混合（`/\server\share`）、`C:relative` 以及 verbatim/设备命名空间一律不探测，不会在入站线程访问网络共享或调用 ffprobe。已映射的网络驱动器或指向共享的联接点仍属于本机配置风险。
- B 站登录和凭据由 biliup CLI 管理。本应用在录制会话中按账户设置只读使用弹幕凭据。
- 新建 WebDAV 同步器的密码保存在 Windows 凭据管理器，同步器和队列保存凭据引用。通知渠道密钥和旧版 WebDAV 任务中直接填写的密码仍可能存在于本机数据目录。数据目录通常为 `%APPDATA%\BiliLiveLoom`，便携版使用解压目录。旧任务仍支持 `BLT_WEBDAV_PASSWORD`。
- 当前设置备份排除通知渠道和登录凭据。旧版备份、运行数据和原始任务日志可能含敏感信息。提交公开问题时优先使用设置里的脱敏环境诊断或队列里的任务诊断。
- 自动化只执行已启用的本地步骤。外部事件需要同时匹配来源和房间号，录制文件须位于允许的录制目录内。`flows.json` 包含本地路径、房间号和流程参数。请不要公开它、`tasks.json` 或旧 `automation.json`。
- 系统截图中的账号名、房间、路径都属于演示/用户数据，发布前请自行清理。
