use env_snapshot::{
    Config, DEFAULT_MAX_SAMPLES, DEFAULT_MIN_SAMPLES, DEFAULT_WINDOW_END, DEFAULT_WINDOW_START,
    default_activity_root, default_state_dir, ensure_git_repo, install_service, parse_hhmm,
    print_status, run_daemon, run_now, uninstall_service,
};
use std::env;
use std::path::PathBuf;

struct Cli {
    command: String,
    repo: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    activity_root: Option<PathBuf>,
    window_start: String,
    window_end: String,
    min_samples: u32,
    max_samples: u32,
    count: u32,
    no_push: bool,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("错误: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let Some(cli) = parse_args(env::args().skip(1))? else {
        print_help();
        return Ok(());
    };
    let repo = match cli.repo {
        Some(path) => path,
        None => env::current_dir().map_err(|e| format!("无法获取当前目录: {e}"))?,
    };
    let state_dir = cli.state_dir.unwrap_or_else(default_state_dir);
    let window_start_secs = parse_hhmm(&cli.window_start)?;
    let window_end_secs = parse_hhmm(&cli.window_end)?;

    if window_start_secs > window_end_secs {
        return Err("--window-start 不能晚于 --window-end".to_string());
    }
    if cli.min_samples == 0 {
        return Err("--min-samples 必须 >= 1".to_string());
    }
    if cli.max_samples < cli.min_samples {
        return Err("--max-samples 不能小于 --min-samples".to_string());
    }
    if cli.count == 0 {
        return Err("--count 必须 >= 1".to_string());
    }

    let cfg = Config {
        repo: repo.clone(),
        state_dir,
        window_start_secs,
        window_end_secs,
        min_samples: cli.min_samples,
        max_samples: cli.max_samples,
        no_push: cli.no_push,
        activity_root: cli.activity_root.or_else(default_activity_root),
    };

    match cli.command.as_str() {
        "daemon" => run_daemon(&cfg),
        "run-now" => run_now(&cfg, cli.count),
        "status" => print_status(&cfg),
        "install" => {
            ensure_git_repo(&cfg.repo, false)?;
            install_service(&cfg.repo)?;
            Ok(())
        }
        "uninstall" => uninstall_service(),
        other => Err(format!("未知命令: {other} (使用 --help 查看用法)")),
    }
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Option<Cli>, String> {
    let mut cli = Cli {
        command: "daemon".to_string(),
        repo: None,
        state_dir: None,
        activity_root: None,
        window_start: DEFAULT_WINDOW_START.to_string(),
        window_end: DEFAULT_WINDOW_END.to_string(),
        min_samples: DEFAULT_MIN_SAMPLES,
        max_samples: DEFAULT_MAX_SAMPLES,
        count: 1,
        no_push: false,
    };
    let mut command_set = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" | "help" => return Ok(None),
            "daemon" | "run-now" | "status" | "install" | "uninstall" => {
                if command_set {
                    return Err(format!("只能指定一个命令，多余: {arg}"));
                }
                cli.command = arg;
                command_set = true;
            }
            "--no-push" => cli.no_push = true,
            "--repo" | "--state-dir" | "--activity-root" | "--window-start" | "--window-end"
            | "--min-samples" | "--max-samples" | "--count" => {
                let value = args.next().ok_or_else(|| format!("{arg} 缺少参数值"))?;
                match arg.as_str() {
                    "--repo" => cli.repo = Some(PathBuf::from(value)),
                    "--state-dir" => cli.state_dir = Some(PathBuf::from(value)),
                    "--activity-root" => cli.activity_root = Some(PathBuf::from(value)),
                    "--window-start" => cli.window_start = value,
                    "--window-end" => cli.window_end = value,
                    "--min-samples" => {
                        cli.min_samples = value
                            .parse()
                            .map_err(|_| format!("无效 --min-samples: {value}"))?;
                    }
                    "--max-samples" => {
                        cli.max_samples = value
                            .parse()
                            .map_err(|_| format!("无效 --max-samples: {value}"))?;
                    }
                    "--count" => {
                        cli.count = value
                            .parse()
                            .map_err(|_| format!("无效 --count: {value}"))?;
                    }
                    _ => unreachable!(),
                }
            }
            other => return Err(format!("未知参数: {other} (使用 --help 查看用法)")),
        }
    }

    Ok(Some(cli))
}

fn print_help() {
    println!(
        r#"env-snapshot - 本地环境快照与工具链清单采集工具

用法:
  env-snapshot [command] [options]

命令:
  daemon                  启动常驻调度循环 (默认命令)
  run-now [--count N]     立即执行今日剩余计划中的 N 次采样 (默认 1)
  status                  查看今日计划、进度与进程状态
  install                 生成并启动 launchd LaunchAgent (开机/重启自动恢复)
  uninstall               停止并删除 LaunchAgent
  help                    显示本帮助

选项:
  --repo <path>           目标 Git 仓库路径 (默认当前目录)
  --state-dir <path>      状态目录 (默认 ~/Library/Application Support/env-snapshot)
  --activity-root <path>  本地仓库扫描根目录 (默认 ~/workspace)
  --window-start <HH:MM>  每日随机时间窗起点 (默认 {DEFAULT_WINDOW_START})
  --window-end <HH:MM>    每日随机时间窗终点 (默认 {DEFAULT_WINDOW_END})
  --min-samples <N>       每日最少采样次数 (默认 {DEFAULT_MIN_SAMPLES})
  --max-samples <N>       每日最多采样次数 (默认 {DEFAULT_MAX_SAMPLES})
  --count <N>             run-now 执行次数 (默认 1)
  --no-push               跳过 git push (本地测试用)

示例:
  env-snapshot status --repo .
  env-snapshot run-now --repo . --count 1
  env-snapshot install --repo .
  env-snapshot uninstall
"#
    );
}
