use std::collections::HashMap;
use std::fs;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::logs;
use crate::net::HttpClient;

/// 界面语言。简体中文内置，其余语言从 GitHub 仓库的 `lang/` 目录下载。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Lang {
    #[serde(rename = "en_us")]
    En,
    #[default]
    #[serde(rename = "zh_cn")]
    ZhCn,
    #[serde(rename = "zh_tw")]
    ZhTw,
    #[serde(rename = "lzh")]
    Lzh,
}

impl Lang {
    pub const ALL: [Lang; 4] = [Lang::ZhCn, Lang::En, Lang::ZhTw, Lang::Lzh];

    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en_us",
            Self::ZhCn => "zh_cn",
            Self::ZhTw => "zh_tw",
            Self::Lzh => "lzh",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhCn => "简体中文",
            Self::ZhTw => "繁體中文",
            Self::Lzh => "文言",
        }
    }

    /// 写入 Minecraft `options.txt` 使用的语言键。
    pub fn game_lang(self) -> &'static str {
        self.code()
    }
}

/// 简体中文语言文件，直接编译进可执行文件，作为内置语言与回退文案。
const ZH_CN_JSON: &str = include_str!("../lang/zh_cn.json");

/// 判断语言文件版本是否匹配的标记词条：缺少它说明下载到的是旧格式文件。
const SENTINEL_KEY: &str = "menu.launch_game";

/// 语言文件的下载地址：优先 GitHub raw，失败再试 jsDelivr 加速。
const LANG_BASE_URLS: [&str; 2] = [
    "https://raw.githubusercontent.com/tertauc/mc-nrel/main/lang",
    "https://cdn.jsdelivr.net/gh/tertauc/mc-nrel@main/lang",
];

fn builtin() -> HashMap<String, String> {
    serde_json::from_str(ZH_CN_JSON).unwrap_or_default()
}

fn table() -> &'static Mutex<HashMap<String, String>> {
    static TABLE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_path(lang: Lang) -> std::path::PathBuf {
    config::cache_dir()
        .join("lang")
        .join(format!("{}.json", lang.code()))
}

/// 语言文件格式版本：词条有增删时递增，旧缓存会自动重新下载。
const LANG_REVISION: &str = "3";

fn revision_path(lang: Lang) -> std::path::PathBuf {
    config::cache_dir()
        .join("lang")
        .join(format!("{}.rev", lang.code()))
}

/// 缓存是否与当前语言文件版本一致。
fn cache_valid(lang: Lang) -> bool {
    cache_path(lang).is_file()
        && std::fs::read_to_string(revision_path(lang))
            .map(|text| text.trim() == LANG_REVISION)
            .unwrap_or(false)
}

fn save_revision(lang: Lang) {
    let _ = std::fs::write(revision_path(lang), LANG_REVISION);
}

/// 切换到指定语言：简体中文直接使用编译进 exe 的内置语言文件。
pub fn set(lang: Lang) {
    let map = if lang == Lang::ZhCn {
        builtin()
    } else {
        load_cached(lang)
            .filter(|map| map.contains_key(SENTINEL_KEY))
            .unwrap_or_else(builtin)
    };
    *table().lock().unwrap() = map;
}

/// 确保语言文件可用。`force` 为真时强制重新下载（设置里切换语言时使用）。
pub fn ensure(client: &HttpClient, lang: Lang, force: bool) {
    if lang == Lang::ZhCn {
        set(lang);
        return;
    }
    if !force && cache_valid(lang) {
        set(lang);
        return;
    }
    match download(client, lang) {
        Ok(map) => {
            if let Err(err) = save_cache(lang, &map) {
                logs::info(format!("语言文件缓存失败：{err:#}"));
            }
            save_revision(lang);
            install(map);
        }
        Err(err) => {
            logs::info(format!(
                "语言文件获取失败（{}），继续使用简体中文：{err:#}",
                lang.code()
            ));
            set(Lang::ZhCn);
        }
    }
}

/// 启动器更新后，把已下载过的语言文件重新拉取一遍并覆盖本地缓存。
pub fn refresh_cached(client: &HttpClient) {
    for lang in Lang::ALL {
        if lang == Lang::ZhCn || !cache_path(lang).is_file() {
            continue;
        }
        match download(client, lang) {
            Ok(map) => {
                if let Err(err) = save_cache(lang, &map) {
                    logs::info(format!("语言文件缓存失败：{err:#}"));
                }
                save_revision(lang);
            }
            Err(err) => logs::info(format!("刷新语言文件失败（{}）：{err:#}", lang.code())),
        }
    }
}

/// 把下载好的词条装进当前翻译表。
pub fn install(map: HashMap<String, String>) {
    *table().lock().unwrap() = map;
}

/// 按英文键取界面文本；没有对应词条时返回键本身。
pub fn t(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let table = table().lock().unwrap();
    match table.get(key) {
        Some(value) => value.clone(),
        None => key.to_string(),
    }
}

/// 翻译一段界面文本；没有对应词条时原样返回。
pub fn tr(text: &str) -> String {
    t(text)
}

/// 菜单等由多段组成的文本：整体匹配失败时，按两段以上空格拆开逐段翻译。
///
/// 这样“内存分配  关闭”这类拼接行里的固定词也能翻译，
/// 而路径、版本号等动态内容保持原样。
pub fn tr_segments(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    {
        let table = table().lock().unwrap();
        if let Some(value) = table.get(text) {
            return value.clone();
        }
        if table.is_empty() {
            return text.to_string();
        }
    }

    let mut out = String::new();
    let mut part = String::new();
    let mut spaces = String::new();
    for ch in text.chars() {
        if ch == ' ' {
            if !part.is_empty() {
                out.push_str(&tr(&part));
                part.clear();
            }
            spaces.push(ch);
            continue;
        }
        if !spaces.is_empty() {
            out.push_str(&spaces);
            spaces.clear();
        }
        part.push(ch);
    }
    if !part.is_empty() {
        out.push_str(&tr(&part));
    }
    if !spaces.is_empty() {
        out.push_str(&spaces);
    }
    out
}

fn download(client: &HttpClient, lang: Lang) -> Result<HashMap<String, String>> {
    let mut last_error = None;
    for base in LANG_BASE_URLS {
        let url = format!("{base}/{}.json", lang.code());
        match crate::net::get_text(client, &url) {
            Ok(text) => {
                let map: HashMap<String, String> =
                    serde_json::from_str(&text).with_context(|| format!("解析语言文件失败：{url}"))?;
                if !map.contains_key(SENTINEL_KEY) {
                    anyhow::bail!("语言文件版本过旧：{url}");
                }
                logs::info(format!("已获取语言文件：{}", lang.code()));
                return Ok(map);
            }
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("没有可用的语言文件地址")))
}

fn load_cached(lang: Lang) -> Option<HashMap<String, String>> {
    let text = fs::read_to_string(cache_path(lang)).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_cache(lang: Lang, map: &HashMap<String, String>) -> Result<()> {
    let path = cache_path(lang);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| "无法创建语言缓存目录")?;
    }
    let text = serde_json::to_string_pretty(map)?;
    fs::write(&path, text).with_context(|| "无法写入语言缓存")?;
    Ok(())
}
