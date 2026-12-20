//! upgrade 工具（v0.19.0）：agent 自升级入口。
//!
//! 与 restart 不同——换代码 = 信任边界变化，本工具**必须过权限门**
//! （approval.rs on_tool_start 恒黄分支，rule "self-upgrade"），过了门才执行：
//! perform_upgrade 下载替换 → host::request 复用 v0.17.0 exec 重启通道生效。

use super::Tool;

pub struct UpgradeTool;

impl UpgradeTool {
    pub fn new() -> Self {
        Self
    }

    /// 内层（fetch/perform 注入可测；真网络路径不进单测）
    async fn do_execute<F, Fut>(perform: F) -> String
    where
        F: FnOnce(crate::upgrade::LatestInfo) -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        let info = match crate::upgrade::fetch_latest().await {
            Ok(i) => i,
            Err(e) => {
                return format!(
                    "ERROR: 查询最新版本失败（{e}）——当前版本 {}，稍后再试",
                    crate::upgrade::current_version()
                )
            }
        };
        if !crate::upgrade::has_newer(crate::upgrade::current_version(), &info.tag) {
            return format!(
                "当前已是最新版 {}（latest {}）",
                crate::upgrade::current_version(),
                info.tag
            );
        }
        let tag = info.tag.clone();
        match perform(info).await {
            Ok(_) => {
                let reason = format!("升级到 {tag}");
                crate::host::request(&reason);
                format!(
                    "✅ 升级完成：已替换为 {tag}，服务即将自动重启（本回合收尾后执行，\
                     重启后自动恢复会话）"
                )
            }
            Err(e) => format!("ERROR: 升级失败：{e}——服务保持当前版本"),
        }
    }
}

#[async_trait::async_trait]
impl Tool for UpgradeTool {
    fn name(&self) -> &str {
        "upgrade"
    }

    fn description(&self) -> &str {
        "升级 R2 自身到最新 release（GitHub latest）：下载对应平台二进制、备份 .old、原子替换，完成后自动重启生效（重启后会话自动恢复）。会触发权限审批（换代码 = 信任边界变化）。用户要求升级/发现新版本提示后确认升级时使用；不要用于安装其他软件。"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn execute(&self, _input: &serde_json::Value) -> String {
        Self::do_execute(|info| async move { crate::upgrade::perform_upgrade(&info).await }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_upgrade_tool_schema_and_meta() {
        let tool = UpgradeTool::new();
        assert_eq!(tool.name(), "upgrade");
        assert!(tool.description().contains("权限审批"));
        // 无必填参数
        assert_eq!(tool.schema()["type"], "object");
        assert!(tool.schema().get("required").is_none());
    }

    #[tokio::test]
    async fn test_upgrade_reply_reuses_upgrade_module() {
        // 三种态文案与 crate::upgrade::upgrade_reply 语义对齐（perform 失败路径）
        let err = crate::upgrade::upgrade_reply(&Err("下载不完整".to_string()));
        assert!(err.starts_with("ERROR:"), "{err}");
        let ok = crate::upgrade::upgrade_reply(&Ok("v9.9.9".to_string()));
        assert!(ok.contains("已替换为 v9.9.9"), "{ok}");
    }
}
