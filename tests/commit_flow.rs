use env_snapshot::{
    Config, DayPlan, capture_next, parse_hhmm, save_state, state_file, today_string,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()))
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        output.status.success(),
        "git {:?} failed: {} {}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-b", "main"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "# test\n").unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-m", "initial"]);
}

#[test]
fn commits_produce_real_data_diff() {
    let root = unique_temp_dir("env-snapshot-commit");
    let repo = root.join("repo");
    let state_dir = root.join("state");
    init_repo(&repo);

    let cfg = Config {
        repo: repo.clone(),
        state_dir: state_dir.clone(),
        window_start_secs: parse_hhmm("08:00").unwrap(),
        window_end_secs: parse_hhmm("23:00").unwrap(),
        min_samples: 10,
        max_samples: 30,
        no_push: true,
        activity_root: None,
    };
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut plan = DayPlan {
        date: today_string(),
        target_samples: 2,
        completed_samples: 0,
        pending_push: false,
        times: vec![now_ts - 20, now_ts - 10],
    };
    save_state(&state_file(&cfg), &plan).unwrap();

    capture_next(&cfg, &mut plan, now_ts - 20).unwrap();
    let msg1 = git(&repo, &["log", "-1", "--format=%s"]);
    assert!(!msg1.contains("env-snapshot:"));
    assert!(!msg1.contains("自动"));
    assert!(repo.join("data/system.json").is_file());
    assert!(repo.join("data/toolchain.txt").is_file());
    assert!(repo.join("data/brew.txt").is_file());
    assert!(repo.join("data/activity.json").is_file());
    let telemetry = repo.join("data/telemetry.jsonl");
    assert_eq!(fs::read_to_string(&telemetry).unwrap().lines().count(), 1);

    capture_next(&cfg, &mut plan, now_ts - 10).unwrap();
    let msg2 = git(&repo, &["log", "-1", "--format=%s"]);
    assert!(!msg2.contains("env-snapshot:"));
    assert!(!msg2.contains("自动"));
    assert_eq!(fs::read_to_string(&telemetry).unwrap().lines().count(), 2);

    assert_eq!(plan.completed_samples, 2);
    assert!(!plan.pending_push);
    assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]), "3");
    let saved = env_snapshot::load_state(&state_file(&cfg)).unwrap();
    assert_eq!(saved.completed_samples, 2);

    let _ = fs::remove_dir_all(&root);
}
