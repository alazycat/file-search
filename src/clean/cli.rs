//! `fsearch clean` — the read-only disk cleanup analyser.

use std::path::PathBuf;
use std::time::Instant;

use crate::fast;
use crate::index::{self, BuildOptions, Index};
use crate::platform;

use super::{CleanReport, ScanOptions, report};

pub const USAGE: &str = "\
fsearch clean — 磁盘清理分析（只统计，不删除）

用法:
  fsearch clean [选项]

选项:
  -r, --root <路径>    要分析的磁盘或目录（可重复，默认 %SystemDrive%）
      --all-drives     分析所有固定磁盘
      --no-index       不建立索引，只扫描已知清理位置
      --no-junk        不扫描清理位置，只做索引分析
      --min <大小>     大文件阈值（默认 500mb）
      --top <数量>     每节显示多少条（默认 20）
      --depth <层级>   目录占用聚合层级（默认 2）
      --mft            强制使用 NTFS MFT（需要管理员权限，速度最快）
      --no-mft         强制使用目录遍历
          --delete-safe    按上面的清单清理「可安全清理」项（默认移到回收站）
      --include-review 连同「需确认」项一起清理（开发缓存等）
      --only <ids>     只清理指定 id（逗号分隔，见清单括号/JSON）
      --permanent      永久删除（不进回收站，不可恢复）
      --yes            确认执行（不加只打印预演）
      --json           输出 JSON（供 GUI/脚本使用）
  -h, --help           显示帮助

说明:
  * 本命令只读：测量大小、列清单，不会删除或修改任何文件。
  * 标记为「需管理员权限」的项请在管理员终端里运行以获取真实大小。
  * 「软件占用」= 安装目录实测大小 + 已知用户数据目录大小；
    索引未覆盖的磁盘会退回到注册表 EstimatedSize（显示为 ≈）。
";

struct Options {
    roots: Vec<PathBuf>,
    all_drives: bool,
    no_index: bool,
    no_junk: bool,
    force_mft: bool,
    no_mft: bool,
    json: bool,
    delete_safe: bool,
    include_review: bool,
    yes: bool,
    permanent: bool,
    only: Vec<String>,
    min_large: u64,
    top: usize,
    depth: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            all_drives: false,
            no_index: false,
            no_junk: false,
            force_mft: false,
            no_mft: false,
            json: false,
            delete_safe: false,
            include_review: false,
            yes: false,
            permanent: false,
            only: Vec::new(),
            min_large: 500 * 1024 * 1024,
            top: 20,
            depth: 2,
        }
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let opts = parse(args)?;
    let roots = resolve_roots(&opts);
    if roots.is_empty() {
        return Err("没有可分析的磁盘".to_string());
    }

    let started = Instant::now();
    let (index, note) = if opts.no_index {
        (Index::new(), "未建立".to_string())
    } else {
        build_index(&roots, &opts)?
    };

    let scan_opts = ScanOptions {
        roots: roots.clone(),
        min_large: opts.min_large,
        top: opts.top.max(1),
        depth: opts.depth.max(1),
        skip_junk: opts.no_junk,
    };
    let mut result: CleanReport = super::scan(&index, &scan_opts);
    result.index_note = note;
    result.elapsed_ms = started.elapsed().as_millis() as u64;

    if opts.json {
        println!(
            "{}",
            report::json(&result).map_err(|err| format!("JSON 序列化失败: {err}"))?
        );
    } else {
        print!("{}", report::text(&result));
    }

    if opts.delete_safe {
        if opts.no_junk {
            return Err("--delete-safe 需要扫描清理位置（去掉 --no-junk）".to_string());
        }
        run_delete(&result, &opts)?;
    }
    Ok(())
}

fn run_delete(result: &CleanReport, opts: &Options) -> Result<(), String> {
    use crate::util::human_size;

    let only = if opts.only.is_empty() {
        None
    } else {
        Some(opts.only.as_slice())
    };
    let plan = super::delete::plan(&result.junk, opts.include_review, only);
    if plan.is_empty() {
        println!(
            "
没有可清理的项目。"
        );
        for note in &plan.skipped {
            println!("  跳过: {note}");
        }
        return Ok(());
    }

    println!(
        "
== 清理计划 · 共 {} ==",
        human_size(plan.bytes)
    );
    for item in &plan.items {
        println!(
            "  {:>9}  {:<20} {}",
            human_size(item.bytes),
            item.name,
            item.paths.join(" ｜ ")
        );
    }
    for note in &plan.skipped {
        println!("  跳过: {note}");
    }

    if !opts.yes {
        println!(
            "
这是预演，不会删除任何文件。确认后加 --yes 执行（默认移到回收站；--permanent 永久删除）。"
        );
        return Ok(());
    }

    let mode = if opts.permanent {
        super::delete::DeleteMode::Permanent
    } else {
        super::delete::DeleteMode::Recycle
    };
    println!(
        "
正在清理（{}）…",
        if opts.permanent {
            "永久删除"
        } else {
            "移到回收站"
        }
    );
    let outcome = super::delete::execute(&plan, mode);
    println!(
        "完成：{} 个文件，{} 个目录，释放 {}；失败 {} 个",
        crate::util::thousands(outcome.files as usize),
        crate::util::thousands(outcome.dirs as usize),
        human_size(outcome.bytes),
        outcome.errors
    );
    if outcome.recycle_bin_emptied {
        println!("已清空回收站。");
    }
    for failure in &outcome.failures {
        println!("  ! {failure}");
    }
    if !opts.permanent && outcome.bytes > 0 {
        println!("提示：文件已移到回收站，清空回收站后磁盘空间才会真正释放。");
    }
    Ok(())
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-r" | "--root" => {
                opts.roots
                    .push(PathBuf::from(it.next().ok_or("--root 需要一个路径参数")?));
            }
            "--all-drives" => opts.all_drives = true,
            "--no-index" => opts.no_index = true,
            "--no-junk" => opts.no_junk = true,
            "--mft" => opts.force_mft = true,
            "--no-mft" => opts.no_mft = true,
            "--json" => opts.json = true,
            "--delete-safe" => opts.delete_safe = true,
            "--include-review" => opts.include_review = true,
            "--yes" => opts.yes = true,
            "--permanent" => opts.permanent = true,
            "--only" => {
                let value = it.next().ok_or("--only 需要 id 列表（逗号分隔）")?;
                opts.only = value
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "--min" | "--min-large" => {
                let value = it.next().ok_or("--min 需要一个大小参数")?;
                opts.min_large = parse_bytes(value)?;
            }
            "--top" => {
                let value = it.next().ok_or("--top 需要一个数字")?;
                opts.top = value.parse().map_err(|_| "--top 需要一个数字")?;
            }
            "--depth" => {
                let value = it.next().ok_or("--depth 需要一个数字")?;
                opts.depth = value.parse().map_err(|_| "--depth 需要一个数字")?;
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(opts)
}

fn resolve_roots(opts: &Options) -> Vec<PathBuf> {
    if !opts.roots.is_empty() {
        return opts.roots.clone();
    }
    if opts.all_drives {
        return platform::fixed_drives();
    }
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let mut root = drive;
    if !root.ends_with('\\') {
        root.push('\\');
    }
    vec![PathBuf::from(root)]
}

fn build_index(roots: &[PathBuf], opts: &Options) -> Result<(Index, String), String> {
    // Cleanup analysis wants everything, including the OS caches the search
    // index normally prunes.
    let build_opts = BuildOptions {
        skip_system_dirs: false,
        excludes: Vec::new(),
    };
    let mut last_report = 0usize;
    let mut progress = |count: usize| {
        if count >= last_report + 500_000 {
            last_report = count;
            eprintln!("  已索引 {} 项…", crate::util::thousands(count));
        }
    };

    let use_mft = !opts.no_mft && (opts.force_mft || platform::is_elevated());
    if use_mft {
        match fast::build_guarded(roots, &build_opts, &mut progress) {
            Ok(build) => return Ok((build.index, "MFT".to_string())),
            Err(err) => eprintln!("MFT 不可用（{err}），回退到目录遍历…"),
        }
    }
    eprintln!("正在建立索引（目录遍历，首次可能需要几秒）…");
    let (index, _stats) = index::build(roots, &build_opts, &mut progress);
    Ok((index, "目录遍历".to_string()))
}

/// `500mb`, `1.5gb`, `800k`, `123` (bytes).
pub fn parse_bytes(text: &str) -> Result<u64, String> {
    let text = text.trim().to_lowercase();
    let (number, multiplier) =
        if let Some(rest) = text.strip_suffix("tb").or_else(|| text.strip_suffix('t')) {
            (rest, 1024u64.pow(4))
        } else if let Some(rest) = text.strip_suffix("gb").or_else(|| text.strip_suffix('g')) {
            (rest, 1024u64.pow(3))
        } else if let Some(rest) = text.strip_suffix("mb").or_else(|| text.strip_suffix('m')) {
            (rest, 1024u64.pow(2))
        } else if let Some(rest) = text.strip_suffix("kb").or_else(|| text.strip_suffix('k')) {
            (rest, 1024)
        } else if let Some(rest) = text.strip_suffix('b') {
            (rest, 1)
        } else {
            (text.as_str(), 1)
        };
    let value: f64 = number
        .trim()
        .parse()
        .map_err(|_| format!("无法识别的大小: {text}"))?;
    if value < 0.0 {
        return Err("大小不能为负数".to_string());
    }
    Ok((value * multiplier as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_bytes("500mb").unwrap(), 500 * 1024 * 1024);
        assert_eq!(parse_bytes("1.5gb").unwrap(), 1_610_612_736);
        assert_eq!(parse_bytes("800k").unwrap(), 819_200);
        assert_eq!(parse_bytes("123").unwrap(), 123);
        assert!(parse_bytes("abc").is_err());
    }

    #[test]
    fn default_root_is_the_system_drive() {
        let opts = Options::default();
        let roots = resolve_roots(&opts);
        assert_eq!(roots.len(), 1);
        let text = roots[0].to_string_lossy();
        assert!(text.ends_with(":\\"), "{text}");
    }
}
