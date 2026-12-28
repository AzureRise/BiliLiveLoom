# BiliLiveLoom

>目前为开发中版本，欢迎下载试用，但请不要作为主力

 B 站录播与后处理工作台：直播录制、弹幕压制、转码切片、素材管理、B 站投稿

## 功能概览

| 模块 | 你能做什么 |
| --- | --- |
| 概览 | 只读查看任务队列统计（运行中/排队/完成/失败）与直播间状态，不展示执行中任务 |
| 直播录制 | 选择 **FFmpeg**（默认）、**mesio**（实验性，需自备 mesio CLI）或 **录播姬（内嵌引擎）** 作为全局默认引擎，并可在房间配置中逐房间覆盖或继承默认；筛选条 + 直播间卡片墙、录制尝试视图与房间配置面板；逐字段继承全局设置，可按房间覆盖引擎、输出目录、画质、格式、编码、输出容器、分段（关闭/按时间/按大小）、命名、封面、重试、监控时段/检查间隔、随录像保存弹幕等；内嵌录播姬支持录制中手动切割；非 FFmpeg 房间在引擎缺失/不支持请求/直播中失败时自动回退一次 FFmpeg，并记录请求/实际引擎与原因；统一会话/尝试/媒体存储、按房间监控模式（自动监控/手动监控/监控已停）、本场跳过、停止监控不中断录像、尝试配置快照、历史、监控室、外部录播姬/ blrec / DDTV / oneLiveRec / custom WebHook 事件与黑名单。**弹幕随直播录制会话采集**（默认匿名）：一个会话一条弹幕 WebSocket，分段/重试/引擎回退不新开连接；每个被接受的有效视频分段旁生成同名 `.xml`，空分段/无媒体尾部不生成；没有录制会话就不采集（全局开关 + 内容类型开关，房间可覆盖启用/停用与弹幕采集账户）。可在全局设置或房间配置中显式选用 biliup 录制账户为弹幕获取登录令牌（房间支持继承全局/匿名/指定账户；只读读取其 Cookie 到内存；不可用时自动降级为匿名） |
| 工作台 | 视频 + XML/ASS/SSA/SRT 弹幕压制 MP4；多选文件拖放；基础/上传/弹幕/ffmpeg 四页签；编码与弹幕预设；单帧画面预览；完成后自动创建投稿任务 |
| 媒体处理 | 切片、转码（CPU / Intel QSV / NVIDIA NVENC / AMD AMF / 仅封装）、视频合并、FLV 修复、弹幕转换（XML→ASS）、音频提取、高能进度 PNG |
| 工具 | B站上传、视频下载、视频订阅（合集/系列新稿检查，可配置间隔）、文件同步、WebDAV 同步；扫码登录、投稿模板、预检/上传/定时发布/追加分 P |
| 自动化与队列 | 按事件/直播间/标题筛选规则触发转码/压制/同步/上传/通知；任务队列并发、暂停、重试、取消、日志与诊断导出；通知收件箱与 9 类通知渠道（含邮件 SMTP） |
| 设置 | 常规（外观/窗口与后台/开机自启/工作目录）、性能、直播录制、二进制文件、通知渠道、备份与恢复 |
| 账户 | 通过 biliup 管理多个 B 站命名账户，查看脱敏状态/有效期；上传、下载、订阅与规则引用稳定账户 ID，不在应用内保存 Cookie |
| 桌面体验 | 浅色/深色 Signal Deck 界面；开机自启动、静默自启；关闭/最小化可选退出、最小化任务栏或隐藏到系统托盘；退出清理子进程 |

## 下载与运行

1. 从 Releases 下载 `BiliLiveLoom-0.1.0-alpha-1227-win-x64.zip` 并解压。
2. 保持 `tools/` 与 `BiliLiveLoom.exe` 在同一个文件夹：

   ```text
   BiliLiveLoom.exe
   tools/
     ffmpeg.exe
     ffprobe.exe
     DanmakuFactory.exe
     biliup.exe
     mesio.exe                    ← 可选：mesio CLI（启用 mesio 引擎时）
     bililive-engine/             ← 内嵌录播姬 FLV 引擎（进程内加载，随应用分发）
       BililiveFlvEngine.dll      ← NativeAOT；或 hostfxr 布局（另含 runtimeconfig 与 runtime/）
   ```

3. 双击运行。便携版默认以应用文件夹作为数据目录：`settings.json`、`downloads/`、`output/`、`recordings/`、`logs/` 均在 `BiliLiveLoom.exe` 同目录内（`BLT_DATA_DIR` 可覆盖）；未按便携布局放置（如同目录无 `tools/`）时使用 `%APPDATA%\BiliLiveLoom`。

外部工具也可以不放进 `tools/`，而在设置页指定，或使用环境变量：
`BLT_FFMPEG`、`BLT_FFPROBE`、`BLT_DANMAKU`、`BLT_BILIUP`、`BLT_MESIO`。
`BLT_DATA_DIR` 可覆盖数据目录。

内嵌录播姬引擎由“设置 → 工具与引擎 → 内嵌录播姬引擎”配置目录（留空自动查找）。自动解析顺序：

1. `BILILIVELOOM_NATIVE_ENGINE_DIR`（开发/CI 覆盖；其目录下需有 `BililiveFlvEngine.dll`）；
2. 应用旁的 `tools/bililive-engine`（发布包契约；`BililiveFlvEngine.dll` 直接加载，若存在 `.runtimeconfig.json` 则按 hostfxr 布局加载同目录 `runtime/` 或 `BILILIVELOOM_NATIVE_RUNTIME_DIR`）；
3. 开发目录 `native/dist/engine/win-x64/aot`（优先），再 `native/dist/engine/win-x64/hostfxr/engine`，最后 `native/BililiveFlvEngine/bin/Release/net10.0`。

NativeAOT 不需要安装 .NET；hostfxr 开发/回退布局自带 `runtime/`。显式配置无效目录时不会静默换到其它位置，而是报错并让该房间回退一次 FFmpeg。旧版 `bililive_flv_path`（CLI 可执行文件）字段已被忽略。


## 从源码构建

前置：

- Windows 10/11 x64
- Rust **1.89+**（开发与验证环境：Rust 1.101.0，`x86_64-pc-windows-gnu`；MSVC 工具链也可用）
- 可访问 crates.io（或你自己的 Cargo 镜像）；`Cargo.lock` 已提交，CPUI 固定为 `=0.4.3`

```powershell
cargo build --release -p bililiveloom-desktop --bin BiliLiveLoom
# 产物：target\release\BiliLiveLoom.exe
```

运行测试（默认不需要外部工具）：

```powershell
cargo test -p bililiveloom-core --lib
cargo test -p bililiveloom-desktop --bin BiliLiveLoom
cargo check -p bililiveloom-desktop --bins
```

可选的集成测试需要本机有 FFmpeg / FFprobe / DanmakuFactory / biliup，且显式开启：

```powershell
$env:BLT_E2E="1"
$env:BLT_E2E_NETWORK="1"   # 需要联网（下载、订阅、直播探针）
cargo test -p bililiveloom-core --test e2e_tools -- --test-threads=1 --nocapture
cargo test -p bililiveloom-core --test ffmpeg_engine_probe -- --nocapture
```

`ffmpeg_engine_probe` 依赖当时 B 站有直播间开播/可访问，不是离线确定性测试；`BLT_E2E_NETWORK=1` 才会真正访问网络。

真实网络下的核心后端端到端测试（同样只在 `BLT_E2E_NETWORK=1` 时运行）通过公开的 `Backend` API 录制一个真实开播房间并采集匿名弹幕。`BLT_REAL_BACKEND_ENGINE` 选择录制引擎：`ffmpeg`（默认）、`mesio`（mesio CLI，仅 FLV 直播流）或 `embedded`（内嵌录播姬 FLV 引擎）。测试验证统一录制存储中的会话/尝试/视频行、弹幕会话与同名 XML 绑定、FFprobe 视频信息，以及 DanmakuFactory 将生成的 XML 转为 ASS；非 FFmpeg 引擎还要求完成尝试的 `engine`/`requested_engine` 就是所选引擎、没有 `fallback_reason`，且该会话没有 FFmpeg 回退尝试：

```powershell
$env:BLT_E2E_NETWORK="1"
$env:BLT_REAL_BACKEND_ENGINE="ffmpeg"   # ffmpeg（默认）| mesio | embedded
$env:BLT_REAL_BACKEND_STREAM_FORMAT="auto"   # auto（默认）| flv | hls | fmp4 | flv_only | hls_only | fmp4_only；HLS 偏好/强制模式仅 ffmpeg 支持
$env:BILILIVELOOM_REAL_BACKEND_ROOM="<真实房间号>"   # 可省略：自动从推荐/候选里挑一个正在直播的房间
$env:BLT_FFMPEG="...\ffmpeg.exe"; $env:BLT_FFPROBE="...\ffprobe.exe"; $env:BLT_DANMAKU_FACTORY="...\DanmakuFactory.exe"
# mesio：$env:BLT_MESIO="...\mesio.exe"（仓库未随附 mesio，必须显式提供；缺失时测试打印 skip 并退出）
# embedded：$env:BILILIVELOOM_NATIVE_ENGINE_DIR="...\native\dist\engine\win-x64\hostfxr\engine"（或 NativeAOT 布局；不设置则走内嵌引擎的常规资产解析）
cargo test -p bililiveloom-core --test real_backend_e2e -- --nocapture --test-threads=1
```

`BLT_REAL_BACKEND_STREAM_FORMAT` 设置 `settings.recorder_stream_format`（默认 `auto`）。`hls`/`hls_only`/`fmp4`/`fmp4_only` 只对 FFmpeg 有意义：mesio 和内嵌录播姬只录 FLV，指定非 `auto` 值时测试打印 skip 并退出。FFmpeg 的输出容器保持 `Auto`（跟随源：HLS-TS → TS，HLS-fMP4 → 分片 MP4）。当请求了 HLS 偏好/强制模式时，测试还会检查 `<data_dir>/logs` 下的 FFmpeg 日志确实使用了 HLS：必须有 `.m3u8` 播放列表引用或 HLS 分段打开，且不能出现 `Input #0, flv`。

默认录制 35 秒（`BLT_REAL_BACKEND_RECORD_SECS` 可调），`BLT_KEEP_REAL_BACKEND_E2E=1` 保留临时目录以便检查产物。该测试只使用匿名弹幕，不涉及登录账户。2026-12-28 在房间 47867 的 FFmpeg 运行：35.7 秒 H.264/AAC 录像、21 条匿名弹幕写入 21 行同名 XML，DanmakuFactory 2.1.2 转为 21 句 ASS。2026-12-29 在同一房间（47867，傲慢的小肉包 / 种种地）对三种引擎各运行一次 15 秒录制，均通过：

- FFmpeg：16.5 秒 H.264/AAC（1280x720）单文件，8 条弹幕 / 8 行 XML / 8 句 ASS；
- mesio：15.0 秒 H.264/AAC（1280x720）单文件，8 条弹幕 / 8 行 XML / 8 句 ASS；
- 内嵌录播姬（hostfxr 布局）：15.0 秒 H.264/AAC（1280x720）`<base>_PART000.flv` 单段，25 条弹幕 / 25 行同名 XML / 25 句 ASS。

三次尝试均为请求的引擎（`engine`/`requested_engine` 一致、无 `fallback_reason`、无 FFmpeg 回退）。2026-12-29 还用 GitHub Actions 的 Native FLV engine 工作流（run 52334148342）首次构建并通过 NativeAOT 布局（以及 hostfxr 回退布局与上游补丁集检查）；下载该 AOT 产物后在房间 47867 以 `embedded` 引擎运行同一 E2E 通过：12.0 秒 H.264/AAC、`<base>_PART000.flv`、9 条弹幕 / 9 行 XML / 9 句 ASS、无回退。真实登录账户仍未验证。

**HLS 长跑（2026-12-29 01:03–01:06 +08:00）**：房间 5050（EdmundDZhang / 永不停歇对未知疆土的检视肃清），`BLT_REAL_BACKEND_ENGINE=ffmpeg`、`BLT_REAL_BACKEND_STREAM_FORMAT=hls_only`、`BLT_REAL_BACKEND_RECORD_SECS=180`；`recorder_output_format=Auto` 跟随 HLS-TS 源输出 `.ts`，无需显式容器。录制启动成功、180 秒后仍为 `is_recording=true`、`stop_room_recording=Ok(())`；会话 Ended，尝试 `Ffmpeg`/`requested_engine=Ffmpeg`/无 `fallback_reason`/`Completed`；一条 Closed 视频行（35,349,452 字节，FFprobe 188.5 秒 H.264/AAC 1280×720），210 条匿名弹幕 / 210 行同名 XML（Sealed 绑定行数一致），DanmakuFactory 2.1.2 转为 210 句 ASS（21,665 字节）。`logs/ffmpeg-recorder-5050.log`（334 行）中有 42 行 `.m3u8` 引用（1 行 `Input #0, hls` 输入 URL + 41 次播放列表 `Opening '...m3u8'` 刷新）和 48 次 `.ts` 分段打开，`Input #0, flv` 为 0。这次长跑验证的是 HLS 播放列表的自然周期性刷新与分段持续拉取，**没有注入网络中断或断流**，因此不构成强制断线后重连的验证。短跑同样通过：20 秒 `hls_only` 得 28.1 秒 `.ts`（3,691,944 字节、38 行 XML / 38 句 ASS、5 行 `.m3u8` / 8 次分段打开），8 秒默认 `auto` 得 11.5 秒 `.flv`（9 句 ASS）；两次尝试均为请求引擎、无回退。

可选的弹幕真实房间冒烟测试（默认 `ignored`，需要网络与正在直播的房间；在 crate 层验证匿名实时传输 → 分段协调器 → 同名 XML，不覆盖 core 后端绑定、录制会话或登录凭证）：

```powershell
$env:BILILIVELOOM_DANMAKU_LIVE_ROOM="<真实房间号>"
cargo test -p bililiveloom-danmaku --test live_session_public_room -- --ignored --nocapture
```

离屏重新渲染 34 张界面截图（写入 `docs/screenshots`）：

```powershell
cargo run -p bililiveloom-desktop --bin screenshots
```

构建内嵌录播姬引擎（需本机 .NET 10 SDK；AOT 另需 MSVC C++ 工具链）：

```powershell
pwsh -File native\scripts\build-engine.ps1 -Mode Auto
```

制作便携包（需自备 `tools/` 目录或 `-ToolsDir`；默认要求引擎产物，缺产物时明确失败，`-AllowMissingEngine` 可仅用于非发布测试）：

```powershell
pwsh -File scripts\package.ps1 -ToolsDir tools
```

打包脚本会优先采用 `native/dist/engine/win-x64/aot`，其次 `native/dist/engine/win-x64/hostfxr/engine`，也可用 `-EngineDir` 显式指定；选中布局会复制到 `tools/bililive-engine`，旧 CLI 文件不会进入发布包。

## 项目结构

```text
apps/desktop/        桌面界面（CPUI、托盘、窗口生命周期、设置、页面）
crates/bililiveloom-core/     纯 Rust 核心：录制器、FFmpeg 参数、任务、通知、WebHook、biliup、同步等
crates/bililiveloom-danmaku/  B 站直播弹幕引擎：轻量 WebSocket/WBI Token、全内容解析、分段 XML 写入/恢复与重连（由 core 绑定到录制会话）
docs/                设计/产品说明、第三方许可、界面截图
scripts/             打包与本地验证脚本
.github/workflows/   Windows CI
```


## 已知限制

- 目标对齐 BiliLive-Tools，但**尚未实现全部功能**；当前重点在 B 站直播录制与统一录制参数，其它平台的录制器、录制账号/批量查询接口、部分高级后处理/通知模板等未覆盖。
- **弹幕采集**随直播录制会话进行，FFmpeg、mesio 与内嵌录播姬都支持：在“设置 → 直播录制”开启后，每个直播会话用**一条弹幕 WebSocket**采集聊天、礼物、SuperChat、舰长/提督/总督、房间标题/分区变化与服务器时间戳（内容开关在全局录制设置中，raw 默认关；修改从下一次直播会话起生效，会话开始时冻结）。只有被接受的有效视频分段才在视频旁生成**同名 `.xml`**；空分段/无媒体尾部不生成 XML，没有录制会话就不采集，不能单独手动启停（房间配置可逐房间覆盖启用/停用与弹幕采集账户，其余内容开关为全局）。旧版“独立弹幕捕获”（不随录制会话、单独的胶囊按钮/状态与连续单文件 XML 写入）已移除；旧录制历史中的独立弹幕捕获/XML 记录在加载时丢弃、不迁移，磁盘上既有的旧 XML 文件保留不动。**登录账户**：默认匿名；可在“设置 → 直播录制 → 弹幕采集账户”显式选择 biliup 托管账户，或在房间配置中按“继承全局/匿名/指定账户”逐房间覆盖（房间账户在直播会话开始时与全局选择一起冻结），核心只读 `accounts/<name>.json` 中的 `SESSDATA`/`DedeUserID`（可选 buvid3）到本机内存，用于 `getDanmuInfo` 令牌请求；Cookie 不写入设置/录制数据/日志/快照，也不用于上传；与 `biliup_account`/biliup 当前 active 账户无关。账户在会话开始时不可用、未知、UID 不符或文件不可读时，本次会话直接以匿名启动并标记已降级（房间指定账户不可用时只影响该房间，不回退到全局或其他账户）；运行中账户被删除、过期或 biliup 凭据文件刷新时，会在**下一次重连时的下一次连接尝试**开始时重新解析同一冻结账户并生效（不改变账户选择，也没有定时刷新或连接中途刷新；若连接一直保持则本次会话不变，选择变更仍从下一次会话生效）；刷新后的凭据 UID 必须与原租约一致，否则按不可用处理并降级为匿名（`credential_unavailable`），绝不切换账户；会话的 `buvid` 在开始时固定，不采纳刷新后的 `buvid3`。服务端拒绝令牌或认证失败时本次会话一次性降级为匿名，并在房间卡片显示原因（如 `auth_failed`）。真实登录账户的端到端采集与重连刷新尚未验证（目前只有基于夹具和模拟传输的测试，以及匿名真实房间的 crate 冒烟与 core 后端 E2E；重连刷新只在下一次连接尝试时用模拟传输验证）；crate 在认证令牌被拒或认证回复前断开时的一次性匿名降级已修复。真实网络下 core 后端端到端录制 + 匿名弹幕配对 + 同名 XML 已通过可选 `real_backend_e2e` 验证（2026-12-28 房间 47867 的 FFmpeg 运行：35.7 秒 H.264/AAC 录像、21 条弹幕写入 21 行 XML，DanmakuFactory 2.1.2 转为 21 句 ASS；2026-12-29 同一房间用 FFmpeg、mesio 与内嵌录播姬三种引擎各记录约 15 秒均通过，见上文与 docs/engine-runtime.md）。
- 内置的录播姬 v2 CLI/daemon 引擎（本地 HTTP/GraphQL 子进程）与旧版 fork FLV CLI 已移除；默认录制引擎为 FFmpeg。录播姬 FLV 录制由进程内的 BililiveRecorder FLV 引擎库承担（加载自 `tools/bililive-engine` 或配置的引擎目录），不存在录播姬 CLI/守护进程回退。外部运行的录播姬仍可通过本机 WebHook 上报录制事件并进入统一录制存储与自动化。
- **逐房间引擎与一次性回退**：全局“默认录制引擎”只用于没有房间覆盖的直播间；房间配置可选择“继承全局”或覆盖为 FFmpeg / mesio / 录播姬（内嵌引擎）。修改默认引擎只影响继承它的房间的下一次录制尝试，不会停止正在录制的房间（全局停止除外）；修改录制目录、检查/并发等调度设置、画质/格式等录制设置或工具路径也不会停止正在录制的房间，调度类设置在下一次判断生效，内容与工具类在下次尝试生效。一个常驻 supervisor 可同时运行使用不同引擎的多个房间。非 FFmpeg 房间在引擎缺失、加载/启动失败、能力不支持（输出格式/仅音频/直播源），或引擎在直播仍进行时失败（包括异常退出但已写出有效文件的中途失败）时，会自动回退一次到 FFmpeg，并在同一录制会话中新增回退尝试，保留原尝试与已生成输出；显式 FFmpeg 房间、用户停止、下播、正常结束和修复任务不会触发回退。每个会话/故障链只回退一次，因回退而失败的 FFmpeg 会明确报错。请求引擎、实际引擎、回退原因会写入录制尝试并显示在历史中。启动/回退准备期间占用常驻房间槽：停止、移除房间或退出会取消准备并阻止迟到启动；AV1 直播流写入 TS 等 FFmpeg 无法处理的请求会在消耗回退前被拒绝；显式 FFmpeg 的参数失败会留下失败的尝试记录。
- **mesio 引擎为实验性**：需自备 mesio CLI（0.9.x）并在“设置 → 工具与引擎”配置路径；当前仅支持 FLV 直播流，不支持“仅音频”；不满足时会尝试一次 FFmpeg 回退。mesio 与 FFmpeg、内嵌录播姬共用常驻房间池和逐房间配置，因此在这三个引擎之间切换时房间列表保留。本仓库不随附 mesio 可执行文件（需自备），引擎仍为实验性；真实直播间录制已用本地 mesio CLI 通过可选 `real_backend_e2e` 验证（2026-12-29，房间 47867，见上文）。
- **分段与最终命名**：FFmpeg/mesio 关闭分段时写单个文件（`<name>.<ext>` / `<name>.flv`）；按时间分段写 `<base>_partNNN.<ext>`。内嵌录播姬始终写 `<base>_PARTnnn.flv`，**即使关闭分段，单文件交付名也是 `<base>_PART000.flv`，不再改名为 `<base>.flv`**。每个有效分段的路径在打开时即为最终路径；分段按序号各自登记为同一会话/尝试下的媒体文件（含分段序号），并分别发送 output.opened/output.closed 事件，历史与尝试中列出所有分段。内嵌引擎的 PartOpened 事实（路径、会话、打开时间）会被保留；为避免空分段产生任何记录/事件，打开事件在分段被确认含媒体时（按保留的打开时间）补发。`hasMedia=false`、零字节或空分段会被清理，不产生媒体记录或事件。**按大小分段**由宿主 FLV 管道拆分器实现：FFmpeg 以 `-f flv ... pipe:1` 输出、宿主在视频关键帧处轮转，FLV 直接写最终文件，TS/MKV/MP4 先写隐藏的中间 FLV 再逐段复制封装为最终容器（MP4 使用 faststart）；mesio 通过 `-O stdout` 原生输出 FLV 由同一拆分器轮转。阈值按**中间 FLV 字节**计算、关键帧粒度，不是硬上限（每个非末段不小于阈值，最多多一个 GOP 加关键帧标签；非 FLV 最终大小与中间 FLV 不同）。回退到 FFmpeg 时保留 Size（不再降级）；AV1→TS 仍在启动前拒绝。手动切割仍仅内嵌录播姬支持，可在房间卡片“更多 → 手动切割分段”触发；FFmpeg/mesio 会明确返回不支持。当前不支持时间+大小组合模式，也不救援进程重启前未完成封装的非 FLV 中间文件；真实网络 HLS 已做 180 秒自然重载长跑（2026-12-29，房间 5050，`hls_only`，见上文 real_backend_e2e），但未注入网络中断，强制断线重连仍未验证。
- **监控模式与配置快照**：每个房间可处于自动监控、手动监控或监控已停。手动监控仍检查开播并通知，但不自动录制；自动监控可“本场跳过”（按 B 站直播场次开始时间持久化，重新开播、显式手动开始或重新开启自动监控后恢复），关闭自动录制只是回到手动监控；“停止监控（不中断录像）”只停止后续自动启动，当前录制及同会话的一次性回退继续到结束，显式手动开始仍可在 Off/跳过后执行。**房间配置**（卡片“更多 → 房间录制配置”）里有独立的“监控方式”三选一：显示当前模式，保存时与覆盖字段分开、仅在改动时调用 `set_room_monitor_mode`（不改写 `RoomOverrides`），切回自动监控会清除本场跳过标记，切换到停止监控不会中断当前录像；添加直播间时的开关只选择初始的自动/手动监控，没有全局默认监控方式（避免修改全局默认悄悄重新启用录制）。每个新的录制会话开始时把内容配置（引擎、输出目录、画质、流格式/编码、容器、分段、命名、封面、重试、仅音频、自定义 CDN、弹幕启用、弹幕采集账户等）冻结为**尝试配置快照**，同一会话的回退尝试沿用父快照；运行中修改这些内容设置从下一次新会话生效。工具路径、调度间隔、并发数、标题关键词、回退额度与房间成员关系仍实时生效。旧尝试没有快照时在尝试页标明“旧记录未保存配置快照”。
- **内嵌录播姬引擎**只录制 FLV，支持“仅音频”，并像其他引擎一样随录制会话采集弹幕，使用与 FFmpeg 相同的房间配置面板。每个进程仅在首次 supervisor 启动时、且没有活动运行时/启动预订时扫描当前配置的录制目录：有效遗留 `_PARTnnn` 文件保持原名保留，零字节空分段被清理，绝不改名；之后即使再次启动 supervisor 也不会扫描（遗留文件留给下次进程启动）。修改录制目录后，旧目录在异常退出时遗留的分段不会由新进程自动恢复。NativeAOT 为发布首选布局，hostfxr + 应用随附运行时为开发/回退布局；本仓库未随附已构建引擎产物，普通 `cargo test` 中 native-host 测试会在产物缺失时跳过；本地 hostfxr 布局已通过内嵌适配器的 HTTP-FLV 集成测试，真实 B 站直播间录制已由可选 `real_backend_e2e` 在 hostfxr 布局上验证（2026-12-29，房间 47867：15.0 秒单段 `<base>_PART000.flv`、25 条匿名弹幕写入同名 XML）；NativeAOT 发布布局的真实房间录制已用 CI 构建的 AOT 产物在本地验证（2026-12-29，房间 47867：12.0 秒单段 `<base>_PART000.flv`、9 条匿名弹幕 / 9 行同名 XML / 9 句 ASS，无回退）；本仓库仍未随仓库分发已构建引擎产物（发布时由 CI/打包生成）。
- **FLV 修复**对齐 BiliLive-Tools，仅支持 FLV：在“媒体处理 → FLV修复”选择录播姬（内嵌库）或 mesio CLI `--fix`，输入/输出都必须是 `.flv`，不做转码；FFmpeg 不再参与修复。旧版队列/任务里残留的 `.mp4` 修复任务会在校验或执行时明确失败，提示只支持 `.flv`，不会自动转换为 FLV，也不会回退到 FFmpeg；非 FLV 素材请改用转码等工具。录播姬修复由内嵌库同步完成（当前 ABI 尚无取消/进度回调，任务取消会等当前修复返回；完成后把库返回的修复统计与有上限的修复记录摘要写入任务日志）；mesio 修复通过 `--fix -o` 运行，支持取消。每次修复在目标所在目录下用随机 UUID 新建独立临时工作区（create-new 语义，不复用、也不删除任何已存在的目录，包括旧版按任务 ID 命名的残留目录），成功、失败或取消都只清理本次运行自己的工作区。所有输出在发布前都会做完整结构校验：9 字节 FLV 头（签名、版本 1、只允许音频/视频标志位、位于文件内的数据偏移）、`PreviousTagSize0`（偏移 9，或扩展/非标准数据偏移前 4 字节）、逐标签遍历并核对标签头、数据长度与 `PreviousTagSize`，且至少包含一个带合理载荷的音频或视频标签（允许前置 script/元数据标签）；截断、尾随垃圾或大小不一致的文件会被拒绝。多段修复的 `overwrite` 只作用于主输出（首段）：次级分段先用不覆盖的方式发布为 `(2)`、`(3)` 等下一个空闲名称（编号基于实际存在的文件与本次已保留的名称，失败回滚后不会跳号），主输出最后发布（勾选覆盖才替换，否则拒绝），任一步失败只删除本次新建的次级文件，既有主输出与既有 `(n)` 文件保持不变；单输出任务遵循同一规则（不勾选覆盖就不替换已有文件）。
- **WebHook 入站适配**：除外部录播姬外，`/webhook/blrec`、`/webhook/ddtv`、`/webhook/oneliverec`、`/webhook/custom` 也已接入，路由与入口提示来自同一张公开路由表。DDTV（`RecordingEnd` / `StartRecording`）与 oneLiveRec（`video_transmux_finish`）只上报完成事件，适配器因此同步合成 `FileOpening` → `FileClosed`，不睡眠、不调用 ffprobe/网络；开始时间优先取提供方时间（DDTV `DownInfo.StartTime`），否则取**本地盘符绝对路径**的文件创建时间或接收时间，均为近似值；UNC、混合/根相对前缀与设备命名空间路径不做文件探测。它们进入 WebHook 幂等账本 `webhook-ledger.json`（仅元数据，2000 条 / 30 天）、EventHub 与（仍处于暂停门控的）自动化，**不进入**统一录制存储，也不再产生旧版场次聚合行（旧 `live.json` 已移除：历史中的旧场次在升级时一次性导入录制领域存储，文件归档为 `live.legacy-*.json`）。DDTV 每个请求只取最后一个匹配 `VideoFile` 的文件，oneLiveRec 通常没有标题/主播名，`data.channel` 非数字时不关联直播间。未在真实 DDTV/oneLiveRec 实例上验证；负载格式、限制与安全边界见 [docs/webhook-ingress.md](docs/webhook-ingress.md)。
- 弹幕实时传输层、分段 XML 协调器与 core 的会话/分段绑定已接入：每个录制 `LiveSession` 一个 `DanmakuSession`/一条弹幕 WebSocket/一个有序 actor，分段、重试与引擎回退复用同一连接；绑定与同名 XML 媒体在临时文件创建前持久化，封存后发出内部 `DanmakuFileClosed`（与视频 `FileClosed` 分离），重启恢复按“已校验接受的有效视频”救援/收养临时 XML。FFmpeg/mesio 的按大小分段已由宿主 FLV 管道拆分器支持（见上）；这两个引擎仍不支持录制中手动切割。旧版“录制完成后自动转封装 MP4”开关已移除；转封装类处理请使用自动化规则或媒体处理工具。
- 仅支持 Windows；同一数据目录使用操作系统独占锁，第二个实例会被拒绝启动。
- 更多设计与取舍见 [docs/DESIGN.md](docs/DESIGN.md)、[docs/PRODUCT.md](docs/PRODUCT.md)。

## 参与贡献

欢迎提交 Issue / PR。开发、测试和提交约定见 [CONTRIBUTING.md](CONTRIBUTING.md)；安全问题请按 [SECURITY.md](SECURITY.md) 私下报告，不要公开贴出凭据或完整日志。

## 致谢与许可

- 上游参照：[renmu123/biliLive-tools](https://github.com/renmu123/biliLive-tools)、[BililiveRecorder/BililiveRecorder](https://github.com/BililiveRecorder/BililiveRecorder)、[biliup](https://github.com/biliup/biliup)、DanmakuFactory、[CPUI](https://crates.io/crates/cpui)、FFmpeg。
- 本项目自助发布为 **GPL-3.0-or-later**；第三方工具保留各自许可证，详见 [docs/THIRD_PARTY.md](docs/THIRD_PARTY.md)。
