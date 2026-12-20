//! AgentSession：面向嵌入方的会话门面
//!
//! 用法：
//! ```no_run
//! # use r2_core::{AgentSession, config::Config};
//! # async fn demo() -> Result<(), String> {
//! let mut s = AgentSession::new(Config::default_config())?;
//! let mut events = s.subscribe();          // 广播通道
//! let reply = s.prompt("帮我看看这个项目").await?;
//! # Ok(())
//! # }
//! ```

use crate::agent::Agent;
use crate::config::Config;
use crate::events::AgentEvent;
use tokio::sync::{broadcast, mpsc};

/// 面向嵌入方的会话门面：包一层 Agent，输出走 broadcast 事件而非 stdout
pub struct AgentSession {
    agent: Agent,
    event_tx: broadcast::Sender<AgentEvent>,
    /// 中途转向发送端（接收端已注入 agent）
    steer_tx: mpsc::Sender<String>,
}

impl AgentSession {
    /// 新建会话（quiet 模式：不打印 stdout，事件照常广播）
    pub fn new(config: Config) -> Result<Self, String> {
        let agent = Agent::new(config).map_err(|e| e.to_string())?;
        Ok(Self::wrap(agent))
    }

    /// 恢复指定会话（带历史上下文继续对话）
    pub fn resume(config: Config, session_id: &str) -> Result<Self, String> {
        let agent = Agent::resume(config, session_id).map_err(|e| e.to_string())?;
        Ok(Self::wrap(agent))
    }

    /// 从指定会话分叉（继承父会话 upto 点之前的历史）
    pub fn branch_from(
        config: Config,
        parent_session_id: &str,
        upto: Option<usize>,
    ) -> Result<Self, String> {
        let agent =
            Agent::branch_from(config, parent_session_id, upto).map_err(|e| e.to_string())?;
        Ok(Self::wrap(agent))
    }

    fn wrap(mut agent: Agent) -> Self {
        let (event_tx, _) = broadcast::channel(256);
        let (steer_tx, steer_rx) = mpsc::channel(32);
        agent.set_emitter(event_tx.clone());
        agent.set_steer_channel(steer_rx);
        agent.set_quiet(true);
        Self {
            agent,
            event_tx,
            steer_tx,
        }
    }

    /// 当前会话 ID（用于恢复）
    /// 会话历史消息（Console 切换/分叉/刷新后的 UI 回放用）
    pub fn messages(&self) -> &[crate::types::Message] {
        self.agent.messages()
    }

    /// 权限门中枢句柄（v0.16.1 批2：壳层 /approve /deny 与 console 审批 UI 经此答复）。
    /// Option 为句柄短暂缺 agent 的窗口预留；正常 Some
    pub fn approvals(&self) -> Option<std::sync::Arc<crate::approval::ApprovalHub>> {
        Some(self.agent.approvals())
    }

    /// 沙箱是否降级（转发内部 agent；降级期黄级操作按红级拒）
    pub fn sandbox_degraded(&self) -> bool {
        self.agent.sandbox_degraded()
    }

    /// 写入后台任务归属（v0.18.0 spawn/watch）：DM 会话创建/重建后由壳层调用，
    /// 转发给内部 Agent 的归属槽（spawn 工具 execute 时读）
    pub fn set_watch_notify(&self, n: crate::watch::WatchNotify) {
        self.agent.set_watch_notify(n);
    }

    pub fn session_id(&self) -> Option<&str> {
        self.agent.session_id()
    }

    /// 订阅事件流（广播通道，capacity 256）
    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.event_tx.subscribe()
    }

    /// 发送一轮输入，返回最终回复。事件同步广播给所有订阅者。
    pub async fn prompt(&mut self, input: &str) -> Result<String, String> {
        match self.agent.run(input).await {
            Ok(text) => Ok(text),
            Err(e) => {
                let msg = e.to_string();
                let _ = self.event_tx.send(AgentEvent::Error(msg.clone()));
                Err(msg)
            }
        }
    }

    /// 中途转向：prompt 运行中随时调用；非运行时注入的消息会被下次 run 开头丢弃
    pub async fn steer(&self, instruction: &str) -> Result<(), String> {
        self.steer_tx
            .send(instruction.to_string())
            .await
            .map_err(|e| e.to_string())
    }

    /// 克隆一份 steer 发送端（交互循环等场景持有，运行中随时注入指令）
    pub fn steer_handle(&self) -> mpsc::Sender<String> {
        self.steer_tx.clone()
    }

    /// 显式停全部 MCP 子进程（v0.17.0 进程重启收尾：exec 不跑 Drop，宿主 exec 前调用）
    pub fn shutdown_mcp(&self) {
        self.agent.shutdown_mcp();
    }

    /// run 结束后取走未消费的 steer（宿主补投递用——绝不丢用户消息）
    pub fn take_stale_steers(&mut self) -> Vec<String> {
        self.agent.take_stale_steers()
    }

    /// 掐断补写：宿主超时 drop 掉 prompt future 后调用，为挂空的 tool_calls
    /// 补写合成 tool_result（协议完整性兜底），返回补写条数
    pub fn interrupt_pending_tools(&mut self) -> usize {
        self.agent.interrupt_pending_tools()
    }

    /// 清空当前上下文（等价于 CLI 的 /clear）：新建会话文件 + 重置 L1
    pub fn reset_context(&mut self) {
        self.agent.reset_context();
    }

    /// 当前 L1 中的历史消息条数（不含 system prompt / L2 摘要）
    pub fn history_len(&self) -> usize {
        self.agent.history_len()
    }

    /// 最近一条 AgentEvent 的产出时刻（v0.12.4 深度心跳探针）
    pub fn last_event_at(&self) -> Option<std::time::Instant> {
        self.agent.last_event_at()
    }

    /// 最近事件时间戳共享句柄（宿主持锁跑 prompt 期间旁路读取用）
    pub fn last_event_handle(&self) -> crate::agent::LastEventHandle {
        self.agent.last_event_handle()
    }

    /// 当前在途工具活动（克隆返回；空闲 = None）
    pub fn current_activity(&self) -> Option<crate::agent::Activity> {
        self.agent.current_activity()
    }

    /// 活动探针共享句柄（宿主持锁跑 prompt 期间旁路读取用）
    pub fn activity_handle(&self) -> crate::agent::ActivityHandle {
        self.agent.activity_handle()
    }

    /// 测试用：把外部构造好的 Agent（注入了 MockProvider）包成会话
    #[cfg(test)]
    pub(crate) fn wrap_test(agent: Agent) -> Self {
        Self::wrap(agent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_probe_delegation() {
        // v0.12.4：探针访问器与共享句柄同源（宿主旁路读取路径）
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default_config();
        config.session.dir = tmp.path().to_string_lossy().to_string();
        config.agent.work_dir = tmp.path().to_string_lossy().to_string();
        let s = AgentSession::new(config).expect("建会话应成功");
        assert!(s.current_activity().is_none());
        assert!(s.last_event_at().is_none());
        *s.activity_handle().lock().unwrap() = Some(crate::agent::Activity {
            tool_name: "bash".into(),
            cmd_preview: "ls".into(),
            started_at: std::time::Instant::now(),
        });
        assert_eq!(s.current_activity().unwrap().tool_name, "bash");
        *s.last_event_handle().lock().unwrap() = Some(std::time::Instant::now());
        assert!(s.last_event_at().is_some());
    }
}
