# 参与贡献

感谢愿意改进 BiliLiveLoom。提交前请先开 Issue 说明问题/方案（小修复可直接 PR）。

## 环境

- Windows 10/11 x64
- Rust 1.89+（已验证 1.101.0；GNU 或 MSVC 工具链均可）
- 可选：FFmpeg/FFprobe、DanmakuFactory、biliup、mesio CLI；内嵌录播姬引擎由 `native/` 的构建脚本生成，用于宿主/真实录制测试（普通单元测试不需要）

## 本地检查

```powershell
cargo fmt --all -- --check
cargo test -p bililiveloom-core --lib
cargo test -p bililiveloom-desktop --bin BiliLiveLoom
cargo check -p bililiveloom-desktop --bins
```

如果修改了外部工具/录制/上传/订阅等路径，请尽量运行相应测试：

```powershell
$env:BLT_E2E="1"
$env:BLT_E2E_NETWORK="1"
cargo test -p bililiveloom-core --test e2e_tools -- --test-threads=1 --nocapture
cargo test -p bililiveloom-core --test ffmpeg_engine_probe -- --nocapture
```

说明：

- 单元测试默认不依赖外部程序；需要真实工具/联网的测试仅在 `BLT_E2E` / `BLT_E2E_NETWORK` 显式开启时运行。
- 内嵌录播姬引擎由 `native/` 单独构建（`native/scripts/build-engine.ps1`），发布时把 NativeAOT（优先）或 hostfxr + 自带 `runtime/` 布局放到 `tools/bililive-engine`；不要打包或恢复旧的 `BililiveRecorder.Cli.exe`。`native_engine_host` 测试在本地没有引擎产物时会跳过，native CI 会强制运行它们。
- 不要在测试、日志或 PR 里提交真实 B 站 Cookie、上传凭据、通知 Token、WebDAV 密码或带个人路径的截图/设置文件。
- 重新生成截图：`cargo run -p bililiveloom-desktop --bin screenshots`。截图是 CPUI 离屏渲染，不是浏览器截图；提交前请检查图里没有真实账号/路径。

## 代码约定

- 核心逻辑放 `crates/bililiveloom-core`，UI 与平台交互放 `apps/desktop`；仅在 UI 线程更新状态，阻塞/联网/外部进程走后台线程（`AsyncRuntime` 或 `Backend` 现有线程）。
- 新增 Windows API/子进程调用请使用已有隐藏控制台辅助（`bililiveloom_core::process::capture` / `run_streaming` / `hide_console`），避免 GUI 启动/任务执行闪控制台。
- 新增设置项请带入 `serde(default)`（或回填 `fill_missing`）与范围校验，避免破坏旧 `settings.json`。
- 涉及文件系统写入优先复用原子写入/唯一命名/no-replace 辅助；删除、覆盖用户文件必须显式确认或明确选项。
- 不要提交 `target/`、`dist/`、`.cargo/`（本机离线覆盖）、`.impeccable/`、本地日志/设置或真实录播文件。

## 提交与 PR

- 建议一个主题一个 PR；说明复现步骤/验证结果，关联 Issue。
- 保持公开文档（README/CHANGELOG）同步更新用户可见行为。
- 提交即表示同意以 GPL-3.0-or-later 许可贡献的内容；第三方程序/资料请遵守其原许可证。
