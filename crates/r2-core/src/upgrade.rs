//! 自升级（v0.19.0）：检测 GitHub latest release → 下载 tar.gz → 解压 r2 二进制
//! → 备份 .old → rename 原子覆盖 → 复用 v0.17.0 exec 重启通道生效。
//!
//! 三入口共用这里的纯逻辑：/upgrade 斜杠命令（web.rs）、upgrade 工具
//! （tools/upgrade.rs，过权限门）、每日定时检查（web.rs spawn_upgrade_check）。
//!
//! 网络函数（fetch_latest / download_asset）不进单测（禁真网络请求）；
//! 版本比较/平台映射/解压是 pure 函数全覆盖。回滚走手动（.old 备份 +
//! README 说明），v1 不做自动回滚。

use std::path::PathBuf;

/// GitHub 仓库（releases/latest 查询对象）
const REPO: &str = "joevise/r2-agent";

/// 编译期嵌入的当前版本号（与 main.rs/rpc.rs/mcp.rs 同款来源）
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// latest release 信息
#[derive(Debug, Clone)]
pub struct LatestInfo {
    /// 形如 "v0.19.0"
    pub tag: String,
    pub assets: Vec<AssetInfo>,
}

#[derive(Debug, Clone)]
pub struct AssetInfo {
    pub name: String,
    pub url: String,
    pub size: u64,
}

/// GET https://api.github.com/repos/{REPO}/releases/latest
/// 公共仓库无 token（限流 60/h，每日 1 次远够）；超时 15s；3 次重试
/// （1s/2s/4s 退避——对齐 provider 建连重试模式）
pub async fn fetch_latest() -> Result<LatestInfo, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent(concat!("r2-agent/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("建 HTTP client 失败：{e}"))?;
    let mut last_err = String::new();
    // 首发 + 3 次重试（1s/2s/4s 退避）
    for attempt in 0..4 {
        if attempt > 0 {
            let wait = 1u64 << (attempt - 1); // 1s / 2s / 4s
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        }
        match client.get(&url).send().await {
            Ok(resp) => {
                if !resp.status().is_success() {
                    last_err = format!("GitHub API 返回 {}", resp.status());
                    continue;
                }
                let v: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("解析 releases/latest 响应失败：{e}"))?;
                return parse_latest(&v);
            }
            Err(e) => last_err = format!("请求失败：{e}"),
        }
    }
    Err(format!("查询最新版本失败（重试 3 次）：{last_err}"))
}

/// 解析 releases/latest JSON → LatestInfo（纯函数可测）
fn parse_latest(v: &serde_json::Value) -> Result<LatestInfo, String> {
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or_else(|| "响应缺 tag_name".to_string())?
        .to_string();
    let mut assets = Vec::new();
    if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
        for a in arr {
            let (Some(name), Some(url)) = (
                a.get("name").and_then(|n| n.as_str()),
                a.get("browser_download_url").and_then(|u| u.as_str()),
            ) else {
                continue;
            };
            assets.push(AssetInfo {
                name: name.to_string(),
                url: url.to_string(),
                size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
            });
        }
    }
    Ok(LatestInfo { tag, assets })
}

/// 版本比较：latest 是否比 current 新。"v" 前缀剥掉 → "." split →
/// 逐段数字比较（v1.10.0 > v1.9.0 数字比较不出错）。解析不了按不新处理（保守）
pub fn has_newer(current: &str, latest_tag: &str) -> bool {
    let parse = |s: &str| -> Option<Vec<u64>> {
        s.trim()
            .strip_prefix('v')
            .unwrap_or(s.trim())
            .split('.')
            .map(|seg| seg.parse::<u64>().ok())
            .collect()
    };
    let (Some(cur), Some(latest)) = (parse(current), parse(latest_tag)) else {
        return false;
    };
    let n = cur.len().max(latest.len());
    for i in 0..n {
        let c = cur.get(i).copied().unwrap_or(0);
        let l = latest.get(i).copied().unwrap_or(0);
        match l.cmp(&c) {
            std::cmp::Ordering::Greater => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Equal => {}
        }
    }
    false
}

/// 当前平台对应的 asset：std::env::consts::{OS, ARCH} → "r2-{os}-{arch}"
/// （linux-x86_64 / linux-aarch64 / macos-x86_64 / macos-aarch64）。
/// asset 名形如 r2-{os}-{arch}.tar.gz，按前缀匹配（兼容 .tar.gz 后缀）
pub fn asset_for_current_platform(info: &LatestInfo) -> Option<&AssetInfo> {
    let os = match std::env::consts::OS {
        "macos" => "macos",
        other => other,
    };
    let want = format!("r2-{os}-{}", std::env::consts::ARCH);
    info.assets
        .iter()
        .find(|a| a.name == want || a.name.starts_with(&format!("{want}.")))
}

/// 下载 asset bytes；长度校验（≠expect_size 报错——防半截文件）。
/// expect_size = 0 时跳过校验（API 未给 size 的容错）
pub async fn download_asset(url: &str, expect_size: u64) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .user_agent(concat!("r2-agent/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("建 HTTP client 失败：{e}"))?;
    let bytes = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("下载失败：{e}"))?
        .error_for_status()
        .map_err(|e| format!("下载返回错误：{e}"))?
        .bytes()
        .await
        .map_err(|e| format!("读取下载内容失败：{e}"))?;
    if expect_size > 0 && bytes.len() as u64 != expect_size {
        return Err(format!(
            "下载不完整：期望 {expect_size} 字节，实收 {}",
            bytes.len()
        ));
    }
    Ok(bytes.to_vec())
}

/// 解压 tar.gz，找 entry name == "r2" 或 "./r2"（产物打包结构两种兼容）→ 读出 bytes
pub fn extract_binary(tar_gz: &[u8]) -> Result<Vec<u8>, String> {
    let dec = flate2::read::GzDecoder::new(tar_gz);
    let mut archive = tar::Archive::new(dec);
    let entries = archive
        .entries()
        .map_err(|e| format!("tar 读取失败：{e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("tar entry 读取失败：{e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("tar entry 路径读取失败：{e}"))?
            .to_path_buf();
        let name = path.to_string_lossy();
        if name == "r2" || name == "./r2" {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut buf)
                .map_err(|e| format!("读取包内 r2 失败：{e}"))?;
            return Ok(buf);
        }
    }
    Err("包内找不到 r2 二进制（entry 名应为 r2 或 ./r2）".to_string())
}

/// 执行替换（此时已过权限门/用户已确认）：① 选平台 asset ② 下载 ③ 解压
/// ④ current_exe ⑤ 备份 exe.old（已存在覆盖）⑥ 写 exe.new + chmod 755
/// ⑦ rename(new, exe) 原子覆盖（运行中进程用旧 inode 不受影响，同路径下次
/// exec 自替换即新版）。返回新版 tag
pub async fn perform_upgrade(info: &LatestInfo) -> Result<String, String> {
    let asset = asset_for_current_platform(info)
        .ok_or_else(|| format!("本机平台无对应产物（可用：{}）", asset_names(info)))?;
    let tar_gz = download_asset(&asset.url, asset.size).await?;
    let binary = extract_binary(&tar_gz)?;
    let exe = std::env::current_exe().map_err(|e| format!("定位当前可执行文件失败：{e}"))?;
    replace_binary(&exe, &binary)?;
    Ok(info.tag.clone())
}

fn asset_names(info: &LatestInfo) -> String {
    if info.assets.is_empty() {
        return "（无产物）".to_string();
    }
    info.assets
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 替换逻辑（路径注入可测）：备份 → 写 .new + chmod 755 → rename 原子覆盖
fn replace_binary(exe: &std::path::Path, binary: &[u8]) -> Result<(), String> {
    let old: PathBuf = exe.with_extension("old");
    std::fs::copy(exe, &old).map_err(|e| format!("备份 {} 失败：{e}", old.display()))?;
    let new: PathBuf = exe.with_extension("new");
    std::fs::write(&new, binary).map_err(|e| format!("写 {} 失败：{e}", new.display()))?;
    // chmod 755 必须在 rename 之前（否则 exec 报权限错）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {} 失败：{e}", new.display()))?;
    }
    std::fs::rename(&new, exe).map_err(|e| format!("原子替换 {} 失败：{e}", exe.display()))
}

/// 组合回执文案（纯函数可测）：三种态
pub fn upgrade_reply(result: &Result<String, String>) -> String {
    match result {
        Ok(tag) => format!("✅ 升级完成：已替换为 {tag}，服务即将自动重启（本回合收尾后执行，重启后自动恢复会话）"),
        Err(e) => format!("ERROR: 升级失败：{e}——服务保持当前版本（备份 .old 未动）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_current_version_embedded() {
        // 编译期嵌入：与 workspace 版本一致，非空且形如 X.Y.Z
        let v = current_version();
        assert_eq!(v, env!("CARGO_PKG_VERSION"));
        assert!(v.split('.').count() >= 3, "{v}");
    }

    #[test]
    fn test_has_newer_numeric_segment_compare() {
        // 数字段比较：1.10.0 > 1.9.0（字典序会错）
        assert!(has_newer("1.9.0", "v1.10.0"));
        assert!(!has_newer("1.10.0", "v1.9.0"));
        assert!(has_newer("0.18.0", "v0.19.0"));
        assert!(has_newer("0.18.0", "v1.0.0"));
        assert!(!has_newer("0.19.0", "v0.19.0")); // 同版不新
        assert!(!has_newer("0.19.1", "v0.19.0")); // 本地更新
        // v 前缀可选
        assert!(has_newer("0.18.0", "0.19.0"));
        // 段数不同按补 0 比较：v0.19 等价 v0.19.0
        assert!(!has_newer("0.19.0", "v0.19"));
        assert!(has_newer("0.19.0", "v0.19.1"));
        // 解析不了 → 保守 false
        assert!(!has_newer("0.18.0", "not-a-version"));
        assert!(!has_newer("dev", "v0.19.0"));
    }

    #[test]
    fn test_asset_for_current_platform() {
        let os = match std::env::consts::OS {
            "macos" => "macos",
            other => other,
        };
        let want = format!("r2-{os}-{}", std::env::consts::ARCH);
        let mk = |name: &str| AssetInfo {
            name: name.to_string(),
            url: "https://example.com/x".to_string(),
            size: 10,
        };
        let info = LatestInfo {
            tag: "v9.9.9".to_string(),
            assets: vec![
                mk("r2-linux-x86_64.tar.gz"),
                mk("r2-linux-aarch64.tar.gz"),
                mk("r2-macos-x86_64.tar.gz"),
                mk("r2-macos-aarch64.tar.gz"),
                mk("r2-windows-x86_64.tar.gz"),
            ],
        };
        let a = asset_for_current_platform(&info).expect("本测试平台必须有映射");
        assert_eq!(a.name, format!("{want}.tar.gz"));
        // 前缀匹配不能误伤别的平台（linux-x86_64 不匹配 linux-x86_64-musl 之外的无关项）
        let other = LatestInfo {
            tag: "v1".to_string(),
            assets: vec![mk("r2-windows-x86_64.tar.gz")],
        };
        let got = asset_for_current_platform(&other);
        if std::env::consts::OS == "windows" {
            assert!(got.is_some());
        } else {
            assert!(got.is_none());
        }
    }

    #[test]
    fn test_extract_binary_real_targz() {
        // 现场打一个含 "r2" entry 的 tar.gz（禁网络，纯本地构造）
        let payload = b"#!/bin/sh\necho fake-r2\n";
        let tar_gz = make_targz("r2", payload);
        let out = extract_binary(&tar_gz).unwrap();
        assert_eq!(out, payload);
        // "./r2" 命名同样匹配
        let tar_gz2 = make_targz("./r2", payload);
        assert_eq!(extract_binary(&tar_gz2).unwrap(), payload);
        // 不含 r2 → 报错
        let tar_gz3 = make_targz("README.md", b"hello");
        let e = extract_binary(&tar_gz3).unwrap_err();
        assert!(e.contains("找不到 r2"), "{e}");
        // 非 gzip 数据 → 报错不 panic
        assert!(extract_binary(b"not a gzip").is_err());
    }

    /// 测试辅助：用 tar + flate2 现场打一个单 entry 的 tar.gz
    fn make_targz(name: &str, payload: &[u8]) -> Vec<u8> {
        let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(enc);
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, name, payload)
            .unwrap();
        let enc = builder.into_inner().unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn test_replace_binary_backup_rename() {
        // 替换闭环：旧内容 → 备份 .old → rename 新内容（运行中 inode 语义无法单测，
        // 但文件内容/备份/权限可验）
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("r2");
        std::fs::write(&exe, b"old-binary").unwrap();
        replace_binary(&exe, b"new-binary").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
        assert_eq!(
            std::fs::read(exe.with_extension("old")).unwrap(),
            b"old-binary"
        );
        // .new 不应残留（已被 rename 走）
        assert!(!exe.with_extension("new").exists());
        // unix 权限 755
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "{mode:o}");
        }
        // 再替换一次：.old 被覆盖为上一次的内容
        replace_binary(&exe, b"v3").unwrap();
        assert_eq!(std::fs::read(exe.with_extension("old")).unwrap(), b"new-binary");
    }

    #[test]
    fn test_upgrade_reply_three_states() {
        let ok = upgrade_reply(&Ok("v0.19.0".to_string()));
        assert!(ok.contains("已替换为 v0.19.0"), "{ok}");
        assert!(ok.contains("自动重启"), "{ok}");
        let err = upgrade_reply(&Err("网络超时".to_string()));
        assert!(err.starts_with("ERROR:"), "{err}");
        assert!(err.contains("保持当前版本"), "{err}");
    }

    #[test]
    fn test_parse_latest_json() {
        let v = serde_json::json!({
            "tag_name": "v0.19.0",
            "assets": [
                {"name": "r2-linux-x86_64.tar.gz", "browser_download_url": "https://u/1", "size": 123},
                {"name": "r2-macos-aarch64.tar.gz", "browser_download_url": "https://u/2", "size": 456}
            ]
        });
        let info = parse_latest(&v).unwrap();
        assert_eq!(info.tag, "v0.19.0");
        assert_eq!(info.assets.len(), 2);
        assert_eq!(info.assets[0].name, "r2-linux-x86_64.tar.gz");
        assert_eq!(info.assets[0].size, 123);
        // 缺 tag_name → 报错
        assert!(parse_latest(&serde_json::json!({})).is_err());
    }
}
