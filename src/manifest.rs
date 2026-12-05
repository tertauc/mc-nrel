use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

use crate::config;
use crate::logs;
use crate::mirror::MirrorKind;
use crate::net;

const CACHE_FILE: &str = "version_manifest_v3.json";
/// 官方启动器未列出的版本清单（愚人节版本、实验性快照等）。
/// 依次尝试：zkitefly 的 GitHub Pages、8Mi 国内镜像。
const UNLISTED_MANIFEST_URLS: [&str; 2] = [
    "https://zkitefly.github.io/unlisted-versions-of-minecraft/version_manifest.json",
    "https://alist.8mi.tech/d/mirror/unlisted-versions-of-minecraft/Auto/version_manifest.json",
];
/// 缓存有效期：6 小时内直接复用，避免每次启动都等待网络。
const CACHE_TTL_SECS: u64 = 6 * 60 * 60;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionManifest {
    pub latest: LatestVersions,
    pub versions: Vec<VersionEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LatestVersions {
    pub release: String,
    pub snapshot: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(rename = "releaseTime")]
    pub release_time: String,
}

/// 未列出清单只有版本数组，没有 `latest` 字段。
#[derive(Debug, Clone, Deserialize)]
struct UnlistedManifest {
    versions: Vec<VersionEntry>,
}

impl VersionManifest {
    pub fn find(&self, id: &str) -> Option<&VersionEntry> {
        self.versions.iter().find(|v| v.id == id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.find(id).is_some()
    }
}

impl VersionEntry {
    pub fn kind_label(&self) -> &'static str {
        match self.kind.as_str() {
            "release" => "version.release",
            "snapshot" => "version.snapshot",
            "pending" => "version.pending",
            "unobfuscated" => "version.unobfuscated",
            "old_beta" => "version.old_beta",
            "old_alpha" => "version.old_alpha",
            _ => "version.other",
        }
    }

    pub fn date(&self) -> String {
        self.release_time.chars().take(10).collect()
    }
}

/// 只读取本地缓存的版本清单，不访问网络。
pub fn read_cached() -> Option<VersionManifest> {
    read_cache(&config::cache_dir().join(CACHE_FILE)).ok()
}

/// 获取版本清单。优先读缓存，返回的 `bool` 表示数据是否来自缓存。
pub fn fetch(
    client: &net::HttpClient,
    mirror: MirrorKind,
    force: bool,
) -> Result<(VersionManifest, bool)> {
    let cache = config::cache_dir().join(CACHE_FILE);

    if !force
        && cache_is_fresh(&cache)
        && let Ok(manifest) = read_cache(&cache)
    {
        return Ok((manifest, true));
    }

    match net::get_text(client, mirror.manifest_url()) {
        Ok(text) => {
            let mut manifest: VersionManifest =
                serde_json::from_str(&text).context("解析版本清单失败")?;
            merge_unlisted(client, &mut manifest);
            let _ = fs::create_dir_all(config::cache_dir());
            if let Ok(merged) = serde_json::to_string(&manifest) {
                let _ = fs::write(&cache, merged);
            }
            Ok((manifest, false))
        }
        Err(err) => {
            if let Ok(manifest) = read_cache(&cache) {
                Ok((manifest, true))
            } else {
                Err(err)
            }
        }
    }
}

/// 把官方未列出的版本（愚人节版本、实验性快照等）并入清单。
///
/// 数据来自 zkitefly 整理的 `unlisted-versions-of-minecraft`，
/// 格式与官方版本清单一致；先试 GitHub Pages，失败再试国内镜像。
/// 拉取失败只记录日志，不影响正常启动。
fn merge_unlisted(client: &net::HttpClient, manifest: &mut VersionManifest) {
    let mut extra: Option<UnlistedManifest> = None;
    for url in UNLISTED_MANIFEST_URLS {
        match net::get_text(client, url) {
            Ok(text) => match serde_json::from_str::<UnlistedManifest>(&text) {
                Ok(parsed) => {
                    extra = Some(parsed);
                    break;
                }
                Err(err) => logs::info(format!("解析未列出的版本失败（{url}）：{err:#}")),
            },
            Err(err) => logs::info(format!("获取未列出的版本失败（{url}）：{err:#}")),
        }
    }
    let Some(extra) = extra else {
        logs::info("所有未列出版本源均不可用，已跳过");
        return;
    };

    let mut added = 0;
    for entry in extra.versions {
        if manifest.contains(&entry.id) {
            continue;
        }
        manifest.versions.push(entry);
        added += 1;
    }
    if added > 0 {
        // 按发布时间倒序，与官方清单的展示顺序保持一致。
        manifest.versions.sort_by(|a, b| b.release_time.cmp(&a.release_time));
        logs::info(format!("已加入 {added} 个官方未列出的版本（UVMC 特供）"));
    }
}

fn cache_is_fresh(path: &Path) -> bool {    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    age.as_secs() <= CACHE_TTL_SECS
}

fn read_cache(path: &Path) -> Result<VersionManifest> {
    let text = fs::read_to_string(path).context("读取版本列表缓存失败")?;
    serde_json::from_str(&text).context("解析版本列表缓存失败")
}
