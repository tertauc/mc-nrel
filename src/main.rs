mod archive;
mod auth;
mod config;
mod hosts;
mod install;
mod java;
mod lang;
mod launch;
mod logs;
mod manifest;
mod mirror;
mod net;
mod trash;
mod ui;
mod update;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyModifiers};
use crossterm::style::Color;
use unicode_width::UnicodeWidthStr;

use crate::config::{Config, LogLevel, LoginMode, UpdateMode};
use crate::install::VersionJson;
use crate::lang::Lang;
use crate::manifest::{VersionEntry, VersionManifest};
use crate::mirror::MirrorKind;
use crate::net::HttpClient;
use crate::ui::{Ui, UiEvent};

const MAIN_MENU: [&str; 6] = [
    "menu.launch_game",
    "menu.select_version",
    "menu.account",
    "menu.settings",
    "menu.news",
    "menu.exit",
];

/// 版本选择列表中的一行（官方清单版本 + 本地已有版本）。
struct VersionRow {
    id: String,
    kind: String,
    date: String,
    installed: bool,
    local_only: bool,
    /// 是否来自官方未列出的版本清单（UVMC 特供）。
    unlisted: bool,
    /// 已安装时对应的版本文件夹名。
    folder: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VersionScope {
    All,
    Installed,
    Local,
}

impl VersionScope {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Installed,
            Self::Installed => Self::Local,
            Self::Local => Self::All,
        }
    }

    fn label(self) -> String {
        match self {
            Self::All => lang::t("common.all"),
            Self::Installed => lang::t("common.installed"),
            Self::Local => lang::t("common.local"),
        }
    }

    fn matches(self, row: &VersionRow) -> bool {
        match self {
            Self::All => true,
            Self::Installed => row.installed,
            Self::Local => row.local_only,
        }
    }
}

/// Minecraft 登录令牌的保守有效期，留一小时余量。
const MC_TOKEN_LIFETIME: i64 = 24 * 60 * 60;

fn main() {
    // 清理上次更新留下的旧版本文件。
    if let Ok(current) = std::env::current_exe()
        && let Some(dir) = current.parent()
    {
        let _ = std::fs::remove_file(dir.join("nrel-old.exe"));
    }
    hosts::install_console_handler();
    match Ui::enter() {
        Ok(mut ui) => {
            let result = run(&mut ui);
            drop(ui);
            hosts::restore();
            if let Err(err) = result {
                eprintln!("启动器异常退出：{err:#}");
            }
            if RELAUNCH.load(Ordering::SeqCst) {
                update::relaunch();
            }
        }
        Err(err) => eprintln!("无法初始化终端：{err:#}"),
    }
}

fn run(ui: &mut Ui) -> Result<()> {
    let mut cfg = Config::load();
    let client = net::client()?;

    // 每次启动创建独立的日志文件，放在 .nrel-cache 中。
    if let Err(err) = logs::init(cfg.log_level) {
        logs::error(format!("日志初始化失败：{err:#}"));
    }
    logs::info(format!("工作目录：{}", config::work_dir().display()));
    logs::info(format!(
        "账户：{} | 下载源：{} | 游戏目录：{} | 版本隔离：{}",
        cfg.account_label(),
        cfg.mirror.label(),
        cfg.game_dir().display(),
        cfg.isolation_label()
    ));

    lang::ensure(&client, cfg.language, false);
    if !cfg.language_chosen {
        choose_language(ui, &client, &mut cfg)?;
    }

    if cfg.github_accel {
        match hosts::apply(&client) {
            Ok(()) => {}
            Err(err) => logs::info(format!("GitHub 加速未生效：{err:#}")),
        }
    } else {
        // 关闭加速时顺带清理上次可能残留的条目。
        hosts::restore();
    }

    if update::should_check(cfg.update_mode) {
        check_update(ui, &client, &cfg)?;
        if RELAUNCH.load(Ordering::SeqCst) {
            return Ok(());
        }
    }

    let mut manifest = match load_manifest(ui, &client, &cfg, false) {
        Ok(manifest) => Some(manifest),
        Err(err) => {
            ui.alert(
                &lang::t("update.fetch_failed"),
                &format!(
                    "{err:#}\n\n{}",
                    lang::t("update.retry_hint")
                ),
            )?;
            None
        }
    };

    init_threads();

    let mut selected = 0usize;
    loop {
        if QUIT_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        if selected >= MAIN_MENU.len() {
            selected = 0;
        }
        let mut items: Vec<String> = MAIN_MENU.iter().map(|item| lang::t(item)).collect();
        if let Some(manifest) = manifest.as_ref() {
            items[0] = launch_menu_label(&cfg, manifest);
        }
        let mirror_before = cfg.mirror;
        let pending = PENDING_ACTION.lock().unwrap().take();
        // 线程切回时恢复到它原先停留的界面。
        let action = match pending.or_else(|| active_screen().action()) {
            Some(action) => action,
            None => {
                let env = CmdEnv { cfg: &cfg };
                match main_menu(ui, &cfg, manifest.as_ref(), &items, &mut selected, &env)? {
                    Some(action) => action,
                    // 切换线程等操作需要重新按当前线程的界面状态路由。
                    None => continue,
                }
            }
        };
        logs::info(format!("执行操作：{}", action.label()));
        let result = match action {
            MainAction::Launch => match &manifest {
                Some(manifest) => start_game(ui, &client, &mut cfg, manifest),
                None => missing_manifest(ui),
            },
            MainAction::Versions => match manifest.as_mut() {
                Some(manifest) => {
                    let owner = ACTIVE_THREAD.load(Ordering::SeqCst);
                    set_screen(ThreadScreen::Versions);
                    let result = match choose_version(ui, &client, &mut cfg, manifest)? {
                        Some(id) => {
                            cfg.last_version = Some(id);
                            cfg.save()?;
                            start_game(ui, &client, &mut cfg, &*manifest)
                        }
                        None => Ok(()),
                    };
                    // 正常退出该界面才回到主界面；若是切换线程离开，保留原界面。
                    if ACTIVE_THREAD.load(Ordering::SeqCst) == owner {
                        set_screen_at(owner, ThreadScreen::Main);
                    }
                    result
                }
                None => missing_manifest(ui),
            },
            MainAction::Account => {
                let owner = ACTIVE_THREAD.load(Ordering::SeqCst);
                set_screen(ThreadScreen::Account);
                let result = account_menu(ui, &client, &mut cfg);
                if ACTIVE_THREAD.load(Ordering::SeqCst) == owner {
                    set_screen_at(owner, ThreadScreen::Main);
                }
                result
            }
            MainAction::Settings => {
                let owner = ACTIVE_THREAD.load(Ordering::SeqCst);
                set_screen(ThreadScreen::Settings);
                let result = settings_menu(ui, &mut cfg, &client);
                if ACTIVE_THREAD.load(Ordering::SeqCst) == owner {
                    set_screen_at(owner, ThreadScreen::Main);
                }
                result
            }
            MainAction::News => match &manifest {
                Some(manifest) => {
                    let owner = ACTIVE_THREAD.load(Ordering::SeqCst);
                    set_screen(ThreadScreen::News);
                    let result = news_menu(ui, &cfg, manifest);
                    if ACTIVE_THREAD.load(Ordering::SeqCst) == owner {
                        set_screen_at(owner, ThreadScreen::Main);
                    }
                    result
                }
                None => missing_manifest(ui),
            },
            MainAction::Refresh => refresh_manifest(ui, &client, &cfg).map(|fresh| manifest = Some(fresh)),
            MainAction::Exit => break,
        };

        if QUIT_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        match result {
            Ok(()) => {
                if cfg.mirror != mirror_before {
                    match refresh_manifest(ui, &client, &cfg) {
                        Ok(fresh) => manifest = Some(fresh),
                        Err(err) => {
                            ui.alert(
                                &lang::t("update.switch_failed"),
                                &format!("{err:#}"),
                            )?;
                            manifest = None;
                        }
                    }
                }
            }
            Err(err) => {
                logs::error(format!("{err:#}"));
                ui.alert(&lang::t("dialog.operation_failed"), &format!("{err:#}"))?
            }
        }
    }

    Ok(())
}

/// 主菜单可触发的动作。
#[derive(Clone, Copy)]
enum MainAction {
    Launch,
    Versions,
    Account,
    Settings,
    News,
    Refresh,
    Exit,
}

impl MainAction {
    fn label(self) -> String {
        match self {
            Self::Launch => lang::t("menu.launch_game"),
            Self::Versions => lang::t("menu.select_version"),
            Self::Account => lang::t("menu.account"),
            Self::Settings => lang::t("menu.settings"),
            Self::News => lang::t("menu.news"),
            Self::Refresh => lang::t("menu.refresh_versions"),
            Self::Exit => lang::t("menu.exit"),
        }
    }
}

/// 一条命令执行后的结果。
enum CommandResult {
    /// 已处理，继续停留在当前界面。
    Handled,
    /// 请返回主界面。
    Main,
    /// 退出启动器。
    Quit,
    /// 直接执行某个主菜单动作。
    Action(MainAction),
}

/// 供命令处理使用的应用上下文。
struct CmdEnv<'a> {
    cfg: &'a Config,
}

static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
/// 更新完成后需要重启启动器。
static RELAUNCH: AtomicBool = AtomicBool::new(false);
static PENDING_ACTION: Mutex<Option<MainAction>> = Mutex::new(None);

/// 线程当前停留的界面，切换线程时据此恢复。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadScreen {
    Main,
    Versions,
    Account,
    Settings,
    News,
}

impl ThreadScreen {
    fn label(self) -> String {
        match self {
            Self::Main => lang::t("common.main_screen"),
            Self::Versions => lang::t("common.version_select"),
            Self::Account => lang::t("menu.account"),
            Self::Settings => lang::t("menu.settings"),
            Self::News => lang::t("menu.news"),
        }
    }

    fn action(self) -> Option<MainAction> {
        match self {
            Self::Main => None,
            Self::Versions => Some(MainAction::Versions),
            Self::Account => Some(MainAction::Account),
            Self::Settings => Some(MainAction::Settings),
            Self::News => Some(MainAction::News),
        }
    }
}

/// 一个启动器线程：拥有独立的后台任务状态与界面位置。
struct LauncherThread {
    status: Arc<Mutex<String>>,
    screen: ThreadScreen,
    /// 保留后台任务的句柄，方便查看运行状态。
    #[allow(dead_code)]
    handle: Option<JoinHandle<()>>,
}

static THREADS: Mutex<Vec<LauncherThread>> = Mutex::new(Vec::new());
static ACTIVE_THREAD: AtomicUsize = AtomicUsize::new(0);

fn init_threads() {
    let mut list = THREADS.lock().unwrap();
    if list.is_empty() {
        list.push(new_thread());
    }
    ACTIVE_THREAD.store(0, Ordering::SeqCst);
}

fn new_thread() -> LauncherThread {
    LauncherThread {
        status: Arc::new(Mutex::new(lang::t("common.idle"))),
        screen: ThreadScreen::Main,
        handle: None,
    }
}

fn set_screen(screen: ThreadScreen) {
    let active = ACTIVE_THREAD.load(Ordering::SeqCst);
    if let Some(thread) = THREADS.lock().unwrap().get_mut(active) {
        thread.screen = screen;
    }
}

fn set_screen_at(index: usize, screen: ThreadScreen) {
    if let Some(thread) = THREADS.lock().unwrap().get_mut(index) {
        thread.screen = screen;
    }
}

fn active_screen() -> ThreadScreen {
    let active = ACTIVE_THREAD.load(Ordering::SeqCst);
    THREADS
        .lock()
        .unwrap()
        .get(active)
        .map(|thread| thread.screen)
        .unwrap_or(ThreadScreen::Main)
}

fn set_thread_status(status: String) {
    let active = ACTIVE_THREAD.load(Ordering::SeqCst);
    if let Some(thread) = THREADS.lock().unwrap().get(active) {
        *thread.status.lock().unwrap() = status;
    }
}

fn thread_status_arc() -> Option<Arc<Mutex<String>>> {
    let active = ACTIVE_THREAD.load(Ordering::SeqCst);
    THREADS
        .lock()
        .unwrap()
        .get(active)
        .map(|thread| Arc::clone(&thread.status))
}

fn thread_status(index: usize) -> String {
    THREADS
        .lock()
        .unwrap()
        .get(index)
        .map(|thread| thread.status.lock().unwrap().clone())
        .unwrap_or_else(|| lang::t("common.idle"))
}

fn thread_label() -> String {
    let index = ACTIVE_THREAD.load(Ordering::SeqCst);
    let screen = active_screen().label();
    format!(
        "{} {}（{}·{}）",
        lang::t("home.thread"),
        index + 1,
        thread_status(index),
        screen
    )
}

fn threads_report() -> String {
    let list = THREADS.lock().unwrap();
    let active = ACTIVE_THREAD.load(Ordering::SeqCst);
    let mut text = String::new();
    for (index, thread) in list.iter().enumerate() {
        let marker = if index == active { "▶ " } else { "  " };
        let status = thread.status.lock().unwrap().clone();
        text.push_str(&format!(
            "{marker}{} {}    {status}    {}：{}\n",
            lang::t("home.thread"),
            index + 1,
            lang::t("common.interface"),
            thread.screen.label()
        ));
    }
    text.push_str(&format!("\n{}", lang::t("command.thread_footer")));
    text
}

fn create_thread() -> usize {
    let mut list = THREADS.lock().unwrap();
    list.push(new_thread());
    let index = list.len() - 1;
    ACTIVE_THREAD.store(index, Ordering::SeqCst);
    index
}

fn switch_thread(index: usize) -> Result<usize> {
    let list = THREADS.lock().unwrap();
    if index >= list.len() {
        bail!("线程 {} 不存在", index + 1);
    }
    drop(list);
    ACTIVE_THREAD.store(index, Ordering::SeqCst);
    Ok(index)
}

/// 删除一个空闲线程，并自动修正当前线程下标。
fn delete_thread(index: usize) -> Result<usize> {
    let mut list = THREADS.lock().unwrap();
    if list.len() <= 1 {
        bail!("至少需要保留一个线程");
    }
    if index >= list.len() {
        bail!("线程 {} 不存在", index + 1);
    }
    let status = list[index].status.lock().unwrap().clone();
    let starting = lang::t("common.starting");
    let running = lang::t("common.running");
    if status.starts_with(&starting) || status.starts_with(&running) {
        bail!("线程 {} 正在运行游戏，无法删除", index + 1);
    }
    let len = list.len();
    list.remove(index);
    let mut active = ACTIVE_THREAD.load(Ordering::SeqCst);
    if active > index {
        active -= 1;
    }
    active = active.min(len - 2);
    ACTIVE_THREAD.store(active, Ordering::SeqCst);
    Ok(active)
}

const MAIN_HINT: &str = "hint.main";

fn main_menu(
    ui: &mut Ui,
    cfg: &Config,
    manifest: Option<&VersionManifest>,
    items: &[String],
    selected: &mut usize,
    env: &CmdEnv,
) -> Result<Option<MainAction>> {
    loop {
        if *selected >= items.len() {
            *selected = 0;
        }
        // 每次重绘都重新读取线程状态，游戏退出后界面能自动更新。
        let rows = overview_rows(cfg, manifest);
        ui.header(&lang::t("home.title"), &lang::t(MAIN_HINT))?;
        ui.card("", &rows)?;
        ui.blank()?;
        ui.menu(items, *selected)?;
        ui.footer(&lang::t(MAIN_HINT), false)?;
        ui.flush()?;

        // 空闲时定时重绘，确保游戏进程状态变化能反映到界面上。
        let Some(event) = ui.poll_event(Duration::from_millis(800))? else {
            continue;
        };
        if let Some(result) = maybe_command(ui, &event, env, true)? {
            match result {
                CommandResult::Action(action) => return Ok(Some(action)),
                CommandResult::Quit => return Ok(Some(MainAction::Exit)),
                // 线程切换或 /main：交回主循环按新线程的界面状态重新路由。
                CommandResult::Main | CommandResult::Handled => return Ok(None),
            }
        }
        match event {
            UiEvent::Key(key) => match key.code {
                KeyCode::Up => *selected = ui::cycle_step(*selected, items.len(), -1),
                KeyCode::Down => *selected = ui::cycle_step(*selected, items.len(), 1),
                KeyCode::Enter => return Ok(Some(action_at(*selected))),
                _ => {}
            },
            UiEvent::Click(index) => return Ok(Some(action_at(index))),
            UiEvent::ScrollUp => *selected = ui::cycle_step(*selected, items.len(), -1),
            UiEvent::ScrollDown => *selected = ui::cycle_step(*selected, items.len(), 1),
            UiEvent::Back | UiEvent::Redraw => {}
        }
    }
}

fn action_at(index: usize) -> MainAction {
    match index {
        0 => MainAction::Launch,
        1 => MainAction::Versions,
        2 => MainAction::Account,
        3 => MainAction::Settings,
        4 => MainAction::News,
        _ => MainAction::Exit,
    }
}

/// vim 风格的底部命令模式：按 `/` 唤起，删到连 `/` 都没有时自动退出。
fn command_mode(ui: &mut Ui) -> Result<Option<String>> {
    let mut buffer = String::from("/");
    let mut blink = true;

    loop {
        let caret = if blink { "▏" } else { " " };
        ui.prompt_line(&format!("  {buffer}{caret}"))?;
        ui.status_line(&lang::t("dialog.command_mode"), false)?;
        ui.flush()?;

        let Some(event) = ui.poll_event(ui::BLINK_INTERVAL)? else {
            blink = !blink;
            continue;
        };
        blink = true;
        let UiEvent::Key(key) = event else {
            continue;
        };
        match key.code {
            KeyCode::Esc => return Ok(None),
            KeyCode::Enter => {
                let command = buffer.trim().to_string();
                if command == "/" {
                    return Ok(None);
                }
                return Ok(Some(command));
            }
            KeyCode::Backspace => {
                buffer.pop();
                if buffer.is_empty() {
                    return Ok(None);
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .contains(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                buffer.push(c);
            }
            _ => {}
        }
    }
}

/// 任意界面按 `/` 即进入命令模式；返回 `None` 表示该事件不是命令。
fn maybe_command(
    ui: &mut Ui,
    event: &UiEvent,
    env: &CmdEnv,
    in_main: bool,
) -> Result<Option<CommandResult>> {
    let UiEvent::Key(key) = event else {
        return Ok(None);
    };
    if key.code != KeyCode::Char('/')
        || key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return Ok(None);
    }

    let result = match command_mode(ui)? {
        Some(command) => {
            logs::detail(|| format!("执行命令：{command}"));
            dispatch_command(ui, env, &command, in_main)?
        }
        None => return Ok(None),
    };
    ui.clear_bottom()?;
    ui.flush()?;
    Ok(Some(result))
}

fn dispatch_command(
    ui: &mut Ui,
    env: &CmdEnv,
    command: &str,
    in_main: bool,
) -> Result<CommandResult> {
    let raw = command.trim();
    let normalized = raw
        .strip_prefix("/t ")
        .or_else(|| raw.strip_prefix("/th "))
        .map(|rest| format!("/thread {}", rest.trim()));
    let cmd = normalized.as_deref().unwrap_or(raw);
    match cmd {
        "/quit" | "/q" | "/exit" => {
            QUIT_REQUESTED.store(true, Ordering::SeqCst);
            return Ok(CommandResult::Quit);
        }
        "/main" | "/home" => {
            return Ok(if in_main {
                CommandResult::Handled
            } else {
                CommandResult::Main
            });
        }
        _ => {}
    }

    let action = match cmd {
        "/launch" | "/l" | "/play" => Some(MainAction::Launch),
        "/versions" | "/v" | "/select" => Some(MainAction::Versions),
        "/account" | "/a" => Some(MainAction::Account),
        "/settings" | "/s" => Some(MainAction::Settings),
        "/news" | "/n" => Some(MainAction::News),
        "/refresh" | "/r" => Some(MainAction::Refresh),
        _ => None,
    };
    if let Some(action) = action {
        if in_main {
            return Ok(CommandResult::Action(action));
        }
        *PENDING_ACTION.lock().unwrap() = Some(action);
        return Ok(CommandResult::Main);
    }

    match cmd {
        "/help" | "/h" | "/?" => {
            ui.notice(&lang::t("dialog.command_help"), &lang::t("command.help"))?;
        }
        "/version" => {
            ui.notice(
                &lang::t("dialog.version_info"),
                &format!(
                    "NREL v{}\n{}：{}\n{}",
                    env!("CARGO_PKG_VERSION"),
                    lang::t("home.game_dir"),
                    env.cfg.game_dir().display(),
                    thread_label()
                ),
            )?;
        }
        "/dir" => {
            ui.notice(&lang::t("home.game_dir"), &env.cfg.game_dir().display().to_string())?;
        }
        "/thread" | "/threads" | "/t" | "/th" => {
            ui.notice(&lang::t("dialog.threads"), &threads_report())?;
        }
        "/thread new" => {
            let index = create_thread();
            logs::info(format!("新建启动器线程 {}", index + 1));
            let created = lang::t("dialog.thread_created").replacen("{}", &(index + 1).to_string(), 1);
            ui.notice(
                &lang::t("dialog.new_thread"),
                &format!("{created}\n\n{}", threads_report()),
            )?;
            return Ok(CommandResult::Main);
        }
        _ if cmd.starts_with("/thread del") => {
            let value = cmd.trim_start_matches("/thread del").trim();
            match value.parse::<usize>() {
                Ok(number) if number >= 1 => match delete_thread(number - 1) {
                    Ok(_) => {
                        let deleted = lang::t("dialog.thread_deleted").replacen("{}", &number.to_string(), 1);
                        ui.notice(
                            &lang::t("dialog.delete_thread"),
                            &format!("{deleted}\n\n{}", threads_report()),
                        )?;
                        return Ok(CommandResult::Main);
                    }
                    Err(err) => {
                        ui.alert(&lang::t("error.cannot_delete_thread"), &format!("{err:#}"))?;
                    }
                },
                _ => {
                    ui.notice(
                        &lang::t("dialog.command_usage"),
                        &lang::t("command.thread_del_usage"),
                    )?;
                }
            }
        }
        _ if cmd.starts_with("/thread ") => {
            let value = cmd.trim_start_matches("/thread ").trim();
            match value.parse::<usize>() {
                Ok(number) if number >= 1 => match switch_thread(number - 1) {
                    Ok(index) => {
                        let switched = lang::t("dialog.thread_switched").replacen("{}", &(index + 1).to_string(), 1);
                        ui.notice(
                            &lang::t("dialog.switch_thread"),
                            &format!("{switched}\n\n{}", threads_report()),
                        )?;
                        return Ok(CommandResult::Main);
                    }
                    Err(err) => {
                        ui.alert(&lang::t("error.cannot_switch_thread"), &format!("{err:#}"))?;
                    }
                },
                _ => {
                    ui.notice(
                        &lang::t("dialog.command_usage"),
                        &lang::t("command.thread_usage"),
                    )?;
                }
            }
        }
        _ => {
            ui.alert(
                &lang::t("dialog.unknown_command"),
                &format!(
                    "{cmd}\n\n{}",
                    lang::t("dialog.unknown_hint")
                ),
            )?;
        }
    }
    Ok(CommandResult::Handled)
}

fn load_manifest(ui: &mut Ui, client: &HttpClient, cfg: &Config, force: bool) -> Result<VersionManifest> {
    ui.begin_work(
        if force {
            lang::t("update.refreshing")
        } else {
            lang::t("update.fetching")
        },
        format!("{}：{}", lang::t("home.download_source"), cfg.mirror.label()),
    )?;
    ui.work_line(&lang::t("update.connecting"))?;
    ui.flush()?;
    logs::info(format!(
        "{}版本列表（下载源：{}）",
        if force { "刷新" } else { "获取" },
        cfg.mirror.label()
    ));
    let (manifest, _) = manifest::fetch(client, cfg.mirror, force)?;
    logs::info(format!(
        "版本列表获取成功：共 {} 个版本，最新正式版 {}，最新快照 {}",
        manifest.versions.len(),
        manifest.latest.release,
        manifest.latest.snapshot
    ));
    Ok(manifest)
}

fn refresh_manifest(ui: &mut Ui, client: &HttpClient, cfg: &Config) -> Result<VersionManifest> {
    load_manifest(ui, client, cfg, true)
}

fn missing_manifest(ui: &mut Ui) -> Result<()> {
    ui.alert(
        &lang::t("update.not_fetched_title"),
        &lang::t("update.source_hint"),
    )
}

/// 同一个菜单循环：始终全屏重绘，Esc 返回。返回被确认的选项下标。
#[allow(clippy::too_many_arguments)]
fn menu_loop(
    ui: &mut Ui,
    title: &str,
    hint: &str,
    back: bool,
    card: &[(&str, String)],
    items: &[String],
    initial: usize,
    env: &CmdEnv,
) -> Result<Option<usize>> {
    let mut selected = initial.min(items.len().saturating_sub(1));
    loop {
        ui.header(&lang::t(title), &lang::t(hint))?;
        if !card.is_empty() {
            ui.card("", card)?;
            ui.blank()?;
        }
        ui.menu(items, selected)?;
        ui.footer(&lang::t(hint), back)?;
        ui.flush()?;

        let event = ui.wait()?;
        if let Some(result) = maybe_command(ui, &event, env, false)? {
            if matches!(result, CommandResult::Main | CommandResult::Quit) {
                return Ok(None);
            }
            continue;
        }
        match event {
            UiEvent::Key(key) => match key.code {
                KeyCode::Up => selected = ui::cycle_step(selected, items.len(), -1),
                KeyCode::Down => selected = ui::cycle_step(selected, items.len(), 1),
                KeyCode::Enter => return Ok(Some(selected)),
                KeyCode::Esc => return Ok(None),
                _ => {}
            },
            UiEvent::Click(index) => return Ok(Some(index)),
            UiEvent::ScrollUp => selected = ui::cycle_step(selected, items.len(), -1),
            UiEvent::ScrollDown => selected = ui::cycle_step(selected, items.len(), 1),
            UiEvent::Back => return Ok(None),
            UiEvent::Redraw => {}
        }
    }
}

/// Minecraft 新闻：展示最新预览版与最新正式版的更新日志入口。
fn news_menu(ui: &mut Ui, cfg: &Config, manifest: &VersionManifest) -> Result<()> {
    let options = news_options(manifest);
    if options.is_empty() {
        ui.alert(&lang::t("menu.news"), &lang::t("news.empty"))?;
        return Ok(());
    }
    let items: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();
    let env = CmdEnv { cfg };
    let Some(index) = menu_loop(
        ui,
        "menu.news",
        "hint.news",
        true,
        &[],
        &items,
        0,
        &env,
    )?
    else {
        return Ok(());
    };
    let (label, id) = &options[index.min(options.len() - 1)];

    let sources = vec![
        lang::t("news.official_changelog_alt"),
        lang::t("news.minecraft_wiki"),
    ];
    let Some(source) = ui.pick(label, &lang::t("news.choose_source"), &sources, 0)? else {
        return Ok(());
    };
    let url = if source == 0 {
        article_url(id)
    } else {
        wiki_url(id, cfg.language)
    };
    auth::open_browser(&url);
    logs::info(format!(
        "打开 Minecraft 最新版内容：{label} · {} {url}",
        sources[source]
    ));
    Ok(())
}

/// 根据版本列表决定最新版内容页展示哪些入口。
///
/// 最新预览版所属的正式版尚未发布时（如预览版 26.4-rc-1、正式版 26.3），
/// 同时展示预览版与正式版；否则只展示最新正式版。
/// 返回值中的第二项是版本号。
fn news_options(manifest: &VersionManifest) -> Vec<(String, String)> {
    let release = manifest.find(&manifest.latest.release);
    let preview = manifest
        .versions
        .iter()
        .filter(|entry| entry.kind == "snapshot")
        .max_by(|a, b| a.release_time.cmp(&b.release_time));

    if let Some(preview) = preview {
        let base = preview_base(&preview.id);
        if base != manifest.latest.release && !manifest.contains(base) {
            let mut options = vec![(
                format!("{}（{}）", lang::t("version.latest_preview"), preview.id),
                preview.id.clone(),
            )];
            if let Some(release) = release {
                options.push((
                    format!("{}（{}）", lang::t("version.latest_release"), release.id),
                    release.id.clone(),
                ));
            }
            return options;
        }
    }

    match release {
        Some(release) => vec![(
            format!("{}（{}）", lang::t("version.latest_release"), release.id),
            release.id.clone(),
        )],
        None => Vec::new(),
    }
}

/// `26.4-rc-1` → `26.4`。
fn preview_base(id: &str) -> &str {
    id.split('-').next().unwrap_or(id)
}

/// 拼接 Minecraft 官网更新日志地址。
///
/// 正式版：`minecraft-java-edition-26-3`
/// 预览版：`minecraft-26-4-release-candidate-1`、`minecraft-26-4-pre-release-1`、
/// `minecraft-26-4-snapshot-7`
fn article_url(id: &str) -> String {
    let slug = match id.split_once('-') {
        None => format!("minecraft-java-edition-{}", id.replace('.', "-")),
        Some((base, suffix)) => {
            let base = base.replace('.', "-");
            let suffix = if let Some(number) = suffix.strip_prefix("rc-") {
                format!("release-candidate-{number}")
            } else if let Some(number) = suffix.strip_prefix("pre-") {
                format!("pre-release-{number}")
            } else {
                suffix.to_string()
            };
            format!("minecraft-{base}-{suffix}")
        }
    };
    format!("https://www.minecraft.net/zh-hans/article/{slug}")
}

/// 拼接 Minecraft Wiki 条目地址，按界面语言选择对应的 Wiki 与条目名。
///
/// 正式版条目为 `Java版26.3`（英文 Wiki 为 `Java Edition 26.3`，
/// 文言 Wiki 为 `爪哇版二六點三`）；预览版按各 Wiki 的命名习惯展开，
/// 例如 `Java Edition 26.4 Snapshot 10`、`爪哇版二六點四之候一`。
fn wiki_url(id: &str, lang: Lang) -> String {
    let encoded = url_encode(&wiki_page(id, lang));
    match lang {
        Lang::En => format!("https://minecraft.wiki/w/{encoded}"),
        Lang::ZhCn => format!("https://zh.minecraft.wiki/w/{encoded}"),
        Lang::ZhTw => format!("https://zh.minecraft.wiki/w/{encoded}?variant=zh-tw"),
        Lang::Lzh => format!("https://lzh.minecraft.wiki/w/{encoded}"),
    }
}

fn wiki_page(id: &str, lang: Lang) -> String {
    let Some((base, kind, number)) = preview_parts(id) else {
        return match lang {
            Lang::En => format!("Java Edition {id}"),
            Lang::Lzh => format!("爪哇版{}", lzh_digits(id)),
            _ => format!("Java版{id}"),
        };
    };
    match lang {
        Lang::En => match kind {
            "snapshot" => format!("Java Edition {base} Snapshot {number}"),
            "pre" => format!("Java Edition {base} Pre-Release {number}"),
            "rc" => format!("Java Edition {base} Release Candidate {number}"),
            _ => id.to_string(),
        },
        Lang::Lzh => {
            let Some(number) = lzh_number(number) else {
                return format!("爪哇版{}", lzh_digits(id));
            };
            let base = lzh_digits(base);
            match kind {
                "snapshot" => format!("爪哇版{base}之快照{number}"),
                "pre" => format!("爪哇版{base}之預{number}"),
                "rc" => format!("爪哇版{base}之候{number}"),
                _ => id.to_string(),
            }
        }
        _ => {
            if preview_base(id) == id {
                format!("Java版{id}")
            } else {
                id.to_string()
            }
        }
    }
}

/// 拆分 `26.4-rc-1` 这样的预览版号，返回（基础版本、类型、序号）。
fn preview_parts(id: &str) -> Option<(&str, &str, &str)> {
    let (base, suffix) = id.split_once('-')?;
    let (kind, number) = suffix.split_once('-')?;
    if number.parse::<u32>().is_err() {
        return None;
    }
    Some((base, kind, number))
}

/// 文言 Wiki 用逐位汉字表示版本号：`26.4` → `二六點四`。
fn lzh_digits(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '0' => out.push('〇'),
            '1' => out.push('一'),
            '2' => out.push('二'),
            '3' => out.push('三'),
            '4' => out.push('四'),
            '5' => out.push('五'),
            '6' => out.push('六'),
            '7' => out.push('七'),
            '8' => out.push('八'),
            '9' => out.push('九'),
            '.' => out.push('點'),
            other => out.push(other),
        }
    }
    out
}

/// 序号用常规汉字数字：1 → 一，10 → 十，12 → 十二。
fn lzh_number(text: &str) -> Option<String> {
    let digits = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    let value: u32 = text.parse().ok()?;
    if value == 0 || value >= 100 {
        return None;
    }
    let ones = |n: u32| digits[n as usize];
    Some(match value {
        1..=9 => ones(value).to_string(),
        10 => "十".to_string(),
        11..=19 => format!("十{}", ones(value % 10)),
        _ if value.is_multiple_of(10) => format!("{}十", ones(value / 10)),
        _ => format!("{}十{}", ones(value / 10), ones(value % 10)),
    })
}

/// 对路径段做百分号编码，保证中文条目名在浏览器里可用。
fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn overview_rows(cfg: &Config, manifest: Option<&VersionManifest>) -> Vec<(&'static str, String)> {
    let mut rows: Vec<(&'static str, String)> = vec![
        ("home.account", cfg.account_label()),
        ("home.thread", thread_label()),
    ];
    match manifest {
        Some(manifest) => {
            let id = current_version_id(cfg, manifest);
            let installed = if install::is_version_installed(&cfg.game_dir(), &id) {
                lang::t("common.installed")
            } else {
                lang::t("common.not_installed")
            };
            rows.push(("home.current_version", format!("{id}（{installed}）")));
            rows.push(("version.latest_release", manifest.latest.release.clone()));
            rows.push(("version.latest_snapshot", manifest.latest.snapshot.clone()));
        }
        None => rows.push(("home.version_list", lang::t("home.not_fetched"))),
    }
    rows.push(("home.memory", memory_label(cfg)));
    rows.push(("home.download_source", cfg.mirror.label()));
    rows.push(("home.game_dir", cfg.game_dir().display().to_string()));
    rows.push(("home.isolation", cfg.isolation_label()));
    let log_name = logs::path()
        .and_then(|path| path.file_name().map(|name| name.to_string_lossy().to_string()))
        .unwrap_or_else(|| lang::t("common.unavailable"));
    rows.push(("home.log", log_name));
    rows
}

fn current_version_id(cfg: &Config, manifest: &VersionManifest) -> String {
    if let Some(id) = &cfg.last_version
        && (manifest.contains(id)
            || install::is_version_installed(&cfg.game_dir(), id)
            || install::has_local_version(&cfg.game_dir(), id))
    {
        return id.clone();
    }
    manifest.latest.release.clone()
}

/// 主菜单“启动游戏”项：附带当前版本号与版本文件夹名。
fn launch_menu_label(cfg: &Config, manifest: &VersionManifest) -> String {
    let id = current_version_id(cfg, manifest);
    let locals = install::list_local_versions(&cfg.game_dir());
    let folder = locals
        .iter()
        .find(|local| local.id == id && local.installed)
        .or_else(|| locals.iter().find(|local| local.id == id))
        .map(|local| local.folder.clone());
    let launch = lang::t("menu.launch_game");
    match folder {
        Some(folder) => format!("{launch} - {id} ({folder})"),
        None => format!("{launch} - {id}"),
    }
}

fn memory_label(cfg: &Config) -> String {
    match cfg.memory_mb {
        Some(memory) => format!("{memory} MB（{}）", lang::t("common.manual")),
        None => format!("{} MB（{}）", cfg.effective_memory_mb(), lang::t("common.auto")),
    }
}

fn java_label(cfg: &Config) -> String {
    match &cfg.java_path {
        Some(path) => format!("{} · {path}", lang::t("common.manual")),
        None => lang::t("common.auto_select"),
    }
}

/// 前台启动：安装与启动过程在当前线程界面展示，启动后回到界面并显示运行状态。
/// 检查并安装启动器更新。
fn check_update(ui: &mut Ui, client: &HttpClient, cfg: &Config) -> Result<()> {
    let release = match update::check(client) {
        Ok(Some(release)) => release,
        Ok(None) => return Ok(()),
        Err(err) => {
            logs::info(format!("检查更新失败：{err:#}"));
            return Ok(());
        }
    };
    logs::info(format!("发现新版本 {}", release.version));

    if cfg.update_mode == UpdateMode::Ask {
        let choices = vec![
            lang::t("common.later"),
            format!("{} {}", lang::t("update.to_version"), release.version),
        ];
        let message = lang::t("update.dialog_message")
            .replacen("{}", env!("CARGO_PKG_VERSION"), 1)
            .replacen("{}", &release.version, 1);
        let Some(choice) = ui.pick(
            &lang::t("update.new_version"),
            &message,
            &choices,
            1,
        )?
        else {
            return Ok(());
        };
        if choice != 1 {
            return Ok(());
        }
    }

    ui.begin_work(
        lang::t("update.title"),
        format!("{} {}", lang::t("install.download"), release.version),
    )?;
    ui.flush()?;
    if let Err(err) = update::install(client, &release) {
        logs::error(format!("更新失败：{err:#}"));
        ui.alert(&lang::t("update.failed"), &format!("{err:#}"))?;
        return Ok(());
    }
    // 启动器已更新：把下载过的语言文件同步到新版本，避免沿用旧文案。
    lang::refresh_cached(client);
    RELAUNCH.store(true, Ordering::SeqCst);
    Ok(())
}

/// 带进度显示与取消能力的版本安装。
fn install_with_screen(
    ui: &mut Ui,
    client: &HttpClient,
    cfg: &Config,
    entry: &VersionEntry,
) -> Result<VersionJson> {
    let installed_before = install::is_version_installed(&cfg.game_dir(), &entry.id);
    let progress = net::begin_shared(&format!("{} {}", lang::t("install.title"), entry.id));
    let worker = {
        let client = client.clone();
        let cfg = cfg.clone();
        let entry = entry.clone();
        std::thread::spawn(move || install::ensure_installed(&client, &cfg, &entry))
    };

    let mut cancelled = false;
    // 显示进度：跟随真实进度平滑追赶，真实进度停滞时也停下。
    let mut shown = 0.0f64;
    let mut last_tick = std::time::Instant::now();
    let mut last_draw: Option<(String, u64, bool, u16, u16)> = None;
    let result = loop {
        if worker.is_finished() {
            break worker
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("安装线程异常结束")));
        }
        let (label, done, total) = progress.snapshot();
        let target = if total > 0 {
            (done as f64 / total as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let now = std::time::Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64().min(0.5);
        last_tick = now;
        if target > shown {
            // 差距越大追得越快，接近真实进度时自然减速，避免数字乱跳。
            let step = (target - shown) * (1.0 - (-dt / 0.25).exp());
            shown = (shown + step).min(target);
        }
        if target >= 1.0 {
            shown = 1.0;
        }

        let key = (
            label,
            (shown * 1000.0) as u64,
            cancelled,
            ui.width(),
            ui.height(),
        );
        // 内容没变化就不重绘，减少闪动。
        if last_draw.as_ref() != Some(&key) {
            draw_install_screen(ui, &key.0, shown, &entry.id, cancelled)?;
            last_draw = Some(key);
        }
        let Some(event) = ui.poll_event(Duration::from_millis(100))? else {
            continue;
        };
        match event {
            UiEvent::Key(key) => match key.code {
                KeyCode::Esc => {
                    progress.cancel();
                    cancelled = true;
                }
                KeyCode::Char('/') => {
                    if let Some(command) = command_mode(ui)? {
                        match command.trim() {
                            "/cancel" => {
                                progress.cancel();
                                cancelled = true;
                            }
                            "/quit" | "/q" | "/exit" => {
                                progress.cancel();
                                QUIT_REQUESTED.store(true, Ordering::SeqCst);
                            }
                            "/help" | "/h" | "/?" => {
                                ui.notice(
                                    &lang::t("dialog.downloading_commands"),
                                    &lang::t("command.cancel_help"),
                                )?;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            UiEvent::Click(0) | UiEvent::Back => {
                progress.cancel();
                cancelled = true;
            }
            _ => {}
        }
    };
    net::end_shared();

    if cancelled && !installed_before {
        // 取消后清理本次下载产生的文件，避免留下半成品。
        let root = cfg.game_dir();
        let _ = std::fs::remove_dir_all(install::version_dir(&root, &entry.id));
        let _ = std::fs::remove_dir_all(install::natives_dir(&root, &entry.id));
    }
    result
}

fn draw_install_screen(
    ui: &mut Ui,
    label: &str,
    ratio: f64,
    version: &str,
    cancelling: bool,
) -> Result<()> {
    ui.header(&lang::t("install.title"), version)?;
    ui.blank()?;
    ui.line(&format!("  {label}"))?;
    ui.blank()?;

    let width = (ui.width() as usize).saturating_sub(16).clamp(16, 44);
    let ratio = ratio.clamp(0.0, 1.0);
    let percent = ratio * 100.0;
    let filled = ((ratio * width as f64) as usize).min(width);

    let mut bar = String::from("  [");
    if filled < width {
        bar.push_str(&"=".repeat(filled));
        bar.push('>');
        bar.push_str(&".".repeat(width - filled - 1));
    } else {
        bar.push_str(&"=".repeat(width));
    }
    bar.push_str(&format!("] {percent:>5.1}%"));
    ui.line(&bar)?;
    ui.blank()?;
    if cancelling {
        ui.dim_line(&lang::t("install.cancelling"))?;
    } else {
        ui.dim_line(&lang::t("hint.cancel"))?;
    }
    ui.blank()?;
    ui.menu(&[lang::t("install.cancel_download")], 0)?;
    ui.footer(&lang::t("hint.install"), false)
}

fn start_game(
    ui: &mut Ui,
    client: &HttpClient,
    cfg: &mut Config,
    manifest: &VersionManifest,
) -> Result<()> {
    let id = current_version_id(cfg, manifest);
    set_thread_status(format!("{}：{id}", lang::t("common.starting")));

    if cfg.login_mode == LoginMode::Offline && cfg.username.trim().is_empty() {
        set_thread_status(lang::t("common.idle"));
        ui.alert(
            &lang::t("error.no_offline_name"),
            &lang::t("account.set_username_msg"),
        )?;
        return Ok(());
    }

    let root = cfg.game_dir();
    let installed = install::is_version_installed(&root, &id);
    logs::info(format!(
        "准备启动版本 {id}（{}，隔离目录 {}）",
        if installed { "已安装" } else { "需安装" },
        cfg.version_game_dir(&id).display()
    ));
    ui.begin_work(
        lang::t("install.preparing"),
        format!("{} {id}", lang::t("home.version")),
    )?;
    ui.flush()?;

    let version = match manifest.find(&id) {
        Some(entry) => {
            if install::is_version_installed(&root, &entry.id) {
                install::ensure_installed(client, cfg, entry)?
            } else {
                install_with_screen(ui, client, cfg, entry)?
            }
        }
        None => {
            let local = install::load_version_merged(&root, &id).with_context(|| {
                format!("无法读取本地版本 {id}（可能缺少父版本 JSON）")
            })?;
            if !installed {
                bail!("本地版本 {id} 缺少客户端 jar，请确认 versions/{id}/{id}.jar 存在");
            }
            local
        }
    };
    let required = launch::required_java_major(&version);
    logs::info(format!(
        "版本文件已就绪：{}（需要 Java {}）",
        version.id, required
    ));

    let java = match java::pick(cfg.java_path.as_deref(), required) {
        Ok(java) => java,
        Err(err) => {
            ui.alert(
                &lang::t("java.auto_failed"),
                &format!("{err:#}\n\n{}", lang::t("java.manual_hint")),
            )?;
            match choose_java(ui, cfg, required)? {
                Some(java) => java,
                None => {
                    set_thread_status(lang::t("common.idle"));
                    return Ok(());
                }
            }
        }
    };

    if java.major < required {
        let message = lang::t("java.required_hint")
            .replacen("{}", &required.to_string(), 1)
            .replacen("{}", &java.major.to_string(), 1);
        ui.alert(&lang::t("java.too_old"), &message)?;
        set_thread_status(lang::t("common.idle"));
        return Ok(());
    }
    logs::info(format!(
        "Java 运行环境：{}（主版本 {}，版本需要 {}）",
        java.path.display(),
        java.major,
        required
    ));

    let Some(session) = ensure_session(ui, client, cfg)? else {
        set_thread_status(lang::t("common.idle"));
        return Ok(());
    };

    let window = if cfg.fullscreen {
        "全屏".to_string()
    } else {
        format!("{} × {}", cfg.width, cfg.height)
    };
    ui.begin()?;
    let starting = lang::t("install.starting")
        .replacen("{}", &version.id, 1)
        .replacen("{}", &java.label(), 1)
        .replacen("{}", &cfg.effective_memory_mb().to_string(), 1);
    ui.line(&format!("  {starting}"))?;
    ui.flush()?;

    // 首次启动前写好中文语言与无障碍设置，跳过欢迎引导界面。
    if let Err(err) = launch::prepare_options(cfg, &version) {
        logs::error(format!("写入游戏初始设置失败：{err:#}"));
    }

    let mut command = launch::build_command(cfg, &java, &version, &session)?;
    // 游戏自带日志文件，控制台输出直接丢弃，避免占满启动器界面。
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    logs::detail(|| {
        format!(
            "Java 程序：{}，启动参数数量：{}",
            java.path.display(),
            command.get_args().count()
        )
    });
    logs::info(format!(
        "启动参数：版本 {}，内存 {} MB，窗口 {}，游戏目录 {}",
        version.id,
        cfg.effective_memory_mb(),
        window,
        cfg.version_game_dir(&version.id).display()
    ));
    let mut child = command
        .spawn()
        .with_context(|| format!("无法启动 Java：{}", java.path.display()))?;

    let pid = child.id();
    logs::info(format!("游戏进程已启动，PID {pid}"));
    set_thread_status(format!("{}：{}（PID {pid}）", lang::t("common.running"), version.id));
    // 在后台等待进程退出，让线程状态能及时恢复为空闲。
    if let Some(status) = thread_status_arc() {
        std::thread::spawn(move || {
            if let Ok(code) = child.wait() {
                logs::info(format!("游戏进程退出：{code}"));
                *status.lock().unwrap() = format!(
                    "{}（{} {}）",
                    lang::t("common.idle"),
                    code,
                    lang::t("common.exited")
                );
            }
        });
    }
    logs::info(format!("游戏已在后台启动（PID {pid}），回到主界面"));
    Ok(())
}

fn choose_java(ui: &mut Ui, cfg: &mut Config, required: u32) -> Result<Option<java::JavaInfo>> {
    let detected = java::detect_all();
    let mut items: Vec<String> = detected
        .iter()
        .map(|info| {
            let tag = if info.major >= required {
                lang::t("common.available")
            } else {
                lang::t("common.too_old")
            };
            format!("[{tag}] {}", info.label())
        })
        .collect();
    items.push(lang::t("settings.java_manual"));

    let subtitle = lang::t("java.select_hint").replacen("{}", &required.to_string(), 1);
    let Some(index) = ui.pick(
        &lang::t("settings.java_select"),
        &subtitle,
        &items,
        0,
    )?
    else {
        return Ok(None);
    };

    if index < detected.len() {
        return Ok(Some(detected[index].clone()));
    }

    let Some(value) = ui.input(
        &lang::t("settings.java_path"),
        &lang::t("settings.java_path_hint"),
        "",
        false,
        None,
    )?
    else {
        return Ok(None);
    };
    let path = PathBuf::from(value.trim_matches('"'));
    match java::probe(&path) {
        Some(info) => {
            cfg.java_path = Some(path.display().to_string());
            cfg.save()?;
            Ok(Some(info))
        }
        None => {
            ui.alert(
                &lang::t("java.unrecognized"),
                &format!("{}\n{}", lang::t("java.read_failed"), path.display()),
            )?;
            Ok(None)
        }
    }
}

fn collect_versions(root: &Path, manifest: &VersionManifest) -> Vec<VersionRow> {
    // 每次打开版本列表都重新扫描 versions 文件夹，确保已安装状态最新。
    let locals = install::list_local_versions(root);
    let mut rows: Vec<VersionRow> = manifest
        .versions
        .iter()
        .map(|entry| {
            let local = locals.iter().find(|local| local.id == entry.id);
            VersionRow {
                id: entry.id.clone(),
                kind: lang::t(entry.kind_label()),
                date: entry.date(),
                installed: local.is_some_and(|local| local.installed),
                local_only: false,
                unlisted: entry.url.contains("unlisted-versions-of-minecraft"),
                folder: local.map(|local| local.folder.clone()),
            }
        })
        .collect();

    for local in locals {
        if rows.iter().any(|row| row.id == local.id) {
            continue;
        }
        let kind = lang::t(local.kind_label());
        rows.push(VersionRow {
            installed: local.installed,
            folder: Some(local.folder),
            id: local.id,
            kind,
            date: lang::t("version.type_local"),
            local_only: true,
            unlisted: false,
        });
    }

    rows
}

/// 二选一确认框，返回是否选择了“确认”。
fn confirm_dialog(ui: &mut Ui, title: &str, message: &str) -> Result<bool> {
    let items = vec![lang::t("dialog.cancel"), lang::t("dialog.trash")];
    Ok(ui.pick(title, message, &items, 0)? == Some(1))
}

fn choose_version(
    ui: &mut Ui,
    client: &HttpClient,
    cfg: &mut Config,
    manifest: &mut VersionManifest,
) -> Result<Option<String>> {
    let root = cfg.game_dir();
    let current = current_version_id(cfg, manifest);
    let mut rows = collect_versions(&root, manifest);
    let mut refreshed = false;

    let mut filter = String::new();
    let mut scope = VersionScope::All;
    let mut start = 0usize;
    let mut selected = rows.iter().position(|row| row.id == current).unwrap_or(0);
    let mut blink = true;

    loop {
        let needle = filter.to_lowercase();
        let visible: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| scope.matches(row))
            .filter(|(_, row)| {
                needle.is_empty()
                    || row.id.to_lowercase().contains(&needle)
                    || row.kind.contains(&filter)
                    || row
                        .folder
                        .as_ref()
                        .is_some_and(|folder| folder.to_lowercase().contains(&needle))
            })
            .map(|(index, _)| index)
            .collect();

        if visible.is_empty() {
            selected = 0;
        } else if selected >= visible.len() {
            selected = visible.len() - 1;
        }

        let items: Vec<String> = visible
            .iter()
            .map(|&index| {
                let row = &rows[index];
                let marker = if row.installed { "●" } else { "○" };
                let name = match (&row.folder, row.installed) {
                    (Some(folder), true) => format!("{}（{}）", row.id, folder),
                    _ => row.id.clone(),
                };
                let mut suffix = String::new();
                if row.unlisted {
                    suffix.push_str(&format!("  {}", lang::t("version.uvmc")));
                }
                if row.local_only {
                    suffix.push_str(&format!("  ◆ {}", lang::t("common.local")));
                }
                if row.id == current {
                    suffix.push_str(&format!("  ★ {}", lang::t("common.current")));
                }
                format!(
                    "{marker} {}  {}  {}{suffix}",
                    pad_label(&name, 24),
                    pad_label(&row.kind, 10),
                    row.date
                )
            })
            .collect();

        let installed_count = rows.iter().filter(|row| row.installed).count();
        ui.header(
            &lang::t("common.version_select"),
            &lang::t("hint.versions"),
        )?;
        ui.card(
            &lang::t("menu.quick_launch"),
            &[
                (
                    "menu.latest_release",
                    format!(
                        "{}  ·  {}",
                        manifest.latest.release,
                        lang::t("version.one_click")
                    ),
                ),
                (
                    "menu.latest_snapshot",
                    format!(
                        "{}  ·  {}",
                        manifest.latest.snapshot,
                        lang::t("version.one_click")
                    ),
                ),
            ],
        )?;
        ui.blank()?;
        let filter_row = ui.row();
        ui.line(&format!(
            "  {}{}{}        {}{}{}",
            lang::t("version.filter"),
            filter,
            if blink { "▏" } else { " " },
            lang::t("version.scope"),
            scope.label(),
            lang::t("version.scope_tab")
        ))?;
        ui.blank()?;

        let max_rows = (ui.height().saturating_sub(ui.row().saturating_add(4)) as usize).max(1);
        if selected >= start + max_rows {
            start = selected + 1 - max_rows;
        }
        if selected < start {
            start = selected;
        }
        ui.list(&items, selected, start, max_rows)?;
        let count_text = lang::t("version.count")
            .replacen("{}", &rows.len().to_string(), 1)
            .replacen("{}", &installed_count.to_string(), 1)
            .replacen("{}", &visible.len().to_string(), 1);
        let refreshed_text = if refreshed {
            format!(" · {}", lang::t("common.refreshed"))
        } else {
            String::new()
        };
        ui.dim_line(&format!("  {count_text}{refreshed_text}"))?;
        if let Some(&index) = visible.get(selected) {
            let row = &rows[index];
            let status = if row.local_only {
                lang::t("version.local_only")
            } else if row.installed {
                lang::t("version.installed_launch")
            } else {
                lang::t("version.not_installed_download")
            };
            ui.blank()?;
            let selected_text = lang::t("version.selected")
                .replacen("{}", &row.id, 1)
                .replacen("{}", &row.kind, 1)
                .replacen("{}", &status, 1);
            ui.line(&format!("  {selected_text}"))?;
        }
        ui.footer(&lang::t("hint.versions_list"), true)?;
        ui.flush()?;

        // 等待输入期间让筛选框的光标闪烁，只重绘筛选行。
        let event = loop {
            if let Some(event) = ui.poll_event(ui::BLINK_INTERVAL)? {
                // 鼠标移动只触发重绘，不能重置光标相位，否则会快速闪烁。
                if matches!(event, UiEvent::Key(_)) {
                    blink = true;
                }
                break event;
            }
            blink = !blink;
            ui.rewrite_line(
                filter_row,
                &format!(
                    "  {}{}{}        {}{}{}",
                    lang::t("version.filter"),
                    filter,
                    if blink { "▏" } else { " " },
                    lang::t("version.scope"),
                    scope.label(),
                    lang::t("version.scope_tab")
                ),
            )?;
            ui.flush()?;
        };

        if let Some(result) = maybe_command(
            ui,
            &event,
            &CmdEnv { cfg: &*cfg },
            false,
        )? {
            if matches!(result, CommandResult::Main | CommandResult::Quit) {
                return Ok(None);
            }
            continue;
        }

        let mut confirm = false;
        refreshed = false;
        match event {
            UiEvent::Click(index) => {
                selected = index;
                confirm = true;
            }
            UiEvent::ScrollUp => selected = ui::cycle_step(selected, visible.len(), -1),
            UiEvent::ScrollDown => selected = ui::cycle_step(selected, visible.len(), 1),
            UiEvent::Back => return Ok(None),
            UiEvent::Redraw => {}
            UiEvent::Key(key) => match key.code {
                KeyCode::Esc => return Ok(None),
                KeyCode::F(1) => return Ok(Some(manifest.latest.release.clone())),
                KeyCode::F(2) => return Ok(Some(manifest.latest.snapshot.clone())),
                KeyCode::F(5) => {
                    match refresh_manifest(ui, client, cfg) {
                        Ok(fresh) => {
                            *manifest = fresh;
                            rows = collect_versions(&root, manifest);
                            let current = current_version_id(cfg, manifest);
                            selected = rows
                                .iter()
                                .position(|row| row.id == current)
                                .unwrap_or(0);
                            start = 0;
                            refreshed = true;
                        }
                        Err(err) => {
                            logs::error(format!("刷新版本列表失败：{err:#}"));
                            ui.alert(&lang::t("update.refresh_failed"), &format!("{err:#}"))?;
                        }
                    }
                    continue;
                }
                KeyCode::Enter => confirm = true,
                KeyCode::Delete => {
                    let Some(&index) = visible.get(selected) else {
                        continue;
                    };
                    let (folder, id, installed) = {
                        let row = &rows[index];
                        (row.folder.clone(), row.id.clone(), row.installed)
                    };
                    let Some(folder) = folder else {
                        ui.alert(&lang::t("error.cannot_delete"), &lang::t("error.no_version_folder"))?;
                        continue;
                    };
                    if !installed {
                        ui.alert(
                            &lang::t("error.cannot_delete"),
                            &lang::t("error.not_installed_no_files"),
                        )?;
                        continue;
                    }
                    let path = root.join("versions").join(&folder);
                    if !path.is_dir() {
                        ui.alert(
                            &lang::t("error.cannot_delete"),
                            &format!(
                                "{}{}",
                                lang::t("error.version_folder_missing"),
                                path.display()
                            ),
                        )?;
                        continue;
                    }
                    let trash_message = lang::t("version.confirm_trash")
                        .replacen("{}", &folder, 1);
                    if !confirm_dialog(ui, &lang::t("dialog.delete_version"), &trash_message)? {
                        continue;
                    }
                    if let Err(err) = trash::move_to_trash(&path) {
                        logs::error(format!("删除版本 {folder} 失败：{err:#}"));
                        ui.alert(&lang::t("error.delete_failed"), &format!("{err:#}"))?;
                        continue;
                    }
                    logs::info(format!("版本 {folder} 已移入回收站"));
                    if cfg.last_version.as_deref() == Some(id.as_str()) {
                        cfg.last_version = None;
                        cfg.save()?;
                    }
                    rows = collect_versions(&root, manifest);
                    selected = 0;
                    start = 0;
                }
                KeyCode::Tab => {
                    scope = scope.next();
                    selected = 0;
                    start = 0;
                }
                KeyCode::Up => selected = ui::cycle_step(selected, visible.len(), -1),
                KeyCode::Down => selected = ui::cycle_step(selected, visible.len(), 1),
                KeyCode::PageUp => selected = selected.saturating_sub(10),
                KeyCode::PageDown => {
                    if !visible.is_empty() {
                        selected = (selected + 10).min(visible.len() - 1);
                    }
                }
                KeyCode::Backspace => {
                    filter.pop();
                    selected = 0;
                    start = 0;
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    filter.push(c);
                    selected = 0;
                    start = 0;
                }
                _ => {}
            },
        }
        if confirm
            && let Some(&index) = visible.get(selected)
        {
            return Ok(Some(rows[index].id.clone()));
        }
    }
}

fn account_menu(ui: &mut Ui, client: &HttpClient, cfg: &mut Config) -> Result<()> {
    let mut selected = 0usize;
    loop {
        let rows = vec![
            ("account.login_method", cfg.login_mode.label()),
            (
                "account.current",
                match cfg.login_mode {
                    LoginMode::Offline => cfg.username.clone(),
                    LoginMode::Microsoft => cfg
                        .ms_name
                        .clone()
                        .unwrap_or_else(|| lang::t("common.not_signed_in")),
                },
            ),
        ];
        let items = vec![
            lang::t("account.offline_login"),
            lang::t("account.ms_login"),
            lang::t("account.sign_out"),
        ];

        let Some(index) = ({
            let env = CmdEnv { cfg: &*cfg };
            menu_loop(
                ui,
                "menu.account",
                "hint.menu",
                true,
                &rows,
                &items,
                selected,
                &env,
            )
        })?
        else {
            return Ok(());
        };
        selected = index;

        match index {
            0 => {
                let Some(name) = ui.input(
                    &lang::t("account.offline"),
                    &lang::t("account.username_hint"),
                    &cfg.username,
                    false,
                    Some(&validate_username),
                )?
                else {
                    continue;
                };
                cfg.username = name;
                cfg.login_mode = LoginMode::Offline;
                cfg.save()?;
            }
            1 => {
                let _ = microsoft_login(ui, client, cfg)?;
            }
            2 => {
                if cfg.ms_name.is_none() && cfg.ms_refresh_token.is_none() {
                    ui.alert(
                        &lang::t("account.no_ms"),
                        &lang::t("error.no_ms_account"),
                    )?;
                } else {
                    cfg.ms_name = None;
                    cfg.ms_uuid = None;
                    cfg.ms_access_token = None;
                    cfg.ms_refresh_token = None;
                    cfg.ms_expires_at = 0;
                    if cfg.login_mode == LoginMode::Microsoft {
                        cfg.login_mode = LoginMode::Offline;
                    }
                    cfg.save()?;
                }
            }
            _ => {}
        }
    }
}

fn settings_menu(ui: &mut Ui, cfg: &mut Config, client: &HttpClient) -> Result<()> {
    let mut selected = 0usize;
    loop {
        let items = vec![
            format!("{}  {}", pad_label(&lang::t("home.memory_alloc"), 13), memory_label(cfg)),
            format!("{}  {}", pad_label(&lang::t("home.download_source"), 13), cfg.mirror.label()),
            format!("{}  {}", pad_label(&lang::t("home.java"), 13), java_label(cfg)),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.game_dir"), 13),
                cfg.game_dir().display()
            ),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.isolation"), 13),
                cfg.isolation_label()
            ),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.log_level"), 13),
                cfg.log_level.label()
            ),
            format!(
                "{}  {} × {}",
                pad_label(&lang::t("home.resolution"), 13),
                cfg.width,
                cfg.height
            ),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.fullscreen"), 13),
                if cfg.fullscreen { lang::t("common.on") } else { lang::t("common.off") }
            ),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.jvm_args"), 13),
                if cfg.extra_jvm_args.trim().is_empty() {
                    lang::t("common.none")
                } else {
                    cfg.extra_jvm_args.trim().to_string()
                }
            ),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.update"), 13),
                cfg.update_mode.label()
            ),
            format!(
                "{}  {}",
                pad_label(&lang::t("home.github_accel"), 13),
                if cfg.github_accel { lang::t("common.on") } else { lang::t("common.off") }
            ),
            format!("{}  {}", pad_label(&lang::t("home.language"), 13), cfg.language.label()),
        ];

        let Some(index) = ({
            let env = CmdEnv { cfg: &*cfg };
            menu_loop(
                ui,
                "menu.settings",
                "hint.settings",
                true,
                &[],
                &items,
                selected,
                &env,
            )
        })?
        else {
            return Ok(());
        };
        selected = index;

        match index {
            0 => {
                let choices = vec![
                    lang::t("settings.memory_auto"),
                    lang::t("settings.memory_manual"),
                ];
                let default = if cfg.memory_mb.is_some() { 1 } else { 0 };
                let Some(choice) = ui.pick(
                    &lang::t("home.memory_alloc"),
                    &lang::t("settings.memory_choose"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                if choice == 0 {
                    cfg.memory_mb = None;
                } else {
                    let Some(value) = ui.input(
                        &lang::t("settings.memory_title"),
                        &lang::t("settings.memory_hint"),
                        &cfg.effective_memory_mb().to_string(),
                        false,
                        Some(&validate_memory),
                    )?
                    else {
                        continue;
                    };
                    cfg.memory_mb = value.parse().ok();
                }
                cfg.save()?;
            }
            1 => {
                let kinds = [MirrorKind::Bmclapi, MirrorKind::Official];
                let choices: Vec<String> = kinds.iter().map(|kind| kind.label()).collect();
                let default = kinds
                    .iter()
                    .position(|kind| *kind == cfg.mirror)
                    .unwrap_or(0);
                let Some(choice) = ui.pick(
                    &lang::t("home.download_source"),
                    &lang::t("settings.download_choose"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                cfg.mirror = kinds[choice];
                cfg.save()?;
            }
            2 => java_settings(ui, cfg)?,
            3 => {
                let current = cfg.game_dir().display().to_string();
                let Some(value) = ui.input(
                    &lang::t("home.game_dir"),
                    &lang::t("settings.game_dir_hint"),
                    &current,
                    true,
                    None,
                )?
                else {
                    continue;
                };
                if value.is_empty() {
                    cfg.game_dir = None;
                } else {
                    let path = PathBuf::from(value.trim_matches('"'));
                    std::fs::create_dir_all(&path)
                        .with_context(|| format!("无法创建目录 {}", path.display()))?;
                    cfg.game_dir = Some(path.display().to_string());
                }
                cfg.save()?;
            }
            4 => {
                let choices = vec![lang::t("common.off"), lang::t("common.on")];
                let default = if cfg.isolate_versions { 1 } else { 0 };
                let Some(choice) = ui.pick(
                    &lang::t("home.isolation"),
                    &lang::t("settings.isolation_hint"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                cfg.isolate_versions = choice == 1;
                cfg.save()?;
            }
            5 => {
                let kinds = [LogLevel::Info, LogLevel::All];
                let choices: Vec<String> = kinds.iter().map(|kind| kind.label()).collect();
                let default = kinds
                    .iter()
                    .position(|kind| *kind == cfg.log_level)
                    .unwrap_or(0);
                let Some(choice) = ui.pick(
                    &lang::t("home.log_level"),
                    &lang::t("settings.log_level_hint"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                cfg.log_level = kinds[choice];
                logs::set_level(cfg.log_level);
                logs::info(format!("日志等级切换为：{}", cfg.log_level.label()));
                cfg.save()?;
            }
            6 => {
                let Some(value) = ui.input(
                    &lang::t("home.resolution"),
                    &lang::t("settings.resolution_hint"),
                    &format!("{}x{}", cfg.width, cfg.height),
                    false,
                    Some(&validate_resolution),
                )?
                else {
                    continue;
                };
                if let Some((width, height)) = parse_resolution(&value) {
                    cfg.width = width;
                    cfg.height = height;
                    cfg.save()?;
                }
            }
            7 => {
                let choices = vec![lang::t("common.off"), lang::t("common.on")];
                let default = if cfg.fullscreen { 1 } else { 0 };
                let Some(choice) = ui.pick(
                    &lang::t("home.fullscreen"),
                    &lang::t("settings.fullscreen_hint"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                cfg.fullscreen = choice == 1;
                cfg.save()?;
            }
            8 => {
                let Some(value) = ui.input(
                    &lang::t("home.jvm_args"),
                    &lang::t("settings.jvm_args_hint"),
                    &cfg.extra_jvm_args,
                    true,
                    None,
                )?
                else {
                    continue;
                };
                cfg.extra_jvm_args = value;
                cfg.save()?;
            }
            9 => {
                let kinds = [UpdateMode::Auto, UpdateMode::Ask, UpdateMode::Off];
                let choices: Vec<String> = kinds.iter().map(|kind| kind.label()).collect();
                let default = kinds
                    .iter()
                    .position(|kind| *kind == cfg.update_mode)
                    .unwrap_or(0);
                let Some(choice) = ui.pick(
                    &lang::t("home.update"),
                    &lang::t("settings.update_hint"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                cfg.update_mode = kinds[choice];
                cfg.save()?;
            }
            10 => {
                let choices = vec![
                    lang::t("common.off"),
                    lang::t("settings.github_on"),
                ];
                let default = if cfg.github_accel { 1 } else { 0 };
                let Some(choice) = ui.pick(
                    &lang::t("home.github_accel"),
                    &lang::t("settings.github_hint"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                if choice == 1 && !hosts::is_admin() {
                    ui.alert(
                        &lang::t("error.cannot_enable_accel"),
                        &lang::t("error.admin_required"),
                    )?;
                    continue;
                }
                cfg.github_accel = choice == 1;
                cfg.save()?;
                // 开关变化后立即同步到 hosts；没有管理员权限时静默跳过。
                if cfg.github_accel {
                    if let Ok(client) = net::client()
                        && let Err(err) = hosts::apply(&client)
                    {
                        logs::info(format!("GitHub 加速未生效：{err:#}"));
                    }
                } else {
                    hosts::restore();
                }
            }
            11 => {
                let choices: Vec<String> =
                    Lang::ALL.iter().map(|lang| lang.label().to_string()).collect();
                let default = Lang::ALL
                    .iter()
                    .position(|lang| *lang == cfg.language)
                    .unwrap_or(0);
                let Some(choice) = ui.pick(
                    &lang::t("home.language"),
                    &lang::t("settings.language_hint"),
                    &choices,
                    default,
                )?
                else {
                    continue;
                };
                cfg.language = Lang::ALL[choice.min(Lang::ALL.len() - 1)];
                cfg.language_chosen = true;
                cfg.save()?;
                lang::ensure(client, cfg.language, true);
                logs::info(format!("界面语言切换为：{}", cfg.language.code()));
            }
            _ => {}
        }
    }
}

/// 首次启动时的语言选择，选择结果写入配置。
fn choose_language(ui: &mut Ui, client: &HttpClient, cfg: &mut Config) -> Result<()> {
    let choices: Vec<String> = Lang::ALL.iter().map(|lang| lang.label().to_string()).collect();
    if let Some(index) = ui.pick(
        &lang::t("menu.choose_language"),
        &lang::t("settings.first_language_hint"),
        &choices,
        0,
    )? {
        cfg.language = Lang::ALL[index.min(Lang::ALL.len() - 1)];
    }
    cfg.language_chosen = true;
    cfg.save()?;
    lang::ensure(client, cfg.language, true);
    Ok(())
}

fn java_settings(ui: &mut Ui, cfg: &mut Config) -> Result<()> {
    let detected = java::detect_all();
    let mut items: Vec<String> = vec![lang::t("common.auto_select")];
    items.extend(detected.iter().map(java::JavaInfo::label));
    items.push(lang::t("settings.java_manual"));

    let default = match &cfg.java_path {
        Some(path) => detected
            .iter()
            .position(|info| info.path.display().to_string() == *path)
            .map(|index| index + 1)
            .unwrap_or(0),
        None => 0,
    };

    let Some(index) = ui.pick(
        &lang::t("settings.java_select"),
        &lang::t("settings.java_auto_hint"),
        &items,
        default,
    )?
    else {
        return Ok(());
    };

    if index == 0 {
        cfg.java_path = None;
        cfg.save()?;
    } else if index <= detected.len() {
        cfg.java_path = Some(detected[index - 1].path.display().to_string());
        cfg.save()?;
    } else {
        let Some(value) = ui.input(
            &lang::t("settings.java_path"),
            &lang::t("settings.java_path_hint"),
            "",
            false,
            None,
        )?
        else {
            return Ok(());
        };
        let path = PathBuf::from(value.trim_matches('"'));
        if let Some(_info) = java::probe(&path) {
            cfg.java_path = Some(path.display().to_string());
            cfg.save()?;
        } else {
            ui.alert(
                &lang::t("java.unrecognized"),
                &format!("{}\n{}", lang::t("java.read_failed"), path.display()),
            )?;
        }
    }
    Ok(())
}

fn ensure_session(ui: &mut Ui, client: &HttpClient, cfg: &mut Config) -> Result<Option<auth::Session>> {
    match cfg.login_mode {
        LoginMode::Offline => {
            let name = cfg.username.trim().to_string();
            if name.is_empty() {
                ui.alert(
                    &lang::t("error.no_offline_name"),
                    &lang::t("account.set_username_msg"),
                )?;
                return Ok(None);
            }
            logs::info(format!("使用离线账户：{name}"));
            Ok(Some(auth::Session::offline(&name)))
        }
        LoginMode::Microsoft => {
            if let (Some(token), Some(name), Some(uuid)) = (
                cfg.ms_access_token.clone(),
                cfg.ms_name.clone(),
                cfg.ms_uuid.clone(),
            ) && cfg.ms_expires_at > now_secs()
                && !token.is_empty()
            {
                logs::info(format!("使用已保存的微软令牌：{name}"));
                return Ok(Some(auth::Session {
                    username: name,
                    uuid,
                    access_token: token,
                    user_type: "msa".to_string(),
                }));
            }

            if let Some(refresh_token) = cfg.ms_refresh_token.clone() {
                ui.begin_work(lang::t("account.refresh_ms"), lang::t("login.refreshing_token"))?;
                ui.flush()?;
                let refreshed = match auth::refresh(client, &cfg.ms_client_id(), &refresh_token) {
                    Ok(tokens) => auth::login_with_ms(client, &tokens.access_token)
                        .map(|session| (tokens, session)),
                    Err(err) => Err(err),
                };
                match refreshed {
                    Ok((tokens, session)) => {
                        logs::info(format!("微软令牌刷新成功：{}", session.username));
                        store_ms_login(cfg, &tokens, &session);
                        cfg.save()?;
                        return Ok(Some(session));
                    }
                    Err(err) => {
                        logs::error(format!("刷新微软令牌失败：{err:#}"));
                        ui.alert(
                            &lang::t("error.ms_reverify"),
                            &format!(
                                "{err:#}\n\n{}",
                                lang::t("error.reauth_followup")
                            ),
                        )?;
                    }
                }
            }

            microsoft_login(ui, client, cfg)
        }
    }
}

fn microsoft_login(ui: &mut Ui, client: &HttpClient, cfg: &mut Config) -> Result<Option<auth::Session>> {
    let client_id = cfg.ms_client_id();

    logs::info(format!("开始微软设备码登录（客户端 ID：{client_id}）"));

    // 设备代码是一次性的：若已被使用（例如在别的窗口兑换过令牌），
    // 自动重新申请一个新的设备代码，避免登录直接失败。
    let mut attempts = 0u32;
    'login: loop {
        attempts += 1;
        ui.begin_work(lang::t("login.title"), lang::t("login.requesting_code"))?;
        ui.flush()?;
        let code = match auth::request_device_code(client, &client_id) {
            Ok(code) => code,
            Err(err) => {
                ui.alert(&lang::t("error.cannot_start_ms"), &format!("{err:#}"))?;
                return Ok(None);
            }
        };

        let copied = auth::copy_to_clipboard(&code.user_code);
        auth::open_browser(&code.verification_uri);

        let mut interval = code.interval.max(1);
        let deadline = Instant::now() + Duration::from_secs(code.expires_in);

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
            draw_device_code(ui, &code, remaining, copied)?;
            if wait_cancel(ui, interval)? {
                return Ok(None);
            }

            match auth::poll_device_code(client, &client_id, &code.device_code) {
                auth::PollResult::Pending => {}
                auth::PollResult::SlowDown => interval += 5,
                auth::PollResult::Expired => {
                    ui.alert(
                        &lang::t("error.device_code_expired"),
                        &lang::t("error.auth_timeout"),
                    )?;
                    return Ok(None);
                }
                auth::PollResult::Declined => {
                    ui.alert(
                        &lang::t("error.auth_cancelled"),
                        &lang::t("error.user_cancelled_auth"),
                    )?;
                    return Ok(None);
                }
                auth::PollResult::Used => {
                    logs::error("设备代码已被使用，重新申请新的设备代码");
                    if attempts >= 3 {
                        ui.alert(
                            &lang::t("error.ms_login_failed"),
                            &lang::t("error.device_code_used"),
                        )?;
                        return Ok(None);
                    }
                    ui.alert(
                        &lang::t("error.device_code_invalid"),
                        &lang::t("error.device_code_reuse"),
                    )?;
                    continue 'login;
                }
                auth::PollResult::Error(err) => {
                    logs::error(format!("微软设备码轮询失败：{err}"));
                    ui.alert(&lang::t("error.ms_login_failed"), &err)?;
                    return Ok(None);
                }
                auth::PollResult::Token(tokens) => {
                    ui.begin_work(lang::t("login.title"), lang::t("login.verifying"))?;
                    ui.work_line(&lang::t("login.success_profile"))?;
                    ui.flush()?;
                    match auth::login_with_ms(client, &tokens.access_token) {
                        Ok(session) => {
                            store_ms_login(cfg, &tokens, &session);
                            cfg.save()?;
                            return Ok(Some(session));
                        }
                        Err(err) => {
                            logs::error(format!("微软账户验证失败：{err:#}"));
                            ui.alert(
                                &lang::t("error.ms_launch"),
                                &format!("{err:#}"),
                            )?;
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }
}

fn draw_device_code(
    ui: &mut Ui,
    code: &auth::DeviceCode,
    remaining: u64,
    copied: bool,
) -> Result<()> {
    ui.header(&lang::t("login.title"), &lang::t("login.browser_hint"))?;
    ui.blank()?;
    ui.line(&lang::t("login.step1"))?;
    ui.line(&format!("     {}", code.verification_uri))?;
    ui.blank()?;
    ui.line(&lang::t("login.step2"))?;
    ui.blank()?;
    ui.centered(&code.user_code, Color::Cyan, true)?;
    if copied {
        ui.dim_line(&lang::t("login.copied"))?;
    } else {
        ui.dim_line(&lang::t("login.copy_failed"))?;
    }
    ui.blank()?;
    let waiting = lang::t("login.waiting").replacen("{}", &remaining.to_string(), 1);
    ui.dim_line(&format!("  {waiting}"))?;
    ui.blank()?;
    ui.dim_line(&lang::t("login.new_account_hint"))?;
    ui.footer(&lang::t("hint.login"), false)?;
    ui.flush()
}

fn wait_cancel(ui: &mut Ui, seconds: u64) -> Result<bool> {
    let end = Instant::now() + Duration::from_secs(seconds);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        if ui.poll_cancel(left.min(Duration::from_millis(100)))? {
            return Ok(true);
        }
    }
}

fn store_ms_login(cfg: &mut Config, tokens: &auth::MsTokens, session: &auth::Session) {
    cfg.login_mode = LoginMode::Microsoft;
    if let Some(refresh) = &tokens.refresh_token {
        cfg.ms_refresh_token = Some(refresh.clone());
    }
    cfg.ms_access_token = Some(session.access_token.clone());
    cfg.ms_expires_at = now_secs() + MC_TOKEN_LIFETIME - 3600;
    cfg.ms_name = Some(session.username.clone());
    cfg.ms_uuid = Some(session.uuid.clone());
    logs::info(format!("微软登录成功：{}（{}）", session.username, session.uuid));
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_resolution(input: &str) -> Option<(u32, u32)> {
    let (width, height) = input.trim().split_once(['x', 'X', '*'])?;
    Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
}

fn validate_resolution(text: &str) -> std::result::Result<(), String> {
    match parse_resolution(text) {
        Some((width, height))
            if (320..=7680).contains(&width) && (240..=4320).contains(&height) =>
        {
            Ok(())
        }
        _ => Err(lang::t("dialog.validate_resolution")),
    }
}

fn validate_memory(text: &str) -> std::result::Result<(), String> {
    match text.parse::<u64>() {
        Ok(value) if (512..=65536).contains(&value) => Ok(()),
        _ => Err(lang::t("dialog.validate_memory")),
    }
}

fn validate_username(text: &str) -> std::result::Result<(), String> {
    match text.chars().count() {
        0 => Err(lang::t("dialog.validate_username_empty")),
        count if count > 16 => Err(lang::t("dialog.validate_username_long")),
        _ => Ok(()),
    }
}

fn pad_label(label: &str, width: usize) -> String {
    let label_width = UnicodeWidthStr::width(label);
    format!("{label}{}", " ".repeat(width.saturating_sub(label_width)))
}
