//! `fsearch` — command-line front end (handy for scripts and for checking the
//! index without a GUI).

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Instant;

use fs_core::fast;
use fs_core::index::{self, BuildOptions, IndexSource};
use fs_core::query::{self, Hit, Kind};
use fs_core::store;
use fs_util as util;

const USAGE: &str = "\
fsearch — 快速文件搜索 (Windows)

用法:
  fsearch [选项] <关键词...>

关键词与过滤器:
  ext:rs,py        只匹配指定扩展名
  type:file        只匹配文件        type:dir      只匹配目录
  size:>10mb       大小过滤 (支持 >,<,>=,<=,=, 以及 1mb..2gb)
  mtime:>7d        修改时间过滤（相对 7d/12h/2w/1mo/1y，绝对 2024-01-01，
                   today，区间 2024-01..2024-06；>=/<= 含端点）
  re:模式          正则匹配文件名/路径（如 re:report_\\d{4}；大小写不敏感）
  sort:mtime       结果排序 (score/name/size/mtime，- 前缀反向，如 sort:-mtime)
  in:D:\\work      限定目录        !word        排除包含 word 的路径
  content:词       按文件内容搜索（同 grep:；UTF-8/UTF-16/GBK，二进制跳过；
                   受预算限制：单文件 ≤4MB、总读取 ≤256MB 或 5 秒）
  *.rs             glob 通配符

选项:
  -r, --root <路径>    索引根目录 (可重复，默认使用配置/所有固定磁盘)
  -n, --limit <数量>   最多输出多少条 (默认 50)
  -f, --fuzzy          模糊匹配 (子序列)
      --dir            只输出目录
      --file           只输出文件
      --sort <方式>    同 sort: token (如 --sort -mtime)
      --group-by <键>  按扩展名(ext)/父目录(dir)分组输出 (--json 下忽略)
      --refresh        忽略缓存，重新扫描
      --no-cache       不读写索引缓存
      --mft            强制使用 NTFS MFT 快速索引（需管理员权限）
      --no-mft         强制使用目录遍历（无需管理员权限）
      --diag           打印 MFT / USN / 权限诊断信息后退出
      --json           以 JSON 输出
      --stats          输出索引统计
  -h, --help           显示帮助

磁盘清理:
  fsearch clean        分析 C 盘可清理项 / 大文件 / 软件占用（只统计，不删除）
  fsearch clean -h     查看清理选项
";

struct Args {
    roots: Vec<String>,
    limit: usize,
    fuzzy: bool,
    kind: Option<Kind>,
    sort: Option<String>,
    group_by: Option<String>,
    refresh: bool,
    no_cache: bool,
    force_mft: bool,
    no_mft: bool,
    diag: bool,
    json: bool,
    stats: bool,
    words: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        roots: Vec::new(),
        limit: 50,
        fuzzy: false,
        kind: None,
        sort: None,
        group_by: None,
        refresh: false,
        no_cache: false,
        force_mft: false,
        no_mft: false,
        diag: false,
        json: false,
        stats: false,
        words: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-r" | "--root" => {
                args.roots.push(it.next().ok_or("--root 需要一个路径参数")?);
            }
            "-n" | "--limit" => {
                args.limit = it
                    .next()
                    .ok_or("--limit 需要一个数字")?
                    .parse()
                    .map_err(|_| "--limit 参数不是数字")?;
            }
            "-f" | "--fuzzy" => args.fuzzy = true,
            "--dir" => args.kind = Some(Kind::Dir),
            "--file" => args.kind = Some(Kind::File),
            "--sort" => {
                args.sort = Some(it.next().ok_or("--sort 需要一个排序方式参数")?);
            }
            "--group-by" => {
                args.group_by = Some(it.next().ok_or("--group-by 需要 ext 或 dir")?);
            }
            "--refresh" => args.refresh = true,
            "--no-cache" => args.no_cache = true,
            "--mft" => args.force_mft = true,
            "--no-mft" => args.no_mft = true,
            "--diag" => args.diag = true,
            "--json" => args.json = true,
            "--stats" => args.stats = true,
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("未知选项: {other}"));
            }
            other => args.words.push(other.to_string()),
        }
    }
    Ok(args)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("错误: {err}");
            ExitCode::from(2)
        }
    }
}

fn print_hit(hit: &Hit, stats: bool) {
    if stats {
        println!(
            "{}\t{}\t{}\t{}",
            util::human_size(hit.size),
            util::format_unix_time(hit.mtime),
            if hit.is_dir { "DIR " } else { "FILE" },
            hit.path
        );
    } else {
        println!("{}", hit.path);
    }
    if let Some(line) = &hit.line {
        println!("    行{}: {}", line.no, line.text);
    }
}

/// 分组 key：文件取小写扩展名（无扩展名给占位名），目录单独一组。
fn group_ext_key(hit: &Hit) -> String {
    if hit.is_dir {
        return "(目录)".into();
    }
    match hit.name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => "(无扩展名)".into(),
    }
}

fn run() -> Result<ExitCode, String> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() >= 2 && argv[1] == "clean" {
        return fs_clean::cli::run(&argv[2..]).map(|()| ExitCode::SUCCESS);
    }
    let args = parse_args()?;
    if args.diag {
        for line in fast::diagnose() {
            println!("{line}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    if args.words.is_empty() {
        print!("{USAGE}");
        return Ok(ExitCode::from(2));
    }

    let config = store::Config::load();
    let roots: Vec<std::path::PathBuf> = if args.roots.is_empty() {
        config.root_paths()
    } else {
        args.roots.iter().map(std::path::PathBuf::from).collect()
    };
    if roots.is_empty() {
        return Err("没有可用的搜索目录，请用 --root 指定".into());
    }

    let use_fast = !args.no_mft && (args.force_mft || (config.use_mft && fast::available()));
    if args.force_mft && !fast::available() {
        return Err("--mft 需要管理员权限（请以管理员身份运行终端）".into());
    }
    if use_fast {
        eprintln!("索引方式: NTFS MFT（管理员模式）");
    }

    let cache_path = store::cache_index_path();
    let mut index: Option<index::Index> = None;
    if !args.refresh && !args.no_cache && config.use_cache {
        match store::load_snapshot(&cache_path) {
            Ok(cached) if store::snapshot_matches(&cached, &roots) && !cached.is_empty() => {
                let mut cached = cached;
                // With MFT available and a cached MFT index, apply the USN delta
                // instead of rebuilding; otherwise report whether the cache is
                // still trustworthy.
                let fresh = if use_fast
                    && cached.source == IndexSource::Mft
                    && !cached.journal.is_empty()
                {
                    let opts = BuildOptions {
                        skip_system_dirs: config.skip_system_dirs,
                        excludes: config.excludes.clone(),
                    };
                    match fast::usn_sync(&mut cached, &opts) {
                        Ok(_) => true,
                        Err(reason) => {
                            eprintln!("USN 增量不可用（{reason}），将重新扫描");
                            false
                        }
                    }
                } else {
                    !use_fast
                };
                if fresh {
                    eprintln!("使用索引缓存: {} 项", util::thousands(cached.len()));
                    index = Some(cached);
                }
            }
            _ => {}
        }
    }

    let index = match index {
        Some(index) => index,
        None => {
            let started = Instant::now();
            let opts = BuildOptions {
                skip_system_dirs: config.skip_system_dirs,
                excludes: config.excludes.clone(),
            };
            let mut fallback: Option<String> = None;
            let (built, stats) = if use_fast {
                match fast::build_guarded(&roots, &opts, &mut |_| {}) {
                    Ok(fast_build) => (fast_build.index, fast_build.stats),
                    Err(err) => {
                        fallback = Some(err);
                        index::build(&roots, &opts, &mut |_| {})
                    }
                }
            } else {
                index::build(&roots, &opts, &mut |_| {})
            };
            let via_mft = built.source == IndexSource::Mft;
            eprintln!(
                "扫描完成: {} 项 ({} 个目录), {} 耗时 {:.2}s{}",
                util::thousands(built.len()),
                util::thousands(stats.dirs),
                if via_mft { "MFT" } else { "目录遍历" },
                started.elapsed().as_secs_f64(),
                if stats.errors > 0 {
                    format!(", {} 个错误", stats.errors)
                } else {
                    String::new()
                }
            );
            if let Some(err) = fallback {
                eprintln!("MFT 不可用，已回退目录遍历: {err}");
            }
            if !args.no_cache && config.use_cache {
                let mut built = built;
                let id = store::new_snapshot_id();
                built.set_snapshot_id(id);
                match store::save_index(&built, &cache_path, id) {
                    Ok(()) => eprintln!("索引已缓存: {}", cache_path.display()),
                    Err(err) => eprintln!("缓存写入失败: {err}"),
                }
                built
            } else {
                built
            }
        }
    };

    let mut q = query::parse(&args.words.join(" "), args.fuzzy);
    q.limit = args.limit;
    if let Some(kind) = args.kind {
        q.kind = kind;
    }
    // --sort 覆盖查询里的 sort: token（与 kind 覆盖同语义）。
    if let Some(sort) = &args.sort {
        match query::parse_sort(sort) {
            Some(spec) => q.sort = spec,
            None => {
                return Err(
                    "--sort 仅支持 score/name/size/mtime（可加 - 前缀反向，如 -mtime）".into(),
                );
            }
        }
    }
    if let Some(gb) = &args.group_by
        && gb != "ext"
        && gb != "dir"
    {
        return Err("--group-by 仅支持 ext（扩展名）或 dir（父目录）".into());
    }

    let outcome = query::search(&index, &q);
    if args.json {
        let items: Vec<serde_json::Value> = outcome
            .hits
            .iter()
            .map(|h| {
                serde_json::json!({
                    "path": h.path,
                    "name": h.name,
                    "is_dir": h.is_dir,
                    "size": h.size,
                    "mtime": h.mtime,
                    "score": h.score,
                    "line_no": h.line.as_ref().map(|l| l.no),
                    "line": h.line.as_ref().map(|l| l.text.clone()),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?
        );
    } else if let Some(gb) = args.group_by.as_deref() {
        // 分组输出：组按 key 排序（BTreeMap），组内保持当前排序。
        let mut groups: BTreeMap<String, Vec<&Hit>> = BTreeMap::new();
        for hit in &outcome.hits {
            let key = match gb {
                "dir" => util::parent_of(&hit.path).to_string(),
                _ => group_ext_key(hit),
            };
            groups.entry(key).or_default().push(hit);
        }
        for (key, hits) in &groups {
            let label = if gb == "dir" {
                key.clone()
            } else {
                format!("扩展名 {key}")
            };
            println!("== {label} · {} 项 ==", hits.len());
            for hit in hits {
                print_hit(hit, args.stats);
            }
        }
    } else {
        for hit in &outcome.hits {
            print_hit(hit, args.stats);
        }
    }

    if !q.regex_errors.is_empty() {
        eprintln!("注意: 无效正则已忽略 —— {}", q.regex_errors.join("；"));
    }

    if outcome.content_truncated {
        eprintln!(
            "注意: 内容扫描达到预算（已读 {} 个文件），结果可能不完整；可加 ext:/in:/size: 或文件名关键词缩小范围",
            util::thousands(outcome.content_scanned)
        );
    }
    eprintln!(
        "{} 个结果 (显示 {}), 搜索耗时 {}{}",
        util::thousands(outcome.total),
        outcome.hits.len(),
        util::human_duration(outcome.elapsed),
        if args.stats {
            format!(
                ", 索引 {} 项, 内存 {}",
                util::thousands(index.len()),
                util::human_size(index.memory_bytes() as u64)
            )
        } else {
            String::new()
        }
    );
    Ok(ExitCode::SUCCESS)
}
