# 后续开发路线图

> 现状：MFT 快速索引（原始卷读取 + data runs）、USN 新鲜度校验、目录遍历回退、实时监听、
> 快照缓存、GUI/CLI 均已可用。3.3M 条目实测索引内存约 830 MB，查询 ~25 ms。
> **已落地**：索引内存优化（只存小写文件名，1M 条目 178 MB）、zstd 快照压缩
> （232k 条目 3.4 MB，约 10×）、磁盘清理分析 + 安全删除（`fsearch clean` 与界面「磁盘清理」）、
> 内容搜索 `content:` / `grep:`（预算限制 + 命中行预览）、
> 正则 `re:` / 时间过滤 `mtime:` / 排序 `sort:` / 结果分组、文件图标与匹配高亮、
> 多标签搜索 / 预览面板 / 拖放。
> 本文件按「先正确性、再性能、再体验」排序，工作量为单人估算。

## 优先级总览

| 优先级 | 功能 | 价值 | 估算 |
| --- | --- | --- | --- |
| ✅ | MFT 路径稳定性（属性列表/坏卷/边界） | 决定快速索引是否真正可用 | 已完成 |
| ✅ | USN 增量回放（启动 <1 s） | 免去每次启动的全量 MFT 解析 | 已完成 |
| ✅ | 索引内存优化（已做：1M 条目 269 → 178 MB） | 3M+ 文件机器上的可用性 | 已完成 |
| ✅ | 快照压缩（已做：zstd，约 10×） | 磁盘占用、启动 I/O | 已完成 |
| ✅ | 快照增量保存（base + delta 日志） | 减少每次全量重写 | 已完成 |
| ✅ | 拼音首字母搜索（含 GUI 状态栏提示） | 中文用户高频刚需 | 已完成 |
| ✅ | 内容搜索 `content:` / `grep:` | 从「找文件」升级到「找内容」 | 已完成 |
| ✅ | 正则 / 时间过滤 / 排序 / 分组 | 搜索表达力 | 已完成 |
| ✅ | Workspace 化重构（参考 codex-rs 架构） | 可维护性：分层 crate、依赖单向 | 已完成 |
| ✅ | GUI 迁移到 gpui-kit（GPUI GPU 渲染） | 现代渲染栈、组件库生态 | 已完成 |
| ✅ | 文件图标与匹配高亮 | 观感与可读性 | 已完成 |
| ✅ | 全局热键（呼出/隐藏主窗口） | 常驻工具形态 | 已完成 |
| ✅ | 开机自启（HKCU Run + 设置开关） | 常驻工具形态 | 已完成 |
| ✅ | 托盘（最小化到托盘 / 右键菜单 / 单实例） | 常驻工具形态 | 已完成 |
| ✅ | 多标签搜索 / 预览面板 / 拖放 | 交互效率 | 已完成 |
| ✅ | 搜索历史与收藏查询 | 高频刚需 | 已完成 |
| ✅ | 主题设置（浅色 / 跟随系统） | 观感 | 已完成 |
| ✅ | 右键菜单扩展 + 结果列自定义 | 交互效率 | 已完成 |
| ✅ | 索引诊断页 | 排障与可维护性 | 已完成 |
| ✅ | 拖出（OLE DoDragDrop） | 交互效率（高风险，需真实环境验证） | 已完成 |
| ✅ | 匹配高亮补全（路径列 / `py:`） | 可读性 | 已完成 |
| ✅ | 多路径拖入（`under` 多目录 OR） | 交互细节 | 已完成 |
| ✅ | 内容搜索缓存（查询结果 + 热文本 LRU） | 重复查询提速 | 已完成 |
| P3 | CLI watch 模式 | 自动化集成 | 1 天 |
| P3 | 打包安装器、签名、自动更新 | 分发 | 2–3 天 |
| P3 | CI、基准、fuzz、崩溃诊断 | 长期质量 | 2–4 天 |

## P0：正确性与核心性能

### 1. MFT 路径稳定性（已完成）

已实现（`src/fast.rs`）：

- **`$ATTRIBUTE_LIST` 拆分**：记录 0 的未命名 `$DATA` 覆盖不足时，解析 `ATTRIBUTE_LIST (0x20)`
  （常驻或非常驻），按 `lowest_vcn` 顺序读取扩展记录，合并各段 runlist；支持多轮迭代
  （扩展记录本身落在新覆盖区间内）、去重、最多 8 轮，缺失段数写入诊断。
- **严格 runlist 校验**：必须从 VCN 0 开始、无缺口、无重叠、长度足以覆盖 `MftValidDataLength`
  （允许不足一条记录的尾部容差）；溢出用 checked/saturating 运算。
- **坏卷/边界**：扇区 512–4096、簇 ≤8 MiB、记录 512–64 KiB，全部要求 2 的幂；
  `MftValidDataLength` 必须 ≤ 卷字节数并按记录大小对齐（多余尾部截断并记录）；
  MFT 起始簇必须在卷内；记录 0 签名必须是 `FILE`，否则回退 `$MFTMirr`。
- **扫描期防护**：记录总数上限 5.12 亿；路径长度 >32 KB 或层级 >512 的坏记录跳过；
  记录大量不可解析时返回错误（提示 chkdsk）而不是产出几乎为空的“快速索引”，由上层回退遍历。
- `--diag` 输出合并信息：`连续` / `N 段数据运行` / `$ATTRIBUTE_LIST 拆分` /
  `记录 0 来自 $MFTMirr` / `尾部截断 N 字节` / `N 段无法读取`。
- 测试：合成卷镜像验证基段+扩展记录合并后能被 `MftParser` 正常读取；缺口/重叠/未从 VCN 0
  开始/覆盖不足分别报错；稀疏 run 零填充；全损坏 MFT 触发失败而不是空索引。

剩余可做：ReFS/非 NTFS 的显式识别（当前直接回退）、真实坏卷镜像回归、fuzz。

### 2. USN 增量回放（已完成）

目标：缓存快照 + USN 差量，启动无需全量解析（3.3M 条目 <1 s）。

实现：

- `Entry` 增加 `frn: u64`（40 B/条，3.3M ≈ 26 MB），快照升级到 **v5** 并持久化 FRN。
- 每卷保存 `(JournalID, NextUsn)`；启动时读 `FSCTL_READ_USN_JOURNAL` 的增量。
- **两阶段**回放：
  1. 只读阶段：按日志里出现过的 FRN（记录号）从 `$MFT` 读回记录，解析当前路径/大小/时间；
     任何 I/O 或解析失败都直接返回 Err，缓存索引保持不变。
  2. 应用阶段：纯内存增删改。新增文件插入；改名/移动先删旧路径再插入新路径；
     目录改名用 `Index::rebase_prefix` 把子树整体重写（USN 只为目录本身发记录）；
     删除目录时 `remove_paths` 连带删除已知子项；仅元数据变化走 `set_meta`。
- FRN 序号（高 16 位）不匹配视为「记录号被复用」：旧条目删除，新文件按自己的 FRN 处理。
- 回退条件：日志回绕/截断、JournalID 变化、增量 >10 万条、记录无法解析、
  或任一 MFT 读取失败 → 上层重新全量解析（状态栏给出原因）。
- 本程序自己的缓存/配置写入按父目录 FRN 过滤，不会触发回放。
- 服务层在回放成功后立刻可搜索，再在后台把新快照写回磁盘；失败时回退全量扫描。

测试：`apply_change` 的单元测试覆盖新增/改名/目录改名（子树 rebase）/删除目录（连带子项）/
仅元数据变化/移出索引根/记录号复用；快照 FRN 往返；无 MFT 索引时回放直接跳过。

已知限制与后续：

- 硬链接：一个 FRN 只跟踪一个路径（索引里同 FRN 的第二个名字不会被单独更新）。
- 目录改名会重写子树路径（O(子项数) + 一次全表前缀扫描），超大目录改名仍比全量解析快一个量级。
- 混合来源（部分卷 MFT、部分遍历）暂不参与回放，直接全量扫描。
- 目标 3.3M 条目启动 <1 s（缓存解压 ~0.5 s + 回放 ~0.3 s），需在真实全盘环境复测。

## P1：搜索能力

### 4. 快照增量保存（已完成）

目标：缓存变更时不再重写整份快照。

实现（`src/store.rs`）：

- **全量基座** `index.bin`：zstd 压缩、带 `snapshot_id`（v6 头部）。
- **增量日志** `index.delta`：追加式块日志，块内容 =
  `base_snapshot_id` + 新的 USN 标记 + 操作列表（`Upsert{path,size,mtime,flags,frn}` /
  `DeletePrefix{path}`），zstd 校验 + 4 字节长度前缀。
- 保存：USN 回放完成后只追加一块（KB 级）；`snapshot_id` 不匹配基座时返回 `NeedsFullSave`，
  由服务层改写全量基座并删除旧增量。
- 加载：`load_snapshot` = 读基座 → 逐块校验、应用（路径级操作，与条目的物理顺序无关）→
  遇到版本不符/半截块/CRC 错误即停止，并把文件截断到最后一个完整块。
- 压缩策略：增量 >8 MB、单次操作 >5 万条、无基座、或基座写入失败（id 归零）时全量重写。
- 崩溃安全：基座先写临时文件再原子 rename，之后才删除增量；若在两者之间崩溃，
  残留增量因 `snapshot_id` 不匹配而被忽略（对应数据已包含在新基座里）。
- 增量写入只追加 + `sync_data`，不阻塞搜索（搜索与保存都持有读锁）。

测试：块编解码 + 应用、多个块顺序应用、`snapshot_id` 不匹配忽略、尾部截断自动丢弃并截短、
全量保存删除增量、无基座时要求全量保存。

后续：多进程同时写增量时的文件锁；按块（chunk）组织的单文件快照（省掉周期性 compaction）。

### 5. 拼音首字母搜索（已完成）

目标：中文用户直接敲拼音首字母（`xm` → 项目、`jdzj` → 季度总结）即可命中文件。

实现：

- **索引期预计算**（`src/pinyin.rs`）：`gen_initials` 把文件名转为小写拼音首字母串
  （ASCII 字母原样保留、汉字取 `pinyin` crate 无声调拼音首字母、其余字符丢弃）。
- **索引存储**（`src/index.rs`）：`Index` 增加 `pinyin_initials` arena（每条目 1 字节/首字母，
  1M 条目约 +10 MB）；`Entry` 从 40 B 扩为 48 B，新增 `pinyin_off/pinyin_len`。拼音统一在
  `push_raw` 生成——快照加载、Delta 应用、compact、USN 回放、merge 全部经此入口，
  自动获得拼音，快照格式（v6）零改动。
- **查询**（`src/query.rs`）双通道：
  - `py:xm` 前缀 → `Mode::Pinyin` 强制仅拼音匹配；
  - 纯 ASCII 字母词（非 glob/模糊）→ Substr 通道内自动附加拼音加分路径（只加分不否决），
    与文件名/路径命中取 max 分。拼音匹配不做文件名 substring。
- **GUI 状态栏提示**（`src/gui.rs`）：`SearchQuery::pinyin_mode`（`Off/Auto/Forced`）由
  `parse` 推断，状态栏右侧显示「拼音」徽标——琥珀色 = 自动加分通道，绿色 = `py:` 强制模式，
  hover 说明用法（强制模式下拼音不命中则无结果，与自动通道语义不同）。

测试：`gen_initials` 中英混排/纯 ASCII/空串用例；查询层 `py:` 前缀命中、自动首字母命中、
拼音与子串双命中并存；`pinyin_mode` 三态推断（glob/模糊/过滤器 token 不触发、Forced 优先）。

已知限制：拼音仅覆盖文件名不含目录路径；模糊匹配模式下无拼音通道。

### 6. Workspace 化重构（已完成）

目标：参考 codex-rs 的 workspace 架构，把单 crate 拆成分层 crate，依赖单向、行为零变化。

布局（7 个成员 crate，`crates/` 目录）：

- `file-search-util`（`fs_util`）/ `file-search-platform`（`fs_platform`）：共享叶子。
- `file-search-core`（`fs_core`）：index + fast + usn + store + pinyin + query，索引引擎。
- `file-search-service`（`fs_service`）：service + watch 编排层。
- `file-search-clean`（`fs_clean`）：磁盘清理分析。
- `file-search-gui`（bin `file-search`）/ `file-search-cli`（bin `fsearch`）：薄入口，名字不变。

codex-rs 借鉴点（`D:\rust_code\codex-main\codex-rs\Cargo.toml`）：

- `[workspace.package]` 统一 version/edition/license 继承；`[workspace.dependencies]`
  集中钉住全部外部依赖版本；`[profile.*]` 集中在 workspace 根；成员 Cargo.toml 极薄。
- 平台依赖（winreg/windows-sys）不进 workspace.dependencies，由各成员在
  `[target.'cfg(windows)'.dependencies]` 自行声明（codex 的 protocol crate 同款做法）。
- 未引入 `[workspace.lints]` clippy 严格规则（unwrap_used/expect_used 等），留作后续独立提交。

关键解耦（拆 crate 时暴露并修复的分层违例）：

- **watch → service 环**：watch.rs 曾反向依赖 `service::IndexStore`；并入 service crate 后消解。
- **service 层依赖 eframe**：service.rs/watch.rs 的签名曾携带
  `Option<eframe::egui::Context>` 做跨线程 repaint。改为 `RepaintFn = Option<Arc<dyn Fn() + Send + Sync>>`
  回调，GUI 侧传 `|| ctx.request_repaint()`，编排层不再依赖任何 GUI 框架。

验证：`cargo check --workspace --all-targets` 零错误零警告；除已知的 Windows TEMP 目录
竞争测试（code 145，pre-existing，与本次无关）外全部测试通过；release 构建成功。
快照格式（v6）、查询语义、测试断言零变化。

### 7. GUI 迁移到 gpui-kit（已完成）

目标：用 GPU 渲染的 gpui 生态替换 egui/eframe，功能等价重写界面。

选型（crates.io 实测版本）：

- `gpui-kit =0.11.0`（longbridge/gpui-kit 伞形 crate，一个依赖带全生态）：默认 feature
  `component`（GPUI Component 0.11 组件库）+ `assets`（内嵌 Lucide 图标），底层
  `gpui-pre 0.3.14`（Zed GPUI 框架的发布名，lib 名 `gpui`）。
- Windows 渲染：DirectX + DirectWrite（`gpui-pre-windows` 内含 `IDWriteFontFallback`，
  中文经系统字体回退渲染，无需内嵌字体）；窗口/任务栏图标只能来自 exe 资源（无运行时
  API，`WindowOptions.icon` 仅 X11），故新增 `build.rs` + `winresource` 嵌入
  `assets/icon.ico`（脚本生成的多尺寸 BMP 条目 ICO）。

实现（`crates/gui/src/lib.rs` 全量重写，~1600 行）：

- **架构模式**：`application().with_assets(Assets).run` 入口；`open_window` 创建
  `SearchApp` 实体；保留 egui 版全部功能（搜索/过滤/模糊/重建/设置面板/磁盘清理/状态栏/
  拼音徽标/键盘导航/右键菜单/确认弹窗/窗口大小记忆）。
- **声明式渲染**：`Render` trait + `div()` flex 布局；结果列表用 gpui 的
  `uniform_list`（虚拟滚动，等价 egui `ScrollArea::show_rows`），行内
  `.on_click`（`click_count>=2` 双击打开）+ `.tooltip` + `.context_menu`
  （PopupMenuItem：打开/打开所在文件夹/复制路径）。
- **事件模型**：动作 + 键绑定（`actions!` + `cx.bind_keys`，Ctrl+F/↑↓/PgUp PgDn/
  Enter/Ctrl+Enter/Esc）；搜索框经 `subscribe_in` 监听 `InputEvent::Change`（增量搜索）
  与 `PressEnter`（回车打开）。gpui 的按键分发按注册顺序取最新绑定，应用级 `escape`
  绑定优先于 Input 内建的 Escape。
- **异步刷新**：`cx.spawn` + `background_executor().timer(200ms)` 的 ticker 任务轮询
  `IndexStore` 状态与清理扫描通道，仅在有变化/忙碌时 `cx.notify()` 触发重绘；service 层
  `RepaintFn` 传 `None`（轮询模式替代回调模式，编排层仍零 GUI 依赖）。
- **组件替换**：通知用 `window.push_notification(Notification::*)`（自动消失）替代
  自绘 toast；确认弹窗用绝对定位 overlay div（自绘，避免 Dialog 状态实体化）；设置面板
  沿用右侧内嵌栏（Textarea/InputState 实体）；主题用 `Theme::change(ThemeMode::Dark)`
  + `theme.font_size = 14px`。
- **退出模型**：`cx.on_window_closed` 窗口空则 `cx.quit()`；提权重启走
  `window.remove_window()`。

验证：`cargo check` 零警告；除已知 flaky（fast::tests、clean junk/measure、
live_index——全部 pre-existing，fs_core/clean 本次零改动）外全部测试通过；debug 构建
+ 冒烟运行（6 s 存活无 panic）+ release 构建成功。行为差异：单行输入框聚焦时 ↑↓ 仍会
导航结果列表（gpui 输入框不消费上下键， Everything 风格，属可用性改进）。

### 8. 内容搜索 `content:` / `grep:`（已完成）

目标：从「找文件」升级到「找内容」——读文件内容匹配关键词，返回命中文件 + 命中行预览。

实现（`src/content.rs` 新模块 + `src/query.rs` 两阶段拆分）：

- **解析**（`query::parse`）：`content:词` / `grep:词` 前缀（大小写均可，值统一小写）→
  `SearchQuery.content`；多个内容词之间 AND。内容词不参与文件名打分。
- **两阶段流水线**：`metadata_pass`（读锁内）在索引上做名称/元数据筛选与打分——目录与
  超 4MB 的文件直接排除；候选按相关性排序（纯内容查询无名称词，按大小升序，预算内尽量
  多扫小文件），上限 5 万个，产出带所有权的 `ScoredCandidate` 列表 → `content_pass`
  （锁外）rayon 并行逐文件读取。service 层借此把秒级文件 I/O 移出索引读锁，不再阻塞
  重建/USN 写入；非内容查询保持原有零拷贝快速路径不变。
- **读取与解码**：单文件 ≤4MB（索引 size 零 I/O 预筛 + 读取上限兜底）；编码顺序 =
  UTF-8 BOM → UTF-16LE/BE BOM → 有效 UTF-8 → GBK 回退（`encoding_rs`，中文 Windows
  遗留文本）；前 8KB 含 NUL 视为二进制跳过（无 BOM 的 UTF-16 因此被跳过，与 ripgrep
  行为一致）。
- **匹配与预览**：复用 `find_ci`（memchr SIMD 大小写折叠）匹配全部内容词（AND），
  取最早命中位置提取行号与预览——长行围绕命中位置取 ≤160 字符窗口，越界侧加 …。
  命中文件保持候选排序，得分加固定 350 bonus（名称命中优先于纯内容命中）。
- **预算**（`content::Budget`，跨线程原子计数）：候选 ≤5 万、单文件 ≤4MB、总读取
  ≤256MB 或 5 秒；超限置 `SearchOutcome.content_truncated`，`content_scanned` 记录
  实际读取文件数。GUI/CLI 给出「结果可能不完整」提示并建议缩小范围。
- **GUI**：内容查询在后台线程执行（`Context::spawn` + background_executor），期间
  空态显示「正在搜索文件内容」；完成后按查询签名（文本/kind/模糊/generation）回填，
  过期结果自动丢弃；命中行预览显示在行的右侧区域（替代父目录，tooltip 两者都保留）；
  状态栏新增「内容」徽标（hover 说明预算语义）。
- **CLI**：命中文件下缩进输出 `行N: 文本`；JSON 增加 `line_no`/`line` 字段；
  截断时 stderr 提示。

测试：解码（UTF-8/UTF-16 BOM/GBK 回退/二进制跳过/UTF-8 BOM 剥离）、多词 AND、
长行窗口预览、字节与时间预算截断；查询层解析（前缀大小写/空值/is_empty）与端到端
（纯内容查询、名称+内容组合、AND、大小写不敏感、目录排除、行号正确）。

已知限制：无 BOM 的 UTF-16 被当作二进制跳过；GBK 对损坏混合编码文件是尽力而为；
多词短语（引号包空格）不支持；负向内容匹配（`!content:`）未做；预算常量暂不可配置。

### 9. 正则 / 时间过滤 / 排序 / 分组（已完成）

目标：提升搜索表达力——正则匹配文件名、按修改时间过滤、自定义结果排序与分组展示。

实现：

- **正则 `re:模式`**（`crates/core/src/query.rs`）：引入 `regex` crate（workspace 集中钉版），
  `Term` 新增编译好的大小写不敏感 `Regex`（`Mode::Regex`）。打分与 Glob 通道同构：
  文件名命中 1000 > 路径组件 650 > 全路径 400。编译失败的模式被丢弃并记入
  `SearchQuery.regex_errors`，GUI 结果区顶部与 CLI stderr 均有提示。模式保留原始大小写
  （编译时统一 `case_insensitive`），`\d` 等转义不受路径分隔符归一化影响。
- **时间过滤 `mtime:`**：语法对齐 `size:`（`> >= < <= =` 与 `A..B` 区间）。相对单位
  `d`/`h`/`w`/`mo`(30 天)/`y`(365 天，支持小数)；绝对日期 `YYYY[-MM[-DD]]`（`/` 分隔亦可，
  本地时区，利用 util 暴露的 `days_from_civil` + `local_offset_secs`）；`today` = 本地零点起。
  区间终止端整个时段含入（`2024-01..2024-06` = 1–6 月）；`=` 匹配整个命名时段；裸值 = 自该
  时刻起。解析产出 `min_mtime/max_mtime`（Unix 秒，含端点），在 `matches_common` 里与
  size 同级的廉价过滤，零额外 I/O。
- **排序 `sort:score|name|size|mtime`**：`SortSpec{key, reverse}`（`-` 前缀反向）。自然方向：
  score/size/mtime 降序、name 升序；键相同按 `rank_order`（相关度）兜底。主比较器同时用于
  每块的 Top-N 选择与最终排序（Top-N 选择可分解，非分数排序下截断仍取全局前 N）。
  `metadata_pass` 显式排序请求优先于「纯内容查询按大小升序」的预算启发式。
- **分组**：GUI「分组」按钮循环 无 → 扩展名 → 目录（`GroupBy`，纯展示不参与搜索），
  `rebuild_rows` 产出组头 + 命中行序列（组按 key 排序、组内保持当前排序，稳定排序），
  `row_of_hit` 维护命中下标 → 视觉行号映射供键盘导航滚动；`uniform_list` 行数随分组行数
  变化，组头为只读行。CLI `--group-by ext|dir` 用 BTreeMap 按组输出 `== 组 · N 项 ==`
  （组内保持排序；`--json` 下忽略）。扩展名组文件取小写扩展名、无扩展名占位、目录单独一组。
- **接入**：GUI 过滤行新增 4 个排序按钮（选中后再点切换升降序，`↓` 自然方向 / `↑` 反向）
  与分组按钮；`maybe_search` 变更检测与内容搜索回填签名纳入 `sort`；GUI 排序按钮优先于
  查询文本里的 `sort:` token。CLI 新增 `--sort`（覆盖 `sort:` token）与 `--group-by`。
  service 层零改动（`SearchQuery` 透传）。
- **依赖**：`regex = "1"` 加入 workspace `[workspace.dependencies]`；core 新增
  `file-search-util` 依赖（时区换算）。util 的 `days_from_civil` 与 `local_offset_secs`
  改为 pub。

测试：正则（精确/大小写不敏感/路径组件命中/与 ext 组合/无效模式丢弃与提示）、
mtime（解析边界：相对单位/区间含端点/月粒度/`=` 整日/`/` 分隔/年粒度/非法输入；
过滤行为：`>7d`/`<7d`/区间/`today`/绝对日期/与名称词组合）、sort（四种键与方向/
无词条仅排序/与词条组合/Top-N 截断/非法值忽略）。GUI/CLI 构建冒烟通过。

已知限制：正则不做高亮（高亮已由 P2「文件图标与匹配高亮」覆盖，见第 10 节）；`mtime:` 无创建时间
通道（索引只存 mtime）；GUI 分组头不参与选中与折叠；分组不改变 CLI `--json` 输出。

### 10. 文件图标与匹配高亮（已完成）

目标：结果列表用真实的分类图标替代 `▸`/`•` 字符，名称与内容预览里高亮查询命中片段。

实现：

- **文件图标**（`crates/gui/src/lib.rs`）：`with_assets(AllAssets)` 内嵌全部 Lucide 图标
  （1830 个约 731 KB，原默认集只有 106 个）；`hit_icon` 按扩展名分类——代码 `file-code`、
  图片 `file-image`、视频 `video`、音频 `file-music`、压缩 `file-archive`、表格
  `file-spreadsheet`、文档 `file-text`、可执行/库 `file-cog`，目录 `folder`，
  其余/无扩展名/隐藏文件 `file`。图标颜色沿用目录琥珀色 / 文件蓝色。
- **匹配高亮（core）**：`highlight_range`（无人调用的单区间版本）替换为
  `highlight_ranges`——Substr 词全部出现位置、`re:` 正则全部匹配、fuzzy 词的子序列字符
  位置（`fuzzy_score` 重构为 `fuzzy_positions` 返回分数 + 合并后的字节区间，分数语义
  不变；存在连续子串时优先整体高亮而非散点）。区间按起点排序并合并重叠/相邻，
  输出保证落在字符边界（小写转换 `push_lower_aligned` 保持字节对齐）。glob 与拼音
  模式无字面映射，不高亮。
- **内容词高亮**：`content_ranges` 计算 `content:` 词在预览行文本中的全部出现位置，
  GUI 渲染时偏移加上「行N: 」前缀字节长度。
- **渲染**（gpui 富文本）：名称/预览列改用 `StyledText::with_default_highlights`
  （`HighlightStyle` = 琥珀色 + 半粗，选中深蓝底上同样可读），单次 shaping、单行裁剪
  与原文本路径一致；无高亮区间时退回普通文本子节点。`maybe_search` 新增
  `searched_query` 保留解析后的查询（渲染时按其计算区间），内容搜索后台回填不受影响。

测试：core 新增高亮测试（Substr 多词多出现/大小写不敏感、正则匹配、fuzzy 散点与连续
子串、中文多字节边界、区间合并、glob/拼音跳过、`content_ranges` 多词与中文偏移）；
GUI 新增 `hit_icon` 资源可用性测试（所有分类图标都能从内嵌资源加载，防渲染空白）与
分类覆盖测试（目录/常见扩展名/无扩展名/隐藏文件）。

已知限制：高亮只在名称与内容预览里做，父目录路径列不高亮（`in:` 等路径命中的词不显示
位置）；fuzzy 散点高亮取贪心子序列位置，可能与打分时选中的位置不完全一致；拼音命中
（`py:`）不做高亮；AllAssets 全量内嵌使二进制增大约 0.7 MB。

### 11. 多标签搜索 / 预览面板 / 拖放（已完成）

目标：多个独立搜索会话并排保留、选中结果即可预览、外部文件拖入即查。

实现：

- **搜索会话标签**（`crates/gui/src/lib.rs`）：会话状态从 `SearchApp` 抽成
  `SearchSession`（查询词、kind/fuzzy 过滤、排序、分组、结果、`searched_*` 签名、
  选中位置、独立滚动位置），`SearchApp` 持 `sessions: Vec<_>` + `active`。快捷键
  `Ctrl+T` 新建 / `Ctrl+W` 关闭（最后一个关闭则重置）/ `Ctrl+Tab`、`Ctrl+Shift+Tab`
  切换，标签条上 chip 点击切换、`×` 关闭（stop_propagation 防止同时触发切换）。
  标签名取查询词前 16 字符。切换标签把查询词回填共享输入框；索引代数落后的会话
  切回时自动重跑。内容搜索后台回填按**会话 id**（不再按查询签名）定位目标会话，
  切走后再回来结果仍在。
- **引号感知分词**（`crates/core/src/query.rs` `split_tokens`）：双引号内的空格不再
  切分词，词内引号一律剥掉——`in:"D:\My Files"`、`content:"hello world"`
  （README 此前标注不支持的带引号多词短语）都可用；分词器 pub 导出供 GUI 拖入逻辑复用。
- **预览面板**：gpui-component `h_resizable` 水平分割结果区与预览列（拖分隔条调宽，
  面板 `size_range` 限最小宽度），工具栏「预览」按钮开关并持久化到
  `Config::preview_visible`。列宽经 `on_resize` 实时写内存并 2 秒去抖主动落盘
  （拖动结束后窗口静止不再渲染，`save_window_size` 的 3 秒节流会错过最后一帧），
  开关预览即时保存；重启恢复。已实测：拖动 → `config.json` `preview_width` 落盘
  → 重启恢复。
  内容 = 元数据（路径/大小 `format_unix_time` 修改时间/类型）
  + 文本预览（`content::read_text_preview` 复用内容搜索解码管线，前 64 KB，截断提示）
  + 图片（png/jpg/gif/webp/bmp/ico 用 gpui `img()` 异步加载，svg 除外）。选中变化
  （点击/键盘导航/切换标签/搜索）统一走 `refresh_preview`：key 变化才在后台线程重读，
  回填前校验 key 一致（快速切换丢弃过期读取）。
- **拖放**：拖入——根节点 `div().on_drop` 收 gpui 的 `FileDropEvent`
  （Windows 平台把外部拖入翻译为内部 drag）。设置面板打开时把全部路径追加进
  「索引目录」textarea；否则收集全部路径目录（文件取父目录，去重）生成多个 `in:`
  词（多目录 OR）——引号包裹含空格路径——并替换查询里已有的 `in:`/`path:` 词。
  拖出——见第 16 节（独立 STA 线程 OLE DoDragDrop）。

测试：core `split_tokens`（普通/引号短语/引号内空格/空引号丢弃/`in:` 带空格路径解析）、
`read_text_preview`（UTF-8/UTF-16 BOM/GBK/二进制/缺失/空文件/0 上限）；GUI
`SearchSession::label` 截断、`is_image_path`/`quote_token`、拖入查询词替换逻辑
（引号 token 不被拆散、`in:` 正确解析）。

已知限制：预览文本 64 KB 截断处可能出现乱码字符；目录无内容预览；svg 不渲染。

### 12. 搜索历史与收藏查询（已完成）

目标：高频查询一键回放，常用查询钉住收藏。

实现：

- **数据层**（`crates/core/src/store.rs`）：`Config` 新增 `search_history`
  （最近 20 条，`SEARCH_HISTORY_MAX`）与 `pinned_queries`（收藏上限 9 条，
  `PINNED_QUERIES_MAX`），旧配置缺字段按空列表回落（`#[serde(default)]`）。
  `record_search` 非空 trim 后去重置顶再截断；`pin_query` 同语义（已收藏的词再次
  钉住会移到最前）；`unpin_query` 删除。每次触发搜索（`maybe_search`）即
  `config.save()` 落盘。
- **历史下拉**（`crates/gui/src/lib.rs` `history_dropdown`）：收藏区（Pin 图标 +
  「收藏（Ctrl+1..9）」标题）+ 最近搜索区（Clock 图标）自绘浮层，`anchored()`
  （Local 模式，TopLeft + (0, 42)）锚定在搜索行下，宽 620px、上限 340px 内滚动。
  两个入口：输入框获得焦点自动打开（`Context::on_focus` 订阅输入框 focus handle）
  与工具栏「历史」按钮开关。
- **键盘与交互分层**：浮层打开时 `↑/↓` 在扁平列表（收藏在前历史在后）移动高亮、
  `Enter` 确认回填查询并立即执行、`Esc` 关闭；浮层关闭时恢复原语义（结果导航 /
  清空查询词 / 打开选中项）。条目行尾按钮：历史条目「收藏」（Pin）、收藏条目
  「取消收藏」（X），`stop_propagation` 防误触行选择；点窗口其他处关闭（根节点
  mousedown + 浮层容器 stop_propagation）。
- **快捷键**：`Ctrl+1..9` 直接恢复对应收藏（`Pinned1..Pinned9` action，序号无
  收藏时无操作）；恢复作用于当前标签（回填查询词并立即搜索）。

测试：core `config_search_history_and_pins`（旧配置回落 / 去重置顶 / 历史上限 /
pin 置顶与上限 / unpin / roundtrip）；GUI 全部既有测试通过。

已知限制：浮层不随输入框失焦自动关闭（刻意不依赖 `on_blur`——浮层行 mousedown
先于焦点变化会导致误关），需 `Esc` 或点击窗口其他处关闭；恢复收藏作用于当前标签，
未做「从收藏新建标签」联动；历史在每次搜索时同步 `config.save()`（与窗口尺寸等
配置一并落盘，无独立节流）。

### 13. 索引诊断页（已完成）

目标：把服务层已有的索引诊断信息集中展示，并提供缓存管理操作。

实现（仅改 `crates/gui/src/lib.rs`，core/service 零改动）：

- **数据源**：`IndexStats`（条目/目录数、内存占用、构建耗时、构建时间、来源
  `IndexSource::{Walker,Mft,Mixed}`、`from_cache`、`watching`、`update_batches`、
  `journal_fresh`）与 `Status`（phase、进度 message、error）直接读
  `IndexStore` 的 pub `RwLock` 字段；快照 id 经 `store.read_index(|i| i.snapshot_id)`；
  缓存文件大小后台读 `cache_index_path()`（index.bin）的 metadata，按索引代数
  （`generation`）变化自动重读，渲染零 I/O。
- **入口**：顶栏第三个标签「诊断」（`Tab::Diag`），与磁盘清理标签同模式
  （toolbar + 内容分支 + 底部操作提示行）。
- **展示**：运行状态卡（阶段中文文案、错误红字、最近更新 message 含 MFT/USN
  回退原因、条目/目录数、内存占用、实时监听开关）；构建与缓存卡（索引来源、
  USN 回放确认状态与累计批次、上次构建耗时与时间、快照 id、缓存文件大小与
  路径）；索引目录列表。
- **操作**：「重建索引」（复用现有 `IndexStore::rebuild`，busy 时 loading/disabled）；
  「清空缓存」（后台删除 index.bin 快照文件——不影响内存中的索引，下次启动
  全量扫描；文件不存在按成功处理）。重建期间两按钮均禁用。

测试：GUI `diag_labels`（阶段/来源/USN 文案映射）；全部既有测试通过。

已知限制：来源为全局粒度（整个索引一个 `IndexSource`，非逐卷展示）；清空缓存
不自动触发重建（有专门的重建按钮）；缓存大小读取在切页或索引代数变化时触发，
重建进行中显示的可能是旧值。

## 后续待办设计要点

以下为总览表中未开工项的实现抓手，开工前按需细化。

### 14. 全局热键 + 托盘 + 开机自启（P2）

- **全局热键（已完成）**：`fs_platform::register_global_hotkey`（crates/platform/src/hotkey.rs）——
  独立线程 `RegisterHotKey(NULL, ...)` + `GetMessageW` 循环收 `WM_HOTKEY`，回调直接用
  Win32 `FindWindowW`（标题「文件搜索」）+ `ShowWindow` / `SetForegroundWindow` 切换主窗口，
  完全绕开 gpui 实体（无跨线程唤醒问题）。热键描述字符串（`ctrl+alt+f` 等）由
  `parse_hotkey` 解析（必须含修饰键，避免抢占普通按键）；设置面板可改，换键时向旧线程
  `PostThreadMessageW(WM_QUIT)` 自动注销重注册。`Config::hotkey` 持久化
  （默认 `ctrl+alt+f`，旧配置兼容回落默认值）。
- **开机自启（已完成）**：写 `HKCU\...\CurrentVersion\Run` 值 `FileSearch` = 当前 exe 路径；
  `Config::launch_on_startup` 持久化，设置面板开关，保存即时生效；启动时按配置同步
  （幂等自愈：配置为 false 时清理残留注册表值）。
- **托盘（已完成）**：`fs_platform::init_tray`（crates/platform/src/tray.rs）——独立线程注册
  窗口类 + 创建 message-only 隐藏窗口（不进任务栏）→ `Shell_NotifyIconW(NIM_ADD)`，
  图标取 exe 内嵌资源（build.rs `set_icon` 资源 id 1，`LoadImageW` 加载，失败回退系统图标）。
  左键单击 = 切换主窗口（与全局热键同一回调）；右键弹出菜单（`TrackPopupMenu` +
  `TPM_RETURNCMD`，弹出前 `SetForegroundWindow` 防菜单不消失）——「显示主窗口」直接
  Win32 show；「立即重建索引」「退出」经 `TrayAction` 回调 → channel → GUI UI ticker
  （200 ms tick 轮询 `try_recv`）在 gpui 上下文中执行（Quit 调 `cx.quit()`，
  `Context<T>` deref 到 `App`）。
- **关闭按钮最小化到托盘（已完成）**：`window.on_window_should_close`（gpui 平台层
  `should_close` 钩子）——回调返回 false 拦截 `WM_CLOSE`；「最小化到托盘」开启时隐藏
  窗口并拦截，进程常驻。运行时开关用全局 `AtomicBool`（回调拿不到实体访问），
  启动/保存设置时从 `Config::close_to_tray` 写入；设置面板开关即时生效。
  **默认开启**（旧配置缺字段回落 true）——托盘菜单「退出」始终可用。
- **单实例（已完成）**：`fs_platform::acquire_single_instance`——命名 mutex
  `Local\FileSearchSingleInstance`（同用户会话内互斥）；已有实例时
  `FindWindowW` 唤起其主窗口（`SW_RESTORE` + 前置）并返回 false，GUI `run()`
  直接 return（gpui 启动前退出，干净）。mutex 句柄不 CloseHandle，随进程清理。
  已知限制：Explorer 重启后托盘图标不自动恢复（未监听 `TaskbarCreated` 广播）。

### 15. GUI 体验小件（P2）

- **主题（已完成）**：设置面板「主题」循环按钮三态——深色 / 浅色 / 跟随系统
  （`ThemeChoice`，gui/src/lib.rs）；`Config::theme` 持久化（默认 dark，旧配置兼容）；
  "system" 在启动与保存时读注册表 `AppsUseLightTheme`（`fs_platform::apps_use_light_theme`，
  winreg）解析为 Light/Dark；保存设置后 `Theme::change` 即时生效。运行中不监听系统
  主题变化（不实时跟随，切系统主题后重开应用或重新保存设置生效）。
- **右键菜单扩展（已完成）**：结果行右键菜单从 3 项扩到 6 项——新增「用编辑器打开」
  （`ShellExecuteW` verb `edit`，无编辑关联时回退 `open` 默认程序）、「在终端中打开」
  （Windows Terminal `wt -d <父目录>` 优先，wt 不可用回退 `cmd /K cd /d`）、
  「复制文件名」（与复制路径同走剪贴板）。platform 层新增 `open_with_editor` /
  `open_terminal`（crates/platform/src/lib.rs）。
- **结果列自定义（已完成）**：结果行新增「大小」（右对齐，目录不显示）与「修改时间」
  （mtime=0 不显示）两列；设置面板新增「结果列显示」组——大小 / 修改时间 /
  路径（内容）三个开关，关闭路径列后名称占满整行。配置持久化于
  `Config.show_size_col / show_mtime_col / show_path_col`（`default_true`，
  旧配置回落三列全显）。

### 16. 拖出（OLE DoDragDrop）（P2，已完成）

- 结果行拖出到资源管理器复制文件（`crates/platform/src/drag_out.rs`，windows crate
  0.62 `implement` 宏实现 `IDataObject`（CF_HDROP，每次 `GetData` 分配副本）+
  `IDropSource`（Esc 取消 / 左键释放落盘 / 默认光标），`SHCreateStdEnumFmtEtc`
  枚举格式，`DoDragDrop` 在独立 STA 线程执行——模态循环不阻塞 gpui 主线程）。
  触发：结果行 `on_mouse_down` 启动监视线程（15ms 轮询 `GetAsyncKeyState` +
  `GetCursorPos`），左键保持按下且移动 ≥6px 进入拖放，直接释放静默退出——单击/
  双击语义不受影响。
- **必须真实资源管理器环境验证**（拖出复制、Esc 取消、与其他应用的拖放目标），
  自动化冒烟仅覆盖启动与单击回归。

### 17. 小项（P2/P3）

- **匹配高亮补全（已完成）**：父目录路径列高亮——`path_ranges` 把普通词条命中与
  `in:`/`path:` 目录前缀（lower 折叠字节对齐，前缀即命中区间）合并（`crates/core/src/query.rs`）；
  `py:` 拼音映射——`pinyin::map_range_to_name` 按首字母串生成规则（ASCII 字母原样、汉字
  1 首字母、其余丢弃）把拼音命中位置映射回原字符，search 时算好存入 `Hit::py_ranges`
  （内容搜索路径锁外无 index 为空），GUI 名称列经 `merge_highlight_ranges` 与字面命中取并集。
- **多路径拖入（已完成）**：`SearchQuery::under: Option<String>` 扩为
  `unders: Vec<String>`——多个 `in:` 词全部收集，路径过滤改任一目录命中即通过
  （OR，`is_under_dir` 辅助保持分隔符边界检查），`path_ranges` 高亮最长命中目录
  前缀（嵌套目录语义最准确）。GUI `handle_drop` 查询模式收集全部拖入路径的目录
  集合（文件取父目录，去重保序）组合为多个 `in:` 词；设置面板打开时本就追加全部
  路径，不变。
- **CLI watch 模式**：`fsearch watch "查询"` 常驻监听索引变化并增量输出
  （服务层实时索引已有基础）。
- **内容搜索缓存（已完成，B+C 方案）**：C——热文本 LRU（`crates/core/src/content.rs`
  `RawTextCache`，键 `(path, mtime, size)` 与磁盘 metadata 校验自然失效，字节总量
  64MB / 条目 256 双上限，命中免重复读盘，`raw_cache_stats()` 供观测）；B——
  content: 查询结果 LRU（`crates/service/src/service.rs` `query_cache`，键
  `(raw|fuzzy)` + 索引代数，install_index / apply_updates 递增代数即失效，
  容量 8 条、结果 >1000 hits 不缓存，MRU 头部插入）。首次查询无收益，重复查询
  从秒级降到毫秒级。

