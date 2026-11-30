# 文件搜索（file-search）

Windows 11 上的快速本地文件搜索工具，纯 Rust 实现。Everything 风格：把全盘文件索引常驻内存，输入即出结果（100 万文件约 5–10 ms），修改文件系统后自动增量更新。

- **GUI**：`file-search.exe`（无控制台窗口，单 exe，无需运行时）
- **CLI**：`fsearch.exe`（脚本 / 命令行使用）

## 功能

- **NTFS MFT 快速索引**：以管理员身份运行时直接解析 `$MFT`，全盘百万文件约 1–2 秒（Everything 级）
- 普通权限自动回退到并行目录遍历（Windows 下用 `FindFirstFileW` 批量读取名称、大小、时间）
- 启动时用 USN 变更日志（`FSCTL_QUERY_USN_JOURNAL` + `FSCTL_READ_USN_JOURNAL`）判断磁盘是否变化：只增量读取日志并忽略本程序自己的缓存写入，无实质变化则直接跳过扫描
- 毫秒级搜索：内存索引 + `memchr` SIMD 子串匹配 + Rayon 并行
- 过滤器：`ext:`、`type:`、`size:`、`mtime:`、`in:`、`!排除`、`*`/`?` 通配符、模糊（子序列）匹配
- **正则匹配**：`re:模式` 大小写不敏感正则（`regex` 引擎，编译失败自动忽略并提示）
- **排序与分组**：`sort:score|name|size|mtime`（界面排序按钮 / CLI `--sort`）、结果按扩展名或
  父目录分组显示（界面分组按钮 / CLI `--group-by ext|dir`）
- **文件图标与匹配高亮**：结果行按扩展名显示分类图标（代码/图片/音视频/压缩/表格/文档等，
  Lucide 图标集）；文件名、父目录路径列与内容预览里的查询命中片段琥珀色加粗高亮
  （子串/正则/模糊/内容词/`in:` 目录前缀）；拼音命中（`py:` 前缀与自动通道）把拼音
  首字母位置映射回原字符高亮（如 `jdzj` 高亮「季度总结」）
- **多标签搜索**：`Ctrl+T` 新建独立搜索会话（各自查询/过滤/排序/分组/结果/选中位置），
  `Ctrl+W` 关闭、`Ctrl+Tab` 切换；索引更新后切回旧标签自动重跑
- **搜索历史与收藏**：非空搜索自动记录（最新在前、去重、上限 20 条，持久化），输入框
  聚焦或点工具栏「历史」按钮弹出下拉（`↑/↓` 选择、`Enter` 恢复执行、`Esc` 关闭）；
  历史条目可钉住为收藏（上限 9 条），`Ctrl+1..9` 一键恢复对应收藏查询
- **预览面板**：工具栏「预览」按钮开关（记忆到配置），结果区右侧可拖分隔条调宽
  （列宽同样持久化，重启恢复）；显示元数据（路径/大小/修改时间/类型）、文本文件前
  64 KB（与内容搜索同一套 UTF-8/UTF-16/GBK 解码）、图片文件直接渲染；选择变化时
  后台异步读取
- **拖放**：从资源管理器拖文件/文件夹进窗口 → 自动生成 `in:` 查询词（文件取其父目录），
  替换原有 `in:` 词；设置面板打开时拖入则把路径追加进「索引目录」
- **内容搜索**：`content:词` / `grep:词` 逐文件读内容匹配（UTF-8 / UTF-16 / GBK，二进制跳过），
  返回命中行预览；受预算限制（单文件 ≤4MB、总读取 ≤256MB 或 5 秒），超限标记「可能不完整」
- 实时监听：新建 / 删除 / 重命名后自动更新索引，无需重扫
- 索引缓存：首次扫描写全量快照（zstd），之后每次变更只追加增量块，下次启动「快照 + 增量」秒开
- Windows 11 风格深色界面，中文字体（Segoe UI + 微软雅黑回退）
- 键盘操作、右键菜单（打开 / 打开所在文件夹 / 用编辑器打开 / 在终端中打开 /
  复制路径 / 复制文件名）
- 结果行大小 / 修改时间 / 路径列显隐开关（设置面板，持久化）
- 拖入文件 / 文件夹即查：多路径组合为多目录 OR 过滤（`in:` 词）
- 结果行拖出到资源管理器复制（OLE DoDragDrop，CF_HDROP）
- 内容搜索双缓存：查询结果 LRU + 热文本 LRU（重复查询毫秒级返回）
- 设置面板：索引目录、排除目录、跳过系统缓存目录、结果上限、主题
  （深色 / 浅色 / 跟随系统，保存后即时生效并持久化）、全局热键、开机自启
- 全局热键（默认 `Ctrl+Alt+F`，设置面板可改）呼出 / 隐藏主窗口；开机自启（HKCU Run 键）
- **系统托盘**：常驻图标，左键呼出/隐藏主窗口，右键菜单（显示主窗口 / 立即重建索引 /
  退出）；关闭按钮默认最小化到托盘（设置可改回直接退出）；单实例运行
  （重复启动唤起已有窗口）
- **磁盘清理分析**（`fsearch clean` / 界面「磁盘清理」标签）：已知垃圾位置、大文件、目录占用、
  每个软件的实测安装 + 数据占用；只统计不删除，确认后默认移入回收站
- **索引诊断页**（界面「诊断」标签）：索引阶段/来源（MFT 快扫 / 目录遍历 / 混合）、条目与
  目录数、内存占用、USN 回放状态、构建耗时与时间、快照 id、缓存文件大小；一键重建索引、
  清空缓存（只删快照文件，下次启动全量扫描）

## 构建

要求：Rust 1.85+（edition 2024）、MSVC 工具链、Windows 10/11。

```bash
cargo build --release
```

产物：

| 文件 | 说明 |
| --- | --- |
| `target/release/file-search.exe` | 图形界面 |
| `target/release/fsearch.exe` | 命令行 |

也可以 `cargo install --path .` 安装两个可执行文件。

## 使用

双击 `file-search.exe`。首次启动会扫描配置的磁盘（默认所有固定磁盘），扫描期间就可以搜索已索引到的部分。

### 索引方式：MFT / 目录遍历

| 运行方式 | 索引机制 | 1M 文件耗时 |
| --- | --- | --- |
| **以管理员身份运行** | 解析 NTFS `$MFT`（记录自带名称/父目录/大小/时间） | 约 1–2 s |
| 普通权限 | 目录遍历（`FindFirstFileW` 批量枚举） | 约 10 s |

管理员模式下，启动流程是：

1. 读取上次的索引快照（zstd 解压，百万文件约 0.3–0.5 s，立即可搜）
2. 读取每个卷的 USN Journal 增量：
   - 没有新记录（或只有本程序写缓存/配置产生的记录）→ **完全跳过扫描**
   - 有少量变更 → **增量回放**：索引里每条目都保存了 NTFS 文件引用（FRN），
     按变更过的 FRN 重新读一次 `$MFT` 记录，得到当前路径/大小/时间后原地增删改；
     目录改名会把整个子树 rebase 到新路径。实测 3.3M 条目约 0.3–0.5 s
   - 日志被截断、JournalID 变化、增量超过 10 万条、或记录读不出来 → 回退全量解析
   - 回放结果只追加到 `index.delta`（几 KB），不再重写几十 MB 的全量快照
3. 全量解析时重新读取 `$MFT`（1–2 s）并原子替换索引

程序界面顶部会在普通权限下提示「以管理员身份重启」，点击后弹出 UAC 并重启进程；
也可以在「设置」里开关 `使用 NTFS MFT 快速索引`。如果 MFT 打开失败（非 NTFS 卷、权限不足等），会自动回退到目录遍历，并在状态栏说明原因。

快照采用「全量基座 + 增量日志」两层结构（`crates/core/src/store.rs`）：

- 基座 `index.bin`：zstd 压缩的完整快照，带 `snapshot_id`；写新基座后自动删除旧增量。
- 增量 `index.delta`：追加式的块日志，每块包含 `base snapshot_id`、新的 USN 标记和一组
  `Upsert`（路径/大小/时间/FRN）与 `DeletePrefix`（目录删除/改名）。块带长度与 zstd 校验，
  读取时遇到半截或损坏的块就停止并截断到最后一个完整块。
- 启动加载：读基座 → 依次应用匹配 `snapshot_id` 的增量块（不匹配的旧块直接忽略）。
- 增量超过 8 MB、单次变更超过 5 万条、或索引没有基座时，自动改写成新的全量基座并清空增量。
- 增量保存的代价只和「改了多少」有关：几个文件的增删改 = 几 KB 追加写。

启动时的 USN 增量回放：

- 快照为每个条目保存 `FRN = 记录号 | 序号 << 48`，并保存每个卷的 `(JournalID, NextUsn)`。
- 有变更时只处理日志里出现过的 FRN：从 `$MFT` 读回该记录 → 解析当前完整路径 → 新增/改名/删除/更新。
- 目录改名（USN 只为目录本身发一条记录）会用「前缀重写」把子树一起搬到新路径。
- 所有 MFT 读取在修改索引之前完成：读失败就整轮回退全量扫描，不会留下半更新的索引。
- 增量日志超过 10 万条、日志回绕、JournalID 变化时同样回退全量解析。

MFT 路径的健壮性（决定快速索引是否真的可用）：

- **`$ATTRIBUTE_LIST` 拆分**：磁盘很大时 `$MFT` 自己的 `$DATA` 会被拆到多个扩展记录里。
  程序会解析记录 0 的 `$ATTRIBUTE_LIST (0x20)`（常驻或非常驻），按 `lowest_vcn` 顺序读出
  扩展记录并合并各段 runlist，而不是看到覆盖不足就回退。
- **坏卷/边界**：扇区、簇、记录大小必须是合理范围内的 2 的幂；`MftValidDataLength` 不能超过
  卷大小并按记录对齐（多余尾部截断）；MFT 起始簇必须在卷内；记录 0 签名必须是 `FILE`，否则
  尝试 `$MFTMirr`。
- **runlist 校验**：必须从 VCN 0 开始、无缺口/重叠；读取时跳过损坏记录，路径异常（>32 KB 或
  >512 层）的记录直接丢弃；整卷记录大量损坏时返回错误并提示 `chkdsk`，由上层回退目录遍历。
- `fsearch --diag` 会打印实际使用的形态：`连续` / `N 段数据运行` / `$ATTRIBUTE_LIST 拆分` /
  `记录 0 来自 $MFTMirr` / `尾部截断 N 字节`。

| 快捷键 | 动作 |
| --- | --- |
| `↑` / `↓`、`PgUp` / `PgDn` | 移动选择 |
| `Enter` | 打开选中项（文件夹在资源管理器中打开） |
| `Ctrl+Enter` | 在资源管理器中定位 |
| `Ctrl+F` | 聚焦搜索框 |
| `Esc` | 清空搜索词 / 关闭历史下拉 / 关闭设置 |
| `Ctrl+T` / `Ctrl+W` | 新建 / 关闭搜索标签 |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | 切换到下一个 / 上一个搜索标签 |
| `Ctrl+1..9` | 恢复第 N 条收藏查询 |
| `Ctrl+Alt+F`（全局热键，可配置） | 在任何应用中呼出 / 隐藏主窗口 |

| 查询语法 | 含义 |
| --- | --- |
| `report` | 路径任意位置包含 `report`（大小写不敏感），按相关度排序 |
| `ext:rs,py` | 只要 `.rs` / `.py` 文件 |
| `type:dir`、`type:file` | 只要目录 / 文件（也可用界面上的分段按钮） |
| `size:>10mb`、`size:<200k`、`size:1mb..2gb` | 大小过滤（支持 `> >= < <= =` 和区间） |
| `mtime:>7d`、`mtime:<2024-01-01`、`mtime:2024-01..2024-06`、`mtime:today` | 修改时间过滤：相对单位 `d`/`h`/`w`/`mo`(30 天)/`y`(365 天，支持小数)；绝对日期 `YYYY[-MM[-DD]]`（本地时区，`/` 分隔亦可）；区间终止端整个时段含入；`=` 整个命名时段；裸值 = 自该时刻起 |
| `re:模式` | **正则匹配**文件名与路径（`re:report_\d{4}`），大小写不敏感；与 glob/fuzzy 通道并列打分（文件名命中 > 路径组件 > 全路径）；无效模式被丢弃并在界面/命令行提示 |
| `sort:mtime` | 结果排序：`score`（默认相关度）/`name`/`size`/`mtime`；自然方向为 score/size/mtime 降序、name 升序，`-` 前缀反向（`sort:-name`）。界面排序按钮选中后再点可切换升降序 |
| `in:D:\code`、`path:D:\code` | 限定目录（含空格路径可用引号：`in:"D:\My Files"`；把文件/文件夹从资源管理器拖进窗口也会自动生成该词） |
| `content:词`、`grep:词` | **按文件内容搜索**：读文件内容匹配（大小写不敏感），结果显示首个命中行（行号 + 文本）。多个 `content:` 词之间是「与」。可与文件名词 / `ext:` / `size:` / `in:` 组合；不带任何其他条件时全库扫描（受预算限制，见下） |
| `!node_modules` | 排除路径中包含该词的项 |
| `*.log`、`report?.docx` | glob 通配符 |
| `模糊匹配` 开关 | 子序列匹配，如 `rprt` 命中 `report` |
| 分组显示 | 界面「分组」按钮循环 无 → 扩展名 → 目录；CLI `--group-by ext|dir` 按组输出（组按 key 排序，组内保持当前排序；`--json` 下忽略） |
| `content:"hello world"` | 带引号的**多词短语**整体匹配（引号内空格不切分词；`in:` 带空格路径同理） |

多个关键词是「与」关系；路径中的 `/` 会自动当作 `\`。

配置文件：`%APPDATA%\file-search\config.json`
索引缓存：`%LOCALAPPDATA%\file-search\index.bin`

## 命令行

```bash
# 搜索（默认所有固定磁盘，使用缓存）
fsearch "Cargo.toml" ext:toml --limit 20

# 只搜某个目录，显示大小/时间/类型
fsearch -r "D:\work" report --stats --limit 10

# 忽略缓存重新扫描，JSON 输出
fsearch --refresh --json ext:log size:>100mb

# 正则 / 时间过滤 / 排序 / 分组
fsearch "re:report_\d{4}" --limit 20
fsearch mtime:>7d size:>10mb --sort mtime
fsearch "*.md" --group-by dir --sort -size

# 强制管理员模式（MFT）/ 强制普通模式
fsearch --mft ext:log
fsearch --no-mft report

# 诊断：是否管理员、各卷 NTFS/MFT/USN 状态、MFT 记录数
fsearch --diag

fsearch --help
```

## 磁盘清理（C 盘瘦身）

`fsearch clean` 复用同一份内存索引，几秒内给出四类结果：

1. **可清理项**：用户/Windows 临时文件、Windows 更新缓存、浏览器缓存（Edge/Chrome/Brave/Firefox）、
   商店缓存、崩溃转储、回收站，以及开发工具缓存（Cargo/npm/pip/NuGet/Gradle/Maven/Go/JetBrains）、
   UWP 缓存、缩略图缓存等，共 30+ 条规则。
2. **大文件**：索引中 ≥ 阈值的文件（默认 500 MB）。
3. **目录占用 / 用户数据**：按 `C:\Windows`、`C:\Users\jin`、`AppData\Local\...` 聚合。
4. **软件占用**：读取卸载注册表（HKLM 64/32 位 + HKCU）的安装位置，用索引实测目录大小；
   再按已知映射（VS Code、Chrome/Edge、Docker、微信、QQ、WPS、Teams…）加上用户数据目录。
   索引未覆盖的盘回退到注册表 `EstimatedSize`，显示为 `≈`。

每条规则都带**安全等级**，决定它能否被自动清理：

| 等级 | 含义 | 示例 |
| --- | --- | --- |
| 可安全清理 | 会自动重建，删了不影响使用 | 临时文件、更新缓存、浏览器缓存、回收站 |
| 需确认 | 可重新生成但要花时间/流量 | Cargo/npm/pip 缓存、缩略图、预读取、UWP 缓存 |
| 谨慎操作 | 含用户数据或系统必需 | hiberfil/pagefile、微信/QQ 文件、Docker 数据、Windows.old |

```bash
# 只统计（默认，不删除）
fsearch clean
fsearch clean --json --top 30 --min 1gb

# 管理员终端：用 MFT 建索引（1–2 秒）+ 统计 Windows 目录
fsearch clean --mft

# 预演清理「可安全清理」项（仍然不删除）
fsearch clean --delete-safe

# 真正执行：移到回收站（默认）
fsearch clean --delete-safe --yes
# 连同开发缓存一起清理，且永久删除
fsearch clean --delete-safe --include-review --permanent --yes
# 只清空回收站
fsearch clean --delete-safe --only recycle_bin --yes
```

安全设计：

- **只删规则目录里的内容**，从不删除规则根目录本身；不跟随 junction/符号链接（避免跨盘重复计算或误删）。
- 计划阶段就拒绝受保护路径（磁盘根、`%WINDIR%`、`%USERPROFILE%`、桌面/文档/下载/图片、
  `Program Files`、`ProgramData` 等）；「谨慎操作」项永不自动清理。
- 默认 `--yes` 之前只打印预演；默认移入回收站，`--permanent` 才不可恢复。
- 界面里同样只有勾选项会被清理，并有二次确认弹窗。

## 实测性能

本机（1,025,352 个条目，C: 盘）：

| 项目 | 数值 |
| --- | --- |
| 目录遍历全盘冷扫描（普通权限） | 10.9 s（291 个权限错误被跳过） |
| MFT 解析吞吐（11,660 条样本，含路径还原/过滤/建索引） | 13.5 ms ≈ **0.86 M 条/秒** |
| MFT 全盘（1M 条，估算） | 约 1.2 s 解析 + 顺序读取 `$MFT`（多卷并行，1–2 s 量级） |
| 目录热遍历（229k 条目） | 0.23 s |
| 1M 条目查询 | 6–10 ms |
| 索引常驻内存 | 约 178 MB / 1M 条目（232k 条目实测 40.8 MB） |
| 缓存文件（zstd） | 232k 条目实测 3.4 MB；1M 条目约 15 MB |

MFT 路径使用 [`mft`](https://github.com/omerbenamram/mft)（MIT/Apache-2.0）解析 `$FILE_NAME`
属性；父目录链还原、路径缓存、记录修复（fixup）都由该库处理。测试夹具见
`tests/fixtures/README.md`。

索引结构说明：只存一份原始大小写路径 + 一份**文件名**的小写副本；路径匹配在查询时做 ASCII 大小写折叠
（`memchr2` + `eq_ignore_ascii_case`），因此不再需要整条路径的小写副本，内存比旧版下降约 30–35%。
快照用 zstd 压缩（路径文本压缩比很高，实测 ~10×），磁盘占用和启动 I/O 都明显下降。

## 架构

Workspace 布局（参考 codex-rs 的分层风格：按领域拆 crate、依赖单向、薄二进制入口、
`[workspace.dependencies]` 集中管理版本）：

```
crates/
├── util/       file-search-util      数字/大小/时间本地化格式化
├── platform/   file-search-platform  Windows API：固定磁盘、ShellExecuteW、UAC 提权、资源管理器定位
├── core/       file-search-core      索引引擎（lib: fs_core）
│   ├── index     内存索引：路径 arena + 条目数组 + 并行目录遍历
│   ├── fast      NTFS MFT 快速索引、卷信息 ioctl、USN 新鲜度校验
│   ├── usn       USN 日志读取（V2/V3 记录解析、FRN、缓存写入识别）
│   ├── query     查询解析（含 re:/mtime:/sort:）、过滤、并行匹配、打分与多键排序；内容搜索两阶段（metadata_pass / content_pass）
│   ├── content   内容匹配：预算（字节/时间）、编码解码（UTF-8/UTF-16 BOM/GBK）、二进制跳过、命中行提取
│   ├── store     配置、zstd 快照（v6：FRN/USN 标记）与增量日志（base + delta）
│   └── pinyin    拼音首字母生成
├── service/    file-search-service   编排层（lib: fs_service）：后台扫描/缓存安装/重建调度；
│                                     watch=notify 监听 + 350ms 批量去抖。repaint 通过
│                                     RepaintFn 回调注入，编排层不依赖 GUI 框架
├── clean/      file-search-clean     磁盘清理：junk 规则、目录测量、大文件/目录聚合、软件占用、安全删除
├── gui/        file-search-gui       gpui-kit 界面（bin: file-search；GPUI GPU 渲染 +
│                                     GPUI Component 组件库，Windows 图标经 build.rs 嵌入 exe 资源）
└── cli/        file-search-cli       命令行入口（bin: fsearch）
```

依赖方向：util/platform ← core ← service ← gui/cli；clean 只依赖 core/util/platform。
二进制入口极薄：gui 的 main 仅 6 行，cli 只做参数解析与调度。

数据流（管理员模式）：

```
启动 → 读快照（立即可搜） → 查 USN Journal ──无变化──→ 直接就绪，零扫描
                                   │
                                有变化
                                   ↓
                         解析 $MFT（1–2 s）→ 原子换入 → 写快照 → 启动监听
                                                                      │
                                                            文件事件批量应用
```

MFT 关键实现（`crates/core/src/fast.rs`）：

- **直接读原始卷**：Windows 即使对管理员也拒绝按名字打开 `C:\$MFT`（access denied），所以用 `\\.\C:` 卷句柄读取
- 先读 `$MFT` 记录 0，解析其 `$DATA` 属性的数据运行（data runs）得到 MFT 的分段布局；再实现一个 `Read + Seek` 的 `MftStream` 按逻辑偏移映射到卷偏移
- `FSCTL_GET_NTFS_VOLUME_DATA` 取 `MftValidDataLength`/簇大小/扇区大小/MFT 起始 LCN，避免读到预分配的空洞
- 顺序遍历用 1 MiB 预读缓存；父目录随机记录只做小范围精确读取，避免随机 seek 触发整块重读
- 多卷并行解析（rayon），扫描完成一个卷就合并一个，避免多卷同时建索引导致内存峰值翻倍
- 顺序读取 `$MFT`，逐条解析（1 MiB 读缓冲，父目录路径用 LRU 缓存还原）
- `FSCTL_QUERY_USN_JOURNAL` 在扫描前采样 `(JournalID, NextUsn)`；扫描期间任何变更都会让下次启动重新扫描，避免缓存漏项
- `FSCTL_READ_USN_JOURNAL` 在下次启动读取增量；`%LOCALAPPDATA%`/`%APPDATA%` 下本程序目录产生的 USN 记录会被忽略（否则写缓存本身就会让标记失效）
- 快照 v3 保存索引来源（MFT/遍历/混合）和每卷 USN 标记

搜索流程：解析查询 → 按 8K 条目并行分块扫描（先做 kind/ext/size/mtime/路径前缀等廉价过滤）→
匹配打分 → 每块按 `sort:` 键保留 Top-N（默认相关度分数，键相同按相关度兜底）→ 合并排序
（文件名命中 > 前缀 > 子串 > 仅路径命中，浅路径优先）。

内容搜索（`content:`）走两阶段：`metadata_pass` 在索引读锁内完成名称/元数据筛选与打分
（目录与超 4MB 的文件直接排除；候选按相关性排序，纯内容查询按大小升序，上限 5 万个）→
`content_pass` 在锁外 rayon 并行读文件：逐个解码（UTF-8 BOM / UTF-16LE/BE BOM / 有效 UTF-8 /
GBK 回退，前 8KB 含 NUL 视为二进制跳过）后用 SIMD 大小写折叠匹配全部内容词（与关系），
产出首个命中行（行号 + 围绕命中位置的窗口预览）。全局预算：总读取 256MB 或 5 秒，超限即停
并标记 `content_truncated`（GUI/CLI 给出「结果可能不完整」提示）。GUI 侧内容搜索在后台线程
执行，期间显示「正在搜索文件内容」，完成后按查询签名回填结果（过期结果自动丢弃）。

删除采用批量 tombstone + 定期压缩；监听事件按批合并，一次 O(n) 遍历处理全部删除。

测试：

```bash
cargo test        # 单元测试 + 索引/监听/缓存集成测试
cargo clippy --all-targets
```

## 已知限制 / 后续方向

完整的优先级、估算与验收指标见 [`docs/roadmap.md`](docs/roadmap.md)。

- 文件名匹配使用 Unicode 简单小写映射；**目录路径**的匹配只折叠 ASCII 大小写（中日韩文字无大小写，不受影响；带重音/西里尔字母的目录名仅精确匹配）。
- 内容搜索：无 BOM 的 UTF-16 文件会被当作二进制跳过（NUL 启发式，与 ripgrep 行为一致）；GBK 解码对「无效 UTF-8」的文件是尽力而为（混合编码的损坏文件可能出现乱码匹配）。
- 内存进一步压缩需要把「完整路径」改为「父目录 id + 文件名」的内部结构（Everything 式），属于较大的查询/快照改造，尚未实现（见 roadmap）。
- MFT 索引需要管理员权限；普通权限仍可用，只是走目录遍历。
- USN 目前用于「磁盘是否变化」的快速校验以及读取增量，但还没有做增量回放：检测到变化后仍会重新解析 MFT（1–2 s），而不是毫秒级补差。后续可利用 `usn::UsnRecord` 的 FRN 做真正的增量更新。
- 扫描期间发生的文件变更会让下次启动重新扫描（保守策略，避免漏项）。
- 卷的 USN Journal 若被禁用、被截断，或包含无法解析的记录，则无法跳过扫描（仍可用 MFT 全量解析）。
- `$MFT` 里同一文件可能有多个硬链接名，当前只索引解析器选出的主文件名。
- 文件大小/时间取自 `$FILE_NAME` 属性（Windows 在关闭/重命名时更新），刚写入尚未刷新的文件可能显示旧值；下一次扫描会校正。
- 匹配高亮覆盖文件名与内容预览；父目录路径列不高亮，`py:` 拼音命中不做高亮。
- 预览面板：文本预览上限 64 KB（截断处可能出现乱码字符），不显示行号；目录只显示元数据；
  svg 不做图片渲染（按二进制提示）；拖出到资源管理器（OLE 拖出）未实现，仅支持拖入。
- 搜索标签数量无上限；标签过多时超出宽度的部分会被裁剪（可关闭旧标签腾出空间）。
- 磁盘清理的软件清单来自卸载注册表：UWP/商店应用的安装条目不在其中（其数据目录会出现在用户数据里）；
  部分程序缺少 `EstimatedSize` 时只能显示 `0 B` 或 `≈`。
- 「软件数据」是启发式匹配（安装目录同名 + 常见应用映射），可能漏掉或低估；微信/QQ 等含聊天的目录
  标记为谨慎项，只统计不清理。
- 未包含 WinSxS 组件清理（需 `DISM /Online /Cleanup-Image /StartComponentCleanup`）、系统还原点（VSS）、
  `cleanmgr` 的「以前的 Windows 安装」等项目；这些需要管理员/专用接口，后续可做成「调用系统工具」。
- 300 万条索引常驻内存约 600 MB（原始路径 + 小写文件名 + 32 B 元数据/条 + 哈希表）；快照 zstd 压缩后约 60–100 MB。

## 验证 MFT 路径

MFT 需要管理员权限，普通终端里会显示「拒绝访问（os error 5）」。用管理员终端执行：

```powershell
# 查看卷/MFT/USN 是否可读，以及 MFT 记录数
.\target\release\fsearch.exe --diag

# 强制 MFT 建索引并计时（应明显快于目录遍历）
.\target\release\fsearch.exe --mft --refresh --stats --limit 5 "Cargo.toml"
```

GUI 里也可以点击顶部的「以管理员身份重启」，或右键 exe →「以管理员身份运行」。

## License

MIT
