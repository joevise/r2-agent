//! spawn 工具（v0.18.0）：派长任务的官方姿势——后台执行 + 完成信号落盘 +
//! 监控登记。完成/失败由常驻 watcher 扫出并唤醒归属会话（B 档聚合窗口）。
//!
//! 沙箱：复用 bash 工具同款构造（Command + sandbox.apply + env_clean）——
//! 外层 bash 秒退，但 rlimits/清洗后环境经 fork 继承给后台孙进程。
//! 注意：用户显式设限（max_memory_mb 等）会作用于后台任务全程；
//! namespace 双 fork 不适用（后台任务要读写宿主 ~/.r2/watch 信号文件），
//! 故 strict 档对 spawn 降级为 rlimits/seccomp 层。

use super::Tool;
use crate::sandbox::Sandbox;
use crate::watch::{self, WatchSlot};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;

/// 缺省超时（分钟）：与 config agent.watch_timeout_mins 默认值一致
const DEFAULT_TIMEOUT_MINS: u64 = 240;

pub struct SpawnTool {
    work_dir: PathBuf,
    sandbox: Sandbox,
    env_clean: bool,
    /// 归属槽（Agent 构造时建，壳层经 set_watch_notify 写入 DM 归属）；
    /// None = console 场景（完成信号落盘但不主动唤醒）
    slot: Option<WatchSlot>,
}

impl SpawnTool {
    pub fn new(
        work_dir: &str,
        sandbox_cfg: &crate::config::SandboxConfig,
        slot: Option<WatchSlot>,
    ) -> Result<Self, String> {
        Ok(Self {
            work_dir: PathBuf::from(work_dir),
            sandbox: Sandbox::from_config(sandbox_cfg)?,
            env_clean: sandbox_cfg.env_clean,
            slot,
        })
    }
}

#[async_trait::async_trait]
impl Tool for SpawnTool {
    fn name(&self) -> &str {
        "spawn"
    }

    fn description(&self) -> &str {
        "派一个后台长任务（分钟级以上）：命令在后台执行，完成/失败/超时由监控系统自动唤醒本会话验收汇报。\
         参数 command（要跑的 shell 命令）、description（任务一句话描述，汇报用）、\
         timeout_mins（可选，超时提醒阈值，缺省 240）。\
         适用：构建/跑测/批处理/外部长命令；短命令请直接用 bash。"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "要后台执行的 shell 命令"},
                "description": {"type": "string", "description": "任务一句话描述（完成汇报用）"},
                "timeout_mins": {"type": "integer", "description": "超时提醒阈值（分钟，缺省 240）"}
            },
            "required": ["command", "description"]
        })
    }

    async fn execute(&self, input: &serde_json::Value) -> String {
        let command = input.get("command").and_then(|v| v.as_str()).unwrap_or("").trim();
        if command.is_empty() {
            return "ERROR: command 参数必填且非空".to_string();
        }
        let description = input
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if description.is_empty() {
            return "ERROR: description 参数必填且非空（完成汇报用）".to_string();
        }
        let timeout_mins = input
            .get("timeout_mins")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_TIMEOUT_MINS);

        // 任务目录：w + 毫秒时间戳；撞名（同毫秒）加序号
        let base = watch::watch_dir();
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut task_id = format!("w{millis}");
        let mut dir = base.join(&task_id);
        for i in 1..100 {
            if std::fs::create_dir(&dir).is_ok() {
                break;
            }
            task_id = format!("w{millis}-{i}");
            dir = base.join(&task_id);
        }
        if !dir.exists() {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return format!("ERROR: 任务目录创建失败：{e}");
            }
        }

        let pid_file = dir.join("pid");
        let log_file = dir.join("task.log");
        let done_file = dir.join("done");
        let wrapped = watch::wrap_command(command, &pid_file, &log_file, &done_file);

        // bash 工具同款构造：cwd + env_clean + sandbox.apply（外层秒退，
        // rlimits 已被 fork 继承给后台任务）。无 kill_on_drop——后台任务
        // 必须比工具调用活得久。
        if !self.work_dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(&self.work_dir);
        }
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(&wrapped)
            .current_dir(&self.work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.env_clean {
            cmd.env_remove("XDG_RUNTIME_DIR")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
                .env_remove("SSH_AUTH_SOCK")
                .env_remove("XAUTHORITY")
                .env_remove("DISPLAY");
        }
        if let Err(e) = self.sandbox.apply(&mut cmd, &self.work_dir) {
            return format!("ERROR: 沙箱应用失败：{e}");
        }
        if let Err(e) = cmd.spawn() {
            return format!("ERROR: 后台任务启动失败：{e}");
        }

        // pid 竞态（已知坑）：内层 bash 自写 pidfile 有窗口——轮询 ≤2s，
        // 读不到则 pid=0 放弃孤儿检测（done/超时兜底仍在）
        let mut pid: u32 = 0;
        for _ in 0..20 {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(p) = text.trim().parse::<u32>() {
                    pid = p;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        // 归属：槽里有 DM 归属（壳层 set_watch_notify 写入）就用；无槽 = console
        let notify = self
            .slot
            .as_ref()
            .and_then(|s| s.lock().expect("watch 槽锁中毒").clone());
        let (agent, open_id) = match &notify {
            Some(n) => (n.agent.clone(), n.open_id.clone()),
            None => ("main".to_string(), String::new()),
        };
        let spawned_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let reg = watch::WatchReg {
            task_id: task_id.clone(),
            description: description.to_string(),
            command: command.to_string(),
            agent,
            open_id,
            session_id: String::new(), // 工具层无会话上下文；watcher 按 (agent, open_id) 定位会话
            spawned_at,
            pid,
            timeout_mins,
        };
        if let Err(e) = watch::save_reg(&dir, &reg) {
            return format!("ERROR: 监控登记失败：{e}（任务已在后台运行，但不会被监控）");
        }

        let wake_note = if notify.is_some() {
            "完成/失败后将自动唤醒本会话验收汇报".to_string()
        } else {
            "当前会话无主动通知通道，完成信号落盘但不主动唤醒".to_string()
        };
        format!(
            "✅ 后台任务已启动（{task_id}）\n描述：{description}\n日志：{log}\n超时提醒：{timeout_mins} 分钟\n{wake_note}",
            log = log_file.display(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn off_cfg() -> crate::config::SandboxConfig {
        crate::config::SandboxConfig {
            level: "off".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_required_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = SpawnTool::new(tmp.path().to_str().unwrap(), &off_cfg(), None).unwrap();
        let r = tool.execute(&serde_json::json!({"description": "x"})).await;
        assert!(r.starts_with("ERROR: command 参数必填"));
        let r = tool.execute(&serde_json::json!({"command": "echo 1"})).await;
        assert!(r.starts_with("ERROR: description 参数必填"));
        let r = tool
            .execute(&serde_json::json!({"command": " ", "description": " "}))
            .await;
        assert!(r.starts_with("ERROR: command 参数必填"));
    }

    #[tokio::test]
    async fn test_receipt_console_no_slot() {
        let _guard = crate::testutil::HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let home_backup = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());
        let work = tmp.path().join("work");
        let tool = SpawnTool::new(work.to_str().unwrap(), &off_cfg(), None).unwrap();
        let r = tool
            .execute(&serde_json::json!({"command": "echo hi", "description": "测试任务"}))
            .await;
        let r = if let Some(h) = home_backup {
            std::env::set_var("HOME", h);
            r
        } else {
            r
        };
        assert!(r.contains("✅ 后台任务已启动（w"), "{r}");
        assert!(r.contains("无主动通知通道"), "{r}");
        assert!(r.contains("超时提醒：240 分钟"), "{r}");
    }

    #[tokio::test]
    async fn test_receipt_dm_slot_and_real_done() {
        let _guard = crate::testutil::HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let home_backup = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());
        let work = tmp.path().join("work");
        let slot = watch::new_watch_slot();
        *slot.lock().unwrap() = Some(watch::WatchNotify {
            agent: "ding".to_string(),
            open_id: "ou_test".to_string(),
        });
        let tool =
            SpawnTool::new(work.to_str().unwrap(), &off_cfg(), Some(slot.clone())).unwrap();
        let r = tool
            .execute(&serde_json::json!({"command": "echo hello-watch", "description": "回执测试", "timeout_mins": 5}))
            .await;
        assert!(r.contains("自动唤醒本会话验收汇报"), "{r}");
        assert!(r.contains("超时提醒：5 分钟"), "{r}");
        // reg 落盘 + 归属正确
        let wdir = watch::watch_dir();
        let entries: Vec<_> = std::fs::read_dir(&wdir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
        let reg = watch::load_reg(&entries[0].path()).unwrap();
        assert_eq!(reg.agent, "ding");
        assert_eq!(reg.open_id, "ou_test");
        assert_eq!(reg.timeout_mins, 5);
        assert!(reg.pid > 0, "内层 pid 应在 2s 轮询内捕获");
        // 真跑：done 落盘 + 日志内容正确
        let done = entries[0].path().join("done");
        for _ in 0..50 {
            if done.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&done).unwrap().trim(),
            "0",
            "退出码应为 0"
        );
        let log = std::fs::read_to_string(entries[0].path().join("task.log")).unwrap();
        assert!(log.contains("hello-watch"), "{log}");
        if let Some(h) = home_backup {
            std::env::set_var("HOME", h);
        }
    }

    #[tokio::test]
    async fn test_real_failure_exit_code() {
        let _guard = crate::testutil::HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let home_backup = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());
        let work = tmp.path().join("work");
        let tool = SpawnTool::new(work.to_str().unwrap(), &off_cfg(), None).unwrap();
        let r = tool
            .execute(&serde_json::json!({"command": "exit 3", "description": "失败任务"}))
            .await;
        assert!(r.contains("✅"), "{r}");
        let wdir = watch::watch_dir();
        let entries: Vec<_> = std::fs::read_dir(&wdir).unwrap().flatten().collect();
        let done = entries[0].path().join("done");
        for _ in 0..50 {
            if done.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(std::fs::read_to_string(&done).unwrap().trim(), "3");
        if let Some(h) = home_backup {
            std::env::set_var("HOME", h);
        }
    }
}
