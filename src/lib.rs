use std::env;
use std::ffi::{CString, c_char, c_void};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const c_char,
}

impl Tm {
    fn zeroed() -> Self {
        unsafe { std::mem::zeroed() }
    }

    fn for_date(year: i32, month: u32, day: u32) -> Self {
        let mut tm = Self::zeroed();
        tm.tm_year = year - 1900;
        tm.tm_mon = month as i32 - 1;
        tm.tm_mday = day as i32;
        tm.tm_isdst = -1;
        tm
    }
}

#[repr(C)]
struct Timeval {
    tv_sec: i64,
    tv_usec: i32,
}

#[repr(C)]
struct Utsname {
    sysname: [c_char; 256],
    nodename: [c_char; 256],
    release: [c_char; 256],
    version: [c_char; 256],
    machine: [c_char; 256],
}

#[repr(C)]
struct Fsid {
    val: [i32; 2],
}

#[repr(C)]
struct StatFs {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: Fsid,
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [c_char; 16],
    f_mntonname: [c_char; 1024],
    f_mntfromname: [c_char; 1024],
    f_flags_ext: u32,
    f_reserved: [u32; 7],
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn getuid() -> u32;
    fn arc4random_buf(buf: *mut c_void, n: usize);
    fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
    fn mktime(tm: *mut Tm) -> i64;
    fn getloadavg(loadavg: *mut f64, nelem: i32) -> i32;
    fn uname(buf: *mut Utsname) -> i32;
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> i32;
    fn sysctl(
        name: *const i32,
        namelen: u32,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> i32;
    fn statfs(path: *const c_char, buf: *mut StatFs) -> i32;
    #[link_name = "write"]
    fn sys_write(fd: i32, buf: *const c_void, count: usize) -> isize;
}

fn write_stdout(bytes: &[u8]) {
    let mut offset = 0;
    while offset < bytes.len() {
        let written = unsafe {
            sys_write(
                1,
                bytes[offset..].as_ptr().cast::<c_void>(),
                bytes.len() - offset,
            )
        };
        if written <= 0 {
            break;
        }
        offset += written as usize;
    }
}

pub const DEFAULT_WINDOW_START: &str = "08:00";
pub const DEFAULT_WINDOW_END: &str = "23:00";
pub const DEFAULT_MIN_SAMPLES: u32 = 10;
pub const DEFAULT_MAX_SAMPLES: u32 = 30;
pub const LAUNCHD_LABEL: &str = "com.iyowei.env-snapshot";

const MAX_SLEEP_SLICE_SECS: u64 = 300;
const MIN_SAMPLE_SPACING_SECS: u32 = 120;
const MAX_LATE_GRACE_SECS: i64 = 20 * 60;

const INITIAL_SUBJECTS: &[&str] = &[
    "chore: 更新环境快照",
    "chore: 刷新系统与工具链信息",
    "chore(data): 同步环境快照",
    "data: 更新每日环境基线",
    "chore: 同步本机环境清单",
];

const SAMPLE_SUBJECTS: &[&str] = &[
    "data: 追加环境采样",
    "chore(data): 更新采样记录",
    "data: 记录最新指标快照",
    "chore: 同步采样数据",
    "data(metrics): 追加采样行",
    "chore: 刷新采样记录",
    "data: 更新系统指标",
    "chore(data): 同步基础指标",
];

const REFRESH_SUBJECTS: &[&str] = &[
    "chore: 刷新环境快照",
    "chore(deps): 同步 Homebrew 清单",
    "chore(data): 更新活跃统计",
    "chore: 更新本机环境信息",
    "data: 同步环境基线",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub repo: PathBuf,
    pub state_dir: PathBuf,
    pub window_start_secs: u32,
    pub window_end_secs: u32,
    pub min_samples: u32,
    pub max_samples: u32,
    pub no_push: bool,
    pub activity_root: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayPlan {
    pub date: String,
    pub target_samples: u32,
    pub completed_samples: u32,
    pub pending_push: bool,
    pub times: Vec<i64>,
}

impl DayPlan {
    pub fn next_run_at(&self) -> Option<i64> {
        if self.completed_samples >= self.target_samples {
            return None;
        }
        self.times.get(self.completed_samples as usize).copied()
    }

    pub fn is_done(&self) -> bool {
        self.completed_samples >= self.target_samples
    }
}

pub struct InstanceLock {
    path: PathBuf,
    pid: u32,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Ok(content) = fs::read_to_string(&self.path)
            && content.trim() == self.pid.to_string()
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn parse_hhmm(value: &str) -> Result<u32, String> {
    let (hour_text, minute_text) = value
        .split_once(':')
        .ok_or_else(|| format!("时间格式应为 HH:MM: {value}"))?;
    let hour: u32 = hour_text
        .parse()
        .map_err(|_| format!("无效小时: {value}"))?;
    let minute: u32 = minute_text
        .parse()
        .map_err(|_| format!("无效分钟: {value}"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("时间超出范围: {value}"));
    }
    Ok(hour * 3600 + minute * 60)
}

pub fn format_hms(total_secs: u32) -> String {
    let hour = total_secs / 3600;
    let minute = (total_secs % 3600) / 60;
    format!("{hour:02}:{minute:02}")
}

pub fn default_state_dir() -> PathBuf {
    match env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join("Library/Application Support/env-snapshot"),
        None => PathBuf::from(".env-snapshot-state"),
    }
}

pub fn default_activity_root() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("workspace"))
        .filter(|path| path.is_dir())
}

pub fn state_file(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("state.txt")
}

pub fn random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    unsafe { arc4random_buf(bytes.as_mut_ptr().cast::<c_void>(), bytes.len()) };
    u64::from_ne_bytes(bytes)
}

pub fn random_inclusive(min: u32, max: u32) -> u32 {
    if max <= min {
        return min;
    }
    let span = (max - min) as u64 + 1;
    min + (random_u64() % span) as u32
}

fn now_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn mtime_secs(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn local_tm(ts: i64) -> Tm {
    let mut tm = Tm::zeroed();
    unsafe {
        localtime_r(&ts, &mut tm);
    }
    tm
}

fn local_date(ts: i64) -> LocalDate {
    let tm = local_tm(ts);
    LocalDate {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
    }
}

pub fn today_string() -> String {
    format_date(local_date(now_timestamp()))
}

fn format_date(date: LocalDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year, date.month, date.day)
}

fn write_date_buf(tm: &Tm, out: &mut [u8; 10]) {
    let year = (tm.tm_year + 1900) as u32;
    let month = (tm.tm_mon + 1) as u32;
    let day = tm.tm_mday as u32;
    out[0] = b'0' + (year / 1000 % 10) as u8;
    out[1] = b'0' + (year / 100 % 10) as u8;
    out[2] = b'0' + (year / 10 % 10) as u8;
    out[3] = b'0' + (year % 10) as u8;
    out[4] = b'-';
    out[5] = b'0' + (month / 10 % 10) as u8;
    out[6] = b'0' + (month % 10) as u8;
    out[7] = b'-';
    out[8] = b'0' + (day / 10 % 10) as u8;
    out[9] = b'0' + (day % 10) as u8;
}

fn write_offset(out: &mut String, offset: i64) {
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    let _ = write!(out, "{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60);
}

pub fn local_midnight_timestamp(date: LocalDate) -> i64 {
    let mut tm = Tm::for_date(date.year, date.month, date.day);
    unsafe { mktime(&mut tm) }
}

pub fn generate_schedule(count: u32, start_ts: i64, end_ts: i64) -> Vec<i64> {
    if count == 0 || end_ts <= start_ts {
        return Vec::new();
    }
    let total = end_ts - start_ts;
    let max_slots = (total / MIN_SAMPLE_SPACING_SECS as i64) as u32;
    let n = count.min(max_slots);
    if n == 0 {
        return Vec::new();
    }
    let slot = total / n as i64;
    let margin = (slot / 4).clamp(60, 1800).min((slot - 60).max(0));
    let mut times = Vec::with_capacity(n as usize);
    for i in 0..n {
        let slot_start = start_ts + i as i64 * slot;
        let slot_end = if i + 1 == n {
            end_ts
        } else {
            slot_start + slot
        };
        let usable = (slot_end - slot_start - margin).max(1);
        let t = slot_start + random_inclusive(0, (usable - 1) as u32) as i64;
        times.push(t);
    }
    times
}

pub fn new_plan(date: LocalDate, cfg: &Config, now_ts: i64) -> DayPlan {
    let date_str = format_date(date);
    let midnight = local_midnight_timestamp(date);
    let window_start = midnight + cfg.window_start_secs as i64;
    let window_end = midnight + cfg.window_end_secs as i64;
    let target = random_inclusive(cfg.min_samples, cfg.max_samples);
    let earliest = window_start.max(now_ts + random_inclusive(30, 180) as i64);
    let times = if earliest < window_end {
        generate_schedule(target, earliest, window_end)
    } else {
        Vec::new()
    };
    let actual_target = times.len() as u32;
    DayPlan {
        date: date_str,
        target_samples: actual_target,
        completed_samples: 0,
        pending_push: false,
        times,
    }
}

fn write_local_timestamp(out: &mut String, ts: i64) {
    let tm = local_tm(ts);
    let _ = write!(
        out,
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} ",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    write_offset(out, tm.tm_gmtoff);
}

pub fn format_local_timestamp(ts: i64) -> String {
    let mut out = String::with_capacity(32);
    write_local_timestamp(&mut out, ts);
    out
}

pub fn log_line(message: &str) {
    let mut out = String::with_capacity(message.len() + 40);
    out.push('[');
    write_local_timestamp(&mut out, now_timestamp());
    out.push_str("] ");
    out.push_str(message);
    out.push('\n');
    write_stdout(out.as_bytes());
}

fn log_plan(plan: &DayPlan, prefix: &str) {
    if plan.times.is_empty() {
        log_line(&format!("{prefix}: 日期={}, 采样次数=0", plan.date));
        return;
    }
    let first = plan.times[0];
    let last = *plan.times.last().unwrap_or(&first);
    log_line(&format!(
        "{prefix}: 日期={}, 采样次数={}, 时间跨度={} .. {}",
        plan.date,
        plan.target_samples,
        format_local_timestamp(first),
        format_local_timestamp(last)
    ));
}

impl DayPlan {
    pub fn to_state_string(&self) -> String {
        let mut times = String::new();
        for (idx, ts) in self.times.iter().enumerate() {
            if idx > 0 {
                times.push(',');
            }
            let _ = write!(times, "{ts}");
        }
        format!(
            "date={}\ntarget_samples={}\ncompleted_samples={}\npending_push={}\ntimes={}\n",
            self.date, self.target_samples, self.completed_samples, self.pending_push as u8, times
        )
    }

    pub fn from_state_string(text: &str) -> Option<Self> {
        let mut date = None;
        let mut target_samples = None;
        let mut completed_samples = Some(0u32);
        let mut pending_push = false;
        let mut times = Vec::new();
        let mut has_times = false;

        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "date" => date = Some(value.trim().to_string()),
                "target_samples" => target_samples = value.trim().parse::<u32>().ok(),
                "completed_samples" => {
                    completed_samples = Some(value.trim().parse::<u32>().ok()?);
                }
                "pending_push" => {
                    pending_push = matches!(value.trim(), "1" | "true" | "True");
                }
                "times" => {
                    has_times = true;
                    for part in value.trim().split(',') {
                        if part.is_empty() {
                            continue;
                        }
                        times.push(part.parse::<i64>().ok()?);
                    }
                }
                _ => {}
            }
        }

        let date = date?;
        let target_samples = target_samples?;
        if date.is_empty() || !has_times {
            return None;
        }

        Some(DayPlan {
            date,
            target_samples,
            completed_samples: completed_samples.unwrap_or(0),
            pending_push,
            times,
        })
    }
}

pub fn load_state(path: &Path) -> Option<DayPlan> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 2048];
    let n = file.read(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    DayPlan::from_state_string(text)
}

pub fn save_state(path: &Path, plan: &DayPlan) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建状态目录 {}: {e}", parent.display()))?;
    }
    let mut tmp = path.to_path_buf();
    tmp.set_extension("tmp");
    fs::write(&tmp, plan.to_state_string())
        .map_err(|e| format!("写入状态文件失败 {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("替换状态文件失败 {}: {e}", path.display()))?;
    Ok(())
}

fn process_alive(pid: u32) -> bool {
    pid > 0 && pid <= i32::MAX as u32 && unsafe { kill(pid as i32, 0) == 0 }
}

pub fn active_lock_pid(state_dir: &Path) -> Option<u32> {
    let path = state_dir.join("env-snapshot.lock");
    let mut file = File::open(&path).ok()?;
    let mut buf = [0u8; 32];
    let n = file.read(&mut buf).ok()?;
    let pid = std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if process_alive(pid) {
        Some(pid)
    } else {
        let _ = fs::remove_file(&path);
        None
    }
}

pub fn acquire_lock(state_dir: &Path) -> Result<InstanceLock, String> {
    fs::create_dir_all(state_dir)
        .map_err(|e| format!("无法创建状态目录 {}: {e}", state_dir.display()))?;
    let path = state_dir.join("env-snapshot.lock");

    for _ in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let pid = std::process::id();
                writeln!(file, "{pid}").map_err(|e| format!("写入锁文件失败: {e}"))?;
                return Ok(InstanceLock { path, pid });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing_pid = fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if let Some(pid) = existing_pid
                    && pid != std::process::id()
                    && process_alive(pid)
                {
                    return Err(format!(
                        "已有 env-snapshot 实例在运行 (pid {pid}, lock {})",
                        path.display()
                    ));
                }
                let _ = fs::remove_file(&path);
            }
            Err(err) => {
                return Err(format!("创建锁文件失败 {}: {err}", path.display()));
            }
        }
    }

    Err(format!("无法获取实例锁: {}", path.display()))
}

pub fn git_bin() -> &'static str {
    static GIT_BIN: OnceLock<&'static str> = OnceLock::new();
    GIT_BIN.get_or_init(|| {
        if Path::new("/usr/bin/git").exists() {
            "/usr/bin/git"
        } else {
            "git"
        }
    })
}

pub fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new(git_bin())
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .map_err(|e| format!("执行 git {} 失败: {e}", args.join(" ")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if output.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        let detail = match (stdout.is_empty(), stderr.is_empty()) {
            (true, true) => format!("exit {}", output.status),
            (false, true) => stdout,
            (true, false) => stderr,
            (false, false) => format!("{stderr}\n{stdout}"),
        };
        Err(format!("git {} 失败: {detail}", args.join(" ")))
    }
}

pub fn run_git_quiet(repo: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new(git_bin())
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("执行 git {} 失败: {e}", args.join(" ")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        Err(format!("git {} 失败: {}", args.join(" "), output.status))
    } else {
        Err(format!("git {} 失败: {detail}", args.join(" ")))
    }
}

pub fn ensure_git_repo(repo: &Path, no_push: bool) -> Result<(), String> {
    if !repo.is_dir() {
        return Err(format!("仓库目录不存在: {}", repo.display()));
    }
    if !repo.join(".git").exists() {
        let inside = run_git(repo, &["rev-parse", "--is-inside-work-tree"])?;
        if inside.trim() != "true" {
            return Err(format!("不是 git 仓库: {}", repo.display()));
        }
    }
    if !no_push {
        run_git(repo, &["remote", "get-url", "origin"])
            .map_err(|_| format!("仓库未配置 origin 远程: {}", repo.display()))?;
    }
    Ok(())
}

fn sysctl_string(name: &str) -> String {
    let Ok(cname) = CString::new(name) else {
        return String::new();
    };
    let mut buf = [0u8; 128];
    let mut len = buf.len();
    let rc = unsafe {
        sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return String::new();
    }
    let bytes = &buf[..len.min(buf.len())];
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn sysctl_u64(name: &str) -> u64 {
    let Ok(cname) = CString::new(name) else {
        return 0;
    };
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let rc = unsafe {
        sysctlbyname(
            cname.as_ptr(),
            (&mut value as *mut u64).cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 { value } else { 0 }
}

fn boot_time_secs() -> i64 {
    let mib = [1i32, 21i32];
    let mut tv = Timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<Timeval>();
    let rc = unsafe {
        sysctl(
            mib.as_ptr(),
            2,
            (&mut tv as *mut Timeval).cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 { tv.tv_sec } else { 0 }
}

fn disk_free_gb() -> u64 {
    let Ok(root) = CString::new("/") else {
        return 0;
    };
    let mut st: StatFs = unsafe { std::mem::zeroed() };
    let rc = unsafe { statfs(root.as_ptr(), &mut st) };
    if rc != 0 {
        return 0;
    }
    let bytes = st.f_bavail.saturating_mul(st.f_bsize as u64);
    bytes / (1024 * 1024 * 1024)
}

fn cbuf_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn collect_system_json(now_ts: i64) -> String {
    let mut uts: Utsname = unsafe { std::mem::zeroed() };
    let _ = unsafe { uname(&mut uts) };
    let kernel = cbuf_to_string(&uts.release);
    let arch = cbuf_to_string(&uts.machine);
    let mut os = sysctl_string("kern.osproductversion");
    if os.is_empty() {
        os = kernel.clone();
    }
    let cores = sysctl_u64("hw.ncpu");
    let mem_gb = sysctl_u64("hw.memsize") / (1024 * 1024 * 1024);
    let free_gb = disk_free_gb();
    let boot = boot_time_secs();
    let uptime_h = if boot > 0 {
        ((now_ts - boot) / 3600).max(0)
    } else {
        0
    };
    let mut tz = String::new();
    write_offset(&mut tz, local_tm(now_ts).tm_gmtoff);
    format!(
        "{{\n  \"arch\": \"{arch}\",\n  \"cores\": {cores},\n  \"disk_free_gb\": {free_gb},\n  \"kernel\": \"{kernel}\",\n  \"mem_gb\": {mem_gb},\n  \"os\": \"{os}\",\n  \"tz\": \"{tz}\",\n  \"uptime_h\": {uptime_h}\n}}\n"
    )
}

fn candidate_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        for p in env::split_paths(&path) {
            dirs.push(p);
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let h = PathBuf::from(home);
        for sub in [
            ".bun/bin",
            ".cargo/bin",
            ".local/share/mise/shims",
            ".local/bin",
        ] {
            dirs.push(h.join(sub));
        }
    }
    for fixed in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        dirs.push(PathBuf::from(fixed));
    }
    dirs
}

fn find_executable(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

fn extract_version(output: &str) -> Option<String> {
    for line in output.lines() {
        for token in line.split_whitespace() {
            let cleaned =
                token.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'));
            if cleaned.contains('.') && cleaned.chars().any(|c| c.is_ascii_digit()) {
                let start = cleaned.find(|c: char| c.is_ascii_digit()).unwrap_or(0);
                let version = &cleaned[start..];
                if version.contains('.') {
                    return Some(version.to_string());
                }
            }
        }
    }
    None
}

fn collect_toolchain() -> String {
    let dirs = candidate_bin_dirs();
    let mut entries: Vec<(&str, String)> = Vec::new();
    for tool in ["bun", "cargo", "git", "node", "python3", "rustc"] {
        let Some(path) = find_executable(tool, &dirs) else {
            continue;
        };
        let output = match Command::new(&path)
            .arg("--version")
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => out,
            _ => continue,
        };
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(version) = extract_version(&text) {
            entries.push((tool, version));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::new();
    for (tool, version) in entries {
        let _ = writeln!(out, "{tool} {version}");
    }
    out
}

fn collect_brew() -> String {
    let mut lines: Vec<String> = Vec::new();
    for root in ["/opt/homebrew/Cellar", "/usr/local/Cellar"] {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for pkg_entry in entries.flatten() {
            if !pkg_entry.path().is_dir() {
                continue;
            }
            let pkg = pkg_entry.file_name().to_string_lossy().to_string();
            let mut versions: Vec<String> = Vec::new();
            if let Ok(ver_entries) = fs::read_dir(pkg_entry.path()) {
                for ver_entry in ver_entries.flatten() {
                    if ver_entry.path().is_dir() {
                        versions.push(ver_entry.file_name().to_string_lossy().to_string());
                    }
                }
            }
            versions.sort();
            for ver in versions {
                lines.push(format!("{pkg} {ver}"));
            }
        }
    }
    lines.sort();
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[derive(Default)]
struct ActivityStats {
    repos: u64,
    active_today: u64,
    commits_today: u64,
}

fn count_today_commits(logs_path: &Path, since_ts: i64) -> u64 {
    let Ok(mut file) = File::open(logs_path) else {
        return 0;
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let read_from = len.saturating_sub(256 * 1024);
    if read_from > 0 {
        let _ = file.seek(SeekFrom::Start(read_from));
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return 0;
    }
    let slice = if read_from > 0 {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(pos) => &bytes[pos + 1..],
            None => &bytes[..],
        }
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let mut count = 0u64;
    for line in text.lines() {
        let Some((head, message)) = line.split_once('\t') else {
            continue;
        };
        if !message.trim_start().starts_with("commit") {
            continue;
        }
        let mut parts = head.split_whitespace().rev();
        let _tz = parts.next();
        let Some(ts) = parts.next().and_then(|v| v.parse::<i64>().ok()) else {
            continue;
        };
        if ts >= since_ts {
            count += 1;
        }
    }
    count
}

fn scan_repos(dir: &Path, depth: u8, today_midnight: i64, stats: &mut ActivityStats) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name == ".git" {
            stats.repos += 1;
            let logs = entry.path().join("logs/HEAD");
            if let Ok(meta) = fs::metadata(&logs)
                && mtime_secs(&meta) >= today_midnight
            {
                stats.active_today += 1;
                stats.commits_today += count_today_commits(&logs, today_midnight);
            }
            continue;
        }
        if name == "node_modules" || name == "target" {
            continue;
        }
        scan_repos(&entry.path(), depth - 1, today_midnight, stats);
    }
}

fn collect_activity_json(root: Option<&Path>, now_ts: i64) -> String {
    let mut stats = ActivityStats::default();
    if let Some(root) = root {
        let today_midnight = local_midnight_timestamp(local_date(now_ts));
        scan_repos(root, 4, today_midnight, &mut stats);
    }
    format!(
        "{{\n  \"active_today\": {},\n  \"commits_today\": {},\n  \"repos\": {}\n}}\n",
        stats.active_today, stats.commits_today, stats.repos
    )
}

fn format_telemetry_line(now_ts: i64) -> String {
    let mut loads = [0.0f64; 3];
    let rc = unsafe { getloadavg(loads.as_mut_ptr(), 3) };
    let l1 = if rc > 0 {
        (loads[0] * 100.0).round().max(0.0) as u64
    } else {
        0
    };
    let l5 = if rc > 1 {
        (loads[1] * 100.0).round().max(0.0) as u64
    } else {
        0
    };
    let boot = boot_time_secs();
    let uptime = if boot > 0 {
        (now_ts - boot).max(0) as u64
    } else {
        0
    };
    let token = random_u64();
    format!("{{\"t\":{now_ts},\"h\":\"{token:016x}\",\"l\":[{l1},{l5}],\"u\":{uptime}}}\n")
}

struct FileSnapshot {
    path: PathBuf,
    existed: bool,
    previous: Option<Vec<u8>>,
    prev_len: u64,
}

fn write_file_snapshot(path: &Path, content: &[u8]) -> Result<FileSnapshot, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录失败 {}: {e}", parent.display()))?;
    }
    let previous = fs::read(path).ok();
    let existed = previous.is_some();
    let prev_len = previous.as_ref().map(|v| v.len() as u64).unwrap_or(0);
    fs::write(path, content).map_err(|e| format!("写入文件失败 {}: {e}", path.display()))?;
    Ok(FileSnapshot {
        path: path.to_path_buf(),
        existed,
        previous,
        prev_len,
    })
}

fn append_line_snapshot(path: &Path, bytes: &[u8]) -> Result<FileSnapshot, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录失败 {}: {e}", parent.display()))?;
    }
    let (existed, prev_len) = match fs::metadata(path) {
        Ok(meta) => (true, meta.len()),
        Err(_) => (false, 0),
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("打开文件失败 {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("写入文件失败 {}: {e}", path.display()))?;
    Ok(FileSnapshot {
        path: path.to_path_buf(),
        existed,
        previous: None,
        prev_len,
    })
}

fn restore_snapshot(snapshot: &FileSnapshot) {
    if let Some(previous) = &snapshot.previous {
        let _ = fs::write(&snapshot.path, previous);
    } else if snapshot.existed {
        if let Ok(file) = OpenOptions::new().write(true).open(&snapshot.path) {
            let _ = file.set_len(snapshot.prev_len);
        }
    } else {
        let _ = fs::remove_file(&snapshot.path);
    }
}

fn pick_message(templates: &[&'static str]) -> &'static str {
    let idx = random_inclusive(0, (templates.len() - 1) as u32) as usize;
    templates[idx]
}

pub fn capture_next(cfg: &Config, plan: &mut DayPlan, now_ts: i64) -> Result<(), String> {
    let state_path = state_file(cfg);
    capture_next_at(cfg, &state_path, plan, now_ts)
}

pub fn capture_next_at(
    cfg: &Config,
    state_path: &Path,
    plan: &mut DayPlan,
    now_ts: i64,
) -> Result<(), String> {
    if plan.completed_samples >= plan.target_samples {
        return Err(format!(
            "今日计划已完成 ({}/{})",
            plan.completed_samples, plan.target_samples
        ));
    }

    let first_of_day = plan.completed_samples == 0;
    let refresh = !first_of_day && plan.completed_samples % 4 == 1;
    let pathspec = if first_of_day || refresh {
        "data"
    } else {
        "data/telemetry.jsonl"
    };
    let mut snapshots: Vec<FileSnapshot> = Vec::with_capacity(5);

    let result: Result<(), String> = (|| {
        if first_of_day || refresh {
            let system_json = collect_system_json(now_ts);
            snapshots.push(write_file_snapshot(
                &cfg.repo.join("data/system.json"),
                system_json.as_bytes(),
            )?);
            if first_of_day {
                let toolchain = collect_toolchain();
                snapshots.push(write_file_snapshot(
                    &cfg.repo.join("data/toolchain.txt"),
                    toolchain.as_bytes(),
                )?);
            }
            let brew = collect_brew();
            snapshots.push(write_file_snapshot(
                &cfg.repo.join("data/brew.txt"),
                brew.as_bytes(),
            )?);
            let activity = collect_activity_json(cfg.activity_root.as_deref(), now_ts);
            snapshots.push(write_file_snapshot(
                &cfg.repo.join("data/activity.json"),
                activity.as_bytes(),
            )?);
        }
        let line = format_telemetry_line(now_ts);
        snapshots.push(append_line_snapshot(
            &cfg.repo.join("data/telemetry.jsonl"),
            line.as_bytes(),
        )?);
        run_git_quiet(&cfg.repo, &["add", "--", pathspec])?;
        let message = if first_of_day {
            pick_message(INITIAL_SUBJECTS)
        } else if refresh {
            pick_message(REFRESH_SUBJECTS)
        } else {
            pick_message(SAMPLE_SUBJECTS)
        };
        run_git_quiet(
            &cfg.repo,
            &["commit", "--only", "-m", message, "--", pathspec],
        )?;
        Ok(())
    })();

    if let Err(err) = result {
        for snapshot in snapshots.iter().rev() {
            restore_snapshot(snapshot);
        }
        let _ = run_git_quiet(&cfg.repo, &["reset", "--", pathspec]);
        return Err(err);
    }

    plan.completed_samples += 1;
    plan.pending_push = !cfg.no_push;
    save_state(state_path, plan)?;
    Ok(())
}

pub fn push_repo(repo: &Path) -> Result<(), String> {
    run_git_quiet(repo, &["push"])
}

fn push_backoff_secs(failures: u32) -> u64 {
    let exponent = failures.saturating_sub(1).min(4);
    (30u64 * 2u64.pow(exponent)).min(300)
}

fn sleep_until(target_ts: i64) {
    loop {
        let now = now_timestamp();
        if now >= target_ts {
            break;
        }
        let remaining = (target_ts - now) as u64;
        let slice = remaining.min(MAX_SLEEP_SLICE_SECS);
        thread::sleep(Duration::from_secs(slice));
    }
}

fn next_local_midnight_timestamp(date: LocalDate) -> i64 {
    let mut tm = Tm::for_date(date.year, date.month, date.day);
    tm.tm_mday += 1;
    unsafe { mktime(&mut tm) }
}

fn reschedule_remaining(
    cfg: &Config,
    state_path: &Path,
    plan: &mut DayPlan,
    today: LocalDate,
    now_ts: i64,
) {
    let remaining = plan.target_samples.saturating_sub(plan.completed_samples);
    if remaining == 0 {
        return;
    }
    let window_end = local_midnight_timestamp(today) + cfg.window_end_secs as i64;
    let earliest = now_ts + random_inclusive(60, 300) as i64;
    let min_span = remaining as i64 * MIN_SAMPLE_SPACING_SECS as i64;
    if earliest + min_span <= window_end {
        let new_times = generate_schedule(remaining, earliest, window_end);
        if new_times.len() as u32 == remaining {
            plan.times.truncate(plan.completed_samples as usize);
            plan.times.extend_from_slice(&new_times);
            let _ = save_state(state_path, plan);
            log_line(&format!(
                "检测到时间偏移，剩余 {remaining} 次已重新分散安排"
            ));
            return;
        }
    }
    plan.target_samples = plan.completed_samples;
    plan.times.truncate(plan.completed_samples as usize);
    let _ = save_state(state_path, plan);
    log_line("错过今日时间窗，跳过剩余计划");
}

pub fn run_daemon(cfg: &Config) -> Result<(), String> {
    ensure_git_repo(&cfg.repo, cfg.no_push)?;
    let _lock = acquire_lock(&cfg.state_dir)?;
    let branch = run_git(&cfg.repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    log_line(&format!(
        "daemon 启动 (pid {}), repo={}, state={}, 分支={branch}, 时间窗={}..{}, 采样次数={}..={}, push={}",
        std::process::id(),
        cfg.repo.display(),
        state_file(cfg).display(),
        format_hms(cfg.window_start_secs),
        format_hms(cfg.window_end_secs),
        cfg.min_samples,
        cfg.max_samples,
        if cfg.no_push { "off" } else { "on" }
    ));
    if branch != "main" {
        log_line(&format!("警告: 当前分支为 {branch}，非默认分支"));
    }

    let state_path = state_file(cfg);
    let mut push_failures: u32 = 0;
    let mut plan: Option<DayPlan> = load_state(&state_path);

    loop {
        let now = now_timestamp();
        let tm = local_tm(now);
        let today = LocalDate {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
        };
        let mut date_buf = [0u8; 10];
        write_date_buf(&tm, &mut date_buf);

        let need_new_plan = !matches!(&plan, Some(p) if p.date.as_bytes() == date_buf);
        if need_new_plan {
            let previous = plan.take().or_else(|| load_state(&state_path));
            let had_previous = previous.is_some();
            if let Some(existing) = previous {
                if existing.pending_push && !cfg.no_push {
                    log_line(&format!(
                        "检测到 {} 尚有未推送的提交，先补推送...",
                        existing.date
                    ));
                    if let Err(err) = push_repo(&cfg.repo) {
                        push_failures += 1;
                        let delay = push_backoff_secs(push_failures);
                        log_line(&format!(
                            "补推送失败 (第 {push_failures} 次): {err}；{delay}s 后重试"
                        ));
                        sleep_until(now_timestamp() + delay as i64);
                        continue;
                    }
                    log_line("补推送成功");
                    push_failures = 0;
                }
                if existing.date.as_bytes() != date_buf {
                    if existing.is_done() {
                        log_line(&format!(
                            "昨日 ({}) 已结束 ({}/{})，切换今日计划",
                            existing.date, existing.completed_samples, existing.target_samples
                        ));
                    } else {
                        log_line(&format!(
                            "昨日 ({}) 未完成 ({}/{})，切换今日计划",
                            existing.date, existing.completed_samples, existing.target_samples
                        ));
                    }
                }
            }
            let fresh = new_plan(today, cfg, now);
            save_state(&state_path, &fresh)?;
            log_plan(
                &fresh,
                if had_previous {
                    "已生成今日计划"
                } else {
                    "首次生成今日计划"
                },
            );
            plan = Some(fresh);
        }

        let p = plan.as_mut().expect("plan must exist");

        if let Some(next_at) = p.next_run_at()
            && now > next_at + MAX_LATE_GRACE_SECS
        {
            reschedule_remaining(cfg, &state_path, p, today, now);
        }

        if p.pending_push {
            if cfg.no_push {
                p.pending_push = false;
                save_state(&state_path, p)?;
            } else {
                match push_repo(&cfg.repo) {
                    Ok(()) => {
                        p.pending_push = false;
                        save_state(&state_path, p)?;
                        push_failures = 0;
                        log_line(&format!(
                            "推送成功 ({}/{})",
                            p.completed_samples, p.target_samples
                        ));
                    }
                    Err(err) => {
                        push_failures += 1;
                        let delay = push_backoff_secs(push_failures);
                        log_line(&format!(
                            "推送失败 (第 {push_failures} 次): {err}；{delay}s 后重试"
                        ));
                        sleep_until(now_timestamp() + delay as i64);
                        continue;
                    }
                }
            }
        }

        if p.is_done() {
            let next_midnight = next_local_midnight_timestamp(today);
            sleep_until(next_midnight);
            continue;
        }

        let Some(next_at) = p.next_run_at() else {
            let next_midnight = next_local_midnight_timestamp(today);
            sleep_until(next_midnight);
            continue;
        };

        if now < next_at {
            sleep_until(next_at);
            continue;
        }

        match capture_next_at(cfg, &state_path, p, now) {
            Ok(()) => {
                log_line(&format!(
                    "已采样 {}/{} · data/telemetry.jsonl",
                    p.completed_samples, p.target_samples
                ));
                if cfg.no_push {
                    log_line("--no-push 已启用，跳过推送");
                } else {
                    match push_repo(&cfg.repo) {
                        Ok(()) => {
                            p.pending_push = false;
                            save_state(&state_path, p)?;
                            push_failures = 0;
                            log_line(&format!(
                                "推送成功 ({}/{})",
                                p.completed_samples, p.target_samples
                            ));
                        }
                        Err(err) => {
                            push_failures += 1;
                            let delay = push_backoff_secs(push_failures);
                            log_line(&format!(
                                "推送失败 (第 {push_failures} 次): {err}；{delay}s 后重试"
                            ));
                            sleep_until(now_timestamp() + delay as i64);
                        }
                    }
                }
                if p.is_done() {
                    log_line(&format!(
                        "今日 {} 计划完成 ({}/{})",
                        p.date, p.completed_samples, p.target_samples
                    ));
                }
            }
            Err(err) => {
                log_line(&format!("提交失败: {err}；60s 后重试"));
                sleep_until(now_timestamp() + 60);
            }
        }
    }
}

pub fn run_now(cfg: &Config, count: u32) -> Result<(), String> {
    ensure_git_repo(&cfg.repo, cfg.no_push)?;
    let _lock = acquire_lock(&cfg.state_dir)?;
    let state_path = state_file(cfg);
    let now = now_timestamp();
    let today = local_date(now);
    let today_str = format_date(today);

    let mut plan = match load_state(&state_path) {
        Some(existing) if existing.date == today_str => existing,
        _ => {
            let fresh = new_plan(today, cfg, now);
            save_state(&state_path, &fresh)?;
            log_plan(&fresh, "已生成今日计划");
            fresh
        }
    };

    if plan.pending_push && !cfg.no_push {
        push_repo(&cfg.repo)?;
        plan.pending_push = false;
        save_state(&state_path, &plan)?;
        log_line("已补推之前未推送的提交");
    }

    let mut done = 0;
    while done < count && plan.completed_samples < plan.target_samples {
        capture_next_at(cfg, &state_path, &mut plan, now_timestamp())?;
        log_line(&format!(
            "已采样 {}/{} · data/telemetry.jsonl",
            plan.completed_samples, plan.target_samples
        ));
        if !cfg.no_push {
            push_repo(&cfg.repo)?;
            plan.pending_push = false;
            save_state(&state_path, &plan)?;
            log_line("推送成功");
        }
        done += 1;
    }

    if plan.is_done() {
        log_line(&format!(
            "今日 {} 计划完成 ({}/{})",
            plan.date, plan.completed_samples, plan.target_samples
        ));
    }
    Ok(())
}

pub fn print_status(cfg: &Config) -> Result<(), String> {
    let now = now_timestamp();
    let tm = local_tm(now);
    let mut date_buf = [0u8; 10];
    write_date_buf(&tm, &mut date_buf);
    let sf = state_file(cfg);
    let mut out = String::with_capacity(384);

    let _ = writeln!(out, "仓库: {}", cfg.repo.display());
    let _ = writeln!(out, "状态文件: {}", sf.display());
    out.push_str("当前时间: ");
    write_local_timestamp(&mut out, now);
    out.push('\n');
    let start_h = cfg.window_start_secs / 3600;
    let start_m = (cfg.window_start_secs % 3600) / 60;
    let end_h = cfg.window_end_secs / 3600;
    let end_m = (cfg.window_end_secs % 3600) / 60;
    let _ = writeln!(
        out,
        "随机时间窗: {start_h:02}:{start_m:02}..{end_h:02}:{end_m:02}，采样次数范围: {}..={}",
        cfg.min_samples, cfg.max_samples
    );
    match active_lock_pid(&cfg.state_dir) {
        Some(pid) => {
            let _ = writeln!(out, "进程状态: 运行中 (pid {pid})");
        }
        None => out.push_str("进程状态: 未运行\n"),
    }
    match load_state(&sf) {
        Some(plan) if plan.date.as_bytes() == date_buf => {
            let phase = if plan.is_done() {
                "已完成"
            } else if plan.next_run_at().is_some_and(|t| now < t) {
                "等待到点"
            } else {
                "待执行/执行中"
            };
            let _ = writeln!(
                out,
                "今日计划: {} · 采样 {}/{} · {}{}",
                plan.date,
                plan.completed_samples,
                plan.target_samples,
                phase,
                if plan.pending_push {
                    " · 待推送"
                } else {
                    ""
                }
            );
            if let Some(next_at) = plan.next_run_at() {
                out.push_str("下次执行: ");
                write_local_timestamp(&mut out, next_at);
                out.push('\n');
            }
        }
        Some(plan) => {
            let _ = writeln!(
                out,
                "今日计划: 尚未生成 (状态文件保留 {} 的计划 {}/{})",
                plan.date, plan.completed_samples, plan.target_samples
            );
        }
        None => out.push_str("今日计划: 尚未生成\n"),
    }
    write_stdout(out.as_bytes());
    Ok(())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn current_uid() -> Result<u32, String> {
    Ok(unsafe { getuid() })
}

pub fn install_service(repo: &Path) -> Result<PathBuf, String> {
    let exe = env::current_exe().map_err(|e| format!("无法获取可执行文件路径: {e}"))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let home = env::var("HOME").map_err(|_| "HOME 环境变量未设置".to_string())?;
    let launch_agents = Path::new(&home).join("Library/LaunchAgents");
    let logs_dir = Path::new(&home).join("Library/Logs");
    fs::create_dir_all(&launch_agents)
        .map_err(|e| format!("无法创建 {}: {e}", launch_agents.display()))?;
    fs::create_dir_all(&logs_dir).map_err(|e| format!("无法创建 {}: {e}", logs_dir.display()))?;

    let plist_path = launch_agents.join(format!("{LAUNCHD_LABEL}.plist"));
    let log_path = logs_dir.join("env-snapshot.log");
    let exe_xml = xml_escape(&exe.to_string_lossy());
    let repo_xml = xml_escape(&repo.to_string_lossy());
    let log_xml = xml_escape(&log_path.to_string_lossy());
    let path_env = xml_escape(&format!(
        "{home}/.bun/bin:{home}/.cargo/bin:{home}/.local/share/mise/shims:{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    ));

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_xml}</string>
        <string>daemon</string>
        <string>--repo</string>
        <string>{repo_xml}</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{repo_xml}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_env}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>{log_xml}</string>
    <key>StandardErrorPath</key>
    <string>{log_xml}</string>
</dict>
</plist>
"#
    );

    fs::write(&plist_path, plist)
        .map_err(|e| format!("写入 {} 失败: {e}", plist_path.display()))?;

    let uid = current_uid()?;
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{LAUNCHD_LABEL}");

    let _ = Command::new("launchctl")
        .args(["bootout", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let bootstrap = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist_path)
        .status()
        .map_err(|e| format!("执行 launchctl bootstrap 失败: {e}"))?;
    if !bootstrap.success() {
        return Err(format!("launchctl bootstrap 失败: {bootstrap}"));
    }

    let enable = Command::new("launchctl")
        .args(["enable", &service])
        .status()
        .map_err(|e| format!("执行 launchctl enable 失败: {e}"))?;
    if !enable.success() {
        return Err(format!("launchctl enable 失败: {enable}"));
    }

    let _ = Command::new("launchctl")
        .args(["kickstart", "-k", &service])
        .status();

    log_line(&format!(
        "已安装并启动 LaunchAgent: {} (日志: {})",
        plist_path.display(),
        log_path.display()
    ));
    Ok(plist_path)
}

pub fn uninstall_service() -> Result<(), String> {
    let home = env::var("HOME").map_err(|_| "HOME 环境变量未设置".to_string())?;
    let plist_path = Path::new(&home)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"));
    let uid = current_uid()?;
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{LAUNCHD_LABEL}");

    let _ = Command::new("launchctl")
        .args(["bootout", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if plist_path.exists() {
        fs::remove_file(&plist_path)
            .map_err(|e| format!("删除 {} 失败: {e}", plist_path.display()))?;
    }
    log_line(&format!("已卸载 LaunchAgent: {}", plist_path.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date_from_str(value: &str) -> LocalDate {
        let mut parts = value.split('-');
        let year: i32 = parts.next().unwrap().parse().unwrap();
        let month: u32 = parts.next().unwrap().parse().unwrap();
        let day: u32 = parts.next().unwrap().parse().unwrap();
        LocalDate { year, month, day }
    }

    fn weekday_label(date: LocalDate) -> &'static str {
        let tm = local_tm(local_midnight_timestamp(date));
        match tm.tm_wday {
            0 => "周日",
            1 => "周一",
            2 => "周二",
            3 => "周三",
            4 => "周四",
            5 => "周五",
            6 => "周六",
            _ => "未知",
        }
    }

    fn test_cfg() -> Config {
        Config {
            repo: PathBuf::from("."),
            state_dir: PathBuf::from("/tmp/env-snapshot-test-state"),
            window_start_secs: parse_hhmm("08:00").unwrap(),
            window_end_secs: parse_hhmm("23:00").unwrap(),
            min_samples: DEFAULT_MIN_SAMPLES,
            max_samples: DEFAULT_MAX_SAMPLES,
            no_push: true,
            activity_root: None,
        }
    }

    #[test]
    fn parses_hhmm() {
        assert_eq!(parse_hhmm("08:00").unwrap(), 8 * 3600);
        assert_eq!(parse_hhmm("23:59").unwrap(), 23 * 3600 + 59 * 60);
        assert!(parse_hhmm("24:00").is_err());
        assert!(parse_hhmm("08-00").is_err());
    }

    #[test]
    fn random_inclusive_stays_in_bounds() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let value = random_inclusive(10, 30);
            assert!((10..=30).contains(&value));
            seen.insert(value);
        }
        assert!(seen.len() > 1);
        assert_eq!(random_inclusive(5, 5), 5);
    }

    #[test]
    fn state_roundtrip() {
        let plan = DayPlan {
            date: "2026-12-19".to_string(),
            target_samples: 12,
            completed_samples: 3,
            pending_push: true,
            times: vec![1_790_000_000, 1_790_001_000, 1_790_002_000],
        };
        let text = plan.to_state_string();
        assert_eq!(DayPlan::from_state_string(&text), Some(plan));
    }

    #[test]
    fn schedule_is_spread_inside_window() {
        let times = generate_schedule(20, 1_000_000, 1_054_000);
        assert_eq!(times.len(), 20);
        for w in times.windows(2) {
            assert!(w[1] > w[0]);
            assert!(w[1] - w[0] >= 60);
        }
        assert!(times[0] >= 1_000_000);
        assert!(*times.last().unwrap() < 1_054_000);
    }

    #[test]
    fn new_plan_respects_window_and_commit_bounds() {
        let cfg = test_cfg();
        let date = date_from_str("2026-12-19");
        let midnight = local_midnight_timestamp(date);
        let now_before_window = midnight;
        let window_start = midnight + cfg.window_start_secs as i64;
        let window_end = midnight + cfg.window_end_secs as i64;
        for _ in 0..50 {
            let plan = new_plan(date, &cfg, now_before_window);
            assert_eq!(plan.date, "2026-12-19");
            assert!(
                (cfg.min_samples..=cfg.max_samples).contains(&plan.target_samples),
                "target={}",
                plan.target_samples
            );
            assert_eq!(plan.times.len(), plan.target_samples as usize);
            assert!(plan.times[0] >= window_start);
            assert!(*plan.times.last().unwrap() <= window_end);
            assert_eq!(plan.completed_samples, 0);
            assert!(!plan.pending_push);
        }
        let late = new_plan(date, &cfg, window_end + 60);
        assert_eq!(late.target_samples, 0);
        assert!(late.times.is_empty());
    }

    #[test]
    fn formats_weekday_and_hms() {
        let date = date_from_str("2026-12-19");
        assert_eq!(weekday_label(date), "周六");
        assert_eq!(format_hms(8 * 3600 + 5 * 60), "08:05");
    }
}
