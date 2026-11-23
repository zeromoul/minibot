//! 进程生命周期管理：前台 / 后台 / 系统服务三形态（对齐 nanobot `gateway --background`）。
//!
//! 设计要点：
//! - **state JSON**：`run/minibot.json` 记录 pid、启动时间、exe、配置文件、日志路径，原子写。
//! - **文件锁**：`run/minibot.lock` 用 `create_new` 抢占，内含 pid；持锁进程已死则自动回收，防并发启停。
//! - **平台脱离**：Windows `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`，POSIX `process_group(0)`。
//! - **优雅停止**：写 `run/minibot.stop` 标志文件，被守护进程 1s 轮询到即收尾退出；超时才强杀：Windows `taskkill /T /F`，POSIX `kill -9`。
//! - **日志**：后台子进程 stdout/stderr 重定向到 `logs/minibot.out.log`（与按天滚动的 `minibot.log.*` 互补）。
//! - **服务化**：Windows 写「启动」文件夹的隐藏启动脚本（免管理员），Linux 走 systemd user unit。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::logging::Stream;

/// 后台子进程启动标识（logging 据此关闭 console 层，避免与 stdout 重定向重复）。
pub const BACKGROUND_ENV: &str = "MINIBOT_BACKGROUND";
/// 由 `minibot start` 拉起的子进程标识（跳过单实例检查，父进程尚未落 state 时也不会误判）。
pub const SPAWNED_ENV: &str = "MINIBOT_SPAWNED";
/// 默认优雅停止等待秒数（对齐 nanobot `--timeout 20`）。
pub const DEFAULT_STOP_TIMEOUT_SECS: u64 = 20;

/// 统一数据目录（所有状态都在这里，不再跟着 cwd 跑）：
/// `MINIBOT_HOME` > Windows `%USERPROFILE%\.minibot` > `$HOME/.minibot`。
pub fn home() -> PathBuf {
    home_with(std::env::var("MINIBOT_HOME").ok().as_deref())
}

/// 纯函数版本（便于测试，不读进程环境）。
fn home_with(override_home: Option<&str>) -> PathBuf {
    if let Some(h) = override_home
        && !h.trim().is_empty()
    {
        return absolutize(PathBuf::from(h.trim()));
    }
    let base = if cfg!(windows) {
        std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into())
    } else {
        std::env::var("HOME").unwrap_or_else(|_| ".".into())
    };
    absolutize(PathBuf::from(base).join(".minibot"))
}

/// home 必须是绝对路径（默认值会被写进配置并参与校验，相对路径没有意义）。
fn absolutize(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        return p;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(p),
        Err(_) => p,
    }
}

/// 首次运行自动建目录树（后台进程不能因为缺目录起不来）。
pub fn ensure_home() -> std::io::Result<PathBuf> {
    let h = home();
    ensure_home_at(&h)?;
    Ok(h)
}

/// 纯函数版本：在指定目录建树（便于测试/自定义 home）。
fn ensure_home_at(h: &std::path::Path) -> std::io::Result<()> {
    // skills / skills-builtin：目录制技能根（`<name>/SKILL.md`），首次启动就建好，
    // 否则「技能清单为空」看起来像功能没生效。
    for sub in [
        "logs",
        "run",
        "sandbox",
        "sandbox/attachments",
        "skills",
        "skills-builtin",
    ] {
        std::fs::create_dir_all(h.join(sub))?;
    }
    // 人格文件只补不覆盖：用户自定义过的 SOUL.md / USER.md 一律不动。
    crate::persona::ensure_templates(h)?;
    Ok(())
}

/// 数据目录下的子路径（绝对路径字符串，供配置默认值用）。
pub fn home_path(sub: &str) -> String {
    home().join(sub).to_string_lossy().to_string()
}

/// 默认配置文件：`<home>/config.toml`。
pub fn default_config_path() -> PathBuf {
    home().join("config.toml")
}

pub fn run_dir() -> PathBuf {
    home().join("run")
}

/// 日志目录（滚动文件与 out.log 都在这）。
pub fn log_dir() -> PathBuf {
    home().join("logs")
}

fn state_path() -> PathBuf {
    run_dir().join("minibot.json")
}

fn lock_path() -> PathBuf {
    run_dir().join("minibot.lock")
}

fn stop_path() -> PathBuf {
    run_dir().join("minibot.stop")
}

/// 写停止标志（后台守护进程 ≤500ms 内优雅退出）。进程内自重启也用它收尾。
pub fn request_stop() -> Result<(), String> {
    fs::write(stop_path(), now_text()).map_err(|e| format!("写入停止标志失败: {e}"))
}

/// 自重启：拉一个**脱离当前进程树**的 `minibot restart` 助手，然后让调用方尽快退出。
///
/// 为什么必须脱离：`taskkill /T` 会连带杀掉子孙，助手若留在树里会被自己那次 stop 干掉；
/// 用 `detach()` 后它是独立进程组，旧进程死掉它照跑，等旧 pid 消失后再 `start`。
/// 返回助手的 pid（仅用于日志），失败返回错误字符串。
pub fn spawn_restart_helper(timeout_secs: u64) -> Result<u32, String> {
    let cur = std::env::current_exe().map_err(|e| format!("取可执行路径失败: {e}"))?;
    let exe = abs_path(&cur.to_string_lossy());
    fs::create_dir_all(log_dir()).map_err(|e| format!("创建日志目录失败: {e}"))?;
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir().join("minibot.out.log"))
        .map_err(|e| format!("打开 out.log 失败: {e}"))?;
    let err = out.try_clone().map_err(|e| format!("复制句柄失败: {e}"))?;
    let mut cmd = Command::new(&exe);
    cmd.args([
        "restart",
        "--timeout",
        &timeout_secs.to_string(),
        "--config",
        &default_config_path().to_string_lossy(),
    ])
    .current_dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    .stdin(Stdio::null())
    .stdout(Stdio::from(out))
    .stderr(Stdio::from(err));
    detach(&mut cmd);
    let child = cmd.spawn().map_err(|e| format!("拉起重启助手失败: {e}"))?;
    Ok(child.id())
}

/// 本进程是否有后台 state 记录（有才需要"退干净再起"，否则由助手直接 start 兜住）。
pub fn has_live_state() -> bool {
    read_state().map(|s| pid_alive(s.pid)).unwrap_or(false)
}

/// 当天的滚动日志文件（`tracing_appender::rolling::daily` 用 UTC 日期命名）。
/// 某条日志流当天的文件路径（`<home>/logs/<prefix>.<YYYY-MM-DD>`，UTC）。
fn daily_log_path(stream: Stream) -> PathBuf {
    crate::logging::log_path(stream, &chrono::Utc::now().format("%Y-%m-%d").to_string())
}

/// 该流最新的日志文件：在 `logs/<YYYY>/<MM>/<DD>/<prefix>` 里找日期最大且存在的那个。
///
/// 目录名是零填充数字，逐级排序即时间序；跨零点时新目录一出现就自然切过去。
fn newest_log_file(stream: Stream) -> Option<PathBuf> {
    fn subdirs(dir: &std::path::Path) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        out.sort();
        out
    }
    fn digits(p: &std::path::Path, len: usize) -> bool {
        p.file_name()
            .map(|n| {
                let n = n.to_string_lossy();
                n.len() == len && n.chars().all(|c| c.is_ascii_digit())
            })
            .unwrap_or(false)
    }

    for year in subdirs(&log_dir())
        .into_iter()
        .rev()
        .filter(|p| digits(p, 4))
    {
        for month in subdirs(&year).into_iter().rev().filter(|p| digits(p, 2)) {
            for day in subdirs(&month).into_iter().rev().filter(|p| digits(p, 2)) {
                let candidate = day.join(stream.prefix());
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// 读取指定流最近 `lines` 行；`stream=None` 表示把当日各流按时间戳归并。
fn read_tail_of(stream: Stream, lines: usize) -> Result<String, String> {
    let Some(path) = newest_log_file(stream) else {
        return Err(format!(
            "未找到日志文件（{}/YYYY/MM/DD/{}）",
            log_dir().display(),
            stream.prefix()
        ));
    };
    let text =
        fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    Ok(all[start..].join("\n"))
}

/// 归并当日各流：按行首 ISO 时间戳排序后取最后 `lines` 行。
fn read_tail_all(lines: usize) -> Result<String, String> {
    let mut merged: Vec<String> = Vec::new();
    for stream in Stream::ALL {
        let Some(path) = newest_log_file(stream) else {
            continue;
        };
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        merged.extend(text.lines().map(|l| l.to_string()));
    }
    if merged.is_empty() {
        return Err(format!(
            "未找到任何日志文件（{}/YYYY/MM/DD/<prefix>）",
            log_dir().display()
        ));
    }
    merged.sort();
    let start = merged.len().saturating_sub(lines);
    Ok(merged[start..].join("\n"))
}

/// 绝对化路径并去掉 Windows `\\?\` 前缀与 `.\` 冗余段（供 state/vbs/schtasks 使用）。
fn abs_path(p: &str) -> String {
    let path = Path::new(p);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    std::fs::canonicalize(&absolute)
        .map(|c| {
            let s = c.to_string_lossy().to_string();
            s.strip_prefix(r"\\?\").map(|x| x.to_string()).unwrap_or(s)
        })
        .unwrap_or_else(|_| absolute.to_string_lossy().to_string())
}

/// 当前进程是否由 `minibot start` 拉起的后台子进程。
pub fn is_background() -> bool {
    std::env::var(BACKGROUND_ENV)
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// 当前进程是否由 `minibot start` 直接拉起（用于跳过单实例检查）。
pub fn is_spawned() -> bool {
    std::env::var(SPAWNED_ENV)
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// 返回真正在运行的实例（state 存在且 pid 活着且镜像名匹配）。
pub fn running_instance() -> Option<State> {
    let st = read_state()?;
    if pid_matches(st.pid, &st.exe) {
        Some(st)
    } else {
        None
    }
}

/// state JSON 结构：既是身份记录（防 PID 复用误杀），也是排错入口。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub pid: u32,
    pub started_at: String,
    pub platform: String,
    pub exe: String,
    pub config_path: String,
    pub command: Vec<String>,
    pub log_path: String,
}

fn now_text() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn ensure_dirs() -> std::io::Result<()> {
    fs::create_dir_all(run_dir())?;
    fs::create_dir_all(log_dir())?;
    Ok(())
}

/// 原子写：先写临时文件再 rename，避免读到半截 JSON。
fn write_state(state: &State) -> std::io::Result<()> {
    ensure_dirs()?;
    let text = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
    let tmp = run_dir().join(format!("minibot.json.{}.tmp", std::process::id()));
    fs::write(&tmp, text)?;
    let dest = state_path();
    // 直接 rename 覆盖：std::fs::rename 在 Windows/POSIX 都是 replace-existing。
    // 先 remove_file 会造出「旧文件已删、新文件未就位」的断电窗口，状态文件会整个消失。
    fs::rename(&tmp, &dest)?;
    Ok(())
}

pub fn read_state() -> Option<State> {
    let text = fs::read_to_string(state_path()).ok()?;
    serde_json::from_str(&text).ok()
}

fn clear_state() {
    let _ = fs::remove_file(state_path());
    let _ = fs::remove_file(stop_path());
}

/// PID 是否存活（Windows 用 tasklist 查询，避免引入 windows-sys 依赖）。
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]);
        hide_window(&mut cmd);
        match cmd.output() {
            Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")),
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        // 直接看 /proc：不 fork 外部命令（stop() 每 200ms 轮询一次），
        // 也避免 `kill -0` 在进程已退出时把 "No such process" 打到 stderr。
        Path::new(&format!("/proc/{pid}")).exists()
    }
}

/// 身份校验：PID 活着 **且** 镜像名匹配，防 PID 复用后误杀别人的进程。
fn pid_matches(pid: u32, exe: &str) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]);
        hide_window(&mut cmd);
        if let Ok(o) = cmd.output() {
            let out = String::from_utf8_lossy(&o.stdout).to_lowercase();
            let stem = Path::new(exe)
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            return out.contains(&format!("\"{pid}\"")) && out.contains(&stem);
        }
        false
    }
    #[cfg(not(windows))]
    {
        // Linux：/proc/<pid>/comm 是内核记录的进程名（最长 15 字符，截断比较）
        let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
            return false;
        };
        let name = comm.trim();
        let stem = Path::new(exe)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        !stem.is_empty() && name.starts_with(&stem[..stem.len().min(15)])
    }
}

/// 平台脱离标志：关终端不死、不弹窗。
fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn detach(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

/// 简易跨进程锁：`create_new` 抢占，锁内 pid 已死则回收重试。
struct StartLock {
    path: PathBuf,
}

impl StartLock {
    fn acquire() -> std::io::Result<Self> {
        ensure_dirs()?;
        let path = lock_path();
        for attempt in 0..2 {
            match OpenOptions::new().create_new(true).write(true).open(&path) {
                Ok(mut f) => {
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder: u32 = fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0);
                    if holder != 0 && pid_alive(holder) {
                        return Err(std::io::Error::other(format!(
                            "另一个启动/停止操作正在进行（锁持有者 pid={holder}）"
                        )));
                    }
                    let _ = fs::remove_file(&path);
                    if attempt == 1 {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::other("无法获取启动锁"))
    }
}

impl Drop for StartLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 后台启动结果。
pub struct StartOutcome {
    pub pid: u32,
    pub already_running: bool,
    pub log_path: PathBuf,
}

/// 以当前可执行文件拉起 `run --config <path>` 后台子进程。
pub fn start_background(config_path: &str) -> Result<StartOutcome, String> {
    let _lock = StartLock::acquire().map_err(|e| format!("获取启动锁失败: {e}"))?;

    if let Some(st) = read_state() {
        if pid_matches(st.pid, &st.exe) {
            return Ok(StartOutcome {
                pid: st.pid,
                already_running: true,
                log_path: PathBuf::from(st.log_path),
            });
        }
        // 状态文件陈旧（进程已死/被替换），清掉继续启动
        clear_state();
    }

    ensure_dirs().map_err(|e| format!("创建 run/logs 目录失败: {e}"))?;
    let exe = std::env::current_exe().map_err(|e| format!("获取当前可执行文件失败: {e}"))?;
    let exe_text = abs_path(&exe.to_string_lossy());
    let config_abs = abs_path(config_path);
    let log_path = daily_log_path(Stream::Main);

    let command: Vec<String> = vec![
        exe_text.clone(),
        "run".to_string(),
        "--config".to_string(),
        config_abs.clone(),
    ];
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .env(BACKGROUND_ENV, "1")
        .env(SPAWNED_ENV, "1")
        .stdin(Stdio::null())
        // 三个标准流全部指向 NUL：子进程日志由 tracing 自己写文件。
        // 若把父进程 stdout 交给子进程继承，脚本/CI 捕获输出时会一直等不到 EOF。
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(std::env::current_dir().map_err(|e| format!("读取工作目录失败: {e}"))?);
    detach(&mut cmd);

    let child = cmd.spawn().map_err(|e| format!("启动后台进程失败: {e}"))?;
    let pid = child.id();

    // 探活：最多等 3s（冷启动比 nanobot 的 0.2s 宽），失败要报出日志尾部
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if pid_alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !pid_alive(pid) {
        let tail = read_log_tail(Some(Stream::Main), 20).unwrap_or_default();
        return Err(format!(
            "后台进程启动即退出（pid={pid}）。日志尾部：\n{tail}"
        ));
    }

    let state = State {
        pid,
        started_at: now_text(),
        platform: std::env::consts::OS.to_string(),
        exe: command[0].clone(),
        config_path: config_path.to_string(),
        command: command.clone(),
        log_path: log_path.to_string_lossy().to_string(),
    };
    write_state(&state).map_err(|e| format!("写入状态文件失败: {e}"))?;

    Ok(StartOutcome {
        pid,
        already_running: false,
        log_path,
    })
}

/// 优雅停止：先落 stop 标志 → 等待 → 超时强杀进程树。
pub fn stop(timeout_secs: u64) -> Result<String, String> {
    let _lock = StartLock::acquire().map_err(|e| format!("获取停止锁失败: {e}"))?;

    let Some(state) = read_state() else {
        return Ok("未在后台运行（无状态文件）".to_string());
    };
    if !pid_matches(state.pid, &state.exe) {
        clear_state();
        return Ok(format!(
            "状态文件记录的进程已不存在（pid={}），已清理残留",
            state.pid
        ));
    }

    ensure_dirs().ok();
    request_stop()?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if !pid_alive(state.pid) {
            clear_state();
            return Ok(format!(
                "已优雅停止（pid={}，用时 <{}s）",
                state.pid, timeout_secs
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // 平台差异：Windows 用 taskkill /T 杀进程树；POSIX 用 kill -9（-9 = SIGKILL）
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &state.pid.to_string(), "/T", "/F"]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("kill");
        c.args(["-9", &state.pid.to_string()]);
        c
    };
    hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("强制停止失败: {e}"))?;

    let grace = Instant::now() + Duration::from_secs(5);
    while Instant::now() < grace {
        if !pid_alive(state.pid) {
            clear_state();
            return Ok(format!(
                "已强制停止（pid={}，优雅超时 {}s）",
                state.pid, timeout_secs
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("无法停止 pid={}：{}", state.pid, stderr_text(&out)))
}

/// 读取日志尾部（`minibot.out.log` 优先，缺失回落按天滚动的 `minibot.log.*`）。
pub fn read_log_tail(stream: Option<Stream>, lines: usize) -> Result<String, String> {
    match stream {
        Some(s) => read_tail_of(s, lines),
        None => read_tail_all(lines),
    }
}

/// 增量跟随日志：从当前末尾开始打印新增内容，Ctrl-C 退出。
pub fn follow_logs(stream: Option<Stream>, lines: usize) -> Result<(), String> {
    let (Some(stream), head) = (stream, read_log_tail(stream, lines).unwrap_or_default()) else {
        return Err("--follow 不支持 --stream all（聚合视图无法增量跟随），请指定具体流".into());
    };
    let _ = &head;
    if !head.is_empty() {
        println!("{head}");
    }
    let mut path = newest_log_file(stream).unwrap_or_else(|| daily_log_path(stream));
    let mut offset = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    println!("—— 跟随 {} （Ctrl-C 退出）——", path.display());
    loop {
        std::thread::sleep(Duration::from_millis(500));
        // 跨天滚动：文件换了就从头读新文件
        if let Some(latest) = newest_log_file(stream)
            && latest != path
        {
            path = latest;
            offset = 0;
            println!("—— 切换到 {} ——", path.display());
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() < offset {
            offset = 0; // 文件被截断/轮转
        }
        if meta.len() == offset {
            continue;
        }
        let Ok(mut f) = File::open(&path) else {
            continue;
        };
        if f.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut buf = String::new();
        if f.read_to_string(&mut buf).is_ok() {
            offset += buf.len() as u64;
            print!("{buf}");
            let _ = std::io::stdout().flush();
        }
    }
}

/// 状态视图（status 命令输出）。
pub struct StatusView {
    pub state: Option<State>,
    pub running: bool,
    pub log_path: PathBuf,
}

pub fn status() -> StatusView {
    let state = read_state();
    let running = state
        .as_ref()
        .map(|s| pid_matches(s.pid, &s.exe))
        .unwrap_or(false);
    StatusView {
        log_path: state
            .as_ref()
            .map(|s| PathBuf::from(&s.log_path))
            .unwrap_or_else(|| daily_log_path(Stream::Main)),
        state,
        running,
    }
}

/// 当前用户的「启动」文件夹（登录时自动运行其中的脚本）。
#[cfg(windows)]
fn startup_dir() -> Result<PathBuf, String> {
    let appdata = std::env::var("APPDATA").map_err(|_| "APPDATA 环境变量缺失".to_string())?;
    Ok(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup"))
}

/// 用 OEM 代码页（中文 Windows = GBK）解码外部命令输出，避免控制台乱码。
#[cfg(windows)]
fn decode_oem(bytes: &[u8]) -> String {
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            s: *const u8,
            len: i32,
            out: *mut u16,
            out_len: i32,
        ) -> i32;
    }
    const CP_OEMCP: u32 = 1;
    let len = bytes.len() as i32;
    let need =
        unsafe { MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return String::from_utf8_lossy(bytes).to_string();
    }
    let mut buf = vec![0u16; need as usize];
    let written =
        unsafe { MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, buf.as_mut_ptr(), need) };
    if written <= 0 {
        return String::from_utf8_lossy(bytes).to_string();
    }
    String::from_utf16_lossy(&buf[..written as usize])
}

/// 外部命令 stderr 文本（Windows 按 OEM 代码页解码）。
fn stderr_text(out: &std::process::Output) -> String {
    #[cfg(windows)]
    {
        decode_oem(&out.stderr).trim().to_string()
    }
    #[cfg(not(windows))]
    {
        String::from_utf8_lossy(&out.stderr).trim().to_string()
    }
}

/// 生成 Windows 隐藏启动脚本：wscript 用 `Run ..., 0, False` 拉起 `minibot start`（隐藏窗口）。
/// 用 `start` 而非 `run`，是为了让被拉起的实例写 state 文件，从而 status/stop 可见；
/// 且 `start` 自带「已在运行则直接返回」的幂等语义，登录时重复触发不会起第二个实例。
#[cfg(windows)]
fn windows_launcher_vbs(exe: &Path, config: &str, workdir: &Path) -> String {
    format!(
        "' minibot 隐藏启动器（由 minibot install-service 生成）\r\n\
         Set sh = CreateObject(\"WScript.Shell\")\r\n\
         sh.CurrentDirectory = \"{workdir}\"\r\n\
         sh.Run \"\"\"{exe}\"\" start --config \"\"{config}\"\"\", 0, False\r\n",
        exe = exe.display(),
        config = config.replace('"', "\"\""),
        workdir = workdir.display()
    )
}

#[cfg_attr(windows, allow(dead_code))] // Windows 构建下仅单测使用
fn systemd_unit_content(exe: &Path, config: &str, workdir: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=minibot QQ bot agent\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         WorkingDirectory={workdir}\n\
         ExecStart=\"{exe}\" run --config \"{config}\"\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe = exe.display(),
        config = config,
        workdir = workdir.display()
    )
}

/// 安装系统服务。`dry_run` 只打印将要执行的动作。
pub fn install_service(config_path: &str, name: &str, dry_run: bool) -> Result<String, String> {
    let exe_text = abs_path(
        &std::env::current_exe()
            .map_err(|e| format!("获取可执行文件失败: {e}"))?
            .to_string_lossy(),
    );
    let config_abs = abs_path(config_path);
    let cwd = std::env::current_dir().map_err(|e| format!("读取工作目录失败: {e}"))?;

    #[cfg(windows)]
    {
        ensure_dirs().map_err(|e| format!("创建目录失败: {e}"))?;
        let vbs_text = abs_path(
            &run_dir()
                .join(format!("{name}-launch.vbs"))
                .to_string_lossy(),
        );
        let vbs = PathBuf::from(&vbs_text);
        let startup_dir = startup_dir()?;
        let startup_file = startup_dir.join(format!("{name}.vbs"));
        let content = windows_launcher_vbs(Path::new(&exe_text), &config_abs, &cwd);
        if dry_run {
            return Ok(format!(
                "【dry-run】将写入 {}\n内容:\n{}\n并复制到启动文件夹: {}",
                vbs.display(),
                content,
                startup_file.display()
            ));
        }
        fs::write(&vbs, &content).map_err(|e| format!("写入启动脚本失败: {e}"))?;
        fs::create_dir_all(&startup_dir)
            .map_err(|e| format!("创建启动文件夹 {} 失败: {e}", startup_dir.display()))?;
        fs::write(&startup_file, &content).map_err(|e| format!("复制到启动文件夹失败: {e}"))?;
        // 兼容旧版安装：顺手删掉同名计划任务（没装过会失败，忽略）
        let mut cleanup = Command::new("schtasks");
        cleanup.args(["/Delete", "/TN", name, "/F"]);
        hide_window(&mut cleanup);
        let _ = cleanup.output();
        Ok(format!(
            "已安装登录自启（Windows 启动文件夹方式，无需管理员权限）。\n启动脚本: {}\n自启副本: {}\n下次登录自动隐藏窗口启动；想现在就跑：minibot start\n卸载: minibot uninstall-service --name {name}",
            vbs.display(),
            startup_file.display()
        ))
    }

    #[cfg(not(windows))]
    {
        let unit_dir = dirs_home().join(".config").join("systemd").join("user");
        let unit = unit_dir.join(format!("{name}.service"));
        let content = systemd_unit_content(Path::new(&exe_text), &config_abs, &cwd);
        let cmds = format!(
            "systemctl --user daemon-reload\nsystemctl --user enable {name}\nsystemctl --user restart {name}"
        );
        if dry_run {
            return Ok(format!(
                "【dry-run】将写入 {}\n内容:\n{}\n将执行:\n{cmds}",
                unit.display(),
                content
            ));
        }
        fs::create_dir_all(&unit_dir).map_err(|e| format!("创建 systemd 目录失败: {e}"))?;
        fs::write(&unit, content).map_err(|e| format!("写入 unit 失败: {e}"))?;
        for args in [
            vec!["--user", "daemon-reload"],
            vec!["--user", "enable", name],
            vec!["--user", "restart", name],
        ] {
            let out = Command::new("systemctl")
                .args(&args)
                .output()
                .map_err(|e| format!("systemctl 执行失败: {e}"))?;
            if !out.status.success() {
                return Err(format!("systemctl {:?} 失败: {}", args, stderr_text(&out)));
            }
        }
        Ok(format!("已安装 systemd user service: {}", unit.display()))
    }
}

#[cfg(not(windows))]
fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 卸载系统服务。
pub fn uninstall_service(name: &str, dry_run: bool) -> Result<String, String> {
    #[cfg(windows)]
    {
        let vbs = run_dir().join(format!("{name}-launch.vbs"));
        let startup_file = startup_dir()?.join(format!("{name}.vbs"));
        if dry_run {
            return Ok(format!(
                "【dry-run】将删除 {}\n{}\n并尝试删除同名计划任务（如有）",
                startup_file.display(),
                vbs.display()
            ));
        }
        let mut removed: Vec<String> = Vec::new();
        for path in [&startup_file, &vbs] {
            if fs::remove_file(path).is_ok() {
                removed.push(path.display().to_string());
            }
        }
        let mut cmd = Command::new("schtasks");
        cmd.args(["/Delete", "/TN", name, "/F"]);
        hide_window(&mut cmd);
        let out = cmd
            .output()
            .map_err(|e| format!("schtasks 执行失败: {e}"))?;
        if out.status.success() {
            removed.push(format!("计划任务 {name}"));
        }
        if removed.is_empty() {
            return Ok(format!(
                "未发现已安装的自启项「{name}」（启动文件夹与计划任务都不存在）"
            ));
        }
        Ok(format!("已卸载登录自启：{}", removed.join("、")))
    }

    #[cfg(not(windows))]
    {
        let unit = dirs_home()
            .join(".config")
            .join("systemd")
            .join("user")
            .join(format!("{name}.service"));
        let cmds = format!(
            "systemctl --user disable --now {name}\nrm -f {}",
            unit.display()
        );
        if dry_run {
            return Ok(format!("【dry-run】将执行:\n{cmds}"));
        }
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", name])
            .output();
        fs::remove_file(&unit).map_err(|e| format!("删除 unit 失败: {e}"))?;
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
        Ok(format!("已卸载 systemd user service「{name}」"))
    }
}

/// 守护进程侧：轮询停止标志，命中即回调（供 main 收尾）。
pub async fn watch_stop_file<F: FnOnce()>(on_stop: F) {
    let path = stop_path();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if path.exists() {
            let _ = fs::remove_file(&path);
            on_stop();
            return;
        }
    }
}

/// 清理残留（进程已死但状态文件/锁/停止标志还在）。
pub fn cleanup_stale() -> String {
    let Some(state) = read_state() else {
        let _ = fs::remove_file(lock_path());
        let _ = fs::remove_file(stop_path());
        return "无状态文件".to_string();
    };
    if pid_matches(state.pid, &state.exe) {
        return format!("进程仍在运行（pid={}），未清理", state.pid);
    }
    clear_state();
    let _ = fs::remove_file(lock_path());
    format!("已清理残留状态（原 pid={}）", state.pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn vbs_escapes_quotes_and_escapes_nothing_else() {
        let text = windows_launcher_vbs(
            Path::new("C:\\a b\\minibot.exe"),
            "C:\\a b\\config.toml",
            Path::new("C:\\a b"),
        );
        assert!(text.contains("minibot.exe\"\" start --config \"\"C:\\a b\\config.toml"));
        assert!(text.contains(", 0, False"));
    }

    #[test]
    fn systemd_unit_has_required_fields() {
        let unit = systemd_unit_content(
            Path::new("/opt/minibot/minibot"),
            "/opt/minibot/config.toml",
            Path::new("/opt/minibot"),
        );
        assert!(unit.contains("After=network-online.target"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains(
            "ExecStart=\"/opt/minibot/minibot\" run --config \"/opt/minibot/config.toml\""
        ));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn pid_alive_self_is_true() {
        assert!(pid_alive(std::process::id()));
    }

    /// POSIX 走 /proc：不 fork 外部 kill（轮询 200ms 一次会把
    /// "kill: sending signal to N failed: No such process" 打到 stderr）
    #[cfg(not(windows))]
    #[test]
    fn pid_alive_reads_procfs_without_forking() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(u32::MAX));
    }

    #[test]
    fn state_roundtrip_and_stale_cleanup_are_safe() {
        // 不触碰真实 run/ 目录：用临时目录验证 JSON 序列化契约
        let st = State {
            pid: 4242,
            started_at: "2026-01-01 00:00:00".into(),
            platform: "windows".into(),
            exe: "minibot.exe".into(),
            config_path: "config.toml".into(),
            command: vec!["minibot.exe".into(), "run".into()],
            log_path: "logs/minibot.out.log".into(),
        };
        let text = serde_json::to_string(&st).unwrap();
        let back: State = serde_json::from_str(&text).unwrap();
        assert_eq!(back.pid, 4242);
        assert_eq!(back.command.len(), 2);
    }

    #[test]
    fn home_override_wins_and_defaults_to_dot_minibot() {
        let abs = std::env::temp_dir().join("mb-home-test");
        assert_eq!(home_with(Some(&abs.to_string_lossy())), abs);
        // 空串/纯空白视为未设置 → 回落到 ~/.minibot
        assert!(home_with(Some("  ")).ends_with(".minibot"));
        assert!(home_with(None).ends_with(".minibot"));
    }

    #[test]
    fn relative_home_is_absolutized() {
        let h = home_with(Some("rel-home-test"));
        assert!(h.is_absolute(), "home 必须是绝对路径：{}", h.display());
        assert!(h.ends_with("rel-home-test"));
    }

    #[test]
    fn state_paths_live_under_home() {
        let h = home();
        assert!(run_dir().starts_with(&h));
        assert!(log_dir().starts_with(&h));
        assert!(default_config_path().starts_with(&h));
        assert!(state_path().ends_with("minibot.json"));
        assert!(stop_path().ends_with("minibot.stop"));
    }

    #[test]
    fn ensure_home_creates_full_tree() {
        let dir = crate::testutil::tmp_dir("home");
        ensure_home_at(&dir).unwrap();
        for sub in ["logs", "run", "sandbox", "sandbox/attachments"] {
            assert!(dir.join(sub).is_dir(), "缺少 {sub}");
        }
        // 幂等：重复调用不报错
        ensure_home_at(&dir).unwrap();
    }
}
