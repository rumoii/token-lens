# Token Lens 桌面应用

Token Lens 的桌面应用：Flutter 界面加 Rust 核心。它包括完整的统计界面（用量总览、明细、会话、工具、价格与设置、首次引导；28 个来源的采集和查询）、AI 热点（20 个新闻与工具更新来源，按天分组、本机已读与收藏、当前热点、条目类型筛选、来源内热度排序、启停、本地缓存、每 30 分钟自动刷新与手动刷新）和检查更新。技术决定见 [desktop.md](../docs/development/desktop.md)，数据与联网边界见 [news.md](../docs/development/news.md)、[stats.md](../docs/development/stats.md)、[update.md](../docs/development/update.md)。

启动打开用量总览，侧栏按「用量 / 资讯 / 设置」分组，「AI 热点」位于资讯组。第一次打开时首次引导只列出找到的工具，点「开始统计」后才读取日志；之后统计在窗口打开时采集一次，每 5 分钟采集一次，也可点「同步用量」。新闻的联网时机见下方「运行与回退」。账本是应用数据目录下的 `ledger.db`，不读取旧版数据目录变量。

开发和冒烟须同时隔离账本与日志根目录：`TOKEN_LENS_PREVIEW_DATA_DIR` 指定独立的测试数据目录，`TOKEN_LENS_PREVIEW_HOME` 指定合成日志根目录。设了日志根目录，所有客户端的日志位置都从它推出（如 `.claude/projects`、Windows 的 `AppData/Roaming`、`.local/share`），继承来的 `APPDATA`、`LOCALAPPDATA`、`XDG_DATA_HOME` 和客户端自己的覆盖变量（如 `OPENCODE_DB`、`GEMINI_HOME`）一律不生效，开发运行和测试因此读不到真实日志；各变量对应的位置以 `app/rust/src/stats/discovery.rs` 的 `Environment::preview` 为准。没设日志根目录时（正式发行的正常运行），读取系统用户目录和这些变量指向的位置。调试构建缺任一预览目录都拒绝启动；`scripts/desktop-dev.py` 会自动建好这两个目录。

`app/rust/tests/golden/*.jsonl` 和 `app/rust/tests/fixtures/` 是旧版 Node 工具生成的对拍金标准（旧版已删除，标签 `legacy-node`），冻结不再重新生成，做法见 [stats.md](../docs/development/stats.md)「对拍」。`cargo test --manifest-path app/rust/Cargo.toml --locked` 读取这些静态夹具，验证适配器、身份字节、写入、迁移、计价与查询。

## 环境

- Flutter stable 3.47.9（Dart 3.13.7）。
- Rust 1.98.0；Windows 构建需要 Visual Studio Desktop development with C++ 和符号链接权限（通常通过 Windows Developer Mode 提供），macOS 构建需要 Xcode。
- flutter_rust_bridge 与 codegen 2.13.0；代码生成另需 cargo-expand。
- Flutter/Rust 依赖分别由 `pubspec.lock`、`rust/Cargo.lock` 锁定。生产包不要求用户安装 Flutter、Rust 或 Node。

Windows 开发环境示例：把下面的占位换成你自己的绝对路径，SDK `<flutter-sdk>`（Flutter SDK 目录），Pub 缓存 `<pub-cache>`（Pub 依赖缓存目录），代码生成工具 `<frb-tools>`（FRB 代码生成工具所在的 bin 目录）。PATH 只在开发进程内设置，不修改系统 PATH。

```powershell
$env:PATH = "<flutter-sdk>\bin;<frb-tools>;$env:PATH"
$env:PUB_CACHE = '<pub-cache>'
$env:FLUTTER_SUPPRESS_ANALYTICS = 'true'
cd app
flutter pub get --enforce-lockfile
```

## 开发与检查

在 `app/` 用 `flutter pub get --enforce-lockfile` 准备依赖，再从仓库根目录运行。入口会为账本、日志和测试建立临时目录。调试运行用合成日志，结束后清理目录，可加 `--keep` 保留。

```sh
python scripts/desktop-dev.py run
python scripts/desktop-dev.py demo
python scripts/desktop-dev.py check
```

`demo` 由 `scripts/desktop_demo.py` 生成 Claude Code、Codex、Gemini CLI、Pi 和 Qwen Code 五个工具约 90 天的固定合成日志（日期相对今天，内容全部虚构，含一个未计价模型和一个跨周的 Codex 会话），用命令行的 `sync` 走真实同步写入账本，再用这份数据启动应用。同一天生成两次，日志逐字节相同。`demo --out <新目录或空目录>` 只生成不启动：日志根在 `<目录>/home`，账本在 `<目录>/data/ledger.db`；目录落在 `~/.token-lens` 或应用数据目录内时拒绝执行。截图测试 `test/stats/stats_demo_visual_test.dart` 用 `D34_DEMO_LEDGER` 指向这份账本、`D34_SCREENSHOT_DIR` 指定输出目录，两个变量都设置时才运行。完整检查在 Rust 测试之后也会生成一份演示数据，核对五个工具的记录数和 token 总数与生成器的预期完全相等。

macOS 可用 `python3`。调试运行需同时设置预览数据目录与预览日志根，发现逻辑从预览日志根解析各客户端的默认位置。检查与桌面 CI 共用入口，可加 `--only rust` 或 `--only flutter`。完整检查需要两个发行目标的 Cargo 缓存。

```sh
cargo fetch --manifest-path app/rust/Cargo.toml --locked --target x86_64-pc-windows-msvc --target aarch64-apple-darwin
```

界面文字分中文和英文两份：在 `lib/l10n/app_strings.dart` 声明，`strings_zh.dart` 和 `strings_en.dart` 各写一份，少写一份无法通过分析。Rust 传给界面的来源说明和价格说明同时带两种语言（`source_notes.rs` 的英文列、`pricing-catalog.json` 的 `conditionsEn`）。

修改 Rust 公共接口后，在 `app/` 运行 `flutter_rust_bridge_codegen generate`，再执行完整检查。构建发行版用 `flutter build windows --release --no-pub` 或 `flutter build macos --release --no-pub`。Flutter native-assets hook 编译并打包 Rust 动态库；测试与发行不需要额外启动 Rust 服务。

## 运行与回退

Windows release 的程序名为 `token-lens.exe`，产品名和窗口标题为 `Token Lens`；必须保留构建输出中的 exe、DLL 与 `data/`，不能只复制 exe。尚未制作安装程序或 dmg。macOS 的应用名为 `Token Lens.app`，bundle id 为 `io.github.rumoii.token-lens`。

AI 热点开着时（「价格与设置」的「联网与更新」，或首次引导的「只用本地统计」勾选框），启动先读新闻缓存；第一次打开要等点「开始统计」后才刷新。所有已启用来源都没有 30 分钟内的成功刷新时，立即刷新一次，之后程序开着时每 30 分钟自动刷新；本地没有任何条目且全部来源失败时，2 分钟、10 分钟后各提前重试一次。也可以手动刷新全部已启用来源或单一来源；单来源失败保留其旧内容，取消保留已经完成的提交。分类、范围、搜索和筛选只处理本地数据；已读和收藏只存在本机；原文在系统浏览器打开。关闭退出，不留常驻进程。一个缓存目录只允许一个写入者。

应用默认使用系统应用支持目录下的 `data`（Windows 为 `%APPDATA%\Token Lens\Token Lens\data`），可以用 `TOKEN_LENS_PREVIEW_DATA_DIR` 覆盖为绝对路径。`TOKEN_LENS_PREVIEW_HOME` 仍用于覆盖日志根目录。它忽略旧版 `TOKEN_LENS_DATA_DIR` 与 `DB_PATH`，不自动读取或迁移旧新闻目录及 `~/.token-lens`。

接手旧版 Node 工具的账本：先关闭新旧两版，备份 `~/.token-lens`，再把其中的 `ledger.db` 以及存在的 `ledger.db-wal`、`ledger.db-shm` 一起复制到新版数据目录，然后启动新版。三个文件要同时复制，WAL 里可能有尚未合并进 `ledger.db` 的记录。如果还没在新版完成首次引导，导入后会先看到引导页：选好是否只用本地统计，点「开始统计」做增量同步，再点「去看看」进入应用。本机找不到任何工具时也可以这样进入。桌面版先将 v1–v4 升到 v5。最早的自动恢复点是 v5，若要保留更早版本，须在打开前自行备份。升级 v5 和 v6 时，程序在账本所在目录分别生成 `ledger-v5-…db` 和 `ledger-v6-…db`。两份备份都包含已提交的 WAL 记录。

回退到旧桌面程序，或处理账本标记为 v6 却已有 v7 缓存表的启动错误（`ledger_corrupt`）：

1. 退出桌面程序，停止 CLI 和定时同步，保留原数据目录及其中的 `ledger.db`、`ledger.db-wal`、`ledger.db-shm`（如存在）。桌面程序和 CLI 都应更新到含并发迁移修复的版本，再继续升级。
2. 找到与目标版本对应的 `ledger-v5-…db` 或 `ledger-v6-…db`，复制到新的空恢复目录，命名为 `ledger.db`。备份是独立数据库，恢复目录无需原库的 WAL/SHM。
3. 在启动应用前，用只读 SQLite 连接检查副本。`PRAGMA integrity_check` 应只返回 `ok`，`PRAGMA user_version` 应与文件名一致。查询 `sqlite_schema` 核对表名：v5 无 `usage_timings`，v6 有该表，两者都没有 `ingest_files`、`ingest_file_replaces`、`ingest_pending_sources`、`ingest_run_files`。再核对 `usage_records` 中已知记录的键、哈希和 token 数。恢复点之后写入的记录不在备份内。
4. 将 `TOKEN_LENS_PREVIEW_DATA_DIR` 设为已验证的恢复目录，用匹配版本的完整构建打开；需要继续升级时使用修复版。若没有可信备份，保留原件，在单独副本上核查结构和数据后再决定恢复方式。普通启动遇到错版会停止，请勿手工改原库的版本号。

“重新读取全部日志”（来源页）只是不看文件缓存把日志重读一遍，不清空账本，也不是回退手段。

Windows 单实例互斥量为 `Local\TokenLens.Desktop`，重复启动仅激活类名为 `FLUTTER_RUNNER_WIN32_WINDOW`、标题为 `Token Lens` 的窗口。

## 发布

版本号规则、发布步骤和草稿核对见 [docs/development/release.md](../docs/development/release.md)。
