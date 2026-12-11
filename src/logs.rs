use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config::{cache_dir, LogLevel};

/// 当前日志文件。
static FILE: Mutex<Option<File>> = Mutex::new(None);
/// 当前日志文件路径。
static PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
/// 是否记录“全部”（含调试）日志。
static ALL: AtomicBool = AtomicBool::new(false);
/// 最近一条错误日志及其发生时间，供界面底部短暂展示。
static LATEST_ERROR: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// 最多保留的日志文件数量，超出后删除最旧的记录。
const MAX_LOG_FILES: usize = 20;

/// 创建本次运行的日志文件，文件名为 `YYYYMMdd-hh-mm-ss.log`，存放于 `.nrel-cache/logs`。
///
/// Windows 文件名不允许出现冒号，因此时间部分用短横线分隔。
pub fn init(level: LogLevel) -> Result<PathBuf> {
    let dir = cache_dir().join("logs");
    fs::create_dir_all(&dir).with_context(|| format!("无法创建日志目录 {}", dir.display()))?;
    let (date, time) = now_parts();
    let stem = format!(
        "{date:08}-{:02}-{:02}-{:02}",
        time.0, time.1, time.2
    );
    let path = dir.join(format!("{stem}.log"));
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("无法创建日志文件 {}", path.display()))?;

    if let Ok(mut guard) = FILE.lock() {
        *guard = Some(file);
    }
    if let Ok(mut guard) = PATH.lock() {
        *guard = Some(path.clone());
    }
    set_level(level);
    info(format!(
        "==== NREL 启动器 v{} 启动，日志等级：{} ====",
        env!("CARGO_PKG_VERSION"),
        level.label()
    ));
    info(format!(
        "平台：{} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    if let Ok(exe) = std::env::current_exe() {
        info(format!("可执行文件：{}", exe.display()));
    }
    prune(&dir, &path);
    Ok(path)
}

/// 删除超出保留数量的旧日志，当前日志始终保留。
fn prune(dir: &std::path::Path, current: &std::path::Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path != current && path.extension().is_some_and(|ext| ext == "log")
        })
        .collect();
    // 文件名以日期时间开头，按名称排序即为从旧到新。
    files.sort();
    let excess = files.len().saturating_sub(MAX_LOG_FILES.saturating_sub(1));
    for path in files.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
}

pub fn set_level(level: LogLevel) {
    ALL.store(matches!(level, LogLevel::All), Ordering::Relaxed);
}

/// 当前日志文件路径。
pub fn path() -> Option<PathBuf> {
    PATH.lock().ok().and_then(|guard| guard.clone())
}

/// 记录信息级日志。
pub fn info(message: impl fmt::Display) {
    write("INFO", &message.to_string());
}

/// 记录错误级日志，同时更新界面底部展示的最新错误。
pub fn error(message: impl fmt::Display) {
    let message = message.to_string();
    if let Ok(mut guard) = LATEST_ERROR.lock() {
        *guard = Some((message.clone(), Instant::now()));
    }
    write("ERROR", &message);
}

/// 取最近 `max_age` 内的一条错误日志，用于界面底部提示。
pub fn latest_error(max_age: Duration) -> Option<String> {
    let guard = LATEST_ERROR.lock().ok()?;
    let (message, at) = guard.as_ref()?;
    (at.elapsed() <= max_age).then(|| message.clone())
}

/// 捕获 panic 并写入日志，便于排查异常退出。
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = if let Some(text) = payload.downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = payload.downcast_ref::<String>() {
            text.clone()
        } else {
            "未知错误".to_string()
        };
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_default();
        error(format!("程序异常退出：{message}（{location}）"));
        default(info);
    }));
}

/// 仅在“全部”等级下记录调试日志（消息按需构造）。
pub fn detail(message: impl FnOnce() -> String) {
    if ALL.load(Ordering::Relaxed) {
        write("DEBUG", &message());
    }
}

fn write(tag: &str, message: &str) {
    // 日志文件名已按日期区分，行内只记录时间。
    let (_, time) = now_parts();
    if let Ok(mut guard) = FILE.lock()
        && let Some(file) = guard.as_mut()
    {
        let _ = writeln!(
            file,
            "[{:02}:{:02}:{:02}] [{tag}] {message}",
            time.0, time.1, time.2
        );
        let _ = file.flush();
    }
}

/// 返回本地日期（YYYYMMDD）与时间（时、分、秒）。
fn now_parts() -> (u32, (u8, u8, u8)) {
    let (year, month, day, hour, minute, second) = platform_parts();
    (
        year as u32 * 10000 + month as u32 * 100 + day as u32,
        (hour, minute, second),
    )
}

#[cfg(windows)]
fn platform_parts() -> (u16, u8, u8, u8, u8, u8) {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    // SAFETY: GetLocalTime 只写入调用方提供的 SYSTEMTIME。
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut st) };
    (
        st.wYear,
        st.wMonth as u8,
        st.wDay as u8,
        st.wHour as u8,
        st.wMinute as u8,
        st.wSecond as u8,
    )
}

#[cfg(not(windows))]
fn platform_parts() -> (u16, u8, u8, u8, u8, u8) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        + local_offset_secs();
    let days = seconds.div_euclid(86400);
    let rest = seconds.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    (
        year as u16,
        month as u8,
        day as u8,
        (rest / 3600) as u8,
        ((rest / 60) % 60) as u8,
        (rest % 60) as u8,
    )
}

/// 非 Windows 平台通过 `date +%z` 取一次本地时区偏移。
#[cfg(not(windows))]
fn local_offset_secs() -> i64 {
    use std::sync::OnceLock;

    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let Ok(output) = std::process::Command::new("date").arg("+%z").output() else {
            return 0;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let text = text.trim();
        let bytes = text.as_bytes();
        if bytes.len() < 5 {
            return 0;
        }
        let sign = match bytes[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return 0,
        };
        let hours: i64 = text[1..3].parse().unwrap_or(0);
        let minutes: i64 = text[3..5].parse().unwrap_or(0);
        sign * (hours * 3600 + minutes * 60)
    })
}

/// 由 Unix 天数换算公历年月日（UTC）。
#[cfg(not(windows))]
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year as i32, month as u32, day as u32)
}
