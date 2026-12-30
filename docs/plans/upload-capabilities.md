# B 站投稿适配能力

本轮按 `UploadSpec`、命令参数、结果解析和本地验收核对 app 与 web 提交接口。离线验收使用随包的 biliup CLI 1.5.1。平台实际行为、稿件归属和审核状态须用单独授权的测试稿件验证。

| 能力 | 新稿 app / web | 续传 app / web | 验证范围与缺口 |
| --- | --- | --- | --- |
| 多文件与顺序 | `upload FILE...` | `video append BV/av FILE...` | 参数保留文件顺序。桌面端可拖动排序、上下移动和移除。独立分 P 标题和批量预览待实现，远端实际分 P 顺序待验证。 |
| 账户与目标 | `--account` 绑定所选账户 | `--account` 与必填目标；目标缺失或格式非法时阻止提交 | 支持离线登录状态检查。稿件列表、目标标题、当前分 P 数、归属和追加位置仍需有账号的只读查询与验证。 |
| 文案与分区 | `--title`、`--desc`、`--tag`、`--tid`、`--copyright`，转载时 `--source` | 只发送目标、文件及传输参数，原稿元数据不进入追加请求 | 本地校验标题、标签数量、分区编号、转载来源。话题、创作声明和按接口查询分区待接入。 |
| 模板 | 保存文案原文和选项，包括音质与互动开关。预览和提交从同一草稿生成标题、简介和标签 | 手填目标与传输参数 | 投稿级变量按排序后的首个文件渲染。历史带入开播时间、标题、主播、房间号及分段 XML 状态。本地视频可补填主播、标题、房间号、日期，缺失变量会提示并保留原文。旧预设的音质与互动开关默认关闭。分 P 模板和转码后的场次关联待接入。 |
| 封面 | 本地图片或视频截帧优先，其次带入录播场次封面。选中的非空文件作为 `--cover` | 维持原稿封面 | 录播封面来自场次中已关闭的封面记录，或与所选视频同名的 `.cover.jpg`。支持单次移除、恢复自动封面，以及预览和应用 16:9、4:3 裁切或留边。本地 FFmpeg 测试对合成视频的第 0、1 秒分别截帧，核对了颜色和 PNG 尺寸。图文设计预设和平台封面回读待接入。 |
| 发布 | `--dynamic`、`--no-reprint 1`、`--is-only-self 1`、`--dtime <unix>` | 维持原稿发布属性 | 本地时间须至少提前四小时。离线工具测试覆盖 app 新稿试运行的参数接收。计划发布的有效时间范围、隐私及动态的线上效果待分别验证 app 和 web。预约和水印待接入。 |
| 音质 | app 与 web 新稿的杜比、Hi-Res 分别使用 `--dolby 1`、`--hires 1`，进入提交和视频预检 | 维持原稿设置 | biliup 1.5.1 的 app、web 试运行和离线视频预检接受两项参数。账户资格、音轨条件及平台输出音质待验证。 |
| 互动 | 仅自己可见进入请求。精选评论、关闭评论、关闭弹幕分别使用 `--up-selection-reply`、`--up-close-reply`、`--up-close-danmu`，仅 app 新稿支持 | 维持原稿互动及可见性 | 精选评论与关闭评论互斥，web 使用 app 专用开关时会阻止预检和提交。离线工具接受互动开关，参数测试覆盖互斥、web 拦截和续传参数。个人空间隐藏与线上行为待验证。 |
| 接口及传输 | `--submit app/web`；可选 `--line`，并发非默认值用 `--limit` | 同左 | 参数级测试覆盖两条代码路径。没有按文件拆出的进度、速率或跨重启传输状态。 |
| 预检 | 校验本地文件及账户，运行 `upload --dry-run`，再运行 `video precheck ... --online` | 校验本地文件和账户，运行 `video append --dry-run` | 提交接口与传输参数在试运行校验。真实工具离线测试覆盖未登录、缺失文件、新稿及续传试运行和本地视频预检。试运行摘要只回显部分参数，稿件归属和平台效果待单独查验。 |
| 返回与审核 | 解析 JSON envelope，将结果摘要写入任务日志 | 同左 | 未结构化持久化稿件、分 P ID 或审核状态。合集、分节、回复、置顶、审核后清理和网络不确定时的续传恢复待实现。 |

参数构建由 `upload_args`、`precheck_args` 负责，真实工具离线用例为 `biliup_offline_auth_and_upload_validation_are_real`。本轮验收范围为本地预检和离线试运行。手动投稿仍受执行开关控制。[参数映射与单元测试](../../crates/bililiveloom-core/src/biliup.rs) · [任务执行与结果解析](../../crates/bililiveloom-core/src/tasks.rs) · [离线工具测试](../../crates/bililiveloom-core/tests/e2e_tools.rs) · [封面截帧测试](../../apps/desktop/src/pages/publish_cover.rs)

## 2026-12-30 随包 CLI 能力复核（2C 前）

对随包 `biliup.exe` 1.5.1 运行 `--help` 的结论（只读帮助输出，未联网、未使用账号）：

| 能力 | CLI 现状 | 对 2C 的影响 |
| --- | --- | --- |
| 逐 P 标题 | `upload`、`video append`、`video edit` 都没有分 P 标题参数 | 需先验证 `--extra-fields` 或独立接口能否真正送达；否则界面禁用逐 P 标题，不静默丢字段 |
| 稿件查询与归属 | `video list`（可按审核中/已通过/未通过筛选）、`video get <BV/av/链接>`（含标题、简介、封面、标签、分 P、合集、联合投稿） | 续传前可只读列出目标稿件、原稿标题与当前 P 数；归属需比对返回的 owner 与当前账户 UID |
| 审核状态 | `video status <ID>`、`video list --pubed/--not-pubed/--is-pubing` | 第三批审核跟踪可基于此实现，需真实稿件核对返回结构 |
| 上传与续传 | `video upload-file` 返回已上传分 P 清单并可写文件，`video publish` 用该清单发布，复用断点续传 checkpoint | 可做两阶段上传/恢复，避免重复上传；`append` 仍只有目标、文件与传输参数 |
| 模板与预检 | `video upload --template`、`video precheck`、`video categories`、`video recommend-tags`、`--tid-v2`、`--charging-pay`、`--stdin-json` | 可用于分区/标签查询与预检增强；模板语义需实测确认 |
| 话题、创作声明、预约、水印 | 帮助中均无对应参数 | 需查 `--extra-fields` 或底层接口；未验证前不加入界面 |
| 提交接口 | `--submit` 支持 `app`、`web`、`b-cut-android` | 现有代码只映射 app/web，第三项未接入 |

## 2026-12-30 续传前稿件核对（2C 第一段）

- `biliup video get <BV/av/链接>` 只读查询已接入：追加模式下可点击「核对目标稿件」，显示原稿标题、UP 主 UID、当前分 P 数与已有分 P 标题。
- 归属校验：返回的 UP 主 UID 必须与当前所选账户 UID 一致；缺失 UID、查询失败或选中的账户/目标在查询后发生变化时，追加按钮与提交都会被拒绝，要求重新核对。只读预检不受此限制。
- `biliup video list` 的后端封装（`Backend::list_remote_videos`）已提供，界面尚未展开列表选择。
- 解析逻辑对 `biliup video get/list` 的 JSON 形状做了容错（直接字段、`owner.mid`、`pages`/`parts`、`videos` 计数等，兼容单行与多行 envelope）。**真实账户下的返回结构与字段名尚未验证**，需要用授权的只读账号跑通后确认。

## 2026-12-30 2C 收尾核对

- **逐 P 标题**：`upload` / `video append` / `video edit` 均无相应参数；`--extra-fields` 为 `#[serde(flatten)]` 合并进提交 JSON，官方示例仅为水印（`{"watermark":{"state":0}}`），未验证覆盖 `videos` 是否生效。因此界面禁用逐 P 改名并明确提示分 P 标题取上传文件名，不静默丢字段。
- **水印**：`upload`、`video precheck`、`video publish` 均接受 `--extra-fields`。随包 CLI 干跑与本地预检已验证接受 `{"watermark":{"state":0}}`；线上效果需授权测试稿件确认。已作为「关闭平台自动水印」开关接入，只影响新投稿。
- **分区与标签查询**：`video categories`、`video recommend-tags` 需要登录态（未登录返回 `AUTH_REQUIRED`）；已接入只读后端与界面按钮，解析器对扁平/嵌套分区、字符串/对象标签做了容错，真实返回结构待授权账号核对。
- **话题、创作声明、预约**：话题与创作声明无 CLI 参数、`extra_fields` 的字段名与结构均无依据，界面已明确说明未开放；预约由现有 `--dtime` 定时发布承担（app/web 均需 >4 小时）。`--charging-pay`、`--tid-v2` 等仍只在 CLI 可用，未接入界面。
- **预检**：`video precheck --json` 返回 `data.checks[{name,status,message}]`、`errors`、`warnings`、`valid`、`duplicate`；已解析为结构化报告并在对应字段下显示错误。
- **上传反馈**：`--json` 只在结束时输出 envelope，无流式字节进度；任务展示总大小、文件数、已运行时间，结束时提取 BV/av 链接，取消时提示可能已部分上传。实时速度无法从当前通道测量，已如实注明。
- **追加列表与核对**：`video list`（可按状态筛选）与 `video get`（标题/UP 主/分 P/合集等）已在界面接入；`video list` 选择的条目会再经 `video get` 核对归属后才允许追加。
