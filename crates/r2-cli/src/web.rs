//! r2 web 子命令：R2 Console 服务层（axum + WebSocket）
//!
//! 架构：浏览器 ↔ WS/HTTP ↔ 本模块 ↔ r2-core 库（同进程直调，不走子进程）。
//! 多客户端共享单 Agent：AgentSession 全局一把锁，prompt 在途时整锁持有，
//! 在途时新输入自动排队（收尾完成续发）；事件经 broadcast 扇出给所有 WS 客户端。

use axum::{
    extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    extract::{DefaultBodyLimit, Multipart, Query, State},
    http::StatusCode,
    response::{Html, Json},
    routing::{get, post},
    Router,
};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use r2_core::agents::{self, ChannelFeishu, MAIN};
use r2_core::channels::{ChannelStatus, FeishuClient, FeishuConfig, FeishuDm};
use r2_core::config::{self, Config};
use r2_core::groups::{self, GroupEvent};
use r2_core::session::{self, Session, SessionSummary};
use r2_core::tools::ToolRegistry;
use r2_core::watch::{self, WatchEvent, WatchEventKind};
use r2_core::{rpc, AgentEvent, AgentSession};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use toml;
use tokio::sync::{broadcast, mpsc, Mutex};

/// 上传大小上限：100MB（2026-10-30 大 Joe 要求放宽：飞书大文件；覆盖
/// Console 上传与飞书 DM 收文件两条链路，下载全程内存缓冲，桌面机可承受）
const MAX_UPLOAD: usize = 100 * 1024 * 1024;
/// 事件广播容量（所有 WS 客户端共享一条通道）
const EVENT_CAPACITY: usize = 512;

/// Web 服务共享状态
struct WebState {
    /// 启动配置（std Mutex：只短持锁取副本。模型切换 = 改副本 + 用新配置重建会话）
    config: StdMutex<Config>,
    /// 当前会话（None = 未创建；prompt 运行期间锁被任务持有）
    agent: Mutex<Option<AgentSession>>,
    /// 当前会话的 steer 发送端缓存：prompt 持锁期间 steering 仍能直达（不经过 agent 锁）
    steer_tx: StdMutex<Option<mpsc::Sender<String>>>,
    /// 排队的下一条 prompt（在途时新输入自动排队，收尾完成后续发；最多 1 条，新的覆盖旧的）
    pending_prompt: StdMutex<Option<String>>,
    /// 事件广播：AgentEvent → JSON 扇出给全部 WS 客户端
    event_tx: broadcast::Sender<Value>,
    /// 会话 JSONL 目录（~ 已展开）
    session_dir: String,
    /// 工作目录（~ 已展开），uploads/ 与 AGENTS.md 都基于它
    work_dir: String,
    /// 工具清单快照（启动时与 Agent 同源构造一次，含 MCP；避免每次请求重连 MCP server）
    tools: Vec<Value>,
    /// 当前选中的 agent（"main" = 主 agent；其余为 ~/.r2/agents/<name> 分身）
    current_agent: StdMutex<String>,
    /// 群调度任务表：群 sid → (世代号, JoinHandle)；世代号防自然退出清理误删新任务
    group_running: StdMutex<HashMap<String, (u64, tokio::task::JoinHandle<()>)>>,
    /// 群任务世代号自增器
    group_seq: StdMutex<u64>,
    /// 运行中的飞书通道：agent 名 → 运行时（只短持锁做增删/查状态）
    channels: StdMutex<HashMap<String, FeishuRuntime>>,
    /// 飞书 DM 会话：key = "agent|open_id" → 会话槽。
    /// 与 state.agent 主槽位完全隔离：main console 会话不受任何影响。
    dm_sessions: StdMutex<HashMap<String, Arc<DmSession>>>,
    /// v0.17.0 重启防重入：true = 已有重启在收尾/执行中
    restarting: std::sync::atomic::AtomicBool,
    /// v0.17.0 重启回报上下文（重启前 marker 恢复）：(reason, 回报方式)，
    /// 通道首次 Connected 后消费（take 一次性）
    restart_ctx: StdMutex<Option<(String, RestartNotify)>>,
}

/// 当前 agent 名
fn current_agent_name(state: &WebState) -> String {
    state.current_agent.lock().expect("agent 锁中毒").clone()
}

/// 当前 agent 的会话目录：main = 启动时的 session_dir；分身 = {profile_dir}/sessions
fn session_dir_for(state: &WebState) -> String {
    let name = current_agent_name(state);
    if name == MAIN {
        state.session_dir.clone()
    } else {
        agents::profile_dir(&name)
            .join("sessions")
            .to_string_lossy()
            .to_string()
    }
}

/// 分身配置叠加：persona_dir/work_dir/session 目录指向分身目录，模型按档案覆盖。
/// main 不改动（纯函数，便于测试；目录不存在则顺带创建）。
fn apply_persona(name: &str, cfg: &mut Config) {
    if name == MAIN {
        return;
    }
    let dir = agents::profile_dir(name);
    let sessions = dir.join("sessions");
    let work = dir.join("work");
    let _ = std::fs::create_dir_all(&sessions);
    let _ = std::fs::create_dir_all(&work);
    cfg.agent.persona_dir = Some(dir.to_string_lossy().to_string());
    cfg.agent.work_dir = work.to_string_lossy().to_string();
    cfg.session.dir = sessions.to_string_lossy().to_string();
    if let Some(p) = agents::load_profile(name) {
        if !p.model.is_empty() {
            match cfg.model.provider.as_str() {
                "anthropic" => cfg.model.anthropic.model = p.model.clone(),
                _ => cfg.model.openai_compat.model = p.model.clone(),
            }
        }
        // Extension 裁剪（v0.14.0）：Some = 分身能力清单覆盖主配置；None = 继承
        if let Some(exts) = &p.extensions {
            cfg.agent.extensions = exts.clone();
        }
    }
    // 分身自己的 MCP.toml 叠加（一亩三分地读侧：agent 用 mcp 工具装的 server
    // 写在自己目录，这里 upsert 进会话配置；同名覆盖全局，幂等可重复调用）
    let mcp_toml = dir.join("MCP.toml");
    if let Ok(content) = std::fs::read_to_string(&mcp_toml) {
        if let Ok(v) = toml::from_str::<toml::Value>(&content) {
            let servers: Vec<config::McpServerConfig> = v
                .get("mcp")
                .and_then(|m| m.get("servers"))
                .and_then(|s| s.clone().try_into().ok())
                .unwrap_or_default();
            for s in servers {
                cfg.mcp.servers.retain(|x| x.name != s.name);
                cfg.mcp.servers.push(s);
            }
        }
    }
}

/// 当前生效配置副本（含当前 agent 的分身叠加）
fn config_snapshot(state: &WebState) -> Config {
    let mut cfg = state.config.lock().expect("config 锁中毒").clone();
    apply_persona(&current_agent_name(state), &mut cfg);
    cfg
}

/// 新会话专用配置快照：从源文件刷新 mcp 段（agent 可用 mcp 工具装 server，
/// 写盘后新建会话即连接），其余段保留运行时状态（模型切换不被文件覆盖）。
fn config_snapshot_fresh_mcp(state: &WebState) -> Config {
    let mut cfg = config_snapshot(state);
    if let Some(p) = cfg.source_path.clone() {
        if let Ok(fresh) = Config::load_from_file(&p) {
            cfg.mcp = fresh.mcp; // 全局原文（此时不含分身条目）
        }
    }
    // 全局刷新会抹掉 apply_persona 的分身合并，重放一次（幂等）
    apply_persona(&current_agent_name(state), &mut cfg);
    cfg
}

/// 向单个 WS 客户端发消息
async fn ws_send(sink: &WsSink, v: Value) {
    let mut s = sink.lock().await;
    let _ = s.send(WsMessage::Text(v.to_string())).await;
}

/// 向单个 WS 客户端发错误
async fn ws_error(sink: &WsSink, message: &str) {
    ws_send(sink, json!({"t": "error", "message": message})).await;
}

/// 广播错误给全部客户端
fn broadcast_error(state: &WebState, message: &str) {
    let _ = state
        .event_tx
        .send(json!({"t": "error", "message": message}));
}

/// 广播会话列表刷新
fn broadcast_sessions(state: &WebState) {
    let _ = state.event_tx.send(json!({
        "t": "sessions",
        "list": sessions_with_groups(&session_dir_for(state)),
    }));
}

/// 执行一条用户 prompt（Prompt 处理器主体；收尾后被排队输入复用）。
/// 在途（锁被持有=上一轮还在收尾）→ 排队最多 1 条（新的覆盖旧的），收尾完自动续发。
/// 8/23 修复：此前直接拒绝（"prompt in flight"），而 Done 后反思/技能钩子
/// 仍在锁内跑 LLM，用户回复完发消息吃闭门羹。
async fn run_prompt(st: Arc<WebState>, input: String) {
    let mut guard = match st.agent.try_lock() {
        Ok(g) => g,
        Err(_) => {
            *st.pending_prompt.lock().expect("排队锁中毒") = Some(input);
            let _ = st.event_tx.send(json!({"t": "event", "evt": {
                "type": "queued_prompt",
                "message": "⏳ 上一条回复还在收尾，本条已排队，完成后自动发送",
            }}));
            return;
        }
    };
    if guard.is_none() {
        // 懒建会话预热反馈：MCP 子进程冷启动（npx 实测 ~9s）期间前端原本完全沉默，
        // 用户以为“没反应”——先推一条 notice，灯亮者有据可依
        let _ = st.event_tx.send(json!({"t": "event", "evt": {
            "type": "notice",
            "data": {"text": "正在创建会话（工具预热，首次约 10 秒）…"},
        }}));
        let config = config_snapshot_fresh_mcp(&st);
        match AgentSession::new(config) {
            Ok(s) => install_session(&st, &mut guard, s),
            Err(e) => {
                broadcast_error(&st, &format!("创建会话失败：{e}"));
                return;
            }
        }
    }
    let session = guard.as_mut().expect("刚确保过会话存在");
    let result = session.prompt(&input).await;
    let sid = session.session_id().map(String::from);
    drop(guard);
    match result {
        Ok(text) => {
            let _ = st.event_tx.send(
                json!({"t": "prompt_done", "final_text": text, "session_id": sid}),
            );
        }
        Err(e) => broadcast_error(&st, &e),
    }
    broadcast_sessions(&st);
    // 收尾完成：取出排队输入自动发起下一轮。
    // 若此刻锁已被并发的新 prompt 抢占 → 该输入会重新排队，自愈无重发。
    // 注：不能直接 spawn(run_prompt(..)) —— 递归 async fn 的 Send 推不出来，
    // 经 spawn_prompt 包装间接递归即可。
    let queued = st.pending_prompt.lock().expect("排队锁中毒").take();
    if let Some(next) = queued {
        spawn_prompt(st.clone(), next);
    }
}

/// run_prompt 的 spawn 包装（打破递归 async fn 的 Send 推断环）
fn spawn_prompt(st: Arc<WebState>, input: String) {
    tokio::spawn(run_prompt(st, input));
}

/// 广播完整状态快照（agent 审批/拒绝后推给全部客户端）
fn broadcast_state(state: &WebState) {
    let mut v = state_json(state);
    v["t"] = json!("state");
    let _ = state.event_tx.send(v);
}

/// 安装新会话：接事件转发 + 缓存 steer 端 + 放入槽位
fn install_session(state: &WebState, slot: &mut Option<AgentSession>, session: AgentSession) {
    spawn_event_forward(&session, &state.event_tx);
    *state.steer_tx.lock().expect("steer 锁中毒") = Some(session.steer_handle());
    *slot = Some(session);
}

/// 事件转发任务：AgentSession 事件流 → event_tx（随会话生命周期存活，会话丢弃后自动退出）
fn spawn_event_forward(session: &AgentSession, event_tx: &broadcast::Sender<Value>) {
    let mut rx = session.subscribe();
    let tx = event_tx.clone();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(evt) => {
                    let _ = tx.send(json!({"t": "event", "evt": rpc::event_json(&evt)}));
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    let _ = tx.send(
                        json!({"t": "error", "message": format!("事件通道滞后，丢弃 {n} 条")}),
                    );
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// 会话摘要 → JSON
fn summary_json(s: &SessionSummary) -> Value {
    json!({
        "id": s.id,
        "message_count": s.message_count,
        "preview": s.first_user_preview,
        "last_ts": s.last_ts,
        "branch_from": s.branch_from,
        "branch_upto": s.branch_upto,
    })
}

/// 组装完整状态快照（GET /api/state 与 WS init 共用）

/// 会话历史 → 前端回放 JSON（Switch/Fork/恢复时随 sessions 一起发）
/// 工具调用还原成 toolblk 结构（thead=名称+参数摘要 / tbody=结果），与实时流一致
fn session_history_json(s: &AgentSession) -> Value {
    use r2_core::types::Role;
    let items: Vec<Value> = s
        .messages()
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| match m.role {
            Role::User => json!({"kind": "user", "text": m.content}),
            Role::Assistant => json!({
                "kind": "assistant",
                "text": m.content,
                "tool_calls": m.tool_calls.clone().unwrap_or_default().iter().map(|c| json!({
                    "id": c.id, "name": c.name, "arguments": c.arguments,
                })).collect::<Vec<_>>(),
            }),
            Role::Tool => json!({
                "kind": "tool_result",
                "call_id": m.tool_call_id.clone().unwrap_or_default(),
                "text": m.content,
            }),
            Role::System => unreachable!(),
        })
        .collect();
    json!({"messages": items})
}

fn state_json(state: &WebState) -> Value {
    let cfg = config_snapshot(state);
    let sessions = session::list_sessions(&session_dir_for(state)).unwrap_or_default();
    // prompt 运行期间 agent 锁被持有：try_lock 失败即 running
    let (running, current) = match state.agent.try_lock() {
        Ok(g) => (
            false,
            g.as_ref().and_then(|s| s.session_id().map(String::from)),
        ),
        Err(_) => (true, None),
    };
    let (_full, sections) = r2_core::agent::build_system_prompt(&cfg);
    // 群会话条目与普通会话合并（kind:"group" 供前端区分渲染）+ 按最近活动混排（新→旧）
    let mut session_list: Vec<Value> = sessions.iter().map(summary_json).collect();
    session_list.extend(group_entries(&session_dir_for(state)));
    session_list.sort_by_key(|v| {
        std::cmp::Reverse(v.get("last_ts").and_then(|x| x.as_u64()).unwrap_or(0))
    });
    // 当前会话的历史（浏览器刷新/重连时回放画面；prompt 运行中则跳过）
    let history = match state.agent.try_lock() {
        Ok(g) => g.as_ref().map(session_history_json),
        Err(_) => None,
    };
    // v0.16.1：沙箱降级标记（无会话 null；前端据此示一次性警示条）
    let sandbox_degraded = match state.agent.try_lock() {
        Ok(g) => g.as_ref().map(|s| s.sandbox_degraded()),
        Err(_) => None,
    };
    json!({
        "model": cfg.current_model(),
        // 可切换模型档案（下拉/命令用；只给名字与模型名，绝不带 key）
        "model_profiles": cfg.model.profiles.iter()
            .map(|p| json!({"name": p.name, "model": p.model}))
            .collect::<Vec<_>>(),
        "active_profile": cfg.model.active_profile,
        "agents": agents::list_profiles().iter().map(agents::profile_json).collect::<Vec<_>>(),
        "current_agent": current_agent_name(state),
        "channels": channels_json(state),
        "tasks": r2_core::tasks::load_store().tasks,
        "history": history,
        "current_session": current,
        "sessions": session_list,
        "tools": state.tools,
        "sandbox": {
            "level": cfg.sandbox.level,
            "bash_timeout_secs": cfg.sandbox.bash_timeout_secs,
            "max_processes": cfg.sandbox.max_processes,
            "max_memory_mb": cfg.sandbox.max_memory_mb,
            "cpu_time_secs": cfg.sandbox.cpu_time_secs,
            "max_file_size_mb": cfg.sandbox.max_file_size_mb,
            "cgroup_memory_mb": cfg.sandbox.cgroup_memory_mb,
        },
        "prompt_sections": {
            "core": sections.core,
            "soul": sections.soul,
            "agents": sections.agents,
            "skills": sections.skills,
            "custom": sections.custom,
            "memory": sections.memory,
            "extensions": sections.extensions,
        },
        "running": running,
        "sandbox_degraded": sandbox_degraded,
    })
}

/// 启动时构造工具清单快照（与 Agent 同源的注册表：核心 5 工具 + extensions 注入 + MCP 连接）
fn build_tool_list(config: &Config) -> Vec<Value> {
    let work_dir = config::expand_tilde(&config.agent.work_dir);
    let Ok(mut registry) = ToolRegistry::new_core(&work_dir, &config.sandbox, &config.session.dir) else {
        return Vec::new();
    };
    let binding = config.mcp_write_path();
    let ext_ctx = r2_core::extensions::ExtCtx {
        work_dir: &work_dir,
        session_dir: &config.session.dir,
        config_path: binding.as_deref(),
        watch_slot: None,
        sandbox: Some(&config.sandbox),
    };
    for ext in r2_core::extensions::resolve_for(&config.agent) {
        registry.extend(ext.tools(&ext_ctx));
    }
    registry.connect_mcp(&config.mcp);
    registry
        .schemas()
        .iter()
        .map(|s| {
            json!({
                "name": s.name,
                "desc": s.description,
                "mcp": s.name.starts_with("mcp_"),
            })
        })
        .collect()
}

// ---------- HTTP 路由 ----------

/// GET /：内嵌的单页 UI。
/// no-cache：HTML 编译期内嵌，每次发版后浏览器若拿旧缓存 JS 会静默丢新事件类型
/// （8/25 实锤：旧页面无 gActRender，3593 条过程事件全部丢弃）——必须每次回源验证
async fn index() -> impl axum::response::IntoResponse {
    (
        [("Cache-Control", "no-cache")],
        Html(include_str!("web_ui.html")),
    )
}

/// 文件上传白名单（Console 拖拽上传与飞书 DM 共用，v0.11.2 统一）：
/// 文本/代码 + 压缩包 + 文档 + 数据 + 图片——用户要 agent 处理的是真实文件，
/// 不是纯文本；执行体（exe/dll/bin）天然不在表内
fn is_allowed_file(name: &str) -> bool {
    const ALLOWED: &[&str] = &[
        // 文本/代码
        "txt", "md", "rs", "py", "js", "ts", "json", "csv", "toml", "yaml", "yml", "log",
        "html", "css", "xml", "sql", "sh", "c", "h", "cpp", "go", "java", "rb", "php", "lua",
        // 压缩包
        "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar",
        // 文档
        "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "epub",
        // 数据
        "db", "sqlite", "sqlite3", "parquet", "ndjson",
        // 图片（file 通道传图）
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg",
    ];
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| ALLOWED.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// 图片魔数 → 扩展名（飞书 image 消息无名，按内容判型；兜底 .jpg）
fn image_ext_from_magic(b: &[u8]) -> &'static str {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        ".png"
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ".jpg"
    } else if b.starts_with(b"GIF8") {
        ".gif"
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        ".webp"
    } else {
        ".jpg"
    }
}

/// 飞书 DM 文件/图片落地（v0.11.1 P0）：下载资源 → 存 {persona}/work/uploads/
/// → 返回合成 prompt（告知 agent 文件在哪、怎么处理）。失败带原因回给用户
async fn receive_dm_file(
    agent: &str,
    client: &Arc<FeishuClient>,
    dm: &FeishuDm,
) -> Result<String, String> {
    let is_image = dm.msg_type == "image";
    let file_name = if is_image {
        String::new() // 图片无文件名，下载后按魔数命名
    } else {
        let n = Path::new(&dm.file_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        if !is_allowed_file(&n) {
            return Err(format!(
                "（暂不支持该文件类型：{n}。支持：文本/代码、压缩包(zip/tar/gz/7z)、文档(pdf/docx/xlsx/pptx)、图片、数据文件）"
            ));
        }
        n
    };
    let res_type = if is_image { "image" } else { "file" };
    let bytes = client
        .download_resource(&dm.message_id, &dm.resource_key, res_type)
        .await?;
    if bytes.len() > MAX_UPLOAD {
        return Err(format!(
            "（文件 {:.1}MB 超过 {}MB 上限）",
            bytes.len() as f64 / 1048576.0,
            MAX_UPLOAD / 1048576
        ));
    }
    let dir = agents::profile_dir(agent).join("work").join("uploads");
    std::fs::create_dir_all(&dir).map_err(|e| format!("（创建 uploads 目录失败：{e}）"))?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = if is_image {
        format!("{ts}_image{}", image_ext_from_magic(&bytes))
    } else {
        format!("{ts}_{file_name}")
    };
    std::fs::write(dir.join(&name), &bytes).map_err(|e| format!("（写入文件失败：{e}）"))?;
    let size = if bytes.len() >= 1048576 {
        format!("{:.1}MB", bytes.len() as f64 / 1048576.0)
    } else {
        format!("{:.0}KB", bytes.len() as f64 / 1024.0)
    };
    let kind = if is_image { "图片" } else { "文件" };
    Ok(format!(
        "[用户发来{kind}] uploads/{name}（{size}），已存到你的工作目录。请按用户后续指示处理（bash 可解压/查看，read 可读文本内容）。"
    ))
}

/// POST /upload：multipart 文件 → {work_dir}/uploads/{时间戳}_{原名}
async fn upload(State(state): State<Arc<WebState>>, mut multipart: Multipart) -> (StatusCode, Json<Value>) {
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": e.to_string()}))),
        };
        let Some(raw_name) = field.file_name().map(String::from) else {
            continue; // 跳过非文件字段
        };
        // 只取文件名部分，防路径穿越
        let file_name = Path::new(&raw_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if file_name.is_empty() || !is_allowed_file(&file_name) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("不允许的文件类型：{file_name}")})),
            );
        }
        let data = match field.bytes().await {
            Ok(d) => d,
            Err(e) => return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": e.to_string()}))),
        };
        if data.len() > MAX_UPLOAD {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"error": format!("文件超过 {}MB 上限", MAX_UPLOAD / 1048576)})),
            );
        }
        let dir = Path::new(&state.work_dir).join("uploads");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("创建 uploads 目录失败：{e}")})),
            );
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let stored = format!("{ts}_{file_name}");
        if let Err(e) = std::fs::write(dir.join(&stored), &data) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("写入失败：{e}")})),
            );
        }
        return (StatusCode::OK, Json(json!({"path": format!("uploads/{stored}")})));
    }
    (StatusCode::BAD_REQUEST, Json(json!({"error": "请求中没有文件字段"})))
}

/// prompt_file 路径解析：soul = ~/.r2/SOUL.md，agents = {work_dir}/AGENTS.md
fn prompt_file_path(state: &WebState, name: &str) -> Option<PathBuf> {
    match name {
        "soul" => Some(PathBuf::from(config::expand_tilde("~/.r2/SOUL.md"))),
        "agents" => Some(Path::new(&state.work_dir).join("AGENTS.md")),
        _ => None,
    }
}

/// GET /prompt_file?name=soul|agents：读文件内容（不存在返回空串 + exists:false）
async fn get_prompt_file(
    State(state): State<Arc<WebState>>,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let Some(path) = prompt_file_path(&state, q.get("name").map(String::as_str).unwrap_or(""))
    else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "name 必须是 soul 或 agents"})));
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => (StatusCode::OK, Json(json!({"exists": true, "content": content}))),
        Err(_) => (StatusCode::OK, Json(json!({"exists": false, "content": ""}))),
    }
}

/// PUT /prompt_file?name=...：写文件（body 为纯文本；父目录不存在则创建）
async fn put_prompt_file(
    State(state): State<Arc<WebState>>,
    Query(q): Query<HashMap<String, String>>,
    body: String,
) -> (StatusCode, Json<Value>) {
    let Some(path) = prompt_file_path(&state, q.get("name").map(String::as_str).unwrap_or(""))
    else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "name 必须是 soul 或 agents"})));
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("创建目录失败：{e}")})),
            );
        }
    }
    match std::fs::write(&path, body.as_bytes()) {
        Ok(()) => (StatusCode::OK, Json(json!({"exists": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("写入失败：{e}")})),
        ),
    }
}

/// GET /skills：列 ~/.r2/skills/*\/SKILL.md 的名称 + 首行（目录不存在返回空数组）
/// skills 搜索路径：~/.r2/skills —— R2 唯一的 skill 家。
/// 归属原则（用户拍板）：各 agent 管各自的目录，不扫别人的
/// （~/.agents/skills 属于 OpenClaw 生态，与 R2 无关）。
/// 安装约定：agent 装新 skill 一律写到 ~/.r2/skills/<name>/SKILL.md。
fn skills_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from(config::expand_tilde("~/.r2/skills"))]
}

/// 从 SKILL.md 提取描述：优先 YAML frontmatter 的 description，
/// 回退正文第一条非空行（剥 markdown 标题符）。
fn skill_description(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    // frontmatter：首行 --- 到下一个 --- 之间
    if lines.first().map(|l| l.trim()) == Some(&"---") {
        if let Some(end) = lines[1..].iter().position(|l| l.trim() == "---") {
            for l in &lines[1..=end] {
                let t = l.trim();
                if let Some(v) = t.strip_prefix("description:") {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if !v.is_empty() {
                        return v.to_string();
                    }
                }
            }
        }
    }
    // 回退：frontmatter 之后的第一条非空行
    let start = if lines.first().map(|l| l.trim()) == Some(&"---") {
        lines.iter().position(|l| l.trim() == "---").map(|p| p + 1).unwrap_or(0)
    } else {
        0
    };
    lines[start..]
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .trim_start_matches('#')
        .trim()
        .to_string()
}

async fn list_skills() -> Json<Value> {
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for dir in skills_dirs() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !seen.insert(name.clone()) {
                    continue; // 专属目录优先，生态目录去重
                }
                let path = entry.path().join("SKILL.md");
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                out.push(json!({
                    "name": name,
                    "first_line": skill_description(&content),
                    // 真实绝对路径（引用按钮插给 agent，用 bash cat 读取）
                    "path": entry.path().to_string_lossy(),
                }));
            }
        }
    }
    out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(json!(out))
}

/// 校验 skill 名 / 会话 id：只允许安全字符，防路径穿越
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.contains("..")
}

/// GET /skill_preview?name=xxx：返回该 SKILL.md 全文
async fn skill_preview(Query(q): Query<HashMap<String, String>>) -> (StatusCode, Json<Value>) {
    let name = q.get("name").map(String::as_str).unwrap_or("");
    if !valid_name(name) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "非法 skill 名"})));
    }
    let mut path = None;
    for dir in skills_dirs() {
        let p = dir.join(name).join("SKILL.md");
        if p.exists() {
            path = Some(p);
            break;
        }
    }
    let Some(path) = path else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("skill 不存在：{name}")})));
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => (StatusCode::OK, Json(json!({"name": name, "content": content}))),
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({"error": format!("skill 不存在：{name}")}))),
    }
}


/// GET /api/growth：成长可观测聚合（事件流 + 技能盘点 + 目标 + 校准统计）
async fn api_growth() -> Json<Value> {
    let events = r2_core::evolution::read_events(200);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let week_ago = now.saturating_sub(7 * 86400);
    let events_json: Vec<Value> = events
        .iter()
        .map(|e| {
            json!({
                "ts": e.ts, "kind": e.kind, "content": e.content,
                "evidence": e.evidence, "session_id": e.session_id,
            })
        })
        .collect();
    // 技能盘点（复用 skills 扫描逻辑的轻量版）
    let skills_dir = config::expand_tilde("~/.r2/skills");
    let mut skills: Vec<Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&skills_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.path().join("SKILL.md").exists() {
                skills.push(json!({"name": name}));
            }
        }
    }
    let lessons_7d = events.iter().filter(|e| e.kind == "lesson" && e.ts >= week_ago).count();
    // 技能状态徽章 + 使用统计 + 衰退预警（阶段2/3）
    let usage = r2_core::evolution::read_usage();
    let skills_with_status: Vec<Value> = skills
        .into_iter()
        .map(|mut s| {
            let name = s["name"].as_str().unwrap_or("").to_string();
            let status = r2_core::evolution::read_skill_status(&name);
            s["status"] = match status.as_deref() {
                Some("trial") => json!("trial"),
                Some("promoted") => json!("promoted"),
                _ => json!("native"), // 手写技能
            };
            if let Some(u) = usage.get(&name) {
                s["used"] = json!(u.count);
                s["success_rate"] = if u.count > 0 {
                    json!(u.success * 100 / (u.success + u.fail))
                } else {
                    json!(null)
                };
            }
            s
        })
        .collect();
    let decayed: Vec<Value> = r2_core::evolution::decayed_skills()
        .into_iter()
        .map(|(name, last)| json!({"name": name, "last_used": last}))
        .collect();
    Json(json!({
        "goal": r2_core::evolution::read_goal(),
        "skills": skills_with_status,
        "skills_count": skills_with_status.len(),
        "events": events_json,
        "lessons_7d": lessons_7d,
        "total_events": events.len(),
        "decayed": decayed,
        "tasks": r2_core::tasks::load_store().tasks,
    }))
}

/// GET /api/state：完整状态快照
async fn api_state(State(state): State<Arc<WebState>>) -> Json<Value> {
    Json(state_json(&state))
}

/// POST /api/approve（v0.16.1 批2 console 审批应答）：
/// body {id: u64, decision: "allow"|"deny", scope: 1|2|3}（deny 时 scope 忽略）
/// → {ok:true, resolved:bool}（resolved=false = 请求不存在/已超时）；无会话 {ok:false}
async fn api_approve(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    use r2_core::approval::{Decision, Scope};
    let Some(id) = body.get("id").and_then(|v| v.as_u64()) else {
        return Json(json!({"ok": false, "error": "缺 id"}));
    };
    let decision = match body.get("decision").and_then(|v| v.as_str()) {
        Some("deny") => Decision::Deny,
        Some("allow") => match body.get("scope").and_then(|v| v.as_u64()).unwrap_or(1) {
            2 => Decision::Allow(Scope::Session),
            3 => Decision::Allow(Scope::Forever),
            _ => Decision::Allow(Scope::Once),
        },
        _ => return Json(json!({"ok": false, "error": "decision 须为 allow|deny"})),
    };
    // tokio Mutex 短持即放，不跨 await（resolve 是同步锁操作）
    let hub = state.agent.lock().await.as_ref().and_then(|s| s.approvals());
    let Some(hub) = hub else {
        return Json(json!({"ok": false, "error": "无活动会话"}));
    };
    Json(json!({"ok": true, "resolved": hub.resolve(id, decision)}))
}

/// POST /api/restart（v0.17.0 console 重启按钮）：body {reason?} → {ok:true}；
/// 已有重启在进行时 {ok:false, error:"restarting"}
async fn api_restart(
    State(state): State<Arc<WebState>>,
    body: Option<Json<Value>>,
) -> Json<Value> {
    let reason = body
        .and_then(|Json(v)| v.get("reason").and_then(|r| r.as_str()).map(String::from))
        .unwrap_or_else(|| "console /api/restart".to_string());
    let ok = schedule_restart(&state, &reason, RestartNotify::Console).await;
    if ok {
        Json(json!({"ok": true}))
    } else {
        Json(json!({"ok": false, "error": "已有重启在进行中"}))
    }
}

/// main agent 的固定档案视图（无 AGENT.toml，~/.r2 根即档案）
fn main_profile_json() -> Value {
    json!({
        "name": MAIN,
        "display_name": "R2 主Agent",
        "model": "",
        "state": "active",
        "description": "主 Agent（~/.r2 根，无分身目录）",
        "created_ts": 0,
    })
}

/// GET /api/agent-files?name=xxx：读 agent 的 SOUL 全文 + 档案（配置页用）
async fn get_agent_files(
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let name = q.get("name").map(String::as_str).unwrap_or("");
    if name == MAIN {
        let soul = std::fs::read_to_string(config::expand_tilde("~/.r2/SOUL.md")).unwrap_or_default();
        return Ok(Json(json!({"soul": soul, "profile": main_profile_json()})));
    }
    let Some(p) = agents::load_profile(name) else {
        return Err((StatusCode::BAD_REQUEST, format!("agent 不存在：{name}")));
    };
    let soul = std::fs::read_to_string(agents::profile_dir(name).join("SOUL.md")).unwrap_or_default();
    Ok(Json(json!({"soul": soul, "profile": agents::profile_json(&p)})))
}

/// POST /api/agent-files（JSON: name/soul/display_name/description/model）：
/// 写回 {profile_dir}/SOUL.md 与 AGENT.toml 对应字段；main 只允许改 soul
async fn post_agent_files(Json(body): Json<Value>) -> Result<Json<Value>, (StatusCode, String)> {
    let name = body.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "缺少字符串字段 name".to_string()));
    }
    let opt = |k: &str| body.get(k).and_then(|x| x.as_str());
    if name == MAIN {
        if let Some(soul) = opt("soul") {
            let path = PathBuf::from(config::expand_tilde("~/.r2/SOUL.md"));
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&path, soul)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("写入失败：{e}")))?;
        }
        return Ok(Json(json!({"ok": true, "profile": main_profile_json()})));
    }
    if !agents::valid_name(name) {
        return Err((StatusCode::BAD_REQUEST, format!("非法档案名：{name}")));
    }
    let dir = agents::profile_dir(name);
    if !dir.exists() {
        return Err((StatusCode::BAD_REQUEST, format!("agent 目录不存在：{name}")));
    }
    if let Some(soul) = opt("soul") {
        std::fs::write(dir.join("SOUL.md"), soul)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("写入失败：{e}")))?;
    }
    let Some(mut p) = agents::load_profile(name) else {
        return Err((StatusCode::BAD_REQUEST, format!("agent 档案损坏：{name}")));
    };
    if let Some(v) = opt("display_name") {
        p.display_name = v.to_string();
    }
    if let Some(v) = opt("description") {
        p.description = v.to_string();
    }
    if let Some(v) = opt("model") {
        p.model = v.to_string();
    }
    agents::save_profile(&p).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!({"ok": true, "profile": agents::profile_json(&p)})))
}

// ---------- WebSocket ----------

type WsSink = Arc<Mutex<SplitSink<WebSocket, WsMessage>>>;

/// C→S 客户端消息（解析结果；垃圾 JSON 在 parse_client_msg 阶段拦下）
enum ClientMsg {
    Prompt(String),
    Steer(String),
    NewSession,
    Switch(String),
    Fork { parent: String, upto: Option<usize> },
    DeleteSession(String),
    SetModel(String),
    SetProfile(String),
    SandboxSet {
        bash_timeout_secs: u64,
        max_processes: usize,
        max_memory_mb: usize,
        cpu_time_secs: u32,
        max_file_size_mb: u32,
        cgroup_memory_mb: u32,
    },
    TaskApprove(String),
    TaskReject(String),
    TaskPause(String),
    TaskResume(String),
    TaskDelete(String),
    AgentApprove(String),
    AgentReject(String),
    AgentSwitch(String),
    GroupCreate { title: String, members: Vec<(String, String)> },
    GroupPrompt { id: String, text: String },
    GroupDiscuss { id: String, topic: String },
    GroupDelegate { id: String, topic: String, lead: String },
    GroupPause(String),
    GroupStop(String),
    GroupRevokeLead(String),
    GroupSummary(String),
    GroupOpen(String),
    GroupSubtaskApprove { id: String, to: String },
    ChannelSet { agent: String, config: Value },
    ChannelTest { agent: String },
}

/// 取字符串字段的辅助
fn get_str<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .ok_or_else(|| format!("缺少字符串字段 {key}"))
}

/// 解析客户端文本消息（纯函数，便于测试）
fn parse_client_msg(text: &str) -> Result<ClientMsg, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("JSON 解析失败：{e}"))?;
    let t = v
        .get("t")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "缺少字符串字段 t".to_string())?;
    match t {
        "prompt" => Ok(ClientMsg::Prompt(get_str(&v, "input")?.to_string())),
        "steer" => Ok(ClientMsg::Steer(get_str(&v, "text")?.to_string())),
        "new_session" => Ok(ClientMsg::NewSession),
        "switch" => Ok(ClientMsg::Switch(get_str(&v, "id")?.to_string())),
        "fork" => {
            let parent = get_str(&v, "parent")?.to_string();
            let upto = match v.get("upto") {
                None | Some(Value::Null) => None,
                Some(x) => match x.as_u64() {
                    Some(n) => Some(n as usize),
                    None => return Err("upto 必须为非负整数".to_string()),
                },
            };
            Ok(ClientMsg::Fork { parent, upto })
        }
        "delete_session" => Ok(ClientMsg::DeleteSession(get_str(&v, "id")?.to_string())),
    "task_approve" => Ok(ClientMsg::TaskApprove(get_str(&v, "id")?.to_string())),
    "task_reject" => Ok(ClientMsg::TaskReject(get_str(&v, "id")?.to_string())),
    "task_pause" => Ok(ClientMsg::TaskPause(get_str(&v, "id")?.to_string())),
    "task_resume" => Ok(ClientMsg::TaskResume(get_str(&v, "id")?.to_string())),
    "task_delete" => Ok(ClientMsg::TaskDelete(get_str(&v, "id")?.to_string())),
    "agent_approve" => Ok(ClientMsg::AgentApprove(get_str(&v, "name")?.to_string())),
    "agent_reject" => Ok(ClientMsg::AgentReject(get_str(&v, "name")?.to_string())),
    "agent_switch" => Ok(ClientMsg::AgentSwitch(get_str(&v, "name")?.to_string())),
        "set_model" => Ok(ClientMsg::SetModel(get_str(&v, "model")?.to_string())),
        "set_profile" => Ok(ClientMsg::SetProfile(get_str(&v, "name")?.to_string())),
        "sandbox_set" => {
            let num = |k: &str| -> Result<u64, String> {
                v.get(k)
                    .and_then(|x| x.as_u64())
                    .ok_or_else(|| format!("缺少数字字段 {k}"))
            };
            Ok(ClientMsg::SandboxSet {
                bash_timeout_secs: num("bash_timeout_secs")?,
                max_processes: num("max_processes")? as usize,
                max_memory_mb: num("max_memory_mb")? as usize,
                cpu_time_secs: num("cpu_time_secs")? as u32,
                max_file_size_mb: num("max_file_size_mb")? as u32,
                cgroup_memory_mb: num("cgroup_memory_mb")? as u32,
            })
        }
        "group_create" => {
            let title = get_str(&v, "title")?.to_string();
            let arr = v
                .get("members")
                .and_then(|x| x.as_array())
                .ok_or_else(|| "缺少数组字段 members".to_string())?;
            let mut members = Vec::new();
            for m in arr {
                let name = m
                    .get("name")
                    .and_then(|x| x.as_str())
                    .ok_or_else(|| "members[] 缺少字符串字段 name".to_string())?;
                let display = m
                    .get("display_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                members.push((name.to_string(), display.to_string()));
            }
            if members.is_empty() {
                return Err("members 至少包含 1 个 agent 分身".to_string());
            }
            Ok(ClientMsg::GroupCreate { title, members })
        }
        "group_prompt" => Ok(ClientMsg::GroupPrompt {
            id: get_str(&v, "id")?.to_string(),
            text: get_str(&v, "text")?.to_string(),
        }),
        "group_discuss" => Ok(ClientMsg::GroupDiscuss {
            id: get_str(&v, "id")?.to_string(),
            topic: get_str(&v, "topic")?.to_string(),
        }),
        "group_delegate" => Ok(ClientMsg::GroupDelegate {
            id: get_str(&v, "id")?.to_string(),
            topic: get_str(&v, "topic")?.to_string(),
            lead: get_str(&v, "lead")?.to_string(),
        }),
        "group_pause" => Ok(ClientMsg::GroupPause(get_str(&v, "id")?.to_string())),
        "group_stop" => Ok(ClientMsg::GroupStop(get_str(&v, "id")?.to_string())),
        "group_revoke_lead" => Ok(ClientMsg::GroupRevokeLead(get_str(&v, "id")?.to_string())),
        "group_summary" => Ok(ClientMsg::GroupSummary(get_str(&v, "id")?.to_string())),
        "group_open" => Ok(ClientMsg::GroupOpen(get_str(&v, "id")?.to_string())),
        "group_subtask_approve" => Ok(ClientMsg::GroupSubtaskApprove {
            id: get_str(&v, "id")?.to_string(),
            to: get_str(&v, "to")?.to_string(),
        }),
        "channel_set" => {
            let agent = get_str(&v, "agent")?.to_string();
            let config = v
                .get("config")
                .cloned()
                .ok_or_else(|| "缺少字段 config".to_string())?;
            Ok(ClientMsg::ChannelSet { agent, config })
        }
        "channel_test" => Ok(ClientMsg::ChannelTest {
            agent: get_str(&v, "agent")?.to_string(),
        }),
        other => Err(format!("未知消息类型：{other}")),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<WebState>>) -> impl axum::response::IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

/// 单条 WS 连接生命周期：先推 init 快照，然后循环处理客户端消息；
/// 同时起一个转发任务把 event_tx 广播扇出到本连接
async fn handle_ws(socket: WebSocket, state: Arc<WebState>) {
    let (sink, mut stream) = socket.split();
    let sink: WsSink = Arc::new(Mutex::new(sink));

    // 广播 → 本连接（心跳+事件扇出：hb 每 15s，前端看门狗 35s 无帧断线重连）
    let mut evt_rx = state.event_tx.subscribe();
    let sink_fwd = sink.clone();
    let forward = tokio::spawn(async move {
        let mut hb = tokio::time::interval(std::time::Duration::from_secs(15));
        loop {
            tokio::select! {
                r = evt_rx.recv() => match r {
                    Ok(v) => {
                        let mut s = sink_fwd.lock().await;
                        if s.send(WsMessage::Text(v.to_string())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = hb.tick() => {
                    let mut s = sink_fwd.lock().await;
                    if s.send(WsMessage::Text(json!({"t": "hb"}).to_string())).await.is_err() {
                        break;
                    }
                },
            }
        }
    });

    // 握手后先推 init（同 /api/state）
    let mut init = state_json(&state);
    init["t"] = json!("init");
    ws_send(&sink, init).await;

    while let Some(Ok(msg)) = stream.next().await {
        match msg {
            WsMessage::Text(text) => handle_client_msg(&text, &state, &sink).await,
            WsMessage::Close(_) => break,
            _ => {} // ping/pong/binary 忽略
        }
    }
    forward.abort();
}

/// 分发一条客户端消息（prompt 异步执行不阻塞 WS 循环，其余同步处理完）
async fn handle_client_msg(text: &str, state: &Arc<WebState>, sink: &WsSink) {
    let msg = match parse_client_msg(text) {
        Ok(m) => m,
        Err(e) => {
            ws_error(sink, &e).await;
            return;
        }
    };
    match msg {
        ClientMsg::Prompt(input) => {
            // prompt 不能阻塞 WS 循环（否则 steer 进不来）：spawn 独立任务；
            // 在途时新输入自动排队，收尾完成后续发（不再拒绝）
            spawn_prompt(state.clone(), input);
        }
        ClientMsg::Steer(text) => {
            // 走缓存的 steer 端：prompt 持锁期间也能注入
            let handle = state.steer_tx.lock().expect("steer 锁中毒").clone();
            match handle {
                Some(tx) => {
                    if let Err(e) = tx.try_send(text) {
                        ws_error(sink, &format!("steer 注入失败：{e}")).await;
                    }
                }
                None => ws_error(sink, "会话尚未创建").await,
            }
        }
        ClientMsg::NewSession => {
            let config = config_snapshot_fresh_mcp(state);
            let mut guard = state.agent.lock().await;
            match AgentSession::new(config) {
                Ok(s) => {
                    install_session(state, &mut guard, s);
                    drop(guard);
                    broadcast_sessions(state);
                }
                Err(e) => {
                    drop(guard);
                    ws_error(sink, &format!("新建会话失败：{e}")).await;
                }
            }
        }
        ClientMsg::Switch(id) => {
            if !valid_name(&id) {
                ws_error(sink, "非法会话 id").await;
                return;
            }
            let config = config_snapshot(state);
            let mut guard = state.agent.lock().await;
            match AgentSession::resume(config, &id) {
                Ok(s) => {
                    let hist = session_history_json(&s);
                    install_session(state, &mut guard, s);
                    drop(guard);
                    ws_send(sink, json!({"t": "session_history", "history": hist})).await;
                    broadcast_sessions(state);
                }
                Err(e) => {
                    drop(guard);
                    ws_error(sink, &format!("切换会话失败：{e}")).await;
                }
            }
        }
        ClientMsg::Fork { parent, upto } => {
            if !valid_name(&parent) {
                ws_error(sink, "非法父会话 id").await;
                return;
            }
            let config = config_snapshot(state);
            let mut guard = state.agent.lock().await;
            match AgentSession::branch_from(config, &parent, upto) {
                Ok(s) => {
                    let new_id = s.session_id().map(String::from);
                    let hist = session_history_json(&s);
                    install_session(state, &mut guard, s);
                    drop(guard);
                    ws_send(sink, json!({"t": "forked", "id": new_id})).await;
                    ws_send(sink, json!({"t": "session_history", "history": hist})).await;
                    broadcast_sessions(state);
                }
                Err(e) => {
                    drop(guard);
                    ws_error(sink, &format!("分叉失败：{e}")).await;
                }
            }
        }
        ClientMsg::DeleteSession(id) => {
            if !valid_name(&id) {
                ws_error(sink, "非法会话 id").await;
                return;
            }
            // 正在用的会话禁删；prompt 在途时锁不可用，直接拒绝
            let current = match state.agent.try_lock() {
                Ok(g) => g.as_ref().and_then(|s| s.session_id().map(String::from)),
                Err(_) => {
                    ws_error(sink, "prompt 运行中，稍后再删").await;
                    return;
                }
            };
            if current.as_deref() == Some(id.as_str()) {
                ws_error(sink, "当前会话使用中，禁止删除").await;
                return;
            }
            let path = Path::new(&session_dir_for(state)).join(format!("{id}.jsonl"));
            match std::fs::remove_file(&path) {
                Ok(()) => broadcast_sessions(state),
                Err(e) => ws_error(sink, &format!("删除失败：{e}")).await,
            }
        }
        ClientMsg::TaskApprove(id) => {
            // 签字权：唯一的 pending→active 通道（工具永远到不了这里）
            let mut store = r2_core::tasks::load_store();
            let tz = r2_core::tasks::local_tz_offset_secs();
            match r2_core::tasks::transition(&mut store, &id, "active") {
                Ok(()) => {
                    if let Some(t) = store.tasks.iter_mut().find(|t| t.id == id) {
                        t.next_due = r2_core::tasks::next_run(&t.schedule, r2_core::tasks::now_ts(), tz);
                    }
                    let _ = r2_core::tasks::save_store(&store);
                    let _ = state.event_tx.send(json!({"t": "task_state", "id": id, "state": "active"}));
                    let _ = state.event_tx.send(tasks_broadcast_payload());
                }
                Err(e) => { ws_error(sink, &format!("批准失败：{e}")).await; }
            }
        }
        ClientMsg::TaskReject(id) => {
            let mut store = r2_core::tasks::load_store();
            match r2_core::tasks::transition(&mut store, &id, "rejected") {
                Ok(()) => {
                    let _ = r2_core::tasks::save_store(&store);
                    let _ = state.event_tx.send(json!({"t": "task_state", "id": id, "state": "rejected"}));
                    let _ = state.event_tx.send(tasks_broadcast_payload());
                }
                Err(e) => { ws_error(sink, &format!("拒绝失败：{e}")).await; }
            }
        }
        ClientMsg::TaskPause(id) => {
            let mut store = r2_core::tasks::load_store();
            match r2_core::tasks::transition(&mut store, &id, "paused") {
                Ok(()) => {
                    let _ = r2_core::tasks::save_store(&store);
                    let _ = state.event_tx.send(tasks_broadcast_payload());
                }
                Err(e) => { ws_error(sink, &format!("暂停失败：{e}")).await; }
            }
        }
        ClientMsg::TaskResume(id) => {
            let mut store = r2_core::tasks::load_store();
            let tz = r2_core::tasks::local_tz_offset_secs();
            match r2_core::tasks::transition(&mut store, &id, "active") {
                Ok(()) => {
                    if let Some(t) = store.tasks.iter_mut().find(|t| t.id == id) {
                        t.next_due = r2_core::tasks::next_run(&t.schedule, r2_core::tasks::now_ts(), tz);
                    }
                    let _ = r2_core::tasks::save_store(&store);
                    let _ = state.event_tx.send(tasks_broadcast_payload());
                }
                Err(e) => { ws_error(sink, &format!("恢复失败：{e}")).await; }
            }
        }
        ClientMsg::TaskDelete(id) => {
            let mut store = r2_core::tasks::load_store();
            match r2_core::tasks::remove_task(&mut store, &id) {
                Ok(()) => {
                    let _ = r2_core::tasks::save_store(&store);
                    let _ = state.event_tx.send(tasks_broadcast_payload());
                }
                Err(e) => { ws_error(sink, &format!("删除失败：{e}")).await; }
            }
        }
        ClientMsg::AgentApprove(name) => {
            // 签字权：pending→active 唯一通道（与 task 审批同款信任模型）
            match agents::approve(&name) {
                Ok(_) => {
                    start_feishu_channels(state); // 档案变更后幂等重载通道
                    broadcast_state(state);
                }
                Err(e) => ws_error(sink, &format!("批准 agent 失败：{e}")).await,
            }
        }
        ClientMsg::AgentReject(name) => {
            match agents::reject(&name) {
                Ok(()) => broadcast_state(state),
                Err(e) => ws_error(sink, &format!("拒绝 agent 失败：{e}")).await,
            }
        }
        ClientMsg::AgentSwitch(name) => {
            // 校验：main 直接放行；分身必须存在且已批准（active）
            if name != MAIN {
                match agents::load_profile(&name) {
                    Some(p) if p.state == "active" => {}
                    Some(p) => {
                        ws_error(sink, &format!("agent {} 当前状态 {}，不可切换", p.name, p.state)).await;
                        return;
                    }
                    None => {
                        ws_error(sink, &format!("agent 不存在：{name}")).await;
                        return;
                    }
                }
            }
            // 旧 agent 的会话不带过去：清槽位（prompt 在途则拒切，防历史串台）
            let mut guard = match state.agent.try_lock() {
                Ok(g) => g,
                Err(_) => {
                    ws_error(sink, "prompt 运行中，稍后再切换 agent").await;
                    return;
                }
            };
            *state.current_agent.lock().expect("agent 锁中毒") = name.clone();
            *state.steer_tx.lock().expect("steer 锁中毒") = None;
            *guard = None;
            drop(guard);
            // 广播全新 init（state_json 已含新 agent 的会话列表 + agents + current_agent）
            let mut init = state_json(state);
            init["t"] = json!("init");
            let _ = state.event_tx.send(init);
        }
        ClientMsg::SandboxSet {
            bash_timeout_secs,
            max_processes,
            max_memory_mb,
            cpu_time_secs,
            max_file_size_mb,
            cgroup_memory_mb,
        } => {
            // 运行时配置即时更新（新会话生效——BashTool 持构建时快照）+ 持久化
            let persist_err = {
                let mut cfg = state.config.lock().expect("config 锁中毒");
                cfg.sandbox.bash_timeout_secs = bash_timeout_secs;
                cfg.sandbox.max_processes = max_processes;
                cfg.sandbox.max_memory_mb = max_memory_mb;
                cfg.sandbox.cpu_time_secs = cpu_time_secs;
                cfg.sandbox.max_file_size_mb = max_file_size_mb;
                cfg.sandbox.cgroup_memory_mb = cgroup_memory_mb;
                let path = cfg.source_path.clone();
                drop(cfg);
                path.and_then(|p| {
                    persist_sandbox(
                        &p,
                        &[
                            ("bash_timeout_secs", bash_timeout_secs.to_string()),
                            ("max_processes", max_processes.to_string()),
                            ("max_memory_mb", max_memory_mb.to_string()),
                            ("cpu_time_secs", cpu_time_secs.to_string()),
                            ("max_file_size_mb", max_file_size_mb.to_string()),
                            ("cgroup_memory_mb", cgroup_memory_mb.to_string()),
                        ],
                    )
                    .err()
                })
            };
            if let Some(e) = persist_err {
                eprintln!("[console] sandbox 持久化失败（运行时已生效）：{e}");
            }
            broadcast_state(state);
            ws_send(sink, json!({"t": "sandbox_set", "ok": true})).await;
        }
        ClientMsg::SetProfile(name) => {
            // 应用模型档案（跨 provider 整套切换）+ 持久化 + 会话重建（历史保留）
            let apply_result = {
                let mut cfg = state.config.lock().expect("config 锁中毒");
                cfg.apply_profile(&name).map(|_| {
                    if let Some(p) = cfg.source_path.clone() {
                        if let Err(e) = persist_active_profile(&p, &name) {
                            eprintln!("[console] active_profile 持久化失败：{e}");
                        }
                    }
                    cfg.current_model().to_string()
                })
            };
            match apply_result {
                Ok(model) => {
                    let mut guard = state.agent.lock().await;
                    let sid = guard.as_ref().and_then(|s| s.session_id().map(String::from));
                    *state.steer_tx.lock().expect("steer 锁中毒") = None;
                    *guard = None;
                    if let Some(sid) = sid {
                        let config = config_snapshot(state);
                        match AgentSession::resume(config, &sid) {
                            Ok(s) => install_session(state, &mut guard, s),
                            Err(e) => broadcast_error(state, &format!("模型已切换，但会话重建失败：{e}")),
                        }
                    }
                    drop(guard);
                    let _ = state
                        .event_tx
                        .send(json!({"t": "model_changed", "model": model}));
                    broadcast_state(state);
                }
                Err(e) => ws_error(sink, &e).await,
            }
        }
        ClientMsg::SetModel(model) => {
            {
                let mut cfg = state.config.lock().expect("config 锁中毒");
                match cfg.model.provider.as_str() {
                    "anthropic" => cfg.model.anthropic.model = model.clone(),
                    _ => cfg.model.openai_compat.model = model.clone(),
                }
            }
            // 运行中的 Agent 换不了模型：用新配置按原 session id 重建（历史保留，模型生效）
            let mut guard = state.agent.lock().await;
            let sid = guard.as_ref().and_then(|s| s.session_id().map(String::from));
            *state.steer_tx.lock().expect("steer 锁中毒") = None;
            *guard = None;
            if let Some(sid) = sid {
                let config = config_snapshot(state);
                match AgentSession::resume(config, &sid) {
                    Ok(s) => install_session(state, &mut guard, s),
                    Err(e) => broadcast_error(state, &format!("模型已切换，但会话重建失败：{e}")),
                }
            }
            drop(guard);
            let _ = state
                .event_tx
                .send(json!({"t": "model_changed", "model": model}));
        }
        ClientMsg::GroupCreate { title, members } => {
            match do_group_create(&state.session_dir, &title, &members) {
                Ok((sid, g)) => {
                    let _ = state
                        .event_tx
                        .send(json!({"t": "group_created", "id": sid, "group": g}));
                    broadcast_sessions(state);
                }
                Err(e) => ws_error(sink, &e).await,
            }
        }
        ClientMsg::GroupPrompt { id, text } => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            let g = groups::load_group(&dir).expect("resolve 已校验");
            if g.state == "stopped" {
                ws_error(sink, "群已终止（stopped），不能发言").await;
                return;
            }
            // 人发言/插话照常入流（discussing 中不打断当前发言者，下轮调度自然读到）
            let mentions = parse_mentions(&text, &g);
            let ev = if mentions.is_empty() {
                GroupEvent::message("user", &text)
            } else {
                GroupEvent::mention("user", &text, mentions.clone())
            };
            if let Err(e) = append_and_broadcast(state, &id, &dir, &ev) {
                ws_error(sink, &e).await;
                return;
            }
            // 人的 @点名 同样跳序（@唤醒权只属于人）
            if g.state == "discussing" {
                if let Some(target) = mentions.first() {
                    if let Some(mut g2) = groups::load_group(&dir) {
                        if let Some(sp) = speaking_to_force_next(&g2, target) {
                            g2.speaking = Some(sp);
                            let _ = groups::save_group(&dir, &g2);
                        }
                    }
                }
            }
            // idle/paused/summarized（重开继续聊）→ discussing 并启动调度
            if g.state == "idle" || g.state == "paused" || g.state == "summarized" {
                match groups::set_state(&dir, "discussing") {
                    Ok(g2) => {
                        broadcast_last_event(state, &id, &dir);
                        broadcast_group_state(state, &id, &g2);
                        if !start_group_scheduler(state, &id) {
                            ws_error(sink, "群调度已在运行").await;
                        }
                    }
                    Err(e) => ws_error(sink, &e).await,
                }
            }
        }
        ClientMsg::GroupDiscuss { id, topic } => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            let Some(mut g) = groups::load_group(&dir) else {
                ws_error(sink, "群档案损坏").await;
                return;
            };
            if g.state != "idle" && g.state != "paused" {
                ws_error(sink, &format!("群当前状态 {}，不能发起讨论", g.state)).await;
                return;
            }
            g.task = Some(groups::GroupTask {
                topic: topic.clone(),
                kind: "discussion".into(),
                lead: None,
                depth_left: r2_core::groups::DEFAULT_TASK_DEPTH,
                started_ts: now_ts(),
            });
            if let Err(e) = groups::save_group(&dir, &g) {
                ws_error(sink, &e).await;
                return;
            }
            if let Err(e) = append_and_broadcast(state, &id, &dir, &GroupEvent::message("user", &topic)) {
                ws_error(sink, &e).await;
                return;
            }
            match groups::set_state(&dir, "discussing") {
                Ok(g2) => {
                    broadcast_last_event(state, &id, &dir);
                    broadcast_group_state(state, &id, &g2);
                    if !start_group_scheduler(state, &id) {
                        ws_error(sink, "群调度已在运行").await;
                    }
                }
                Err(e) => ws_error(sink, &e).await,
            }
        }
        ClientMsg::GroupDelegate { id, topic, lead } => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            let Some(g) = groups::load_group(&dir) else {
                ws_error(sink, "群档案损坏").await;
                return;
            };
            if g.state != "idle" && g.state != "paused" {
                ws_error(sink, &format!("群当前状态 {}，不能委任", g.state)).await;
                return;
            }
            if let Err(e) = groups::promote_lead(&dir, &lead) {
                ws_error(sink, &e).await;
                return;
            }
            let mut g = groups::load_group(&dir).expect("promote 后必可读");
            g.task = Some(groups::GroupTask {
                topic: topic.clone(),
                kind: "delegation".into(),
                lead: Some(lead.clone()),
                depth_left: r2_core::groups::DEFAULT_TASK_DEPTH,
                started_ts: now_ts(),
            });
            if let Err(e) = groups::save_group(&dir, &g) {
                ws_error(sink, &e).await;
                return;
            }
            if let Err(e) = append_and_broadcast(
                state,
                &id,
                &dir,
                &GroupEvent::message("user", &format!("委任 @{lead}：{topic}")),
            ) {
                ws_error(sink, &e).await;
                return;
            }
            match groups::set_state(&dir, "discussing") {
                Ok(g2) => {
                    broadcast_last_event(state, &id, &dir);
                    broadcast_group_state(state, &id, &g2);
                    if !start_group_scheduler(state, &id) {
                        ws_error(sink, "群调度已在运行").await;
                    }
                }
                Err(e) => ws_error(sink, &e).await,
            }
        }
        ClientMsg::GroupPause(id) => {
            handle_group_pause_stop(state, sink, id, "paused").await;
        }
        ClientMsg::GroupStop(id) => {
            handle_group_pause_stop(state, sink, id, "stopped").await;
        }
        ClientMsg::GroupRevokeLead(id) => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            match groups::revoke_lead(&dir) {
                Ok(g) => broadcast_group_state(state, &id, &g),
                Err(e) => ws_error(sink, &e).await,
            }
        }
        ClientMsg::GroupSummary(id) => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            let g = groups::load_group(&dir).expect("resolve 已校验");
            if g.state != "discussing" {
                ws_error(sink, &format!("仅讨论中可小结（当前 {}）", g.state)).await;
                return;
            }
            abort_group_scheduler(state, &id);
            let st = state.clone();
            tokio::spawn(async move { run_group_summary(&st, &id).await });
        }
        ClientMsg::GroupOpen(id) => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            let g = groups::load_group(&dir).expect("resolve 已校验");
            let events = groups::read_stream(&dir);
            ws_send(sink, json!({"t": "group_open", "id": id, "group": g, "events": events})).await;
        }
        ClientMsg::GroupSubtaskApprove { id, to } => {
            let dir = match resolve_group_dir(state, &id) {
                Ok(d) => d,
                Err(e) => {
                    ws_error(sink, &e).await;
                    return;
                }
            };
            // 找该成员最近一条 pending 子任务（append-only：新事件覆盖语义）
            let pending = groups::read_stream(&dir).into_iter().rev().find(|e| {
                matches!(e, GroupEvent::Subtask { to: t, state, .. } if *t == to && state == "pending")
            });
            let Some(GroupEvent::Subtask { from, prompt, .. }) = pending else {
                ws_error(sink, &format!("成员 {to} 没有待批准子任务")).await;
                return;
            };
            let approved = GroupEvent::Subtask {
                from,
                to: to.clone(),
                prompt: prompt.clone(),
                ts: now_ts(),
                state: "approved".into(),
            };
            if let Err(e) = append_and_broadcast(state, &id, &dir, &approved) {
                ws_error(sink, &e).await;
                return;
            }
            let st = state.clone();
            tokio::spawn(async move { run_group_subtask(st, id, to, prompt).await });
        }
        ClientMsg::ChannelSet { agent, config } => {
            // channel_feishu 全量写入档案 + 幂等重载该通道
            let Some(mut p) = agents::load_profile(&agent) else {
                ws_error(sink, &format!("agent 不存在：{agent}")).await;
                return;
            };
            match serde_json::from_value::<ChannelFeishu>(config) {
                Err(e) => ws_error(sink, &format!("channel_feishu 配置解析失败：{e}")).await,
                Ok(cf) => {
                    p.channel_feishu = cf;
                    match agents::save_profile(&p) {
                        Ok(()) => {
                            start_feishu_channels(state);
                            // 回包带保存后的配置（前端就地更新 store，不用刷新页面）
                            let cf = &p.channel_feishu;
                            ws_send(
                                sink,
                                json!({
                                    "t": "channel_set", "agent": agent, "ok": true,
                                    "config": {
                                        "enabled": cf.enabled,
                                        "app_id": cf.app_id,
                                        "dm_policy": cf.effective_policy().0,
                                        "policy_list": cf.effective_policy().1,
                                        "show_process": cf.show_process,
                                    }
                                }),
                            )
                            .await;
                            // 全量广播：其他打开的标签页也同步新配置/新通道状态
                            broadcast_state(state);
                        }
                        Err(e) => ws_error(sink, &format!("保存档案失败：{e}")).await,
                    }
                }
            }
        }
        ClientMsg::ChannelTest { agent } => {
            // 自检有网络等待（≤10s）：spawn 独立任务，不阻塞 WS 循环
            let sink2 = sink.clone();
            tokio::spawn(async move {
                let (ok, detail) = test_feishu_channel(&agent).await;
                ws_send(
                    &sink2,
                    json!({"t": "channel_test", "agent": agent, "ok": ok, "detail": detail}),
                )
                .await;
            });
        }
    }
}

// ---------- 飞书 DM 通道（v0.10.0-B：飞书消息 ↔ agent 会话） ----------
//
// 每个 active 分身可在 AGENT.toml 配 [channel_feishu]：启用后该 agent 的飞书机器人
// 私聊消息路由到它自己的持久 AgentSession（每 (agent, open_id) 一个），回复发回飞书。
// dm_sessions 与 state.agent 主槽位完全隔离：main console 会话不受任何影响。

/// DM 回合真死判据（秒，v0.12.5 活性驱动）：连续 600s 零事件才掐断，
/// 替代 v0.12.3 的固定墙钟 deadline——忙 = 永生（模型每吐一个 chunk、
/// 工具每回一个结果，计时器经 IdleDeadline 重置），死 = 有交代
const DM_IDLE_KILL_SECS: u64 = 600;
/// 真死保险丝：掐断后延迟 5 秒自动续跑（给收尾留时间）
const DM_RESUME_DELAY_SECS: u64 = 5;
/// 真死保险丝：最多自动续跑 2 次，再掐断则挂起等用户
const DM_RESUME_MAX: u32 = 2;
/// 续跑内部消息（role=user 进会话 JSONL，[系统续跑] 前缀可审计）
const DM_RESUME_MSG: &str = "[系统续跑] 上一任务因长时间无响应被中断（工具结果已标记未知）。请基于当前上下文继续任务或向用户汇报状态。";
/// none 档心跳间隔：静默处理超 2 分钟时告知用户还活着（compact/full 有过程流不需）
const DM_HEARTBEAT_SECS: u64 = 120;
/// 深度心跳间隔（v0.12.4）：连续 300s 无任何新输出即汇报，不限模式（有卡片也发）
const DM_DEEP_HEARTBEAT_SECS: u64 = 300;
/// 深度心跳单段静默期上限（有新输出计数归零）
const DM_DEEP_HEARTBEAT_MAX: u32 = 3;
/// 忙碌旁路 AI 应答的总超时（超时/失败 → 降级模板直答）
const DM_BUSY_REPLY_TIMEOUT_SECS: u64 = 8;
/// 单个 DM 会话排队上限（满了回"忙"）
const DM_QUEUE_MAX: usize = 8;
/// full 档思考流累计多少字发一段
const DM_THINKING_FLUSH_CHARS: usize = 500;
/// 通道自检等待 Connected/Failed 的超时（秒）
const CHANNEL_TEST_TIMEOUT_SECS: u64 = 10;

/// 运行中的飞书通道
struct FeishuRuntime {
    client: Arc<FeishuClient>,
    /// 幂等对比用：凭证变了才重启
    app_id: String,
    app_secret: String,
    status: ChannelStatus,
    /// v0.15.0：启动恢复扫描只跑一次（通道重连会反复 Connected，不能重复续跑）
    startup_recovered: bool,
}

/// 一个 (agent, open_id) 的持久 DM 会话
struct DmSession {
    /// prompt 串行化：持锁期间新消息进 pending
    session: Mutex<AgentSession>,
    /// 会话级排队：FIFO，元素 (text, message_id)——排队消息完成时贴各自的 👍
    pending: StdMutex<VecDeque<(String, String)>>,
    /// steer 发送端（与 session 内部通道同源克隆）：在途消息插话不打断排队机制，
    /// 也不用锁 session（运行中锁被 prompt 持有）。/new /model 重建会话后刷新
    steer_tx: StdMutex<tokio::sync::mpsc::Sender<String>>,
    /// 在途活动探针句柄（v0.12.4 忙碌必答的信息源）：外层 Mutex 只为
    /// /new /model 重建会话时换句柄；读时双锁均短持。与 steer_tx 同生命周期
    activity: StdMutex<r2_core::agent::ActivityHandle>,
    /// 真死保险丝计数（v0.12.5）：掐断触发续跑前 +1，回合正常完成清零；
    /// >= DM_RESUME_MAX 不再自动续跑，挂起等用户
    resume_count: StdMutex<u32>,
    /// 权限门中枢（v0.16.1 批2）：/approve /deny 应答入口；与 session 同生命周期，
    /// /new /model 重建会话后随 steer_tx/activity 一并刷新
    hub: StdMutex<Option<Arc<r2_core::approval::ApprovalHub>>>,
}

/// show_process 分档（带序：None < Compact < Full，便于 >= 判断）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ShowProcess {
    None,
    Compact,
    Full,
}

/// show_process 配置 → 分档（空串/未识别值按默认 compact 处理）
fn show_process_mode(s: &str) -> ShowProcess {
    match s {
        "none" => ShowProcess::None,
        "full" => ShowProcess::Full,
        _ => ShowProcess::Compact,
    }
}

/// DM 策略判定（v0.10.1）：deny_all 拒绝所有人 / allow_all 允许所有人 /
/// allow_list 仅允许名单内 / deny_list 拒绝名单内（其余放行）。
/// 老档案 allow_from 语义经 effective_policy 归一，此处不再关心兼容细节
fn feishu_allowed(cf: &ChannelFeishu, open_id: &str) -> bool {
    match cf.effective_policy() {
        ("deny_all", _) => false,
        ("allow_all", _) => true,
        ("allow_list", list) => list.iter().any(|x| x == open_id),
        ("deny_list", list) => !list.iter().any(|x| x == open_id),
        _ => false,
    }
}

/// DM 会话槽位 key：agent|open_id
fn dm_key(agent: &str, open_id: &str) -> String {
    format!("{agent}|{open_id}")
}

/// DM 会话指针持久化：(agent, open_id) → 当前 session id 落盘。
/// dm_sessions 是内存表，服务重启即清空——没有指针，重启后第一条消息
/// 会 AgentSession::new 开全新会话，历史永远没人 resume（用户实测：
/// 每次重启飞书对话就失忆）。有指针则 resume 同一会话，记忆跨重启连续
fn dm_sid_path(agent: &str, open_id: &str) -> std::path::PathBuf {
    agents::profile_dir(agent).join("dm").join(format!("{open_id}.sid"))
}

fn read_dm_sid(agent: &str, open_id: &str) -> Option<String> {
    std::fs::read_to_string(dm_sid_path(agent, open_id))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn write_dm_sid(agent: &str, open_id: &str, sid: &str) {
    let p = dm_sid_path(agent, open_id);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, sid);
}

/// DM 排队消息持久化（v0.12.6 持久化第一批 B）：pending 纯内存，重启会丢光
/// 排队中的用户消息（违背"绝不静默丢消息"）。每次变更（入队/出队）同步写
/// ~/.r2/agents/<name>/dm/<oid>.pending（JSON，原子写：临时文件 + rename，
/// 与 write_dm_sid 同目录模式）；DmSession 创建时若文件存在则加载恢复进内存
/// （文件保留作事实来源，后续变更会重写）。steer 通道不持久化
/// （进程死 = 在途 run 死，steer 丢失合理）。
fn dm_pending_path(agent: &str, open_id: &str) -> std::path::PathBuf {
    agents::profile_dir(agent).join("dm").join(format!("{open_id}.pending"))
}

fn write_dm_pending_to(path: &std::path::Path, pending: &VecDeque<(String, String)>) {
    let Ok(body) = serde_json::to_vec(pending) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn read_dm_pending_from(path: &std::path::Path) -> VecDeque<(String, String)> {
    let Ok(body) = std::fs::read(path) else {
        return VecDeque::new();
    };
    // 文件损坏等降级为空队列启动，不阻塞
    serde_json::from_slice(&body).unwrap_or_default()
}

fn persist_dm_pending(agent: &str, open_id: &str, pending: &VecDeque<(String, String)>) {
    write_dm_pending_to(&dm_pending_path(agent, open_id), pending);
}

/// DM 启动续跑 marker（v0.15.0 跨重启崩溃循环保护）：{profile_dir}/dm/{oid}.resume，
/// JSON {count, ts}，原子写（临时文件 + rename，对齐 write_dm_pending_to 模式）。
/// 触发启动续跑前 count+1 落盘；续跑回合正常完成 / 用户真实消息进线 → 删除。
/// 崩溃 → marker 留着，下次启动计数递增，>= DM_RESUME_MAX 挂起等用户
fn dm_resume_marker_path(agent: &str, open_id: &str) -> std::path::PathBuf {
    agents::profile_dir(agent).join("dm").join(format!("{open_id}.resume"))
}

/// 读 marker 计数：文件缺失/损坏一律按 0 处理（宁可多续跑一次，不可拒绝恢复）
fn read_dm_resume_marker(agent: &str, open_id: &str) -> u32 {
    let Ok(body) = std::fs::read(dm_resume_marker_path(agent, open_id)) else {
        return 0;
    };
    serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("count")?.as_u64())
        .map(|n| n.min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

fn write_dm_resume_marker(agent: &str, open_id: &str, count: u32) {
    let path = dm_resume_marker_path(agent, open_id);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let Ok(body) = serde_json::to_vec(&json!({"count": count, "ts": ts})) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// 清 marker（存在则删，幂等）：用户在场接手 / 续跑回合正常完成 → 计数归零
fn clear_dm_resume_marker(agent: &str, open_id: &str) {
    let _ = std::fs::remove_file(dm_resume_marker_path(agent, open_id));
}

/// DM 会话用的配置快照：全局运行时配置 + mcp 源文件刷新 + persona 叠加。
/// handle_dm 创建分支与 /model 原地重建共用（保证两条路拿到同款 config）
fn dm_config(state: &WebState, agent: &str) -> Config {
    let mut cfg = state.config.lock().expect("config 锁中毒").clone();
    if let Some(p) = cfg.source_path.clone() {
        if let Ok(fresh) = Config::load_from_file(&p) {
            cfg.mcp = fresh.mcp; // 全局原文（不含分身条目）
        }
    }
    apply_persona(agent, &mut cfg); // 含分身 MCP.toml upsert
    cfg
}

/// active_profile 持久化到 config.toml（文本手术：只动 active_profile 一行，
/// 绝不整体序列化——用户的注释与字段顺序全部保留）。无该行则在 [model] 段头插入
fn persist_active_profile(path: &str, name: &str) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("读配置失败：{e}"))?;
    let line = format!("active_profile = \"{name}\"");
    let mut out: Vec<String> = Vec::new();
    let mut replaced = false;
    let mut in_model = false;
    for l in content.lines() {
        if l.trim_start().starts_with("[model]") && !l.trim_start().starts_with("[model.") {
            in_model = true;
            out.push(l.to_string());
            if !replaced {
                out.push(line.clone());
                replaced = true;
            }
            continue;
        }
        if l.trim_start().starts_with('[') && !l.trim_start().starts_with("[model") {
            in_model = false;
        }
        if !replaced && in_model && l.trim_start().starts_with("active_profile") {
            out.push(line.clone());
            replaced = true;
            continue;
        }
        out.push(l.to_string());
    }
    if !replaced {
        return Err("config.toml 缺 [model] 段，无法持久化 active_profile".into());
    }
    let mut s = out.join("\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    std::fs::write(path, s).map_err(|e| format!("写配置失败：{e}"))
}

/// [sandbox] 段多键持久化（文本手术：有则替换、无则段头后插入，
/// 绝不整体序列化——level 与用户注释原样保留）
fn persist_sandbox(path: &str, vals: &[(&str, String)]) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("读配置失败：{e}"))?;
    let mut lines: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut done: Vec<&str> = Vec::new();
    let mut header_idx: Option<usize> = None;
    for l in content.lines() {
        let t = l.trim_start();
        if t.starts_with('[') {
            in_section = t == "[sandbox]";
            if in_section && header_idx.is_none() {
                header_idx = Some(lines.len());
            }
        } else if in_section {
            if let Some(eq) = t.find('=') {
                let key = t[..eq].trim();
                if let Some((_, val)) = vals.iter().find(|(k, _)| *k == key) {
                    lines.push(format!("{key} = {val}"));
                    done.push(key);
                    continue;
                }
            }
        }
        lines.push(l.to_string());
    }
    let h = match header_idx {
        Some(h) => h,
        None => {
            lines.push(String::new());
            lines.push("[sandbox]".to_string());
            lines.len() - 1
        }
    };
    let mut insert_at = h + 1;
    for (k, v) in vals {
        if !done.contains(&k) {
            lines.insert(insert_at, format!("{k} = {v}"));
            insert_at += 1;
        }
    }
    let mut s = lines.join("\n");
    if !s.ends_with('\n') {
        s.push('\n');
    }
    std::fs::write(path, s).map_err(|e| format!("写配置失败：{e}"))
}

/// 飞书 DM 斜杠命令（纯文本入口无 UI 控件，命令是刚需；Console/CLI 不需要）。
/// 返回 Some(回复文本) = 命令已处理，不再进 prompt
async fn dm_slash_command(
    state: &Arc<WebState>,
    agent: &str,
    dm_sess: Option<&Arc<DmSession>>,
    client: &Arc<FeishuClient>,
    open_id: &str,
    text: &str,
) -> Option<String> {
    let t = text.trim();
    if !t.starts_with('/') {
        return None;
    }
    let (cmd, arg) = match t.find(' ') {
        Some(i) => (&t[..i], t[i + 1..].trim()),
        None => (t, ""),
    };
    match cmd {
        "/help" => Some(
            "📋 可用命令：\n             /model [名字] — 查看/切换模型（不带参数列出可用档案）\n             /new — 开启新话题（历史自动归档）\n             /status — 当前模型/会话/通道状态\n             /approve <id> [1|2|3] — 放行授权请求（仅此一次/本会话/永远，缺省 1）\n             /deny <id> — 拒绝授权请求\n             /restart — 重启服务（配置改动生效，未完成任务自动续跑）\n             /upgrade — 检测并升级到最新版本（自动下载替换 + 重启生效）\n             /help — 本帮助\n\n💡 回复进行中直接发消息 = ⚡ 插话转向（不用等它跑完）"
                .to_string(),
        ),
        "/approve" | "/deny" => {
            use r2_core::approval::{Decision, Scope};
            // 解析：/approve <id> [1|2|3]（档位缺省 1）；/deny <id>
            let mut parts = arg.split_whitespace();
            let id: Option<u64> = parts.next().and_then(|s| s.parse().ok());
            let Some(id) = id else {
                return Some(format!("用法：{cmd} <id>{}", if cmd == "/approve" { " [1|2|3]" } else { "" }));
            };
            let decision = if cmd == "/approve" {
                match parts.next().unwrap_or("1") {
                    "1" => Decision::Allow(Scope::Once),
                    "2" => Decision::Allow(Scope::Session),
                    "3" => Decision::Allow(Scope::Forever),
                    s => return Some(format!("（未知档位 {s}：1=仅此一次 2=本会话 3=永远）")),
                }
            } else {
                Decision::Deny
            };
            let hub = dm_sess.and_then(|d| d.hub.lock().expect("hub 锁中毒").clone());
            let Some(hub) = hub else {
                return Some("当前无会话".into());
            };
            // resolve 是同步锁操作，无需 await（返回 false = 请求不存在或已超时关闭）
            if !hub.resolve(id, decision) {
                return Some("该请求不存在或已超时关闭（300 秒无人应答默认拒）".into());
            }
            match decision {
                Decision::Allow(Scope::Once) => Some(format!("✅ 已放行 #{id}（仅此一次）")),
                Decision::Allow(Scope::Session) => Some(format!("✅ 已放行 #{id}（本会话）")),
                Decision::Allow(Scope::Forever) => Some(format!("✅ 已放行 #{id}（永远）")),
                Decision::Deny => Some(format!("🚫 已拒绝 #{id}，agent 会收到拒绝说明")),
            }
        }
        "/restart" => {
            // v0.17.0 官方重启通道：回执由调用方在本函数返回后发出，
            // fire 层本身有最多 10s 的在途等待，回执必然先于 exec 送达
            let reason = if arg.is_empty() {
                "手动 /restart".to_string()
            } else {
                format!("手动 /restart：{arg}")
            };
            let ok = schedule_restart(
                state,
                &reason,
                RestartNotify::Feishu(open_id.to_string()),
            )
            .await;
            Some(if ok {
                "🔄 正在重启——几秒后恢复，未完成任务自动续跑".to_string()
            } else {
                "（已有重启在进行中，无需重复触发）".to_string()
            })
        }
        "/upgrade" => {
            // v0.19.0 自升级（A 档通知制的手动入口）：查 latest → 已最新/失败回执
            // → 有新版下载替换 → 复用 exec 重启通道生效（marker 回报本对话）
            Some(dm_upgrade(state, open_id).await)
        }
        "/status" => {
            let cfg = state.config.lock().expect("config 锁中毒").clone();
            let prof = if cfg.model.active_profile.is_empty() {
                "（单模型配置）".to_string()
            } else {
                cfg.model.active_profile.clone()
            };
            let ch_status = {
                let table = state.channels.lock().expect("通道锁中毒");
                table
                    .get(agent)
                    .map(|rt| channel_status_str(&rt.status))
                    .unwrap_or_else(|| "stopped".into())
            };
            let (busy, queued) = match dm_sess {
                Some(d) => (
                    d.session.try_lock().is_err(),
                    d.pending.lock().expect("排队锁中毒").len(),
                ),
                None => (false, 0),
            };
            Some(format!(
                "🤖 模型：{}（档案 {prof}）\n📭 会话：{}（排队 {queued} 条）\n🔌 通道：{ch_status}\n📦 沙箱：{}",
                cfg.current_model(),
                if busy { "处理中" } else { "空闲" },
                cfg.sandbox.level,
            ))
        }
        "/new" => {
            let Some(d) = dm_sess else {
                return Some("当前没有进行中的会话，直接发消息即可".into());
            };
            let mut guard = match d.session.try_lock() {
                Ok(g) => g,
                Err(_) => return Some("（正在处理消息，完成后在发 /new）".into()),
            };
            let cfg = dm_config(state, agent);
            match AgentSession::new(cfg) {
                Ok(s) => {
                    s.set_watch_notify(watch::WatchNotify {
                        agent: agent.to_string(),
                        open_id: open_id.to_string(),
                    });
                    let sid = s.session_id().map(|x| x[..8.min(x.len())].to_string()).unwrap_or_default();
                    let steer = s.steer_handle();
                    let activity = s.activity_handle();
                    let hub = s.approvals();
                    if let Some(full) = s.session_id() {
                        write_dm_sid(agent, open_id, full);
                    }
                    *guard = s;
                    *d.steer_tx.lock().expect("steer 锁中毒") = steer;
                    *d.activity.lock().expect("activity 锁中毒") = activity;
                    *d.hub.lock().expect("hub 锁中毒") = hub;
                    Some(format!("🆕 新话题已开启（{sid}…）——历史已归档，我们从头开始"))
                }
                Err(e) => Some(format!("（新建会话失败：{e}）")),
            }
        }
        "/model" => {
            let apply = |name: &str| -> Result<String, String> {
                let mut cfg = state.config.lock().expect("config 锁中毒");
                cfg.apply_profile(name)?;
                if let Some(p) = cfg.source_path.clone() {
                    if let Err(e) = persist_active_profile(&p, name) {
                        eprintln!("[feishu] active_profile 持久化失败（本次会话仍生效）：{e}");
                    }
                }
                Ok(format!("模型已切换为 {}（{name}）", cfg.current_model()))
            };
            let msg = if arg.is_empty() {
                let cfg = state.config.lock().expect("config 锁中毒").clone();
                if cfg.model.profiles.is_empty() {
                    "（config.toml 未配置 [[model.profiles]]，只有单模型：{}）".replace("{}", cfg.current_model())
                } else {
                    let list: Vec<String> = cfg
                        .model
                        .profiles
                        .iter()
                        .map(|p| {
                            let cur = if p.name == cfg.model.active_profile { " ✓当前" } else { "" };
                            format!("· {} → {}{cur}", p.name, p.model)
                        })
                        .collect();
                    format!("可用模型档案：\n{}\n用法：/model 档案名", list.join("\n"))
                }
            } else {
                match apply(arg) {
                    Ok(m) => m,
                    Err(e) => return Some(format!("（{e}）")),
                }
            };
            if arg.is_empty() {
                return Some(msg);
            }
            // 已切换：空闲则原地重建会话（历史保留 + steer 通道刷新）
            let Some(d) = dm_sess else {
                return Some(format!("{msg}\n（当前无会话，下一条消息将以新模型开始）"));
            };
            let mut guard = match d.session.try_lock() {
                Ok(g) => g,
                Err(_) => return Some(format!("{msg}\n（正在处理消息，当前会话不动；下一条新消息用新模型）")),
            };
            let sid = guard.session_id().map(String::from);
            let cfg = dm_config(state, agent);
            let rebuilt = match sid {
                Some(id) => AgentSession::resume(cfg, &id),
                None => AgentSession::new(cfg),
            };
            match rebuilt {
                Ok(s) => {
                    s.set_watch_notify(watch::WatchNotify {
                        agent: agent.to_string(),
                        open_id: open_id.to_string(),
                    });
                    let steer = s.steer_handle();
                    let activity = s.activity_handle();
                    let hub = s.approvals();
                    *guard = s;
                    *d.steer_tx.lock().expect("steer 锁中毒") = steer;
                    *d.activity.lock().expect("activity 锁中毒") = activity;
                    *d.hub.lock().expect("hub 锁中毒") = hub;
                    Some(format!("{msg}\n会话已按新模型重建（历史保留）"))
                }
                Err(e) => Some(format!("{msg}\n（会话重建失败：{e}；新消息将新建会话）")),
            }
        }
        _ => Some(format!("未知命令 {cmd}——/help 查看可用命令")),
    }
}

/// /upgrade 斜杠命令执行（网络部分不进单测；回执文案走纯函数 upgrade_slash_reply）
async fn dm_upgrade(state: &Arc<WebState>, open_id: &str) -> String {
    use r2_core::upgrade as up;
    let info = match up::fetch_latest().await {
        Ok(i) => i,
        Err(e) => return upgrade_slash_reply(&UpgradeSlash::QueryFailed(e)),
    };
    if !up::has_newer(up::current_version(), &info.tag) {
        return upgrade_slash_reply(&UpgradeSlash::Latest(up::current_version().to_string()));
    }
    let tag = info.tag.clone();
    match up::perform_upgrade(&info).await {
        Ok(_) => {
            // 复用 v0.17.0 exec 重启通道：marker 回报本对话（重启完成自动发 ✅）
            let ok = schedule_restart(
                state,
                &format!("升级到 {tag}"),
                RestartNotify::Feishu(open_id.to_string()),
            )
            .await;
            upgrade_slash_reply(&UpgradeSlash::Upgraded(tag, ok))
        }
        // 失败：二进制未替换/有 .old 兜底，服务不受影响
        Err(e) => upgrade_slash_reply(&UpgradeSlash::Failed(e)),
    }
}

/// /upgrade 回执三种态（+重启防重入命中），纯函数组装便于单测
enum UpgradeSlash {
    /// 当前已是最新（值为当前版本号）
    Latest(String),
    /// latest 查询失败（网络）
    QueryFailed(String),
    /// 替换成功（tag, 重启是否成功调度）
    Upgraded(String, bool),
    /// 下载/解压/替换失败
    Failed(String),
}

fn upgrade_slash_reply(o: &UpgradeSlash) -> String {
    match o {
        UpgradeSlash::Latest(cur) => format!("当前已是最新版 {cur}"),
        UpgradeSlash::QueryFailed(e) => {
            format!("查询失败（网络）：{e}——稍后再试或手动下载")
        }
        UpgradeSlash::Upgraded(tag, true) => {
            format!("🔄 已升级到 {tag}，服务重启中——几秒后恢复，未完成任务自动续跑")
        }
        UpgradeSlash::Upgraded(tag, false) => {
            format!("🔄 已升级到 {tag}（已有重启在进行中，生效后即为新版）")
        }
        UpgradeSlash::Failed(e) => {
            format!("升级失败：{e}——服务保持当前版本（备份 .old 兜底，可手动回滚）")
        }
    }
}

/// compact 档工具调用摘要：🔧 工具名 + 参数前 60 字（只发调用不发结果）
fn tool_call_summary(name: &str, arguments: &str) -> String {
    let mut args: String = arguments.chars().take(60).collect();
    if arguments.chars().count() > 60 {
        args.push('…');
    }
    format!("🔧 {name} {args}")
}

/// 飞书授权卡文案（v0.16.1 批2，纯函数可测）：命令超长截 300 字符防刷屏
fn approval_card_text(id: u64, command: &str, reason: &str) -> String {
    let mut cmd: String = command.chars().take(300).collect();
    if command.chars().count() > 300 {
        cmd.push('…');
    }
    format!(
        "🔐 授权请求 #{id}\n命令：{cmd}\n理由：{reason}\n回复应答（300 秒内有效）：\n  /approve {id} 1 — 仅此一次\n  /approve {id} 2 — 本会话内允许\n  /approve {id} 3 — 永远允许\n  /deny {id} — 拒绝"
    )
}

/// token 数紧凑格式：999 → 999，1234 → 1.2k，1234567 → 1.2m（状态行用）
fn fmt_tok(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// 耗时人性化：`已 N 分钟`，不足 1 分钟显示"不到 1 分钟"
fn elapsed_zh(started: std::time::Instant) -> String {
    let m = started.elapsed().as_secs() / 60;
    if m == 0 {
        "不到 1 分钟".to_string()
    } else {
        format!("{m} 分钟")
    }
}

/// 深度心跳（v0.12.4）：跟踪"最近一次新输出"与已发次数。
/// 有新事件 → 计数归零并重排 300s；单段静默期最多发 DM_DEEP_HEARTBEAT_MAX 次。
struct DeepHeartbeat {
    count: u32,
    last_seen: Option<std::time::Instant>,
    next_at: tokio::time::Instant,
}

impl DeepHeartbeat {
    fn new() -> Self {
        Self {
            count: 0,
            last_seen: None,
            next_at: tokio::time::Instant::now() + Duration::from_secs(DM_DEEP_HEARTBEAT_SECS),
        }
    }

    /// 每轮 select 前调用：事件时间戳变了 = 有新输出 → 计数归零、重排计时
    fn on_event(&mut self, evt: Option<std::time::Instant>) {
        if evt != self.last_seen {
            self.last_seen = evt;
            self.count = 0;
            self.next_at =
                tokio::time::Instant::now() + Duration::from_secs(DM_DEEP_HEARTBEAT_SECS);
        }
    }

    /// 单段静默期配额是否已用完
    fn exhausted(&self) -> bool {
        self.count >= DM_DEEP_HEARTBEAT_MAX
    }

    /// 发出一次后：计数 +1 并重排 300s
    fn fired(&mut self) {
        self.count += 1;
        self.next_at =
            tokio::time::Instant::now() + Duration::from_secs(DM_DEEP_HEARTBEAT_SECS);
    }
}

/// 活性驱动 deadline（v0.12.5）：跟踪"最近一次事件时间戳"，有新事件就把
/// 掐断点推移到 now+DM_IDLE_KILL_SECS——忙=永生；连续 10 分钟零事件才到点
/// 判真死。与 DeepHeartbeat 同款的 last_seen 比较模式
struct IdleDeadline {
    last_seen: Option<std::time::Instant>,
    deadline: tokio::time::Instant,
}

impl IdleDeadline {
    fn new() -> Self {
        Self {
            last_seen: None,
            deadline: tokio::time::Instant::now() + Duration::from_secs(DM_IDLE_KILL_SECS),
        }
    }

    /// 每轮 select 前调用：事件时间戳变了 = 有新动静 → deadline 重置续命
    fn on_event(&mut self, evt: Option<std::time::Instant>) {
        if evt != self.last_seen {
            self.last_seen = evt;
            self.deadline =
                tokio::time::Instant::now() + Duration::from_secs(DM_IDLE_KILL_SECS);
        }
    }
}

/// 真死保险丝判定（v0.12.5）：续跑计数未达上限才允许自动续跑
fn should_auto_resume(count: u32) -> bool {
    count < DM_RESUME_MAX
}

/// 深度心跳文案：有在途命令带命令摘要（前 60 字符），无则报"思考/处理中"
fn deep_heartbeat_msg(activity: Option<&r2_core::agent::Activity>, silent_secs: u64) -> String {
    let mins = (silent_secs / 60).max(1);
    match activity {
        Some(act) => {
            let full = format!("{} {}", act.tool_name, act.cmd_preview);
            let mut summary: String = full.chars().take(60).collect();
            if full.chars().count() > 60 {
                summary.push('…');
            }
            format!("⏳ 还在干活：正在执行 {summary}（已 {mins} 分钟），请稍等")
        }
        None => format!("⏳ 仍在思考/处理中（已 {mins} 分钟无输出），请稍等"),
    }
}

/// 忙碌状态文本（旁路 AI 应答 system 提示词与降级模板共用）
fn busy_status_text(activity: Option<&r2_core::agent::Activity>, queued: usize) -> String {
    match activity {
        Some(act) => format!(
            "正在执行 {} {}（已 {}），队列中还有 {queued} 条消息",
            act.tool_name,
            act.cmd_preview,
            elapsed_zh(act.started_at)
        ),
        None => format!("正在思考/处理中，队列中还有 {queued} 条消息"),
    }
}

/// 忙碌降级模板（AI 失败/超时时直答）
fn dm_busy_template(activity: Option<&r2_core::agent::Activity>, queued: usize) -> String {
    match activity {
        Some(act) => format!(
            "📊 正在执行 {}（已 {}），前面还有 {queued} 条排队消息。我不会丢你的消息，处理完当前任务就回你。",
            act.tool_name,
            elapsed_zh(act.started_at)
        ),
        None => format!(
            "📊 正在处理任务中，前面还有 {queued} 条排队消息。我不会丢你的消息，处理完当前任务就回你。"
        ),
    }
}

/// 忙碌旁路 AI 应答（v0.12.4）：独立单轮请求——不碰主会话上下文、
/// 不写 JSONL、用完即弃。失败/超时才由调用方降级模板
async fn dm_busy_ai_reply(
    state: &Arc<WebState>,
    agent: &str,
    user_text: &str,
    activity: Option<&r2_core::agent::Activity>,
    queued: usize,
) -> Result<String, String> {
    let cfg = dm_config(state, agent);
    let provider = r2_core::model::create_provider(&cfg).map_err(|e| e.to_string())?;
    let status = busy_status_text(activity, queued);
    let system = format!(
        "你是 {agent}，正在执行长任务无暇分身。用户发来了消息。基于下面的状态数据，\
         用你的口吻用一两句中文自然回复用户（安抚 + 简报进度），不要编造状态之外的信息，\
         结尾自然带一句“忙完就回你”意思的话。回复控制在 200 字以内。\n状态：{status}"
    );
    let msgs = vec![
        r2_core::types::Message {
            role: r2_core::types::Role::System,
            content: system,
            tool_calls: None,
            tool_call_id: None,
        },
        r2_core::types::Message {
            role: r2_core::types::Role::User,
            content: format!("用户消息：{user_text}"),
            tool_calls: None,
            tool_call_id: None,
        },
    ];
    let mut stream = provider
        .chat_stream(&msgs, &[])
        .await
        .map_err(|e| e.to_string())?;
    let mut chunks = Vec::new();
    while let Some(item) = stream.next().await {
        chunks.push(item.map_err(|e| e.to_string())?);
    }
    let (text, _) = provider.parse_response(&chunks).map_err(|e| e.to_string())?;
    if text.trim().is_empty() {
        return Err("旁路应答模型返回空内容".into());
    }
    Ok(text.trim().to_string())
}

/// 忙碌必答入口：8s 内拿到 AI 应答发 AI 版（截 200 字），否则降级模板直答
async fn dm_busy_reply(
    state: &Arc<WebState>,
    agent: &str,
    client: &Arc<FeishuClient>,
    open_id: &str,
    user_text: &str,
    activity: Option<r2_core::agent::Activity>,
    queued: usize,
) {
    let ai = tokio::time::timeout(
        Duration::from_secs(DM_BUSY_REPLY_TIMEOUT_SECS),
        dm_busy_ai_reply(state, agent, user_text, activity.as_ref(), queued),
    )
    .await;
    let reply = match ai {
        Ok(Ok(text)) => text.chars().take(200).collect::<String>(),
        _ => dm_busy_template(activity.as_ref(), queued),
    };
    let _ = client.send_text(open_id, &reply).await;
}

/// 通道状态 → 前端字符串（failed 附带原因）
fn channel_status_str(st: &ChannelStatus) -> String {
    match st {
        ChannelStatus::Connecting => "connecting".into(),
        ChannelStatus::Connected => "connected".into(),
        ChannelStatus::Reconnecting => "reconnecting".into(),
        ChannelStatus::Failed(e) => format!("failed: {e}"),
    }
}

/// 通道状态列表（init/state_json 的 "channels" 字段）：
/// 凡配过 [channel_feishu]（enabled 或填了 app_id）的分身都列出
fn channels_json(state: &WebState) -> Vec<Value> {
    let table = state.channels.lock().expect("通道锁中毒");
    agents::list_profiles()
        .iter()
        .filter(|p| p.channel_feishu.enabled || !p.channel_feishu.app_id.is_empty())
        .map(|p| {
            let status = table
                .get(&p.name)
                .map(|rt| channel_status_str(&rt.status))
                .unwrap_or_else(|| "stopped".to_string());
            json!({
                "agent": p.name,
                "enabled": p.channel_feishu.enabled,
                "app_id": p.channel_feishu.app_id,
                "status": status,
                // v0.10.1：策略化 DM 准入（前端下拉选择器用；老档案 allow_from 已归一）
                "dm_policy": p.channel_feishu.effective_policy().0,
                "policy_list": p.channel_feishu.effective_policy().1,
                // 过程可见性回显（缺了它前端下拉永远显示第一项，重存时静默覆盖成 none——8/25 实锤）
                "show_process": p.channel_feishu.show_process,
            })
        })
        .collect()
}

/// 启动/重载全部飞书通道（幂等对账，以 active 档案的 [channel_feishu] 为准）：
/// - active 且 enabled 且凭证齐备 → 未运行则起；(app_id, secret) 变了才重启
/// - 档案禁用/删除/不再是 active → 停掉并移除运行表项
/// main 不绑通道（v1 只遍历分身）
fn start_feishu_channels(state: &Arc<WebState>) {
    // 目标集合
    let mut desired: HashMap<String, ChannelFeishu> = HashMap::new();
    for p in agents::list_profiles() {
        let cf = &p.channel_feishu;
        if p.state == "active" && cf.enabled && !cf.app_id.is_empty() && !cf.app_secret.is_empty()
        {
            desired.insert(p.name.clone(), cf.clone());
        }
    }
    let mut table = state.channels.lock().expect("通道锁中毒");
    // ① 下线：不再需要的运行项
    let stale: Vec<String> = table
        .keys()
        .filter(|k| !desired.contains_key(*k))
        .cloned()
        .collect();
    for k in stale {
        if let Some(rt) = table.remove(&k) {
            rt.client.stop();
            // 停用后没有后续 start（永远不会有状态回调）→ 主动广播 stopped，
            // 前端状态点实时熄灭，不用刷新页面
            let _ = state.event_tx.send(json!({
                "t": "channel_status",
                "agent": k,
                "status": "stopped",
            }));
        }
    }
    // ② 上新/重启
    for (name, cf) in desired {
        let unchanged = table
            .get(&name)
            .map(|rt| rt.app_id == cf.app_id && rt.app_secret == cf.app_secret)
            .unwrap_or(false);
        if unchanged {
            continue; // 凭证没变 → 不动（幂等）
        }
        if let Some(old) = table.remove(&name) {
            old.client.stop();
        }
        let client = Arc::new(FeishuClient::new(FeishuConfig {
            app_id: cf.app_id.clone(),
            app_secret: cf.app_secret.clone(),
            domain: String::new(), // 空 = 默认 https://open.feishu.cn
        }));
        // on_message 是同步 Fn：里面 tokio::spawn 包异步工作
        let st = state.clone();
        let agent = name.clone();
        let cfg_msg = cf.clone();
        let client_msg = client.clone();
        let st_status = state.clone();
        let agent_status = name.clone();
        let st_recover = state.clone();
        let agent_recover = name.clone();
        let cf_recover = cf.clone();
        let client_recover = client.clone();
        client.start(
            Box::new(move |dm: FeishuDm| {
                tokio::spawn(handle_dm(
                    st.clone(),
                    agent.clone(),
                    cfg_msg.clone(),
                    client_msg.clone(),
                    dm,
                ));
            }),
            Box::new(move |status: ChannelStatus| {
                // 注：初始状态即 Connecting，start() 内 set_status(Connecting) 相等不回调，
                // 这里的锁不会与 start_feishu_channels 持有的表锁形成重入
                let mut first_connected = false;
                {
                    let mut t = st_status.channels.lock().expect("通道锁中毒");
                    if let Some(rt) = t.get_mut(&agent_status) {
                        rt.status = status.clone();
                        if status == ChannelStatus::Connected && !rt.startup_recovered {
                            rt.startup_recovered = true;
                            first_connected = true;
                        }
                    }
                }
                let _ = st_status.event_tx.send(json!({
                    "t": "channel_status",
                    "agent": agent_status,
                    "status": channel_status_str(&status),
                }));
                // v0.15.0：通道首次就绪 → 启动恢复扫描（跨进程重启续跑）。
                // 只触发一次：重连的 Connected 不重复扫
                if first_connected {
                    startup_recover_dm(&st_recover, &agent_recover, &cf_recover, &client_recover);
                    // v0.17.0：重启自愈回报（marker 有 Feishu 回报上下文时发「✅ 重启完成」，
                    // 一次性 take；与 startup_recover_dm 互不干扰——残缺回合续跑是它的事）
                    maybe_report_restart(&st_recover, &client_recover);
                }
            }),
        );
        table.insert(
            name,
            FeishuRuntime {
                client,
                app_id: cf.app_id,
                app_secret: cf.app_secret,
                status: ChannelStatus::Connecting,
                startup_recovered: false,
            },
        );
    }
}

/// 获取或懒建 (agent, open_id) 的 DmSession（v0.15.0 提取：handle_dm 与
/// 启动恢复扫描共用，行为不变）。锁外创建（AgentSession::new 可能做 MCP 冷启动
/// 秒级，不能卡 dm_sessions 表锁）；并发下同 key 只留一个（后到者复用先入者）
async fn get_dm_session(
    state: &Arc<WebState>,
    agent: &str,
    open_id: &str,
    client: &Arc<FeishuClient>,
) -> Result<Arc<DmSession>, String> {
    let key = dm_key(agent, open_id);
    let existing = state
        .dm_sessions
        .lock()
        .expect("dm 锁中毒")
        .get(&key)
        .cloned();
    if let Some(d) = existing {
        return Ok(d);
    }
    // 飞书会话 = 该 agent 的一个普通会话：config 快照 + apply_persona
    // （session.dir 指向 ~/.r2/agents/<agent>/sessions，历史可审计、Console 可见）
    // 会话指针：重启后 resume 同一会话（飞书连续记忆跨重启）；
    // 无指针（首次）或会话文件丢失/损坏 → 新开并落新指针
    let session = match read_dm_sid(agent, open_id) {
        Some(sid) => AgentSession::resume(dm_config(state, agent), &sid)
            .or_else(|_| AgentSession::new(dm_config(state, agent))),
        None => AgentSession::new(dm_config(state, agent)),
    };
    let session = session.map_err(|e| format!("（创建会话失败：{e}）"))?;
    // v0.18.0：spawn 工具归属槽——本 DM 会话派的后台任务完成时唤醒这里
    session.set_watch_notify(watch::WatchNotify {
        agent: agent.to_string(),
        open_id: open_id.to_string(),
    });
    if let Some(sid) = session.session_id() {
        write_dm_sid(agent, open_id, sid);
    }
    let degraded = session.sandbox_degraded();
    let hub = session.approvals();
    let mut map = state.dm_sessions.lock().expect("dm 锁中毒");
    let mut inserted = false;
    let dm = map
        .entry(key)
        .or_insert_with(|| {
            inserted = true;
            let steer = session.steer_handle();
            let activity = session.activity_handle();
            Arc::new(DmSession {
                session: Mutex::new(session),
                // v0.12.6 B：重启后恢复重启前排队未处理的用户消息
                pending: StdMutex::new(read_dm_pending_from(&dm_pending_path(agent, open_id))),
                steer_tx: StdMutex::new(steer),
                activity: StdMutex::new(activity),
                resume_count: StdMutex::new(0),
                hub: StdMutex::new(hub),
            })
        })
        .clone();
    drop(map);
    // v0.16.1：沙箱降级一次性提示（entry 只插一次 = 每进程每 DM 一次，重建不重发）
    if inserted && degraded {
        let c = client.clone();
        let oid = open_id.to_string();
        tokio::spawn(async move {
            let _ = c
                .send_text(
                    &oid,
                    "⚠️ 沙箱降级提示：本机 namespaces 不可用（userns 被拒），当前 rlimits-only 模式——需要授权的操作将直接拒绝，直至环境修复",
                )
                .await;
        });
    }
    Ok(dm)
}

/// 处理一条飞书 DM：白名单 → 文本校验 → 会话获取 → 排队/prompt → 回复
async fn handle_dm(
    state: Arc<WebState>,
    agent: String,
    cf: ChannelFeishu,
    client: Arc<FeishuClient>,
    dm: FeishuDm,
) {
    // a. DM 策略校验（deny_all/allow_all/allow_list/deny_list）
    if !feishu_allowed(&cf, &dm.open_id) {
        let _ = client
            .send_text(&dm.open_id, "（未授权：该机器人设置了访问限制）")
            .await;
        return;
    }
    // b. 非文本消息：文件/图片 → 下载落地到工作目录（v0.11.1 P0），
    //    合成 prompt 告知 agent；其他类型（语音/表情等）友好提示
    let prompt_text = if dm.msg_type == "file" || dm.msg_type == "image" {
        match receive_dm_file(&agent, &client, &dm).await {
            Ok(note) => note,
            Err(e) => {
                let _ = client.send_text(&dm.open_id, &e).await;
                return;
            }
        }
    } else if dm.text.trim().is_empty() {
        let _ = client
            .send_text(
                &dm.open_id,
                &format!("暂不支持该消息类型（{}），支持：文本/文件/图片", dm.msg_type),
            )
            .await;
        return;
    } else {
        dm.text.clone()
    };
    // b2. 斜杠命令（/model /new /status /help）：纯文本入口的控件，
    //     处理完直接回复，不进 prompt、不占会话；无会话时（首条 /help）也可用
    {
        let dm_sess0 = state
            .dm_sessions
            .lock()
            .expect("dm 锁中毒")
            .get(&dm_key(&agent, &dm.open_id))
            .cloned();
        if let Some(reply) = dm_slash_command(
            &state,
            &agent,
            dm_sess0.as_ref(),
            &client,
            &dm.open_id,
            &dm.text,
        )
        .await
        {
            let _ = client.send_text(&dm.open_id, &reply).await;
            return;
        }
    }
    // 收到确认：贴 Typing 表情（成功后回复完换 👍；失败记日志方便诊断权限缺失）
    // 内部续跑消息（v0.12.5）无真实 message_id，跳过表情
    if !dm.message_id.is_empty() {
        if let Err(e) = client.add_reaction(&dm.message_id, "Typing").await {
            eprintln!("[feishu] Typing 表情贴失败（检查 im:message.reaction:write 权限是否开通并重新发布）：{e}");
        }
    }
    // v0.15.0：用户真实消息进线 = 用户在场接手，清启动续跑 marker（计数归零）；
    // 内部合成消息（空 message_id 的续跑/后台任务唤醒通知）不清，保崩溃循环计数
    if !(dm.message_id.is_empty()
        && (dm.text == DM_RESUME_MSG || dm.text.starts_with("[系统通知]")))
    {
        clear_dm_resume_marker(&agent, &dm.open_id);
    }
    // c. 会话获取：每 (agent, open_id) 一个持久 AgentSession
    let dm_sess = match get_dm_session(&state, &agent, &dm.open_id, &client).await {
        Ok(d) => d,
        Err(e) => {
            let _ = client.send_text(&dm.open_id, &e).await;
            return;
        }
    };
    // g. prompt 在途 → steer 插话（对齐 Console 语义：在途消息=转向指令，
    //    打断当前流注入 [用户中途指令]）；通道满/关闭才回落排队 FIFO
    let mut guard = match dm_sess.session.try_lock() {
        Ok(g) => g,
        Err(_) => {
            // 忙碌状态必答（v0.12.4）：旁路应答先行（spawn 不阻塞入队路径，
            // 不写会话 JSONL、不进主上下文），原消息照常走 steer/排队
            {
                let activity = dm_sess
                    .activity
                    .lock()
                    .expect("activity 锁中毒")
                    .lock()
                    .expect("activity 锁中毒")
                    .clone();
                let queued = dm_sess.pending.lock().expect("排队锁中毒").len();
                let st2 = state.clone();
                let agent2 = agent.clone();
                let client2 = client.clone();
                let oid = dm.open_id.clone();
                let utext = dm.text.clone();
                tokio::spawn(async move {
                    dm_busy_reply(&st2, &agent2, &client2, &oid, &utext, activity, queued).await;
                });
            }
            if dm_sess
                .steer_tx
                .lock()
                .expect("steer 锁中毒")
                .try_send(dm.text.clone())
                .is_ok()
            {
                let _ = client
                    .send_text(&dm.open_id, "⚡ 已插入当前回复（转向中）")
                    .await;
                return;
            }
            // 队列入队/判满在锁内做完即放锁（std guard 不可跨 await）
            let full = {
                let mut q = dm_sess.pending.lock().expect("排队锁中毒");
                if q.len() >= DM_QUEUE_MAX {
                    true
                } else {
                    q.push_back((prompt_text.clone(), dm.message_id.clone()));
                    persist_dm_pending(&agent, &dm.open_id, &q); // v0.12.6 B：入队落盘
                    false
                }
            };
            if full {
                let _ = client.send_text(&dm.open_id, "（忙，请稍后再发）").await;
            }
            return;
        }
    };
    // d-f. 串行跑本 DM 的消息（含排队续发，同 spawn_prompt 的收尾续发语义）
    let mut item = (prompt_text, dm.message_id.clone());
    loop {
        let (text, mid) = &item;
        run_dm_prompt(&state, &agent, &cf, &client, &dm.open_id, mid, &mut guard, &dm_sess, text).await;
        // 收尾窗口落进来的 steer（本轮 run 没来得及消费）转为排队补投——用户消息绝不静默丢
        let stale = guard.take_stale_steers();
        if !stale.is_empty() {
            let mut q = dm_sess.pending.lock().expect("排队锁中毒");
            for x in stale {
                q.push_back((x, String::new()));
            }
            persist_dm_pending(&agent, &dm.open_id, &q); // v0.12.6 B：补投落盘
        }
        let next = {
            let mut q = dm_sess.pending.lock().expect("排队锁中毒");
            let n = q.pop_front();
            if n.is_some() {
                persist_dm_pending(&agent, &dm.open_id, &q); // v0.12.6 B：出队落盘
            }
            n
        };
        match next {
            Some(x) => item = x,
            None => break,
        }
    }
}

/// 真死保险丝的续跑投递（v0.12.5）：合成内部 FeishuDm 走 handle_dm 正常管线。
/// 盒装擦除 future 类型——handle_dm → run_dm_prompt →（续跑）→ handle_dm 的
/// 类型级递归会让 rustc 的 Send 推断走入死循环编不过，断点必须立在这里
fn dm_resume_fut(
    state: Arc<WebState>,
    agent: String,
    cf: ChannelFeishu,
    client: Arc<FeishuClient>,
    open_id: String,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        handle_dm(
            state,
            agent,
            cf,
            client,
            FeishuDm {
                open_id,
                message_id: String::new(), // 内部消息：无真实 message_id（跳过贴表情）
                text: DM_RESUME_MSG.to_string(),
                msg_type: "text".into(),
                resource_key: String::new(),
                file_name: String::new(),
            },
        )
        .await;
    })
}

/// 启动续跑判定（v0.15.0 纯函数）：需要续跑 = 排队未消费（触发 FIFO 消费）
/// 或会话尾部角色非 assistant（残缺回合：tool = 中断；user = 未开始/回复蒸发）。
/// 无会话指针/会话文件缺失（last_role None）且排队为空 = 干净，跳过
fn dm_needs_startup_resume(
    session_dir: &str,
    sid: Option<&str>,
    pending: &VecDeque<(String, String)>,
) -> bool {
    if !pending.is_empty() {
        return true;
    }
    let Some(sid) = sid else {
        return false;
    };
    matches!(
        Session::last_role_of(session_dir, sid).as_deref(),
        Some(role) if role != "assistant"
    )
}

/// 启动恢复扫描（v0.15.0 跨进程重启续跑）：通道首次 Connected 后对单个 active 档案调用。
/// 扫 {profile_dir}/dm/ 下全部有会话痕迹（{oid}.sid）或排队未消费（{oid}.pending 非空）
/// 的 oid，判定需要续跑 → marker 计数检查 → 提示用户 + spawn dm_resume_fut
/// （不阻塞启动；多 DM 并行无碍——各自独立 session）。续跑回合正常完成
/// （dm_resume_fut 返回即算）→ 清 marker；崩溃 → marker 留着计数递增。
/// 全程容错：单 DM 失败 eprintln 跳过，绝不阻塞其他 DM 与启动
fn startup_recover_dm(
    state: &Arc<WebState>,
    agent: &str,
    cf: &ChannelFeishu,
    client: &Arc<FeishuClient>,
) {
    let dm_dir = agents::profile_dir(agent).join("dm");
    let Ok(entries) = std::fs::read_dir(&dm_dir) else {
        return; // 无 dm 目录 = 该档案从未有过 DM，无事可干
    };
    let session_dir = agents::profile_dir(agent)
        .join("sessions")
        .to_string_lossy()
        .to_string();
    // 收集候选 oid：有过会话的 ∪ 排队非空的
    let mut oids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(oid) = name.strip_suffix(".sid") {
            oids.insert(oid.to_string());
        } else if let Some(oid) = name.strip_suffix(".pending") {
            if !read_dm_pending_from(&e.path()).is_empty() {
                oids.insert(oid.to_string());
            }
        }
    }
    for oid in oids {
        let pending = read_dm_pending_from(&dm_pending_path(agent, &oid));
        let sid = read_dm_sid(agent, &oid);
        if !dm_needs_startup_resume(&session_dir, sid.as_deref(), &pending) {
            continue; // 干净收尾
        }
        // 崩溃循环保护：marker 超限 → 挂起通知，不再自动续跑
        let count = read_dm_resume_marker(agent, &oid);
        if count >= DM_RESUME_MAX {
            let c = client.clone();
            tokio::spawn(async move {
                let _ = c
                    .send_text(&oid, "（自动恢复已达上限，等待你的指示）")
                    .await;
            });
            continue;
        }
        write_dm_resume_marker(agent, &oid, count + 1);
        let st2 = state.clone();
        let agent2 = agent.to_string();
        let cf2 = cf.clone();
        let client2 = client.clone();
        let oid2 = oid.clone();
        tokio::spawn(async move {
            // 先懒建会话（resume 指针）；失败记日志跳过，不打扰用户
            if let Err(e) = get_dm_session(&st2, &agent2, &oid2, &client2).await {
                eprintln!("[feishu] 启动续跑建会话失败（{agent2}/{oid2}）：{e}");
                return;
            }
            let _ = client2
                .send_text(&oid2, "（检测到上次会话未完成，正在自动恢复…）")
                .await;
            dm_resume_fut(st2, agent2.clone(), cf2, client2, oid2.clone()).await;
            // 续跑管线正常返回 = 回合完成 → 清 marker（崩溃则留着，下次启动计数递增）
            clear_dm_resume_marker(&agent2, &oid2);
        });
    }
}

/// 执行一条 DM prompt：事件转发到 Console（带 from_channel 标记）+ 按 show_process
/// 分档回传过程消息，完成后最终回复发回飞书（FeishuClient 自带 4000 字分片）
async fn run_dm_prompt(
    state: &Arc<WebState>,
    agent: &str,
    cf: &ChannelFeishu,
    client: &Arc<FeishuClient>,
    open_id: &str,
    message_id: &str,
    session: &mut AgentSession,
    dm_sess: &Arc<DmSession>,
    text: &str,
) {
    let mode = show_process_mode(&cf.show_process);
    // ① 流式卡片（Card Kit）：主区=最终回复 markdown 流式渲染，note=灰色小字思考流。
    //    建/发卡任一步失败 → 降级纯文本路径（主链路不受影响），日志留座
    //    v0.10.3：note 区两段生命——生成中=过程流，完成后=状态行（模型/token/缓存/费用）
    //    （none 档也建 note：生成中留空，收尾时变身状态行）
    let card_holder: Arc<tokio::sync::Mutex<Option<r2_core::channels::StreamingCard>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    match client.start_streaming_card(open_id, true).await {
        Ok(c) => *card_holder.lock().await = Some(c),
        Err(e) => eprintln!("[feishu] 流式卡片创建失败，降级纯文本：{e}"),
    }
    let has_card = card_holder.try_lock().map(|g| g.is_some()).unwrap_or(false);
    // 用量快照：UsageUpdate 在 Done 前发出，消费任务写入，收尾时读出拼状态行
    let usage_snap: Arc<StdMutex<Option<r2_core::types::UsageStats>>> =
        Arc::new(StdMutex::new(None));
    // ② 事件消费任务：转发 Console + 卡片流式更新（降级时走纯文本过程消息）
    let mut rx = session.subscribe();
    let etx = state.event_tx.clone();
    let client2 = client.clone();
    let oid = open_id.to_string();
    let agent2 = agent.to_string();
    let cards = card_holder.clone();
    let usnap = usage_snap.clone();
    let consumer = tokio::spawn(async move {
        let mut thinking_buf = String::new();
        let mut main_buf = String::new();
        loop {
            match rx.recv().await {
                Ok(evt) => {
                    // Console 实时可见飞书来的对话（含过程）
                    let _ = etx.send(json!({
                        "t": "event",
                        "evt": rpc::event_json(&evt),
                        "from_channel": "feishu",
                        "agent": agent2,
                    }));
                    let mut card_guard = cards.lock().await;
                    match &evt {
                        // 主区流式：助手文本增量实时上屏（打字机效果）
                        AgentEvent::MessageUpdate(s) => {
                            main_buf.push_str(s);
                            if let Some(c) = card_guard.as_mut() {
                                let _ = c.update_content(&main_buf).await;
                            }
                        }
                        // note 小字：full=思考流追加；compact=工具状态单行替换
                        AgentEvent::Thinking(t) if mode == ShowProcess::Full => {
                            thinking_buf.push_str(t);
                            if let Some(c) = card_guard.as_mut() {
                                // 显示层截尾（思考流可能很长，PUT 全量代价高）
                                let tail: String =
                                    thinking_buf.chars().rev().take(1200).collect::<Vec<_>>()
                                        .into_iter().rev().collect();
                                let _ = c.update_note(&tail).await;
                            } else if thinking_buf.chars().count() >= DM_THINKING_FLUSH_CHARS {
                                let chunk = std::mem::take(&mut thinking_buf);
                                let _ = client2.send_text(&oid, &format!("💭 {chunk}")).await;
                            }
                        }
                        AgentEvent::ToolCall { name, arguments }
                            if mode >= ShowProcess::Compact =>
                        {
                            if let Some(c) = card_guard.as_mut() {
                                if mode == ShowProcess::Compact {
                                    // 单行状态：当前在干嘛（实时替换，不刷屏）
                                    let _ = c.update_note(&tool_call_summary(name, arguments)).await;
                                } else {
                                    thinking_buf.push('\n');
                                    thinking_buf.push_str(&tool_call_summary(name, arguments));
                                    let tail: String =
                                        thinking_buf.chars().rev().take(1200).collect::<Vec<_>>()
                                            .into_iter().rev().collect();
                                    let _ = c.update_note(&tail).await;
                                }
                            } else {
                                let _ = client2
                                    .send_text(&oid, &tool_call_summary(name, arguments))
                                    .await;
                            }
                        }
                        AgentEvent::UsageUpdate(u) => {
                            *usnap.lock().unwrap() = Some(u.clone());
                        }
                        // 🔐 授权请求（v0.16.1 批2）：发授权卡，用户回 /approve /deny 应答
                        AgentEvent::ApprovalRequest { id, command, reason } => {
                            let _ = client2
                                .send_text(&oid, &approval_card_text(*id, command, reason))
                                .await;
                        }
                        // ⚡ 插话反馈：note 区瞬时提示（finalize 时被状态行替换）
                        AgentEvent::Steered(_) => {
                            if let Some(c) = card_guard.as_mut() {
                                let _ = c.update_note("⚡ 收到用户中途指令，转向中…").await;
                            }
                        }
                        AgentEvent::Done { .. } => {
                            // 收尾：flush 残余思考流（降级路径）后退出
                            if mode == ShowProcess::Full && !thinking_buf.is_empty() {
                                if card_guard.is_none() {
                                    let chunk = std::mem::take(&mut thinking_buf);
                                    let _ = client2.send_text(&oid, &format!("💭 {chunk}")).await;
                                }
                            }
                            break;
                        }
                        AgentEvent::Error(_) => break,
                        _ => {}
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    // ③ prompt 主体：活性驱动 deadline + none 档心跳 + 深度心跳（select 循环，心跳不打断 prompt）
    // v0.12.5：固定墙钟改为活性驱动——有新事件 deadline 自动续命，忙=永生；
    // 连续 DM_IDLE_KILL_SECS 零事件才掐（120s 心跳分支保证至少每 2 分钟重检一次探针）
    let mut kill = IdleDeadline::new();
    // 探针句柄在 prompt 持锁前取出（Arc 克隆，之后旁路读取不碰 session 锁）
    let last_event = session.last_event_handle();
    let activity_probe = session.activity_handle();
    let prompt_started = std::time::Instant::now();
    let mut deep = DeepHeartbeat::new();
    let mut prompt_fut = Box::pin(session.prompt(text));
    let timed_out;
    let result = loop {
        // 有新事件 → 深度心跳计数归零、重排 300s；deadline 推移续命（每轮 select 前检查）
        let evt = *last_event.lock().expect("事件探针锁中毒");
        deep.on_event(evt);
        kill.on_event(evt);
        tokio::select! {
            r = &mut prompt_fut => {
                timed_out = false;
                break r;
            }
            _ = tokio::time::sleep_until(kill.deadline) => {
                timed_out = true;
                break Ok(String::new());
            }
            // 深度心跳（v0.12.4）：300s 无任何新输出 → 带命令信息汇报，
            // 单段静默期最多 3 次；不限模式（卡片显示内容、文本是提醒，可共存）
            _ = tokio::time::sleep_until(deep.next_at), if !deep.exhausted() => {
                let silent_secs = deep
                    .last_seen
                    .unwrap_or(prompt_started)
                    .elapsed()
                    .as_secs();
                let act = activity_probe.lock().expect("activity 锁中毒").clone();
                let _ = client
                    .send_text(open_id, &deep_heartbeat_msg(act.as_ref(), silent_secs))
                    .await;
                deep.fired();
            }
            _ = tokio::time::sleep(Duration::from_secs(DM_HEARTBEAT_SECS)) => {
                // none 档且无卡片时防"假死"；有卡片时主区/note 自带活性
                if mode == ShowProcess::None && !has_card {
                    let _ = client.send_text(open_id, "⏳ 仍在处理中…").await;
                }
            }
        }
    };
    if !timed_out {
        // 等消费任务收尾（flush 残余思考流）；Done/Error 后它自行退出
        let _ = tokio::time::timeout(Duration::from_secs(2), consumer).await;
    } else {
        consumer.abort();
        // 掐断补写（INCIDENT-20261007-ODIN P0-1）：prompt_fut 被 drop 后在途
        // 工具结果蒸发，上下文挂着无结果的 tool_calls → 下轮请求协议残废。
        // 先 drop 归还 session 可变借用，再补写合成 tool_result 保协议完整
        drop(prompt_fut);
        let patched = session.interrupt_pending_tools();
        if patched > 0 {
            eprintln!("[feishu] DM 超时掐断：已补写 {patched} 条合成 tool_result");
        }
    }
    // 真死保险丝（v0.12.5）：掐断 → 触发续跑前计数 +1（达上限则挂起）；
    // 回合正常完成（非掐断）→ 计数清零
    let will_resume = if timed_out {
        let mut c = dm_sess.resume_count.lock().expect("续跑计数锁中毒");
        if should_auto_resume(*c) {
            *c += 1;
            true
        } else {
            false
        }
    } else {
        *dm_sess.resume_count.lock().expect("续跑计数锁中毒") = 0;
        false
    };
    // 掐断通知文案：准备续跑与挂起两种口径（挂起时不谎称"自动恢复"）
    let timeout_msg = if will_resume {
        format!("（{DM_IDLE_KILL_SECS} 秒无响应已中断，正在尝试自动恢复…）")
    } else {
        format!("（{DM_IDLE_KILL_SECS} 秒无响应已中断）")
    };
    // ④ 收尾：卡片路径 finalize（主区定格最终回复 + note 变身状态行 + 关流式）；降级路径纯文本
    let succeeded = !timed_out && result.is_ok();
    // 状态行：模型/token/缓存命中/费用（estimate_cost 与 Console 顶栏同源）
    let model_name = state.config.lock().expect("config 锁中毒").current_model().to_string();
    let usage_now = usage_snap.lock().unwrap().clone();
    let status_line = match &usage_now {
        Some(u) => {
            let cache_pct = if u.input_tokens > 0 {
                u.cached_tokens * 100 / u.input_tokens
            } else {
                0
            };
            let cost = r2_core::models::estimate_cost(&model_name, u)
                .map(|c| format!(" · ≈¥{c:.2}"))
                .unwrap_or_default();
            format!(
                "🤖 {model_name} · ↑{} ↓{} tok · 💾 cache {cache_pct}%{cost}",
                fmt_tok(u.input_tokens),
                fmt_tok(u.output_tokens)
            )
        }
        None => format!("🤖 {model_name}"),
    };
    let card_opt = card_holder.lock().await.take();
    if let Some(mut c) = card_opt {
        if timed_out {
            // finalize 失败不静默吞：降级 send_text（带重试一次），用户必须收到收尾通知
            if let Err(e) = c.finalize(&timeout_msg, Some(status_line.as_str())).await {
                eprintln!("[feishu] 超时卡片收尾失败，降级文本通知：{e}");
                if let Err(e2) = client.send_text(open_id, &timeout_msg).await {
                    eprintln!("[feishu] 超时通知降级发送失败，重试一次：{e2}");
                    let _ = client.send_text(open_id, &timeout_msg).await;
                }
            }
        } else {
            match &result {
                Ok(reply) => {
                    if let Err(e) = c.finalize(reply, Some(status_line.as_str())).await {
                        eprintln!("[feishu] 卡片收尾失败，改发文本：{e}");
                        let _ = client.send_text(open_id, reply).await;
                    }
                }
                Err(e) => {
                    let brief: String = e.chars().take(200).collect();
                    let _ = c
                        .finalize(&format!("（出错：{brief}）"), Some(status_line.as_str()))
                        .await;
                }
            }
        }
    } else if timed_out {
        let _ = client.send_text(open_id, &timeout_msg).await;
    } else {
        match result {
            Ok(reply) => {
                let _ = client.send_text(open_id, &reply).await;
            }
            Err(e) => {
                let brief: String = e.chars().take(200).collect();
                let _ = client.send_text(open_id, &format!("（出错：{brief}）")).await;
            }
        }
    }
    // 成功完成贴 👍（换掉收到时的 Typing；失败记日志方便诊断权限缺失）
    // （result 在上方 match 已部分 move，成功标志提前存）
    if succeeded && !message_id.is_empty() {
        if let Err(e) = client.add_reaction(message_id, "THUMBSUP").await {
            eprintln!("[feishu] 👍 表情贴失败：{e}");
        }
    }
    // 真死保险丝（v0.12.5）：掐断通知发出后，未达上限 → 5s 后投递内部续跑消息
    // （走 handle_dm 正常管线：抢锁/steer/排队/卡片/deadline 全复用，与用户消息
    //   同路径先到先得，绝不并发两个 prompt）；达上限 → 挂起等用户
    if timed_out {
        if will_resume {
            let st2 = state.clone();
            let agent2 = agent.to_string();
            let cf2 = cf.clone();
            let client2 = client.clone();
            let oid = open_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(DM_RESUME_DELAY_SECS)).await;
                dm_resume_fut(st2, agent2, cf2, client2, oid).await;
            });
        } else {
            let _ = client
                .send_text(open_id, "⚠️ 该任务多次无响应已挂起，回复任意内容可继续。")
                .await;
        }
    }
}

/// 通道自检：用档案配置起临时 client 连一次，等首个 Connected/Failed（≤10s）后立即停掉
async fn test_feishu_channel(agent: &str) -> (bool, String) {
    let Some(p) = agents::load_profile(agent) else {
        return (false, format!("agent 不存在：{agent}"));
    };
    let cf = &p.channel_feishu;
    if cf.app_id.is_empty() || cf.app_secret.is_empty() {
        return (false, "app_id/app_secret 未配置".into());
    }
    let client = FeishuClient::new(FeishuConfig {
        app_id: cf.app_id.clone(),
        app_secret: cf.app_secret.clone(),
        domain: String::new(),
    });
    let (tx, mut rx) = mpsc::channel::<ChannelStatus>(8);
    client.start(
        Box::new(|_| {}),
        Box::new(move |st| {
            let _ = tx.try_send(st);
        }),
    );
    let verdict = tokio::time::timeout(Duration::from_secs(CHANNEL_TEST_TIMEOUT_SECS), async {
        while let Some(st) = rx.recv().await {
            match st {
                ChannelStatus::Connected => return (true, "连接成功".to_string()),
                ChannelStatus::Failed(e) => return (false, e),
                _ => {} // Connecting/Reconnecting 继续等
            }
        }
        (false, "连接提前结束".to_string())
    })
    .await
    .unwrap_or_else(|_| (false, "10 秒内未连上（超时）".to_string()));
    client.stop();
    verdict
}

// ---------- 群聊调度引擎（v0.9.1 会议室） ----------
//
// 一个群 = {session_dir}/group-<uuid>/（group.json + stream.jsonl，r2_core::groups 地基）。
// 调度器 run_group_turn 是 tokio 后台任务：轮流为每个成员开独立临时 AgentSession 发言，
// 事件逐条 append 到 stream 并实时广播；pause/stop 经 group.json 状态快照对比 + JoinHandle::abort 生效。

/// 群上下文带入最近事件条数
const GROUP_CTX_EVENTS: usize = 40;
/// 群上下文字符上限（防 prompt 爆炸）
const GROUP_CTX_CHARS: usize = 12_000;
/// 每位成员发言间隔（给前端渲染喘息）
const GROUP_TURN_GAP_MS: u64 = 300;
/// 连续失败上限：达到后自动 paused
const GROUP_MAX_FAIL_STREAK: u32 = 3;
/// 单轮发言超时（秒）
const GROUP_TURN_TIMEOUT_SECS: u64 = 300;

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 群 sid 合法性：group-<uuid> 形态，防路径穿越
fn valid_group_sid(sid: &str) -> bool {
    sid.strip_prefix("group-")
        .map(|rest| !rest.is_empty() && valid_name(rest))
        .unwrap_or(false)
}

/// 群目录：{session_dir}/group-<uuid>
fn group_dir_path(session_dir: &str, sid: &str) -> PathBuf {
    Path::new(session_dir).join(sid)
}

/// 建群：自动含 owner（main=人），目录落为 group-<uuid>，stream 首条 StateChange idle。
/// 返回 (sid, config)。成员必须是已存在的 agent 分身。
fn do_group_create(
    session_dir: &str,
    title: &str,
    members: &[(String, String)],
) -> Result<(String, groups::GroupConfig), String> {
    if title.trim().is_empty() {
        return Err("ERROR: 群标题不能为空".into());
    }
    if members.is_empty() {
        return Err("ERROR: 至少 1 个 agent 分身".into());
    }
    let mut list: Vec<(&str, &str)> = vec![(MAIN, "小JOE（主Agent）")];
    for (n, d) in members {
        if n == MAIN {
            return Err("ERROR: main（主Agent）由系统自动加入，无需指定".into());
        }
        if agents::load_profile(n).is_none() {
            return Err(format!("ERROR: agent 不存在：{n}"));
        }
        list.push((n, d));
    }
    let root = Path::new(session_dir);
    std::fs::create_dir_all(root).map_err(|e| format!("ERROR: 创建会话目录失败：{e}"))?;
    let g = groups::create_group(root, title, &list)?;
    let sid = format!("group-{}", g.id);
    std::fs::rename(groups::group_dir(root, &g.id), root.join(&sid))
        .map_err(|e| format!("ERROR: 群目录改名失败：{e}"))?;
    let dir = root.join(&sid);
    groups::append_event(
        &dir,
        &GroupEvent::StateChange {
            from_state: "idle".into(),
            to_state: "idle".into(),
            ts: now_ts(),
        },
    )?;
    Ok((sid, g))
}

/// 群条目注入会话列表：group-<id> 目录 → kind:"group"
fn group_entries(session_dir: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let dir = Path::new(session_dir);
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("group-") {
                continue;
            }
            let Some(g) = groups::load_group(&path) else {
                continue;
            };
            out.push(json!({
                "id": name,
                "title": g.title,
                "kind": "group",
                "members_count": g.members.len(),
                "state": g.state,
                "round": g.round,
                "used_tokens": g.used_tokens,
                "preview": g.title,
                "last_ts": g.created_ts,
            }));
        }
    }
    out
}

/// 普通会话 + 群条目合并列表
fn sessions_with_groups(session_dir: &str) -> Vec<Value> {
    let mut list: Vec<Value> = session::list_sessions(session_dir)
        .unwrap_or_default()
        .iter()
        .map(summary_json)
        .collect();
    list.extend(group_entries(session_dir));
    // 群与普通会话按最近活动混排（新→旧）：刚聊过的群排最前，
    // 不再被埋在 256 个普通会话后面（8/23 大Joe 实测病灶：群在列表里消失）
    list.sort_by_key(|v| {
        std::cmp::Reverse(v.get("last_ts").and_then(|x| x.as_u64()).unwrap_or(0))
    });
    list
}

/// 广播一条群事件（前端实时渲染）
fn broadcast_group_event(state: &WebState, sid: &str, event: &GroupEvent) {
    let _ = state
        .event_tx
        .send(json!({"t": "group_event", "id": sid, "event": event}));
}

/// 广播群档案快照（speaking/round/token 账等变化）
fn broadcast_group_state(state: &WebState, sid: &str, g: &groups::GroupConfig) {
    let _ = state
        .event_tx
        .send(json!({"t": "group_state", "id": sid, "group": g}));
}

/// append 事件并广播
fn append_and_broadcast(state: &WebState, sid: &str, dir: &Path, event: &GroupEvent) -> Result<(), String> {
    groups::append_event(dir, event)?;
    broadcast_group_event(state, sid, event);
    Ok(())
}

/// set_state 后广播其内部追加的 StateChange（stream 末条）
fn broadcast_last_event(state: &WebState, sid: &str, dir: &Path) {
    if let Some(ev) = groups::read_stream(dir).last().cloned() {
        broadcast_group_event(state, sid, &ev);
    }
}

/// 文本里的 @成员名（只认群成员里的分身，人 main 不参与被点名）
fn parse_mentions(text: &str, g: &groups::GroupConfig) -> Vec<String> {
    // main（主Agent）也是同事，可被 @ 点名；人=user 不在成员表，天然不可被点
    let mut names: Vec<&str> = g.members.iter().map(|m| m.name.as_str()).collect();
    // 最长匹配优先，防前缀误伤（@cfo2 不被 @cfo 吃掉）
    names.sort_by(|a, b| b.len().cmp(&a.len()));
    let mut out: Vec<String> = Vec::new();
    for n in names {
        if text.contains(&format!("@{n}")) && !out.iter().any(|x| x == n) {
            out.push(n.to_string());
        }
    }
    out
}

/// 收敛信号
fn has_done(text: &str) -> bool {
    text.contains("[DONE]")
}

/// 解析 lead 派卡指令：[DELEGATE @成员名 任务描述] → (成员名, 任务)
fn parse_delegate(text: &str) -> Option<(String, String)> {
    let start = text.find("[DELEGATE")?;
    let inner = &text[start + "[DELEGATE".len()..];
    let end = inner.find(']')?;
    let inner = inner[..end].trim().strip_prefix('@')?.trim();
    let mut it = inner.splitn(2, char::is_whitespace);
    let to = it.next()?.to_string();
    let task = it.next().unwrap_or("").trim().to_string();
    if to.is_empty() || task.is_empty() {
        return None;
    }
    Some((to, task))
}

/// 与 next_speaker 同构的有效轮序（lead 挪队尾）
fn effective_turn_order(g: &groups::GroupConfig) -> Vec<String> {
    let mut order = g.settings.turn_order.clone();
    if let Some(lead) = g
        .members
        .iter()
        .find(|m| m.role == "lead")
        .map(|m| m.name.clone())
    {
        if let Some(pos) = order.iter().position(|n| *n == lead) {
            let l = order.remove(pos);
            order.push(l);
        }
    }
    order
}

/// 点名跳序：返回应写入 speaking 的值，使下一次 next_speaker(g, Some(main)) 命中 target
fn speaking_to_force_next(g: &groups::GroupConfig, target: &str) -> Option<String> {
    let order = effective_turn_order(g);
    let pos = order.iter().position(|n| n == target)?;
    if order.len() < 2 {
        return None;
    }
    Some(order[(pos + order.len() - 1) % order.len()].clone())
}

/// 单事件文本化（群上下文用）
fn event_text(e: &GroupEvent) -> String {
    match e {
        // 过程事件是给人看的可观测数据，不进 LLM 群上下文（防膨胀）；
        // 空串在 stream_context 拼接时破过滤掉
        GroupEvent::MemberActivity { .. } => String::new(),
        GroupEvent::Message { from, text, .. } => format!("{from}: {text}"),
        GroupEvent::Mention {
            from,
            text,
            mentions,
            ..
        } => format!("{from}: {text}（@{}）", mentions.join(" ")),
        GroupEvent::Subtask {
            from,
            to,
            prompt,
            state,
            ..
        } => format!("[{from} → {to}] 子任务（{state}）：{prompt}"),
        GroupEvent::Summary { text, .. } => format!("[小结] {text}"),
        GroupEvent::StateChange {
            from_state,
            to_state,
            ..
        } => format!("[状态] {from_state} → {to_state}"),
        GroupEvent::Error { text, .. } => format!("[错误] {text}"),
    }
}

/// 群上下文：最近 max_events 条、max_chars 字符上限（从头部截断保最近）
fn stream_context(dir: &Path, max_events: usize, max_chars: usize) -> String {
    let events = groups::read_stream(dir);
    // 过程事件（思考/工具）不进上下文：结论已沉淀在 Message/Summary 里
    let events: Vec<&GroupEvent> = events
        .iter()
        .filter(|e| !matches!(e, GroupEvent::MemberActivity { .. }))
        .collect();
    let start = events.len().saturating_sub(max_events);
    let s = events[start..].iter().map(|e| event_text(e)).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
    if s.chars().count() <= max_chars {
        return s;
    }
    let kept: String = {
        let mut v: Vec<char> = s.chars().rev().take(max_chars).collect();
        v.reverse();
        v.into_iter().collect()
    };
    format!("……（前文省略）\n{kept}")
}

/// 组装成员发言 prompt（纯函数，便于测试）
fn build_member_prompt(g: &groups::GroupConfig, dir: &Path, name: &str) -> String {
    let roster = g
        .members
        .iter()
        .map(|m| {
            let disp = if m.display_name.is_empty() {
                m.name.clone()
            } else {
                m.display_name.clone()
            };
            format!("- {}（{}，{}）", m.name, disp, m.role)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let lead = g
        .members
        .iter()
        .find(|m| m.role == "lead")
        .map(|m| m.name.clone())
        .unwrap_or_else(|| "无".to_string());
    let is_lead = g.members.iter().any(|m| m.name == name && m.role == "lead");
    let topic = g
        .task
        .as_ref()
        .map(|t| t.topic.clone())
        .unwrap_or_else(|| "自由讨论".to_string());
    let budget_left = g.settings.budget_tokens.saturating_sub(g.used_tokens);
    let ctx = stream_context(dir, GROUP_CTX_EVENTS, GROUP_CTX_CHARS);
    format!(
        "你正在参加群聊「{title}」，你的身份是成员 {name}{lead_note}。\n\n\
         【群成员】\n{roster}\n\n\
         【当前 lead】{lead}\n\
         【主题】{topic}\n\
         【进度】第 {round}/{max_rounds} 轮，剩余 token 预算约 {budget_left}\n\n\
         【最近讨论记录】\n{ctx}\n\n\
         【规则】\n\
         1. 你是群聊中的 {name}，接续上下文讨论，不要重复别人说过的话。\n\
         2. 可以 @成员名 点名追问（被点名者将优先发言）。\n\
         3. 认为讨论已收敛时，在回复末尾单独输出 [DONE]。\n\
         4. 如果你是 lead：先做规划，可用 [DELEGATE @成员名 任务描述] 派卡（需人批准后执行）。\n\
         5. 回复控制在 300 字以内，直接说内容，不要客套。",
        title = g.title,
        name = name,
        lead_note = if is_lead { "（lead）" } else { "" },
        round = g.round + 1,
        max_rounds = g.settings.max_rounds,
    )
}

/// 小结 prompt（main persona 读全流收敛）
fn build_summary_prompt(g: &groups::GroupConfig, dir: &Path) -> String {
    let ctx = stream_context(dir, GROUP_CTX_EVENTS, GROUP_CTX_CHARS);
    format!(
        "以下是群聊「{title}」（主题：{topic}）的讨论记录：\n\n{ctx}\n\n\
         请输出不超过 300 字的小结：达成的结论、未决分歧、后续行动。直接给小结正文。",
        title = g.title,
        topic = g
            .task
            .as_ref()
            .map(|t| t.topic.clone())
            .unwrap_or_else(|| "自由讨论".to_string()),
    )
}

/// token 记账（落盘）；返回 false = 超预算
fn group_add_tokens(dir: &Path, n: u64) -> bool {
    let Some(mut g) = groups::load_group(dir) else {
        return true;
    };
    let ok = groups::add_tokens(&mut g, n);
    let _ = groups::save_group(dir, &g);
    ok
}

/// 预算耗尽：paused + Error 事件
fn group_pause_budget(state: &WebState, sid: &str, dir: &Path) {
    if let Ok(g) = groups::set_state(dir, "paused") {
        broadcast_last_event(state, sid, dir);
        broadcast_group_state(state, sid, &g);
    }
    let _ = append_and_broadcast(state, sid, dir, &GroupEvent::error("预算耗尽，等待续期"));
}

/// 失败记账：append Error；连续失败达上限 → paused，返回 true = 调度器应退出
fn group_note_failure(state: &WebState, sid: &str, dir: &Path, streak: u32, err: &str) -> bool {
    let _ = append_and_broadcast(state, sid, dir, &GroupEvent::error(err));
    if streak < GROUP_MAX_FAIL_STREAK {
        return false;
    }
    if let Ok(g) = groups::set_state(dir, "paused") {
        broadcast_last_event(state, sid, dir);
        broadcast_group_state(state, sid, &g);
    }
    let _ = append_and_broadcast(
        state,
        sid,
        dir,
        &GroupEvent::error("连续 3 次模型调用失败，群已自动暂停"),
    );
    true
}

/// 成员过程事件转发：AgentSession 事件流 → MemberActivity（全量存档 + 实时广播）。
/// thinking 增量逐条转发（前端合并渲染，回放同样合并）；工具调用/结果带完整参数与输出。
/// 挂在会话生命周期上，会话 drop 后自动退出；返回 JoinHandle 供调用方在轮次结束时 abort。
fn spawn_activity_forward(
    state: &Arc<WebState>,
    sid: &str,
    dir: &Path,
    from: &str,
    session: &AgentSession,
) -> tokio::task::JoinHandle<()> {
    let mut rx = session.subscribe();
    let state = state.clone();
    let sid = sid.to_string();
    let dir = dir.to_path_buf();
    let from = from.to_string();
    tokio::spawn(async move {
        while let Ok(e) = rx.recv().await {
            let ev = match e {
                r2_core::AgentEvent::Thinking(t) => {
                    GroupEvent::member_activity(&from, "thinking", &t)
                }
                r2_core::AgentEvent::ToolCall { name, arguments } => {
                    let payload =
                        serde_json::json!({"name": name, "arguments": arguments}).to_string();
                    GroupEvent::member_activity(&from, "tool_call", &payload)
                }
                r2_core::AgentEvent::ToolResult { name, output } => {
                    let payload =
                        serde_json::json!({"name": name, "output": output}).to_string();
                    GroupEvent::member_activity(&from, "tool_result", &payload)
                }
                _ => continue,
            };
            let _ = append_and_broadcast(&state, &sid, &dir, &ev);
        }
    })
}

/// 收敛：main persona 读全流生成 Summary → state summarized
async fn run_group_summary(state: &Arc<WebState>, sid: &str) {
    let dir = group_dir_path(&state.session_dir, sid);
    let Some(g) = groups::load_group(&dir) else {
        return;
    };
    let mut cfg = state.config.lock().expect("config 锁中毒").clone();
    apply_persona(MAIN, &mut cfg);
    // 小结轮同样写入群 turns/（不污染主会话列表）
    cfg.session.dir = dir.join("turns").to_string_lossy().to_string();
    let _ = std::fs::create_dir_all(&cfg.session.dir);
    let prompt = build_summary_prompt(&g, &dir);
    let outcome = match AgentSession::new(cfg) {
        Ok(mut s) => {
            // 小结轮过程同样全量可观测（from=main）
            let fwd = spawn_activity_forward(state, sid, &dir, MAIN, &s);
            let r = tokio::time::timeout(
                std::time::Duration::from_secs(GROUP_TURN_TIMEOUT_SECS),
                s.prompt(&prompt),
            )
            .await;
            fwd.abort();
            match r {
                Ok(Ok(text)) => Some(text),
                Ok(Err(e)) => {
                    let _ = append_and_broadcast(state, sid, &dir, &GroupEvent::error(&format!("小结生成失败：{e}")));
                    None
                }
                Err(_) => {
                    let _ = append_and_broadcast(state, sid, &dir, &GroupEvent::error("小结生成超时"));
                    None
                }
            }
        }
        Err(e) => {
            let _ = append_and_broadcast(state, sid, &dir, &GroupEvent::error(&format!("小结会话创建失败：{e}")));
            None
        }
    };
    if let Some(text) = outcome {
        let _ = append_and_broadcast(state, sid, &dir, &GroupEvent::summary(&text));
    }
    if let Ok(g2) = groups::set_state(&dir, "summarized") {
        broadcast_last_event(state, sid, &dir);
        broadcast_group_state(state, sid, &g2);
    }
    broadcast_sessions(state);
}

/// 群调度器主循环（tokio 后台任务；seq 用于退出清理防误删新一代任务）
async fn run_group_turn(state: Arc<WebState>, sid: String, seq: u64) {
    let dir = group_dir_path(&state.session_dir, &sid);
    let mut fail_streak: u32 = 0;
    // 本轮已发言的分身集合：全员覆盖 = 一轮结束
    let mut round_speakers: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        // 每步对比 group.json 实时状态：pause/stop 立即生效
        let Some(mut g) = groups::load_group(&dir) else {
            break;
        };
        if g.state != "discussing" {
            break;
        }
        // main（主Agent）也是群里的同事：与分身一起轮流发言（人=user 只经输入框插话）
        let name = match groups::next_speaker(&g, None) {
            Some(n) => n,
            None => {
                // speaking 占住唯一候选 → 清 speaking 重取一次
                g.speaking = None;
                let _ = groups::save_group(&dir, &g);
                match groups::next_speaker(&g, None) {
                    Some(n) => n,
                    None => break,
                }
            }
        };
        g.speaking = Some(name.clone());
        let _ = groups::save_group(&dir, &g);
        broadcast_group_state(&state, &sid, &g);

        // 独立临时 AgentSession（不碰前台 state.agent 槽位），成员自己的 persona/work_dir
        let mut cfg = state.config.lock().expect("config 锁中毒").clone();
        apply_persona(&name, &mut cfg);
        // 群轮次会话写入群目录 turns/：不污染主会话列表，也留每轮原始记录可审计
        cfg.session.dir = dir.join("turns").to_string_lossy().to_string();
        let _ = std::fs::create_dir_all(&cfg.session.dir);
        let prompt = build_member_prompt(&g, &dir, &name);
        let mut session = match AgentSession::new(cfg) {
            Ok(s) => s,
            Err(e) => {
                fail_streak += 1;
                if group_note_failure(&state, &sid, &dir, fail_streak, &format!("成员 {name} 会话创建失败：{e}")) {
                    break;
                }
                continue;
            }
        };
        // usage 捕获（UsageUpdate 在 Done 前发出，会话级累计；本会话只跑一轮，直接取值）
        // 过程事件捕获（全量存档）：思考/工具调用/结果 → MemberActivity 进 stream.jsonl + 实时广播
        let usage = Arc::new(StdMutex::new(r2_core::types::UsageStats::default()));
        let usage2 = usage.clone();
        let mut rx = session.subscribe();
        let fwd = spawn_activity_forward(&state, &sid, &dir, &name, &session);
        let cap = tokio::spawn(async move {
            while let Ok(e) = rx.recv().await {
                if let r2_core::AgentEvent::UsageUpdate(u) = e {
                    *usage2.lock().expect("usage 锁中毒") = u;
                }
            }
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(GROUP_TURN_TIMEOUT_SECS),
            session.prompt(&prompt),
        )
        .await;
        cap.abort();
        fwd.abort();

        let text = match result {
            Ok(Ok(text)) => text,
            Ok(Err(e)) => {
                fail_streak += 1;
                if group_note_failure(&state, &sid, &dir, fail_streak, &format!("成员 {name} 发言失败：{e}")) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(GROUP_TURN_GAP_MS)).await;
                continue;
            }
            Err(_) => {
                fail_streak += 1;
                if group_note_failure(&state, &sid, &dir, fail_streak, &format!("成员 {name} 发言超时")) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(GROUP_TURN_GAP_MS)).await;
                continue;
            }
        };
        fail_streak = 0;

        // 发言入流（@点名 → Mention 事件）
        let mentions = parse_mentions(&text, &g);
        let ev = if mentions.is_empty() {
            GroupEvent::message(&name, &text)
        } else {
            GroupEvent::mention(&name, &text, mentions.clone())
        };
        let _ = append_and_broadcast(&state, &sid, &dir, &ev);

        // lead 派卡指令 → Subtask pending（前端审批卡；批准走 group_subtask_approve）
        if let Some((to, task)) = parse_delegate(&text) {
            if g.members.iter().any(|m| m.name == to) {
                let _ = append_and_broadcast(
                    &state,
                    &sid,
                    &dir,
                    &GroupEvent::Subtask {
                        from: name.clone(),
                        to,
                        prompt: task,
                        ts: now_ts(),
                        state: "pending".into(),
                    },
                );
            }
        }

        // 点名跳序：被 @ 者优先下一位
        if let Some(target) = mentions.first() {
            if *target != name {
                if let Some(mut g3) = groups::load_group(&dir) {
                    if let Some(sp) = speaking_to_force_next(&g3, target) {
                        g3.speaking = Some(sp);
                        let _ = groups::save_group(&dir, &g3);
                    }
                }
            }
        }

        // token 记账：usage 优先，无则按字符数/4 估算（prompt + 回复）
        let u = usage.lock().expect("usage 锁中毒").clone();
        let tokens = if u.input_tokens + u.output_tokens > 0 {
            u.input_tokens + u.output_tokens
        } else {
            (prompt.chars().count() + text.chars().count()) as u64 / 4
        };
        if !group_add_tokens(&dir, tokens) {
            group_pause_budget(&state, &sid, &dir);
            break;
        }

        // 轮次推进：全员（含 main 主Agent）都发过言 = 一轮结束
        let member_count = g.members.len();
        round_speakers.insert(name.clone());
        if round_speakers.len() >= member_count {
            round_speakers.clear();
            if let Some(mut g4) = groups::load_group(&dir) {
                g4.round += 1;
                let _ = groups::save_group(&dir, &g4);
                broadcast_group_state(&state, &sid, &g4);
                if g4.round + 1 > g4.settings.max_rounds {
                    run_group_summary(&state, &sid).await;
                    break;
                }
            }
        }

        // [DONE] 收敛
        if has_done(&text) {
            run_group_summary(&state, &sid).await;
            break;
        }

        tokio::time::sleep(std::time::Duration::from_millis(GROUP_TURN_GAP_MS)).await;
    }
    // 退出清理：只删自己这一代（pause/stop 已 abort 并移除时跳过；新一代已占位时不误删）
    let mut map = state.group_running.lock().expect("群任务锁中毒");
    if map.get(&sid).map(|(s, _)| *s == seq).unwrap_or(false) {
        map.remove(&sid);
    }
}

/// 启动群调度器：同群重复启动拒绝（任务还活着时）
fn start_group_scheduler(state: &Arc<WebState>, sid: &str) -> bool {
    let mut map = state.group_running.lock().expect("群任务锁中毒");
    if let Some((_, h)) = map.get(sid) {
        if !h.is_finished() {
            return false;
        }
    }
    let seq = {
        let mut s = state.group_seq.lock().expect("群世代锁中毒");
        *s += 1;
        *s
    };
    let st = state.clone();
    let id = sid.to_string();
    let handle = tokio::spawn(async move { run_group_turn(st, id, seq).await });
    map.insert(sid.to_string(), (seq, handle));
    true
}

/// 中止群调度器（pause/stop 路径；只用 JoinHandle::abort，不碰 OS 信号）
fn abort_group_scheduler(state: &WebState, sid: &str) {
    if let Some((_, h)) = state.group_running.lock().expect("群任务锁中毒").remove(sid) {
        h.abort();
    }
}

/// 群 sid → 目录（校验 + 存在性）
fn resolve_group_dir(state: &WebState, sid: &str) -> Result<PathBuf, String> {
    if !valid_group_sid(sid) {
        return Err("ERROR: 非法群 id".into());
    }
    let dir = group_dir_path(&state.session_dir, sid);
    if groups::load_group(&dir).is_none() {
        return Err(format!("ERROR: 群不存在：{sid}"));
    }
    Ok(dir)
}

/// 批准 lead 的子任务：置 approved → 被执行成员独立会话跑 → 结果回群
async fn run_group_subtask(state: Arc<WebState>, sid: String, to: String, prompt: String) {
    let dir = group_dir_path(&state.session_dir, &sid);
    let Some(g) = groups::load_group(&dir) else {
        return;
    };
    let mut cfg = state.config.lock().expect("config 锁中毒").clone();
    apply_persona(&to, &mut cfg);
    // 子任务执行轮写入群 turns/
    cfg.session.dir = dir.join("turns").to_string_lossy().to_string();
    let _ = std::fs::create_dir_all(&cfg.session.dir);
    let full = format!(
        "你在群聊「{title}」中被委任子任务：\n{prompt}\n\n最近群上下文：\n{ctx}\n\n\
         请执行该任务并给出结果汇报（300 字以内）。",
        title = g.title,
        ctx = stream_context(&dir, GROUP_CTX_EVENTS, GROUP_CTX_CHARS),
    );
    let outcome = match AgentSession::new(cfg) {
        Ok(mut s) => {
            // 子任务执行过程同样全量可观测（from=受任成员）
            let fwd = spawn_activity_forward(&state, &sid, &dir, &to, &s);
            let r = tokio::time::timeout(
                std::time::Duration::from_secs(GROUP_TURN_TIMEOUT_SECS),
                s.prompt(&full),
            )
            .await;
            fwd.abort();
            match r {
                Ok(Ok(text)) => Some(text),
                Ok(Err(e)) => {
                    let _ = append_and_broadcast(&state, &sid, &dir, &GroupEvent::error(&format!("子任务执行失败（{to}）：{e}")));
                    None
                }
                Err(_) => {
                    let _ = append_and_broadcast(&state, &sid, &dir, &GroupEvent::error(&format!("子任务执行超时（{to}）")));
                    None
                }
            }
        }
        Err(e) => {
            let _ = append_and_broadcast(&state, &sid, &dir, &GroupEvent::error(&format!("子任务会话创建失败（{to}）：{e}")));
            None
        }
    };
    if let Some(text) = outcome {
        let _ = append_and_broadcast(&state, &sid, &dir, &GroupEvent::message(&to, &text));
        let _ = append_and_broadcast(
            &state,
            &sid,
            &dir,
            &GroupEvent::Subtask {
                from: to.clone(),
                to,
                prompt,
                ts: now_ts(),
                state: "done".into(),
            },
        );
    }
}

/// pause/stop 公共路径：abort 调度句柄 + set_state + 清 speaking + 广播
async fn handle_group_pause_stop(state: &Arc<WebState>, sink: &WsSink, id: String, to: &str) {
    let dir = match resolve_group_dir(state, &id) {
        Ok(d) => d,
        Err(e) => {
            ws_error(sink, &e).await;
            return;
        }
    };
    abort_group_scheduler(state, &id);
    match groups::set_state(&dir, to) {
        Ok(mut g) => {
            g.speaking = None;
            let _ = groups::save_group(&dir, &g);
            broadcast_last_event(state, &id, &dir);
            broadcast_group_state(state, &id, &g);
            broadcast_sessions(state);
        }
        Err(e) => ws_error(sink, &e).await,
    }
}

// ---------- 启动 ----------

/// r2 web 入口：绑定 127.0.0.1（仅本机，安全默认），起 axum 服务

// ═══ 定时任务调度器（v0.8 后台成长）═══

/// 每日后台运行上限（预算护栏：无人值守的烧钱上限）
const BG_MAX_PER_DAY: u64 = 12;
/// 后台任务超时（秒）
const BG_TIMEOUT_SECS: u64 = 600;

fn tasks_broadcast_payload() -> Value {
    let store = r2_core::tasks::load_store();
    json!({"t": "tasks", "tasks": store.tasks})
}

/// 执行一个到期的后台任务：独立 AgentSession（不碰前台会话锁），
/// 事件桥接到全局广播，结果摘要回写任务表
async fn run_background_task(state: &Arc<WebState>, task: &mut r2_core::tasks::Task) {
    let cfg = config_snapshot_fresh_mcp(state);
    let Ok(mut session) = AgentSession::new(cfg) else {
        task.last_result = Some("ERROR: 后台会话创建失败".into());
        return;
    };
    // 事件桥：后台会话 → 全局 WS 广播（前端实时看到它在学什么）
    let mut rx = session.subscribe();
    let tx = state.event_tx.clone();
    let bg_name = task.name.clone();
    let fwd = tokio::spawn(async move {
        while let Ok(e) = rx.recv().await {
            let _ = tx.send(json!({"t": "event", "evt": rpc::event_json(&e), "bg": bg_name}));
        }
    });
    let _ = state.event_tx.send(json!({
        "t": "bg_started", "name": task.name, "prompt_preview":
        task.prompt.chars().take(120).collect::<String>(),
    }));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(BG_TIMEOUT_SECS),
        session.prompt(&task.prompt),
    )
    .await;
    fwd.abort();
    let summary = match result {
        Ok(Ok(text)) => {
            let s: String = text.chars().take(300).collect();
            format!("✅ {s}")
        }
        Ok(Err(e)) => format!("❌ {e}"),
        Err(_) => format!("⏱ 超时（{}s）", BG_TIMEOUT_SECS),
    };
    task.last_result = Some(summary.clone());
    let _ = state.event_tx.send(json!({
        "t": "bg_done", "name": task.name,
        "result_preview": summary.chars().take(200).collect::<String>(),
    }));
}

/// 调度循环：每 20 秒一拍。①新起草任务 → 推审批卡 ②到期 active 任务 → 执行。
/// 挂在 Console 进程内（不加新常驻进程——方案C 核心）。
fn spawn_scheduler(state: Arc<WebState>) {
    tokio::spawn(async move {
        let tz = r2_core::tasks::local_tz_offset_secs();
        let mut known_pending: std::collections::HashSet<String> = r2_core::tasks::load_store()
            .tasks
            .iter()
            .filter(|t| t.state == "pending")
            .map(|t| t.id.clone())
            .collect();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let mut store = r2_core::tasks::load_store();
            // ① 新 pending → 广播审批卡（含启动时已有的：首次也会推一遍）
            for t in store.tasks.iter().filter(|t| t.state == "pending") {
                if known_pending.insert(t.id.clone()) {
                    let _ = state.event_tx.send(json!({"t": "task_pending", "task": t}));
                }
            }
            known_pending.retain(|id| {
                store.tasks.iter().any(|t| &t.id == id && t.state == "pending")
            });
            // ② 到期执行
            let now = r2_core::tasks::now_ts();
            let due: Vec<String> = store
                .tasks
                .iter()
                .filter(|t| t.state == "active" && t.next_due.map(|d| d <= now).unwrap_or(false))
                .map(|t| t.id.clone())
                .collect();
            for id in due {
                // 预算闸先行（独占可变借用），再取任务借用——两段借用不重叠
                if r2_core::tasks::budget_gate(&mut store, BG_MAX_PER_DAY).is_err() {
                    if let Some(task) = store.tasks.iter_mut().find(|t| t.id == id) {
                        task.last_result = Some("⏭ 今日预算已满，跳过（明日恢复）".into());
                        task.next_due = r2_core::tasks::next_run(&task.schedule, now, tz);
                    }
                    continue;
                }
                let Some(task) = store.tasks.iter_mut().find(|t| t.id == id) else {
                    continue;
                };
                run_background_task(&state, task).await;
                task.last_run = Some(now);
                task.next_due = r2_core::tasks::next_run(&task.schedule, now, tz);
            }
            let _ = r2_core::tasks::save_store(&store);
            let _ = state.event_tx.send(tasks_broadcast_payload());
        }
    });
}

// ---------- v0.18.0 后台任务 watcher（spawn/watch 体系：完成自动唤醒会话） ----------

/// 扫描事件的标记动作：Done/Orphan 唤醒前置 consumed；Timeout 进组前落 reminded
/// （防窗口期内每 10s 重复进组）
#[derive(Debug)]
enum WatchMark {
    ConsumedOnWake,
    RemindedNow,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 扫描 watch_dir（watcher 只读 + 写标记文件；纯机械判定，验收由被唤醒的 agent 做）：
/// 未 consumed 的任务目录 → done 完成事件 / 孤儿事件 / 超时提醒事件
fn watch_scan(now: u64, cfg_timeout_mins: u64) -> Vec<(WatchEvent, WatchMark)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(watch::watch_dir()) else {
        return out;
    };
    for e in entries.flatten() {
        let td = e.path();
        if !td.is_dir() || td.join("consumed").exists() {
            continue;
        }
        let Some(reg) = watch::load_reg(&td) else {
            continue;
        };
        // done 内容 = 退出码数字；解析失败（半截写入窗口）本轮跳过，下轮再判
        let done_exit = match std::fs::read_to_string(td.join("done")) {
            Ok(s) => match s.trim().parse::<i32>() {
                Ok(c) => Some(c),
                Err(_) => continue,
            },
            Err(_) => None,
        };
        let mut reg = reg;
        if reg.timeout_mins == 0 {
            reg.timeout_mins = cfg_timeout_mins; // config 兜底（spawn 工具恒写 >0）
        }
        let reminded = td.join("reminded").exists();
        let alive = watch::process_alive(reg.pid);
        let Some(kind) = watch::classify(&reg, done_exit, reminded, alive, now) else {
            continue;
        };
        let mark = match kind {
            WatchEventKind::Timeout => WatchMark::RemindedNow,
            _ => WatchMark::ConsumedOnWake,
        };
        out.push((
            WatchEvent {
                task_id: reg.task_id,
                description: reg.description,
                agent: reg.agent,
                open_id: reg.open_id,
                kind,
                duration_secs: now.saturating_sub(reg.spawned_at),
                log_path: td.join("task.log").display().to_string(),
            },
            mark,
        ));
    }
    out
}

/// 唤醒一组事件：DM 归属走 handle_dm 完整管线（dm_resume_fut 同款合成 FeishuDm）；
/// console 归属（open_id 空）不唤醒——WS notice + eprintln
async fn watch_wake_group(state: &Arc<WebState>, events: &[WatchEvent]) {
    let msg = watch::wake_message(events);
    let (agent, open_id) = (&events[0].agent, &events[0].open_id);
    if open_id.is_empty() {
        let names: Vec<String> = events
            .iter()
            .map(|e| format!("{}「{}」", e.task_id, e.description))
            .collect();
        let _ = state.event_tx.send(json!({
            "t": "notice",
            "text": format!("后台任务{}完成（详见 ~/.r2/watch）", names.join("、")),
        }));
        eprintln!("[watch] {msg}");
        return;
    }
    let client = state
        .channels
        .lock()
        .expect("通道锁中毒")
        .get(agent)
        .map(|rt| rt.client.clone());
    let cf = agents::list_profiles()
        .into_iter()
        .find(|p| &p.name == agent)
        .map(|p| p.channel_feishu);
    match (client, cf) {
        (Some(client), Some(cf)) => {
            handle_dm(
                state.clone(),
                agent.clone(),
                cf,
                client,
                FeishuDm {
                    open_id: open_id.clone(),
                    message_id: String::new(), // 内部消息：无真实 message_id
                    text: msg,
                    msg_type: "text".into(),
                    resource_key: String::new(),
                    file_name: String::new(),
                },
            )
            .await;
        }
        _ => {
            // 通道不在线：事件已 consumed，降级 WS + 日志（agent 上线后可凭日志验收）
            let _ = state.event_tx.send(json!({
                "t": "notice",
                "text": format!("后台任务完成但飞书通道「{agent}」不在线（详见 ~/.r2/watch）"),
            }));
            eprintln!("[watch] 通道不在线，唤醒降级（{agent}/{open_id}）：{msg}");
        }
    }
}

/// watcher 启动时清理 >48h 的 consumed 任务目录（任务目录平时保留——agent 要读 log 验收）
fn watch_cleanup_consumed() {
    let cutoff = now_secs().saturating_sub(48 * 3600);
    let Ok(entries) = std::fs::read_dir(watch::watch_dir()) else {
        return;
    };
    for e in entries.flatten() {
        let td = e.path();
        let Ok(meta) = std::fs::metadata(td.join("consumed")) else {
            continue;
        };
        let stale = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(&td);
        }
    }
}

/// 常驻 watcher（同 scheduler 模式）：每 10s 扫完成信号 → 聚合窗口（B 档
/// 120s + 失败插队 + 频率兜底 ≤2 次/分）→ 唤醒原会话。重启恢复：pending
/// 窗口丢失没关系——done 未 consumed 的目录重新扫出即重新进窗口
fn spawn_watcher(state: Arc<WebState>) {
    tokio::spawn(async move {
        watch_cleanup_consumed();
        let mut agg = watch::WatchAggregator::new();
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let (window_secs, wake_max, cfg_timeout) = {
                let cfg = state.config.lock().expect("config 锁中毒");
                (
                    cfg.agent.watch_window_secs,
                    cfg.agent.watch_wake_max_per_min,
                    cfg.agent.watch_timeout_mins,
                )
            };
            let now = now_secs();
            for (ev, mark) in watch_scan(now, cfg_timeout) {
                if agg.has_task(&ev.task_id) {
                    continue; // 窗口期内重复扫出，去重
                }
                if matches!(mark, WatchMark::RemindedNow) {
                    let _ = std::fs::write(
                        watch::watch_dir().join(&ev.task_id).join("reminded"),
                        b"",
                    );
                }
                agg.add(ev, now, window_secs);
            }
            for key in agg.due(now) {
                // 频率兜底：近 60s 唤醒超限 → 整组延 60s 再试（事件保留）
                if !agg.wake_allowed(&key, now, wake_max) {
                    agg.postpone(&key, now, 60);
                    continue;
                }
                let events = agg.take(&key, now);
                if events.is_empty() {
                    continue;
                }
                // 唤醒前置 .consumed（防 watcher 重启重复唤醒）；Timeout 提醒不消费
                // （任务还在跑，done 事件后续仍要报）
                for ev in &events {
                    if !matches!(ev.kind, WatchEventKind::Timeout) {
                        let _ = std::fs::write(
                            watch::watch_dir().join(&ev.task_id).join("consumed"),
                            b"",
                        );
                    }
                }
                watch_wake_group(&state, &events).await;
            }
        }
    });
}

/// web 进程日志落盘（INCIDENT-20261007-ODIN P1-5）：stdout/stderr 重定向到
/// ~/.r2/logs/web.log（append，超 5MB 轮转成 web.log.1，只留一代）。
/// 失败（如权限）降级：保持现状并 eprintln 提示，不阻塞启动。
fn redirect_stdio_to_log() {
    const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
    let Some(home) = std::env::var_os("HOME") else {
        eprintln!("[web] HOME 未设置，日志落盘跳过");
        return;
    };
    let dir = Path::new(&home).join(".r2/logs");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("[web] 日志目录创建失败（{}），保持现状：{e}", dir.display());
        return;
    }
    let log = dir.join("web.log");
    if let Ok(meta) = std::fs::metadata(&log) {
        if meta.len() > MAX_LOG_BYTES {
            let _ = std::fs::rename(&log, dir.join("web.log.1"));
        }
    }
    let file = match std::fs::OpenOptions::new().create(true).append(true).open(&log) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[web] 日志文件打开失败（{}），保持现状：{e}", log.display());
            return;
        }
    };
    use std::os::unix::io::IntoRawFd;
    let fd = file.into_raw_fd();
    // SAFETY：fd 来自刚打开的有效文件；dup2 原子地把 stdout(1)/stderr(2)
    // 重指向该文件，失败时原 fd 不受影响；返回值已检查，泄漏的 fd 立即关闭
    unsafe {
        if libc::dup2(fd, 1) == -1 || libc::dup2(fd, 2) == -1 {
            eprintln!("[web] stdout/stderr 重定向失败，保持现状");
            libc::close(fd);
        }
    }
}

// ═══ v0.17.0 官方重启通道：marker + plan/fire 分层调度 ═══
//
// 分层原则：plan 层（防重入 + marker 落盘）可测；fire 层（graceful 收尾 +
// exec 自替换）绝不进测试——测试不真 exec、不真停通道。

/// 重启回报方式：重启完成后「✅ 重启完成」发给谁
#[derive(Debug, Clone, PartialEq)]
enum RestartNotify {
    /// 飞书 DM（值为回报对象 open_id；需等通道首次 Connected 后发出）
    Feishu(String),
    /// Console 触发（前端 WS 重连/refetchState 天然恢复，只记日志）
    Console,
    /// agent restart 工具触发（回报由会话续跑机制覆盖，不额外发消息）
    Silent,
}

impl RestartNotify {
    fn to_json(&self) -> Value {
        match self {
            RestartNotify::Feishu(oid) => json!({"t": "feishu", "open_id": oid}),
            RestartNotify::Console => json!({"t": "console"}),
            RestartNotify::Silent => json!({"t": "silent"}),
        }
    }
    fn from_json(v: &Value) -> Option<Self> {
        match v.get("t").and_then(|t| t.as_str()) {
            Some("feishu") => Some(RestartNotify::Feishu(
                v.get("open_id")?.as_str()?.to_string(),
            )),
            Some("console") => Some(RestartNotify::Console),
            Some("silent") => Some(RestartNotify::Silent),
            _ => None,
        }
    }
}

/// 重启 marker 默认路径（~/.r2/restart.marker）
fn restart_marker_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".r2/restart.marker")
}

/// marker 落盘（原子：临时文件 + rename）
fn write_restart_marker_to(
    path: &Path,
    reason: &str,
    notify: &RestartNotify,
) -> Result<(), String> {
    let body = json!({
        "ts": now_ts(),
        "reason": reason,
        "notify": notify.to_json(),
    })
    .to_string();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("marker 落盘失败（{}）：{e}", path.display()))
}

/// 读 marker（损坏容错：读不出/解析失败 → None——回报是锦上添花，不阻塞启动）
fn read_restart_marker_from(path: &Path) -> Option<(String, RestartNotify)> {
    let body = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let reason = v.get("reason")?.as_str()?.to_string();
    let notify = RestartNotify::from_json(v.get("notify")?)?;
    Some((reason, notify))
}

/// 删 marker（幂等：不存在不算错）
fn clear_restart_marker_at(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("[restart] marker 删除失败（{}）：{e}", path.display()),
    }
}

/// plan 层：防重入 + marker 落盘。返回 false = 已有重启在进行或落盘失败
fn schedule_restart_plan(
    state: &Arc<WebState>,
    marker_path: &Path,
    reason: &str,
    notify: &RestartNotify,
) -> bool {
    if state
        .restarting
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    if let Err(e) = write_restart_marker_to(marker_path, reason, notify) {
        eprintln!("[restart] {e}，取消本次重启");
        state
            .restarting
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return false;
    }
    true
}

/// 统一重启调度入口（三入口共用）：plan 通过后 spawn fire 任务
async fn schedule_restart(state: &Arc<WebState>, reason: &str, notify: RestartNotify) -> bool {
    if !schedule_restart_plan(state, &restart_marker_path(), reason, &notify) {
        return false;
    }
    eprintln!("[restart] 重启已调度（原因：{reason}，回报：{:?}）", notify);
    let st = state.clone();
    tokio::spawn(async move { fire_restart(st).await });
    true
}

/// fire 层：graceful 收尾 → exec 自替换。**绝不进测试**（不真 exec/真停通道）。
async fn fire_restart(state: Arc<WebState>) {
    // 1. 等在途回合收尾：主会话 + 全部 DM 会话锁可得 = 空闲；上限 10s 到点照样重启
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let main_idle = state.agent.try_lock().is_ok();
        let dm_idle = state
            .dm_sessions
            .lock()
            .expect("dm 锁中毒")
            .values()
            .all(|d| d.session.try_lock().is_ok());
        if main_idle && dm_idle {
            break;
        }
        if std::time::Instant::now() >= deadline {
            eprintln!("[restart] 等待在途回合超时（10s），强制继续重启");
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // 2. 停全部飞书通道（幂等 stop：置 stop_flag + abort ws 任务）
    {
        let table = state.channels.lock().expect("通道锁中毒");
        for (name, rt) in table.iter() {
            rt.client.stop();
            eprintln!("[restart] 通道 {name} 已停止");
        }
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    // 3. 显式停 MCP 子进程：exec 不跑 Drop，McpConnection 的 child.kill 不会执行。
    //    兜底：Rust std 对所有 fd 默认 CLOEXEC，exec 时父侧 stdin 管道关闭，
    //    守规矩的 stdio MCP server 收到 EOF 也会自退
    if let Some(sess) = state.agent.lock().await.as_ref() {
        sess.shutdown_mcp();
    }
    for d in state.dm_sessions.lock().expect("dm 锁中毒").values() {
        if let Ok(g) = d.session.try_lock() {
            g.shutdown_mcp();
        }
    }
    // 4. exec 自替换（进程映替换，PID 不变，不依赖外部管理器）。
    //    必须独立线程：async 上下文 exec 会卡 runtime。
    //    argv[0] 用 current_exe()：systemd PATH 环境可能不同
    eprintln!("[restart] 执行 exec 自替换…");
    let st2 = state.clone();
    std::thread::spawn(move || {
        use std::os::unix::process::CommandExt;
        let args: Vec<String> = std::env::args().skip(1).collect();
        match std::env::current_exe() {
            Ok(exe) => {
                let err = std::process::Command::new(exe).args(&args).exec();
                // exec 成功不返回；走到这里 = 失败
                eprintln!("[restart] exec 失败：{err}");
            }
            Err(e) => eprintln!("[restart] current_exe 失败：{e}"),
        }
        // exec 失败恢复防重入 flag（进程还活着，允许再次触发重启）
        st2.restarting
            .store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

/// host 信号泵（web 启动时 spawn）：restart 工具 → host::request → 本泵消费。
/// watch 只存最新值，重复请求天然去重；restarting flag 再兜底一次。
fn spawn_restart_signal_pump(state: &Arc<WebState>) {
    let st = state.clone();
    tokio::spawn(async move {
        let mut rx = r2_core::host::subscribe();
        loop {
            if rx.changed().await.is_err() {
                break; // 发送端永不 drop，正常走不到
            }
            let reason = rx.borrow().clone();
            if let Some(r) = reason {
                schedule_restart(&st, &r, RestartNotify::Silent).await;
            }
        }
    });
}

// ── v0.19.0 自升级：每日检查 ──

/// A 档通知文案（纯函数可测）
fn upgrade_notify_text(latest: &str, current: &str) -> String {
    format!(
        "📦 发现新版本 {latest}（当前 {current}）。回复 /upgrade 升级，或让 agent 用 upgrade 工具"
    )
}

/// B 档自动升级开始文案（纯函数可测）
fn upgrade_auto_start_text(latest: &str) -> String {
    format!("🔄 发现新版 {latest}，自动升级中…")
}

/// B 档自动升级失败文案（纯函数可测）
fn upgrade_auto_failed_text(err: &str) -> String {
    format!("⚠️ 自动升级失败：{err}——服务保持当前版本")
}

/// 收集全部 active 档案 DM 的 (agent, open_id, client)（startup_recover_dm 同款
/// sid 扫描模式：遍历 `{profile_dir}/dm/*.sid` 取 open_id，client 从通道表拿）。
/// 锁内收集完即放——不持通道锁跨 await
fn collect_dm_targets(state: &Arc<WebState>) -> Vec<(String, String, Arc<FeishuClient>)> {
    let table = state.channels.lock().expect("通道锁中毒");
    let mut out = Vec::new();
    for (agent, rt) in table.iter() {
        let dm_dir = agents::profile_dir(agent).join("dm");
        let Ok(entries) = std::fs::read_dir(&dm_dir) else {
            continue; // 无 dm 目录 = 该档案从未有过 DM
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(oid) = name.strip_suffix(".sid") {
                out.push((agent.clone(), oid.to_string(), rt.client.clone()));
            }
        }
    }
    out
}

/// 广播文案到全部 DM 目标（各发各的 client，失败静默——通知不阻塞主流程）
fn broadcast_dm(targets: &[(String, String, Arc<FeishuClient>)], text: &str) {
    for (_, oid, client) in targets {
        let c = client.clone();
        let o = oid.clone();
        let t = text.to_string();
        tokio::spawn(async move {
            let _ = c.send_text(&o, &t).await;
        });
    }
}

/// 每日自升级检查（v0.19.0）：首次延迟 60s 查，之后每 24h 一次。
/// 发现新版：A 档（auto_upgrade=false，默认）通知全部 active DM；
/// B 档自动下载替换 → schedule_restart(Silent)（通知已发过，重启后 startup
/// recover 恢复）。fetch 失败静默 eprintln（网络抖动是常态，不骚扰用户）
fn spawn_upgrade_check(state: &Arc<WebState>) {
    let st = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            upgrade_check_once(&st).await;
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        }
    });
}

async fn upgrade_check_once(state: &Arc<WebState>) {
    use r2_core::upgrade as up;
    let (enabled, auto) = {
        let cfg = state.config.lock().expect("config 锁中毒");
        (cfg.agent.upgrade_check_enabled, cfg.agent.auto_upgrade)
    };
    if !enabled {
        return;
    }
    let info = match up::fetch_latest().await {
        Ok(i) => i,
        Err(e) => {
            eprintln!("[upgrade] 每日检查查询失败：{e}");
            return;
        }
    };
    if !up::has_newer(up::current_version(), &info.tag) {
        return;
    }
    let targets = collect_dm_targets(state);
    if !auto {
        broadcast_dm(&targets, &upgrade_notify_text(&info.tag, up::current_version()));
        return;
    }
    // B 档全自动
    broadcast_dm(&targets, &upgrade_auto_start_text(&info.tag));
    match up::perform_upgrade(&info).await {
        Ok(tag) => {
            eprintln!("[upgrade] 自动升级完成（{tag}），调度重启生效");
            schedule_restart(state, &format!("自动升级到 {tag}"), RestartNotify::Silent).await;
        }
        Err(e) => {
            eprintln!("[upgrade] 自动升级失败：{e}");
            broadcast_dm(&targets, &upgrade_auto_failed_text(&e));
        }
    }
}

/// 启动时恢复重启 marker（v0.17.0 自愈回报）：读入 restart_ctx 等通道首次
/// Connected 回报；Console/Silent 无需通道，直接记日志 + 删 marker。
fn restore_restart_ctx(state: &Arc<WebState>) {
    let path = restart_marker_path();
    let Some((reason, notify)) = read_restart_marker_from(&path) else {
        return;
    };
    match &notify {
        RestartNotify::Feishu(_) => {
            *state.restart_ctx.lock().expect("restart_ctx 锁中毒") = Some((reason, notify));
        }
        other => {
            eprintln!("[restart] 重启完成（原因：{reason}，回报：{other:?}）");
            clear_restart_marker_at(&path);
        }
    }
}

/// 通道首次 Connected 后的重启回报（与 startup_recover_dm 同钩子位）：
/// Feishu(open_id) → 发完成通知 → 删 marker。一次性（take 语义）。
fn maybe_report_restart(state: &Arc<WebState>, client: &Arc<FeishuClient>) {
    let ctx = state.restart_ctx.lock().expect("restart_ctx 锁中毒").take();
    let Some((reason, RestartNotify::Feishu(open_id))) = ctx else {
        return;
    };
    clear_restart_marker_at(&restart_marker_path());
    let c = client.clone();
    tokio::spawn(async move {
        let _ = c
            .send_text(
                &open_id,
                &format!("✅ 重启完成（原因：{reason}）。会话与未完成任务已自动恢复。"),
            )
            .await;
    });
}

pub async fn run(config: Config, port: u16, host: String) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    redirect_stdio_to_log();
    let session_dir = config::expand_tilde(&config.session.dir);
    let work_dir = config::expand_tilde(&config.agent.work_dir);
    // 没有会话目录也能起服务（首次 new_session 时 Agent 会自动建）
    let _ = std::fs::create_dir_all(&session_dir);

    let tools = build_tool_list(&config);
    let (event_tx, _) = broadcast::channel(EVENT_CAPACITY);
    let state = Arc::new(WebState {
        config: StdMutex::new(config),
        agent: Mutex::new(None),
        steer_tx: StdMutex::new(None),
        pending_prompt: StdMutex::new(None),
        event_tx,
        session_dir,
        work_dir,
        tools,
        current_agent: StdMutex::new(MAIN.to_string()),
        group_running: StdMutex::new(HashMap::new()),
        group_seq: StdMutex::new(0),
        channels: StdMutex::new(HashMap::new()),
        dm_sessions: StdMutex::new(HashMap::new()),
        restarting: std::sync::atomic::AtomicBool::new(false),
        restart_ctx: StdMutex::new(None),
    });

    // 调度器/通道先克隆再建路由（with_state 会 move state）
    spawn_scheduler(state.clone());
    // v0.17.0：host 重启信号泵（restart 工具 → 统一调度）
    spawn_restart_signal_pump(&state);
    // v0.18.0：后台任务 watcher（spawn/watch 体系：完成信号 → 唤醒原会话）
    spawn_watcher(state.clone());
    // v0.19.0：每日自升级检查（A 档通知 / B 档全自动）
    spawn_upgrade_check(&state);
    // v0.17.0：重启 marker 恢复（Feishu 回报等通道首次 Connected；Console/Silent 直接删）
    restore_restart_ctx(&state);
    let state_channels = state.clone();
    let app = Router::new()
        .route("/", get(index))
        .route("/upload", post(upload))
        .route("/prompt_file", get(get_prompt_file).put(put_prompt_file))
        .route("/skills", get(list_skills))
        .route("/api/growth", get(api_growth))
        .route("/skill_preview", get(skill_preview))
        .route("/api/state", get(api_state))
        .route("/api/approve", post(api_approve))
        .route("/api/restart", post(api_restart))
        .route("/api/agent-files", get(get_agent_files).post(post_agent_files))
        .route("/ws", get(ws_handler))
        // 请求体上限：upload 上限 + 1MB 表单余量（其余路由 body 都很小，一并覆盖）
        .layer(DefaultBodyLimit::max(MAX_UPLOAD + 1024 * 1024))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    // web server 已就绪：按档案起一轮飞书通道（之后档案变更/审批会幂等重载）
    start_feishu_channels(&state_channels);
    println!("R2 Console → http://{}:{port}", if host == "0.0.0.0" { "0.0.0.0（本机局域网IP）".to_string() } else { host.clone() });
    if host == "0.0.0.0" {
        println!("⚠ 已绑定 0.0.0.0：局域网内设备可访问，注意环境安全");
    }
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_channel_feishu_toml_roundtrip() {
        // 老档案（无 channel_feishu 段）→ 默认全关，show_process 默认 compact
        let old = "name = \"cfo\"\ndisplay_name = \"CFO\"\n";
        let p: agents::AgentProfile = toml::from_str(old).unwrap();
        assert!(!p.channel_feishu.enabled);
        assert!(p.channel_feishu.app_id.is_empty());
        assert!(p.channel_feishu.allow_from.is_empty());
        assert_eq!(p.channel_feishu.show_process, "compact");
        // 完整段 → roundtrip 不丢字段
        let full = "name = \"cfo\"\n\n[channel_feishu]\nenabled = true\napp_id = \"cli_xxx\"\napp_secret = \"sec\"\nallow_from = [\"ou_1\", \"*\"]\nshow_process = \"full\"\n";
        let p: agents::AgentProfile = toml::from_str(full).unwrap();
        assert!(p.channel_feishu.enabled);
        let s = toml::to_string(&p).unwrap();
        let p2: agents::AgentProfile = toml::from_str(&s).unwrap();
        assert_eq!(p2.channel_feishu.app_id, "cli_xxx");
        assert_eq!(p2.channel_feishu.app_secret, "sec");
        assert_eq!(
            p2.channel_feishu.allow_from,
            vec!["ou_1".to_string(), "*".to_string()]
        );
        assert_eq!(p2.channel_feishu.show_process, "full");
    }

    #[test]
    fn test_feishu_whitelist() {
        // 策略四档：deny_all / allow_all / allow_list / deny_list
        let mut cf = ChannelFeishu::default();
        // deny_all（默认）= 拒绝所有人
        assert!(!feishu_allowed(&cf, "ou_a"));
        // allow_all = 允许所有人
        cf.dm_policy = "allow_all".into();
        assert!(feishu_allowed(&cf, "ou_a"));
        // allow_list = 仅名单内
        cf.dm_policy = "allow_list".into();
        cf.policy_list = vec!["ou_a".into()];
        assert!(feishu_allowed(&cf, "ou_a"));
        assert!(!feishu_allowed(&cf, "ou_b"));
        // deny_list = 拒绝名单内，其余放行
        cf.dm_policy = "deny_list".into();
        assert!(!feishu_allowed(&cf, "ou_a"));
        assert!(feishu_allowed(&cf, "ou_b"));
        // 老档案 allow_from 归一：["*"] → allow_all；非空 → allow_list
        let mut old = ChannelFeishu::default();
        old.allow_from = vec!["*".into()];
        assert!(feishu_allowed(&old, "ou_any"));
        let mut old2 = ChannelFeishu::default();
        old2.allow_from = vec!["ou_x".into()];
        assert!(feishu_allowed(&old2, "ou_x"));
        assert!(!feishu_allowed(&old2, "ou_y"));
    }

    #[test]
    fn test_deep_heartbeat_count_and_reset() {
        // v0.12.4：单段静默期最多 3 次；有新输出计数归零；时间戳不变不归零
        let mut h = DeepHeartbeat::new();
        let t0 = std::time::Instant::now();
        h.on_event(Some(t0));
        assert_eq!(h.count, 0);
        h.fired();
        h.fired();
        h.fired();
        assert!(h.exhausted(), "3 次后配额用完");
        // 时间戳没变（仍无新输出）→ 不归零
        h.on_event(Some(t0));
        assert!(h.exhausted());
        // 新事件（时间戳变了）→ 计数归零
        h.on_event(Some(t0 + Duration::from_secs(1)));
        assert_eq!(h.count, 0);
        assert!(!h.exhausted());
    }

    #[test]
    fn test_idle_deadline_reset_on_event() {
        // v0.12.5：有新事件 deadline 推移续命；时间戳不变（零事件）不推移
        let mut d = IdleDeadline::new();
        // 初始 deadline ≈ now + DM_IDLE_KILL_SECS
        let upper = tokio::time::Instant::now() + Duration::from_secs(DM_IDLE_KILL_SECS);
        assert!(d.deadline <= upper);
        assert!(
            d.deadline > tokio::time::Instant::now() + Duration::from_secs(DM_IDLE_KILL_SECS - 5)
        );
        let t0 = std::time::Instant::now();
        d.on_event(Some(t0));
        std::thread::sleep(Duration::from_millis(20));
        let before = d.deadline;
        // 时间戳没变（无新事件）→ deadline 不动（无事件到点即掐）
        d.on_event(Some(t0));
        assert_eq!(d.deadline, before);
        // 新事件（时间戳变了）→ deadline 推移到新的 now+600
        d.on_event(Some(t0 + Duration::from_secs(1)));
        assert!(d.deadline > before, "有事件必须续命");
        let upper2 = tokio::time::Instant::now() + Duration::from_secs(DM_IDLE_KILL_SECS);
        assert!(d.deadline <= upper2);
        assert!(
            d.deadline
                > tokio::time::Instant::now() + Duration::from_secs(DM_IDLE_KILL_SECS - 5)
        );
    }

    #[test]
    fn test_resume_count_decision() {
        // v0.12.5：掐断触发续跑前 +1、正常完成清零、>= DM_RESUME_MAX 挂起不再续跑
        assert!(should_auto_resume(0));
        assert!(should_auto_resume(1));
        assert!(!should_auto_resume(2));
        assert!(!should_auto_resume(3));
        // 生命周期演练：掐断+1 → 再掐断+1 → 第三次掐断挂起 → 正常完成清零复活
        let c = StdMutex::new(0u32);
        {
            let mut g = c.lock().unwrap();
            assert!(should_auto_resume(*g), "第 1 次掐断可续跑");
            *g += 1;
        }
        {
            let mut g = c.lock().unwrap();
            assert!(should_auto_resume(*g), "第 2 次掐断可续跑");
            *g += 1;
        }
        assert!(!should_auto_resume(*c.lock().unwrap()), "第 3 次掐断挂起");
        *c.lock().unwrap() = 0; // 回合正常完成清零
        assert!(should_auto_resume(*c.lock().unwrap()), "清零后恢复续跑资格");
    }

    /// v0.15.0 启动续跑 marker：往返/缺失降级 0/损坏降级 0/超限判定/清除幂等
    #[test]
    fn test_dm_resume_marker() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());

        // 缺失 → 0
        assert_eq!(read_dm_resume_marker("cfo", "ou_1"), 0);
        // 往返
        write_dm_resume_marker("cfo", "ou_1", 1);
        assert_eq!(read_dm_resume_marker("cfo", "ou_1"), 1);
        write_dm_resume_marker("cfo", "ou_1", 2);
        let count = read_dm_resume_marker("cfo", "ou_1");
        assert_eq!(count, 2);
        // 超限判定（startup_recover_dm 的挂起门：count >= DM_RESUME_MAX 不续跑）
        assert!(count >= DM_RESUME_MAX, "count=2 必须触发挂起路径");
        // 损坏 → 降级 0（宁可多续跑一次，不拒绝恢复）
        let p = dm_resume_marker_path("cfo", "ou_1");
        std::fs::write(&p, "garbage{{{").unwrap();
        assert_eq!(read_dm_resume_marker("cfo", "ou_1"), 0);
        // 清除幂等
        clear_dm_resume_marker("cfo", "ou_1");
        assert!(!p.exists());
        clear_dm_resume_marker("cfo", "ou_1"); // 再删不炸
        assert_eq!(read_dm_resume_marker("cfo", "ou_1"), 0);

        std::env::set_var("HOME", old_home);
    }

    /// v0.15.0 启动续跑判定四态：残缺回合（tool 尾）/排队未消费 → 需要；
    /// 干净会话（assistant 尾、空 pending）/无会话 → 不需要
    #[test]
    fn test_dm_needs_startup_resume() {
        use r2_core::session::SessionEntry;
        use r2_core::types::Role;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        let empty: VecDeque<(String, String)> = VecDeque::new();
        let queued: VecDeque<(String, String)> =
            VecDeque::from([("排队消息".to_string(), "m1".to_string())]);

        // 无会话指针 + 空 pending → 不需要
        assert!(!dm_needs_startup_resume(&dir, None, &empty));
        // 无会话指针但排队非空 → 需要（触发 FIFO 消费）
        assert!(dm_needs_startup_resume(&dir, None, &queued));

        // 残缺回合：user 问 + assistant 工具调用 + tool_result 尾（中断现场）
        let mut s = Session::create(&dir).unwrap();
        let sid = s.id().to_string();
        s.append(&SessionEntry::message(Role::User, "问")).unwrap();
        s.append(&SessionEntry::assistant(
            "",
            vec![r2_core::types::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        ))
        .unwrap();
        s.append(&SessionEntry::tool_result("c1", "ok")).unwrap();
        drop(s);
        assert!(dm_needs_startup_resume(&dir, Some(&sid), &empty), "tool 尾 = 残缺");
        assert!(dm_needs_startup_resume(&dir, Some(&sid), &queued), "残缺+排队 = 需要");

        // user 尾（回复蒸发）→ 需要
        let mut s2 = Session::create(&dir).unwrap();
        let sid2 = s2.id().to_string();
        s2.append(&SessionEntry::message(Role::User, "问")).unwrap();
        drop(s2);
        assert!(dm_needs_startup_resume(&dir, Some(&sid2), &empty), "user 尾 = 残缺");

        // 干净会话：assistant 尾 + 空 pending → 不需要
        let mut s3 = Session::create(&dir).unwrap();
        let sid3 = s3.id().to_string();
        s3.append(&SessionEntry::message(Role::User, "问")).unwrap();
        s3.append(&SessionEntry::message(Role::Assistant, "答")).unwrap();
        drop(s3);
        assert!(!dm_needs_startup_resume(&dir, Some(&sid3), &empty), "assistant 尾 = 干净");
        // 干净会话但排队非空 → 需要
        assert!(dm_needs_startup_resume(&dir, Some(&sid3), &queued));
        // 会话文件丢失（指针在、文件没了）+ 空 pending → 不需要
        assert!(!dm_needs_startup_resume(&dir, Some("nonexistent"), &empty));
    }

    #[test]
    fn test_deep_heartbeat_msg() {
        let act = r2_core::agent::Activity {
            tool_name: "bash".into(),
            cmd_preview: "cargo test --workspace".into(),
            started_at: std::time::Instant::now(),
        };
        let m = deep_heartbeat_msg(Some(&act), 300);
        assert!(m.contains("还在干活"), "{m}");
        assert!(m.contains("bash cargo test --workspace"), "{m}");
        assert!(m.contains("已 5 分钟"), "{m}");
        // 无在途命令
        let m2 = deep_heartbeat_msg(None, 600);
        assert!(m2.contains("仍在思考/处理中"), "{m2}");
        assert!(m2.contains("已 10 分钟无输出"), "{m2}");
        // 命令摘要超 60 字符截断
        let long = r2_core::agent::Activity {
            tool_name: "bash".into(),
            cmd_preview: "x".repeat(100),
            started_at: std::time::Instant::now(),
        };
        let m3 = deep_heartbeat_msg(Some(&long), 300);
        let summary_start = m3.find("bash ").unwrap();
        let summary_end = m3.find("（已").unwrap();
        let summary = &m3[summary_start..summary_end];
        assert!(summary.chars().count() <= 62, "摘要截断到 60 字符+省略号：{summary}");
    }

    #[test]
    fn test_dm_busy_template() {
        let act = r2_core::agent::Activity {
            tool_name: "bash".into(),
            cmd_preview: "ls".into(),
            started_at: std::time::Instant::now(),
        };
        let m = dm_busy_template(Some(&act), 2);
        assert!(m.contains("正在执行 bash"), "{m}");
        assert!(m.contains("2 条排队消息"), "{m}");
        assert!(m.contains("不会丢你的消息"), "{m}");
        assert!(m.contains("忙完") || m.contains("处理完当前任务就回你"), "{m}");
        // 无在途命令时也能答
        let m2 = dm_busy_template(None, 0);
        assert!(m2.contains("处理任务"), "{m2}");
        assert!(m2.contains("0 条排队消息"), "{m2}");
    }

    #[test]
    fn test_busy_status_text() {
        let act = r2_core::agent::Activity {
            tool_name: "read".into(),
            cmd_preview: "src/main.rs".into(),
            started_at: std::time::Instant::now(),
        };
        let s = busy_status_text(Some(&act), 1);
        assert!(s.contains("read src/main.rs"), "{s}");
        assert!(s.contains("队列中还有 1 条"), "{s}");
        let s2 = busy_status_text(None, 3);
        assert!(s2.contains("思考/处理中"), "{s2}");
    }

    // ── v0.18.0 watcher 扫描 ──

    /// 在临时 HOME 下落一个任务目录（reg + 可选 done/consumed/reminded）
    fn plant_watch_task(
        tmp: &tempfile::TempDir,
        task_id: &str,
        spawned_at: u64,
        pid: u32,
        timeout_mins: u64,
        done: Option<&str>,
        consumed: bool,
        reminded: bool,
    ) {
        let td = tmp.path().join(".r2/watch").join(task_id);
        std::fs::create_dir_all(&td).unwrap();
        let reg = watch::WatchReg {
            task_id: task_id.to_string(),
            description: format!("任务{task_id}"),
            command: "echo x".to_string(),
            agent: "main".to_string(),
            open_id: "ou_t".to_string(),
            session_id: String::new(),
            spawned_at,
            pid,
            timeout_mins,
        };
        watch::save_reg(&td, &reg).unwrap();
        if let Some(c) = done {
            std::fs::write(td.join("done"), c).unwrap();
        }
        if consumed {
            std::fs::write(td.join("consumed"), b"").unwrap();
        }
        if reminded {
            std::fs::write(td.join("reminded"), b"").unwrap();
        }
    }

    #[test]
    fn test_watch_scan_done_and_consumed_skip() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());
        let now = now_secs();
        plant_watch_task(&tmp, "w_a", now - 100, 0, 240, Some("0"), false, false);
        plant_watch_task(&tmp, "w_b", now - 100, 0, 240, Some("1"), false, false);
        plant_watch_task(&tmp, "w_c", now - 100, 0, 240, Some("0"), true, false);
        let got = watch_scan(now, 240);
        std::env::set_var("HOME", old_home.unwrap_or_default());
        assert_eq!(got.len(), 2, "consumed 目录应跳过：{got:?}");
        let a = got.iter().find(|(e, _)| e.task_id == "w_a").unwrap();
        assert_eq!(a.0.kind, WatchEventKind::Done(0));
        assert!(matches!(a.1, WatchMark::ConsumedOnWake));
        assert!(a.0.log_path.ends_with("w_a/task.log"));
        let b = got.iter().find(|(e, _)| e.task_id == "w_b").unwrap();
        assert_eq!(b.0.kind, WatchEventKind::Done(1));
        assert!(b.0.kind.is_failure());
    }

    #[test]
    fn test_watch_scan_orphan_and_timeout() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());
        let now = now_secs();
        // 孤儿：真起一个短命进程拿 pid（死后 process_alive=false）
        let mut child = std::process::Command::new("sleep").arg("0.05").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        plant_watch_task(&tmp, "w_orph", now - 3600, dead_pid, 240, None, false, false);
        // 超时提醒：自己 pid（必活）+ 超时阈值已到
        plant_watch_task(&tmp, "w_slow", now - 3600, std::process::id(), 1, None, false, false);
        // 已提醒过：不再报
        plant_watch_task(&tmp, "w_slow2", now - 3600, std::process::id(), 1, None, false, true);
        // 运行中未超时：不报
        plant_watch_task(&tmp, "w_run", now - 10, std::process::id(), 240, None, false, false);
        let got = watch_scan(now, 240);
        std::env::set_var("HOME", old_home.unwrap_or_default());
        assert_eq!(got.len(), 2, "{got:?}");
        let o = got.iter().find(|(e, _)| e.task_id == "w_orph").unwrap();
        assert_eq!(o.0.kind, WatchEventKind::Orphan);
        assert!(matches!(o.1, WatchMark::ConsumedOnWake));
        let t = got.iter().find(|(e, _)| e.task_id == "w_slow").unwrap();
        assert_eq!(t.0.kind, WatchEventKind::Timeout);
        assert!(matches!(t.1, WatchMark::RemindedNow));
        assert!(!t.0.kind.is_failure());
    }

    #[test]
    fn test_watch_scan_uses_config_timeout_when_reg_zero() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());
        let now = now_secs();
        // reg.timeout_mins=0 → config 兜底（120 分钟）：运行 100 分钟未超时
        plant_watch_task(&tmp, "w_z", now - 6000, std::process::id(), 0, None, false, false);
        assert!(watch_scan(now, 120).is_empty());
        // config 兜底 90 分钟：超时
        assert_eq!(watch_scan(now, 90).len(), 1);
        std::env::set_var("HOME", old_home.unwrap_or_default());
    }

    #[test]
    fn test_dm_key() {
        assert_eq!(dm_key("cfo", "ou_1"), "cfo|ou_1");
        assert_eq!(dm_key("main", "ou_1"), "main|ou_1");
        // 同 open_id 不同 agent 不串台
        assert_ne!(dm_key("a", "ou_1"), dm_key("b", "ou_1"));
    }

    #[test]
    fn test_show_process_mode() {
        assert_eq!(show_process_mode("none"), ShowProcess::None);
        assert_eq!(show_process_mode("compact"), ShowProcess::Compact);
        assert_eq!(show_process_mode("full"), ShowProcess::Full);
        // 空串/未识别值按默认 compact
        assert_eq!(show_process_mode(""), ShowProcess::Compact);
        assert_eq!(show_process_mode("verbose"), ShowProcess::Compact);
        // 档位序：None < Compact < Full
        assert!(ShowProcess::None < ShowProcess::Compact);
        assert!(ShowProcess::Compact < ShowProcess::Full);
    }

    #[test]
    fn test_tool_call_summary() {
        assert_eq!(tool_call_summary("bash", "{}"), "🔧 bash {}");
        // 参数超 60 字截断加省略号
        let long = "x".repeat(100);
        let s = tool_call_summary("read", &long);
        assert!(s.starts_with("🔧 read "));
        assert!(s.ends_with('…'));
        assert_eq!(s.chars().count(), "🔧 read ".chars().count() + 61);
    }

    #[test]
    fn test_parse_channel_msgs() {
        match parse_client_msg(
            r#"{"t":"channel_set","agent":"cfo","config":{"enabled":true,"app_id":"cli_1"}}"#,
        )
        .unwrap()
        {
            ClientMsg::ChannelSet { agent, config } => {
                assert_eq!(agent, "cfo");
                assert_eq!(config["app_id"], "cli_1");
            }
            _ => panic!("应为 ChannelSet"),
        }
        match parse_client_msg(r#"{"t":"channel_test","agent":"cfo"}"#).unwrap() {
            ClientMsg::ChannelTest { agent } => assert_eq!(agent, "cfo"),
            _ => panic!("应为 ChannelTest"),
        }
        // 缺字段 → 报错
        assert!(parse_client_msg(r#"{"t":"channel_set","agent":"cfo"}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"channel_test"}"#).is_err());
    }

    #[test]
    fn test_upload_extension_whitelist() {
        // 白名单内（大小写不敏感；v0.11.2 起含压缩包/文档/图片，与飞书 DM 共用）
        for name in [
            "a.txt", "b.md", "c.rs", "d.py", "g.json", "M.MD", "w.html",
            "data.zip", "backup.tar.gz", "report.pdf", "doc.docx", "sheet.xlsx", "slide.pptx",
            "pic.png", "photo.jpg", "anim.gif", "db.sqlite", "log.ndjson",
        ] {
            assert!(is_allowed_file(name), "{name} 应被允许");
        }
        // 白名单外 / 无扩展名 / 执行体
        for name in ["x.exe", "y.dll", "z.bat", "noext", ".hidden", "run.sh.bin"] {
            assert!(!is_allowed_file(name), "{name} 应被拒绝");
        }
    }

    #[test]
    fn test_parse_prompt_and_steer() {
        match parse_client_msg(r#"{"t":"prompt","input":"你好"}"#).unwrap() {
            ClientMsg::Prompt(input) => assert_eq!(input, "你好"),
            _ => panic!("应为 Prompt"),
        }
        match parse_client_msg(r#"{"t":"steer","text":"改成诗"}"#).unwrap() {
            ClientMsg::Steer(text) => assert_eq!(text, "改成诗"),
            _ => panic!("应为 Steer"),
        }
        // 缺 input 字段 → 报错
        assert!(parse_client_msg(r#"{"t":"prompt"}"#).is_err());
    }

    #[test]
    fn test_parse_garbage_and_unknown() {
        assert!(parse_client_msg("这不是 JSON {{{").is_err());
        assert!(parse_client_msg(r#"{"t":"fly"}"#).is_err());
        assert!(parse_client_msg(r#"{"foo":1}"#).is_err());
        assert!(parse_client_msg("").is_err());
    }

    #[test]
    fn dm_pending_persist_roundtrip() {
        // v0.12.6 持久化第一批 B：pending 保存→加载内容一致；入队/出队后
        // 文件与内存一致；文件损坏降级为空队列不阻塞
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("dm").join("ou_x.pending");

        // 文件不存在 → 空队列
        assert!(read_dm_pending_from(&path).is_empty());

        // 保存 → 加载往返一致
        let mut q: VecDeque<(String, String)> = VecDeque::new();
        q.push_back(("第一条".into(), "om_1".into()));
        q.push_back(("第二条".into(), String::new()));
        write_dm_pending_to(&path, &q);
        assert!(path.exists(), "落盘文件应存在");
        assert_eq!(read_dm_pending_from(&path), q, "往返应一致");

        // 出队后重写：文件内容与内存一致
        let mut mem = read_dm_pending_from(&path);
        let popped = mem.pop_front();
        assert_eq!(popped, Some(("第一条".into(), "om_1".into())));
        write_dm_pending_to(&path, &mem);
        let disk = read_dm_pending_from(&path);
        assert_eq!(disk, mem, "出队后文件应与内存一致");
        assert_eq!(disk.len(), 1);

        // 入队同理
        mem.push_back(("第三条".into(), "om_3".into()));
        write_dm_pending_to(&path, &mem);
        assert_eq!(read_dm_pending_from(&path), mem, "入队后文件应与内存一致");

        // 原子写不残留临时文件
        assert!(!path.with_extension("tmp").exists(), "临时文件应已 rename");

        // 文件损坏 → 空队列降级
        std::fs::write(&path, b"not json {{{").unwrap();
        assert!(read_dm_pending_from(&path).is_empty(), "损坏文件应降级为空");
    }

    #[test]
    fn test_parse_fork_upto_validation() {
        // 不带 upto
        match parse_client_msg(r#"{"t":"fork","parent":"abc-123"}"#).unwrap() {
            ClientMsg::Fork { parent, upto } => {
                assert_eq!(parent, "abc-123");
                assert_eq!(upto, None);
            }
            _ => panic!("应为 Fork"),
        }
        // upto 为 null → None
        match parse_client_msg(r#"{"t":"fork","parent":"p","upto":null}"#).unwrap() {
            ClientMsg::Fork { upto, .. } => assert_eq!(upto, None),
            _ => panic!("应为 Fork"),
        }
        // upto 为非负整数
        match parse_client_msg(r#"{"t":"fork","parent":"p","upto":5}"#).unwrap() {
            ClientMsg::Fork { upto, .. } => assert_eq!(upto, Some(5)),
            _ => panic!("应为 Fork"),
        }
        // upto 为负数 / 字符串 / 浮点 → 报错
        assert!(parse_client_msg(r#"{"t":"fork","parent":"p","upto":-1}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"fork","parent":"p","upto":"5"}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"fork","parent":"p","upto":1.5}"#).is_err());
        // 缺 parent → 报错
        assert!(parse_client_msg(r#"{"t":"fork","upto":3}"#).is_err());
    }

    #[test]
    fn test_parse_other_msgs() {
        assert!(matches!(
            parse_client_msg(r#"{"t":"new_session"}"#).unwrap(),
            ClientMsg::NewSession
        ));
        match parse_client_msg(r#"{"t":"switch","id":"s1"}"#).unwrap() {
            ClientMsg::Switch(id) => assert_eq!(id, "s1"),
            _ => panic!("应为 Switch"),
        }
        match parse_client_msg(r#"{"t":"delete_session","id":"s2"}"#).unwrap() {
            ClientMsg::DeleteSession(id) => assert_eq!(id, "s2"),
            _ => panic!("应为 DeleteSession"),
        }
        match parse_client_msg(r#"{"t":"set_model","model":"glm-5.2"}"#).unwrap() {
            ClientMsg::SetModel(m) => assert_eq!(m, "glm-5.2"),
            _ => panic!("应为 SetModel"),
        }
    }

    #[test]
    fn test_parse_agent_msgs() {
        match parse_client_msg(r#"{"t":"agent_approve","name":"cfo"}"#).unwrap() {
            ClientMsg::AgentApprove(n) => assert_eq!(n, "cfo"),
            _ => panic!("应为 AgentApprove"),
        }
        match parse_client_msg(r#"{"t":"agent_reject","name":"bob"}"#).unwrap() {
            ClientMsg::AgentReject(n) => assert_eq!(n, "bob"),
            _ => panic!("应为 AgentReject"),
        }
        match parse_client_msg(r#"{"t":"agent_switch","name":"main"}"#).unwrap() {
            ClientMsg::AgentSwitch(n) => assert_eq!(n, "main"),
            _ => panic!("应为 AgentSwitch"),
        }
        // 缺 name 字段 → 报错
        assert!(parse_client_msg(r#"{"t":"agent_approve"}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"agent_reject"}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"agent_switch"}"#).is_err());
    }

    /// HOME 是进程级全局：改 HOME 的测试必须串行（r2-core 的 testutil 锁不导出，本 crate 自持一把）
    static HOME_LOCK: StdMutex<()> = StdMutex::new(());

    #[test]
    fn test_persona_config_overlay() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());

        agents::draft_profile("cfo", "CFO 参谋", "glm-x", "管钱", "soul").unwrap();
        agents::approve("cfo").unwrap();

        // 分身叠加：persona_dir / work_dir / session.dir / 模型覆盖（openai_compat 分支）
        let mut cfg = Config::default_config();
        cfg.model.provider = "openai_compat".into();
        cfg.model.openai_compat.model = "base-model".into();
        apply_persona("cfo", &mut cfg);
        let dir = agents::profile_dir("cfo");
        assert_eq!(cfg.agent.persona_dir.as_deref(), Some(dir.to_string_lossy().as_ref()));
        assert_eq!(cfg.agent.work_dir, dir.join("work").to_string_lossy());
        assert_eq!(cfg.session.dir, dir.join("sessions").to_string_lossy());
        assert_eq!(cfg.model.openai_compat.model, "glm-x");
        // sessions/work 目录被顺带创建
        assert!(dir.join("sessions").is_dir());
        assert!(dir.join("work").is_dir());

        // anthropic 分支模型覆盖
        let mut cfg = Config::default_config();
        cfg.model.provider = "anthropic".into();
        cfg.model.anthropic.model = "claude-base".into();
        apply_persona("cfo", &mut cfg);
        assert_eq!(cfg.model.anthropic.model, "glm-x");

        // 档案 model 为空 → 不覆盖
        agents::draft_profile("plain", "Plain", "", "", "").unwrap();
        agents::approve("plain").unwrap();
        let mut cfg = Config::default_config();
        cfg.model.openai_compat.model = "keep-me".into();
        apply_persona("plain", &mut cfg);
        assert_eq!(cfg.model.openai_compat.model, "keep-me");

        // main：完全不改动
        let mut cfg = Config::default_config();
        cfg.model.openai_compat.model = "keep-me".into();
        apply_persona(MAIN, &mut cfg);
        assert!(cfg.agent.persona_dir.is_none());
        assert_eq!(cfg.model.openai_compat.model, "keep-me");

        std::env::set_var("HOME", old_home);
    }

    #[test]
    fn test_persona_extensions_overlay() {
        // v0.14.0：AGENT.toml extensions=Some(清单) 时裁剪，None 时继承主配置
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());

        // None（默认档案）：继承主配置清单
        agents::draft_profile("inherit", "Inherit", "", "", "").unwrap();
        let mut cfg = Config::default_config();
        cfg.agent.extensions = vec!["evolution".into(), "tasks".into()];
        apply_persona("inherit", &mut cfg);
        assert_eq!(cfg.agent.extensions, vec!["evolution", "tasks"]);

        // Some(["tasks"])：裁剪后只剩 tasks
        agents::draft_profile("trimmed", "Trimmed", "", "", "").unwrap();
        let mut p = agents::load_profile("trimmed").unwrap();
        p.extensions = Some(vec!["tasks".to_string()]);
        agents::save_profile(&p).unwrap();
        let mut cfg = Config::default_config();
        apply_persona("trimmed", &mut cfg);
        assert_eq!(cfg.agent.extensions, vec!["tasks"]);

        std::env::set_var("HOME", old_home);
    }

    #[test]
    fn test_session_dir_for_switching() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());

        let (event_tx, _) = broadcast::channel(EVENT_CAPACITY);
        let state = WebState {
            tools: vec![],
            config: StdMutex::new(Config::default_config()),
            agent: Mutex::new(None),
            steer_tx: StdMutex::new(None),
            pending_prompt: StdMutex::new(None),
            event_tx,
            session_dir: "/main/sessions".to_string(),
            work_dir: "/main/work".to_string(),
            current_agent: StdMutex::new(MAIN.to_string()),
            group_running: StdMutex::new(HashMap::new()),
            group_seq: StdMutex::new(0),
            channels: StdMutex::new(HashMap::new()),
            dm_sessions: StdMutex::new(HashMap::new()),
            restarting: std::sync::atomic::AtomicBool::new(false),
            restart_ctx: StdMutex::new(None),
        };
        assert_eq!(session_dir_for(&state), "/main/sessions");
        *state.current_agent.lock().unwrap() = "cfo".to_string();
        assert_eq!(
            session_dir_for(&state),
            agents::profile_dir("cfo").join("sessions").to_string_lossy()
        );

        std::env::set_var("HOME", old_home);
    }

    #[test]
    fn test_valid_name() {
        assert!(valid_name("abc-123_def.skill"));
        assert!(!valid_name(""));
        assert!(!valid_name("../etc"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("a\\b"));
        assert!(!valid_name(".."));
    }

    #[test]
    fn test_state_json_shape() {
        // 用临时目录构造最小状态，验证快照结构（不起真实服务）
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default_config();
        config.session.dir = tmp.path().join("sessions").to_string_lossy().to_string();
        let session_dir = config.session.dir.clone();
        let (event_tx, _) = broadcast::channel(EVENT_CAPACITY);
        let state = WebState {
            tools: vec![json!({"name": "read", "desc": "读文件", "mcp": false})],
            config: StdMutex::new(config),
            agent: Mutex::new(None),
            steer_tx: StdMutex::new(None),
            pending_prompt: StdMutex::new(None),
            event_tx,
            session_dir,
            work_dir: tmp.path().to_string_lossy().to_string(),
            current_agent: StdMutex::new(MAIN.to_string()),
            group_running: StdMutex::new(HashMap::new()),
            group_seq: StdMutex::new(0),
            channels: StdMutex::new(HashMap::new()),
            dm_sessions: StdMutex::new(HashMap::new()),
            restarting: std::sync::atomic::AtomicBool::new(false),
            restart_ctx: StdMutex::new(None),
        };
        let v = state_json(&state);
        assert!(v["model"].is_string());
        assert!(v["agents"].is_array());
        assert_eq!(v["current_agent"], MAIN);
        assert!(v["sessions"].is_array());
        assert_eq!(v["tools"][0]["name"], "read");
        assert_eq!(v["tools"][0]["mcp"], false);
        assert!(v["sandbox"]["level"].is_string());
        assert!(v["sandbox"]["max_memory_mb"].is_number());
        assert!(v["prompt_sections"]["core"].is_string());
        assert_eq!(v["running"], false);
        assert!(v["current_session"].is_null());
    }

    // ═══ 群聊调度引擎测试 ═══

    /// 最小 WebState（临时目录，不起服务）
    fn make_test_state(session_dir: &str) -> WebState {
        let (event_tx, _) = broadcast::channel(EVENT_CAPACITY);
        WebState {
            tools: vec![],
            config: StdMutex::new(Config::default_config()),
            agent: Mutex::new(None),
            steer_tx: StdMutex::new(None),
            pending_prompt: StdMutex::new(None),
            event_tx,
            session_dir: session_dir.to_string(),
            work_dir: "/tmp".to_string(),
            current_agent: StdMutex::new(MAIN.to_string()),
            group_running: StdMutex::new(HashMap::new()),
            group_seq: StdMutex::new(0),
            channels: StdMutex::new(HashMap::new()),
            dm_sessions: StdMutex::new(HashMap::new()),
            restarting: std::sync::atomic::AtomicBool::new(false),
            restart_ctx: StdMutex::new(None),
        }
    }

    /// 临时群根 + 三人群（main + cfo + cto），走 r2-core 直建（不校验档案存在）
    fn make_test_group() -> (tempfile::TempDir, String, groups::GroupConfig) {
        let root = tempfile::tempdir().unwrap();
        let g = groups::create_group(
            root.path(),
            "评审会",
            &[(MAIN, "主人"), ("cfo", "CFO"), ("cto", "CTO")],
        )
        .unwrap();
        // 与生产一致：目录改名 group-<id>
        let sid = format!("group-{}", g.id);
        std::fs::rename(groups::group_dir(root.path(), &g.id), root.path().join(&sid)).unwrap();
        (root, sid, g)
    }

    #[test]
    fn test_parse_group_create() {
        match parse_client_msg(
            r#"{"t":"group_create","title":"评审会","members":[{"name":"cfo","display_name":"CFO"},{"name":"cto"}]}"#,
        )
        .unwrap()
        {
            ClientMsg::GroupCreate { title, members } => {
                assert_eq!(title, "评审会");
                assert_eq!(
                    members,
                    vec![("cfo".to_string(), "CFO".to_string()), ("cto".to_string(), String::new())]
                );
            }
            _ => panic!("应为 GroupCreate"),
        }
        // 空 members / 缺 title / members 非数组 → 报错
        assert!(parse_client_msg(r#"{"t":"group_create","title":"t","members":[]}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"group_create","members":[{"name":"cfo"}]}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"group_create","title":"t","members":"cfo"}"#).is_err());
        assert!(parse_client_msg(r#"{"t":"group_create","title":"t","members":[{"display_name":"x"}]}"#).is_err());
    }

    #[test]
    fn test_parse_group_msgs() {
        match parse_client_msg(r#"{"t":"group_prompt","id":"group-a","text":"大家好"}"#).unwrap() {
            ClientMsg::GroupPrompt { id, text } => {
                assert_eq!(id, "group-a");
                assert_eq!(text, "大家好");
            }
            _ => panic!("应为 GroupPrompt"),
        }
        match parse_client_msg(r#"{"t":"group_discuss","id":"group-a","topic":"预算"}"#).unwrap() {
            ClientMsg::GroupDiscuss { id, topic } => {
                assert_eq!(id, "group-a");
                assert_eq!(topic, "预算");
            }
            _ => panic!("应为 GroupDiscuss"),
        }
        match parse_client_msg(r#"{"t":"group_delegate","id":"group-a","topic":"年报","lead":"cfo"}"#).unwrap() {
            ClientMsg::GroupDelegate { id, topic, lead } => {
                assert_eq!(id, "group-a");
                assert_eq!(topic, "年报");
                assert_eq!(lead, "cfo");
            }
            _ => panic!("应为 GroupDelegate"),
        }
        assert!(matches!(
            parse_client_msg(r#"{"t":"group_pause","id":"group-a"}"#).unwrap(),
            ClientMsg::GroupPause(_)
        ));
        assert!(matches!(
            parse_client_msg(r#"{"t":"group_stop","id":"group-a"}"#).unwrap(),
            ClientMsg::GroupStop(_)
        ));
        assert!(matches!(
            parse_client_msg(r#"{"t":"group_revoke_lead","id":"group-a"}"#).unwrap(),
            ClientMsg::GroupRevokeLead(_)
        ));
        assert!(matches!(
            parse_client_msg(r#"{"t":"group_summary","id":"group-a"}"#).unwrap(),
            ClientMsg::GroupSummary(_)
        ));
        assert!(matches!(
            parse_client_msg(r#"{"t":"group_open","id":"group-a"}"#).unwrap(),
            ClientMsg::GroupOpen(_)
        ));
        match parse_client_msg(r#"{"t":"group_subtask_approve","id":"group-a","to":"cto"}"#).unwrap() {
            ClientMsg::GroupSubtaskApprove { id, to } => {
                assert_eq!(id, "group-a");
                assert_eq!(to, "cto");
            }
            _ => panic!("应为 GroupSubtaskApprove"),
        }
        // 缺字段 → 报错
        for bad in [
            r#"{"t":"group_prompt","id":"group-a"}"#,
            r#"{"t":"group_discuss","id":"group-a"}"#,
            r#"{"t":"group_delegate","id":"group-a","topic":"x"}"#,
            r#"{"t":"group_pause"}"#,
            r#"{"t":"group_open"}"#,
            r#"{"t":"group_subtask_approve","id":"group-a"}"#,
        ] {
            assert!(parse_client_msg(bad).is_err(), "{bad} 应报错");
        }
    }

    #[test]
    fn test_valid_group_sid() {
        assert!(valid_group_sid("group-550e8400-e29b-41d4-a716-446655440000"));
        assert!(!valid_group_sid("group-"));
        assert!(!valid_group_sid("abc"));
        assert!(!valid_group_sid("group-../etc"));
        assert!(!valid_group_sid("group-a/b"));
    }

    #[test]
    fn test_group_create_dir_structure() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());
        agents::draft_profile("cfo", "CFO", "", "", "").unwrap();
        agents::approve("cfo").unwrap();
        agents::draft_profile("cto", "CTO", "", "", "").unwrap();
        agents::approve("cto").unwrap();

        let session_dir = tmp.path().join("sessions");
        let (sid, g) = do_group_create(
            session_dir.to_str().unwrap(),
            "评审会",
            &[("cfo".to_string(), "CFO".to_string()), ("cto".to_string(), "CTO".to_string())],
        )
        .unwrap();
        assert!(sid.starts_with("group-"));
        let dir = session_dir.join(&sid);
        // group.json + stream.jsonl 落盘；owner 自动加入且 role=owner
        assert!(dir.join("group.json").is_file());
        assert!(dir.join("stream.jsonl").is_file());
        assert_eq!(g.members[0].name, MAIN);
        assert_eq!(g.members[0].role, "owner");
        // stream 首条 = StateChange idle
        let events = groups::read_stream(&dir);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            GroupEvent::StateChange { ref from_state, ref to_state, .. }
                if from_state == "idle" && to_state == "idle"
        ));
        // 不存在的 agent / 指定 main / 空标题 → 报错
        assert!(do_group_create(session_dir.to_str().unwrap(), "t", &[("ghost".into(), "".into())]).is_err());
        assert!(do_group_create(session_dir.to_str().unwrap(), "t", &[(MAIN.into(), "".into())]).is_err());
        assert!(do_group_create(session_dir.to_str().unwrap(), "  ", &[("cfo".into(), "".into())]).is_err());

        std::env::set_var("HOME", old_home);
    }

    #[test]
    fn test_group_entries_inject() {
        let (root, sid, _g) = make_test_group();
        let session_dir = root.path().to_string_lossy().to_string();
        let entries = group_entries(&session_dir);
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e["id"], json!(sid));
        assert_eq!(e["kind"], "group");
        assert_eq!(e["title"], "评审会");
        assert_eq!(e["members_count"], 3);
        assert_eq!(e["state"], "idle");
        // 普通 *.jsonl 列表不受群目录影响（list_sessions 只挑 .jsonl 文件）
        let plain = session::list_sessions(&session_dir).unwrap();
        assert!(plain.is_empty());
    }

    #[test]
    fn test_parse_mentions_done_delegate() {
        let (_root, _sid, g) = make_test_group();
        // @点名认群成员（含 main 主Agent——他也是同事）；user 不在成员表天然不可被点
        assert_eq!(parse_mentions("请 @cfo 报个数", &g), vec!["cfo".to_string()]);
        assert_eq!(parse_mentions("@main 你怎么看", &g), vec!["main".to_string()]);
        assert_eq!(parse_mentions("@cfo 和 @cto 都对", &g), vec!["cfo".to_string(), "cto".to_string()]);
        assert_eq!(parse_mentions("没有点名", &g), Vec::<String>::new());
        assert_eq!(parse_mentions("@ghost 不存在", &g), Vec::<String>::new());
        // 收敛信号
        assert!(has_done("综上 [DONE]"));
        assert!(!has_done("[DONE 还没收敛"));
        // 派卡指令
        assert_eq!(
            parse_delegate("规划如下 [DELEGATE @cto 拉取 Q3 数据] 以上"),
            Some(("cto".to_string(), "拉取 Q3 数据".to_string()))
        );
        assert_eq!(parse_delegate("[DELEGATE cfo 缺@号]"), None);
        assert_eq!(parse_delegate("[DELEGATE @cto]"), None); // 无任务描述
        assert_eq!(parse_delegate("没有指令"), None);
    }

    #[test]
    fn test_speaking_to_force_next_jump() {
        let (_root, _sid, mut g) = make_test_group();
        // 顺序 main → cfo → cto：点名 cto → speaking 置 cfo，下一位即 cto
        let sp = speaking_to_force_next(&g, "cto").unwrap();
        g.speaking = Some(sp);
        assert_eq!(groups::next_speaker(&g, Some(MAIN)).as_deref(), Some("cto"));
        // 点名 cfo → speaking 置 main
        let sp = speaking_to_force_next(&g, "cfo").unwrap();
        g.speaking = Some(sp);
        assert_eq!(groups::next_speaker(&g, Some(MAIN)).as_deref(), Some("cfo"));
        // 目标不存在 → None
        assert_eq!(speaking_to_force_next(&g, "ghost"), None);
    }

    #[test]
    fn test_budget_pause_path() {
        let (root, sid, _g) = make_test_group();
        let dir = root.path().join(&sid);
        groups::set_state(&dir, "discussing").unwrap();
        // 记账到顶仍放行
        assert!(group_add_tokens(&dir, 300_000));
        // 超 1 个 token → false（调度器据此走 group_pause_budget）
        assert!(!group_add_tokens(&dir, 1));
        let state = make_test_state(root.path().to_str().unwrap());
        group_pause_budget(&state, "group-x", &dir);
        let g2 = groups::load_group(&dir).unwrap();
        assert_eq!(g2.state, "paused");
        let events = groups::read_stream(&dir);
        assert!(matches!(events.last(), Some(GroupEvent::Error { text, .. }) if text.contains("预算耗尽")));
        // paused 后 budget 已超：used_tokens 落盘保留
        assert!(g2.used_tokens > 300_000);
    }

    #[test]
    fn test_group_state_smoke() {
        let (root, sid, _g) = make_test_group();
        let dir = root.path().join(&sid);
        // idle → discussing → summarized 状态落盘正确（无需真模型）
        let g = groups::set_state(&dir, "discussing").unwrap();
        assert_eq!(g.state, "discussing");
        let g = groups::set_state(&dir, "summarized").unwrap();
        assert_eq!(g.state, "summarized");
        // summarized 可重开继续聊（v0.9.1）；stopped 才是真终态
        assert!(groups::set_state(&dir, "discussing").is_ok());
        groups::set_state(&dir, "stopped").unwrap();
        assert!(groups::set_state(&dir, "discussing").is_err());
        // StateChange 事件入流
        let events = groups::read_stream(&dir);
        assert_eq!(events.len(), 4);
        assert!(matches!(events[1], GroupEvent::StateChange { ref from_state, ref to_state, .. } if from_state == "discussing" && to_state == "summarized"));
    }

    #[test]
    fn test_interject_keeps_speaking() {
        let (root, sid, _g) = make_test_group();
        let dir = root.path().join(&sid);
        groups::set_state(&dir, "discussing").unwrap();
        let mut g = groups::load_group(&dir).unwrap();
        g.speaking = Some("cfo".into());
        groups::save_group(&dir, &g).unwrap();
        // 人插话：只入流，不动 speaking（模拟 group_prompt discussing 分支）
        groups::append_event(&dir, &GroupEvent::message("user", "插一句")).unwrap();
        let g2 = groups::load_group(&dir).unwrap();
        assert_eq!(g2.speaking.as_deref(), Some("cfo"));
        assert_eq!(g2.state, "discussing");
    }

    #[test]
    fn test_group_note_failure_pause() {
        let (root, sid, _g) = make_test_group();
        let dir = root.path().join(&sid);
        groups::set_state(&dir, "discussing").unwrap();
        let state = make_test_state(root.path().to_str().unwrap());
        // 前两次失败：只记 Error，不暂停
        assert!(!group_note_failure(&state, "group-x", &dir, 1, "失败1"));
        assert!(!group_note_failure(&state, "group-x", &dir, 2, "失败2"));
        assert_eq!(groups::load_group(&dir).unwrap().state, "discussing");
        // 第三次：自动 paused
        assert!(group_note_failure(&state, "group-x", &dir, 3, "失败3"));
        assert_eq!(groups::load_group(&dir).unwrap().state, "paused");
        let events = groups::read_stream(&dir);
        assert!(events.iter().filter(|e| matches!(e, GroupEvent::Error { .. })).count() >= 3);
    }

    #[test]
    fn test_stream_context_caps() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // 60 条事件 → 只取最近 40 条
        for i in 0..60 {
            groups::append_event(dir, &GroupEvent::message("cfo", &format!("第{i}条"))).unwrap();
        }
        let ctx = stream_context(dir, 40, 12_000);
        assert!(!ctx.contains("第19条"));
        assert!(ctx.contains("第20条"));
        assert!(ctx.contains("第59条"));
        // 字符上限：超长事件流从头部截断
        let long = "字".repeat(500);
        for _ in 0..30 {
            groups::append_event(dir, &GroupEvent::message("cto", &long)).unwrap();
        }
        let ctx = stream_context(dir, 40, 12_000);
        assert!(ctx.starts_with("……（前文省略）"));
        assert!(ctx.chars().count() <= 12_000 + 20); // 截断标记少量余量
    }

    #[test]
    fn test_build_member_prompt_contents() {
        let (root, sid, g) = make_test_group();
        let dir = root.path().join(&sid);
        groups::append_event(&dir, &GroupEvent::message("user", "聊聊 Q3 预算")).unwrap();
        let prompt = build_member_prompt(&g, &dir, "cfo");
        assert!(prompt.contains("评审会"));
        assert!(prompt.contains("成员 cfo"));
        assert!(prompt.contains("- cfo（CFO，member）"));
        assert!(prompt.contains("聊聊 Q3 预算"));
        assert!(prompt.contains("[DONE]"));
        assert!(prompt.contains("[DELEGATE"));
    }

    // ═══ v0.16.1 批2：审批应答闭环 ═══

    #[test]
    fn test_approval_card_text() {
        let t = approval_card_text(7, "sudo apt install vim", "提权操作（sudo） [规则:sudo]");
        assert!(t.contains("🔐 授权请求 #7"), "{t}");
        assert!(t.contains("命令：sudo apt install vim"), "{t}");
        assert!(t.contains("理由：提权操作"), "{t}");
        assert!(t.contains("/approve 7 1"), "{t}");
        assert!(t.contains("/approve 7 2"), "{t}");
        assert!(t.contains("/approve 7 3"), "{t}");
        assert!(t.contains("/deny 7"), "{t}");
        assert!(t.contains("300 秒"), "{t}");
    }

    #[test]
    fn test_approval_card_text_truncates_long_command() {
        let long = "x".repeat(500);
        let t = approval_card_text(1, &long, "r");
        // 截 300 字符 + 省略号，绝不含完整 500 字
        assert!(!t.contains(&long), "超长命令必须截断");
        assert!(t.contains(&format!("{}…", "x".repeat(300))), "{t}");
    }

    /// 测试用最小 DmSession（hub 外挂，不起通道）
    fn make_test_dm_session(
        sess: AgentSession,
        hub: Option<Arc<r2_core::approval::ApprovalHub>>,
    ) -> Arc<DmSession> {
        let steer = sess.steer_handle();
        let activity = sess.activity_handle();
        Arc::new(DmSession {
            session: Mutex::new(sess),
            pending: StdMutex::new(VecDeque::new()),
            steer_tx: StdMutex::new(steer),
            activity: StdMutex::new(activity),
            resume_count: StdMutex::new(0),
            hub: StdMutex::new(hub),
        })
    }

    fn test_feishu_client() -> Arc<FeishuClient> {
        Arc::new(FeishuClient::new(FeishuConfig {
            app_id: String::new(),
            app_secret: String::new(),
            domain: String::new(),
        }))
    }

    fn test_agent_session(tmp: &tempfile::TempDir) -> AgentSession {
        let mut cfg = Config::default_config();
        cfg.session.dir = tmp.path().join("sessions").to_string_lossy().to_string();
        cfg.agent.work_dir = tmp.path().to_string_lossy().to_string();
        AgentSession::new(cfg).expect("建会话应成功")
    }

    #[tokio::test]
    async fn test_dm_slash_approve_three_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(make_test_state("/tmp/sessions"));
        let sess = test_agent_session(&tmp);
        let hub = sess.approvals().unwrap();
        let dm = make_test_dm_session(sess, Some(hub.clone()));
        let client = test_feishu_client();
        // 登记三条在途请求，分别用 1/2/3 档应答
        let t1 = hub.request("s", "sudo ls", "r1");
        let t2 = hub.request("s", "sudo ps", "r2");
        let t3 = hub.request("s", "npm -g i x", "r3");
        let r1 = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve 1 1").await.unwrap();
        assert!(r1.contains("已放行 #1（仅此一次）"), "{r1}");
        let r2 = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve 2 2").await.unwrap();
        assert!(r2.contains("已放行 #2（本会话）"), "{r2}");
        let r3 = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve 3 3").await.unwrap();
        assert!(r3.contains("已放行 #3（永远）"), "{r3}");
        use r2_core::approval::{Decision, Scope};
        assert_eq!(t1.rx.await.unwrap(), Decision::Allow(Scope::Once));
        assert_eq!(t2.rx.await.unwrap(), Decision::Allow(Scope::Session));
        assert_eq!(t3.rx.await.unwrap(), Decision::Allow(Scope::Forever));
        // 档位缺省 = 1
        let t4 = hub.request("s", "sudo top", "r4");
        let r4 = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve 4").await.unwrap();
        assert!(r4.contains("仅此一次"), "{r4}");
        assert_eq!(t4.rx.await.unwrap(), Decision::Allow(Scope::Once));
        // /deny
        let t5 = hub.request("s", "sudo kill", "r5");
        let r5 = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/deny 5").await.unwrap();
        assert!(r5.contains("已拒绝 #5"), "{r5}");
        assert_eq!(t5.rx.await.unwrap(), Decision::Deny);
    }

    #[tokio::test]
    async fn test_dm_slash_approve_bad_args() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(make_test_state("/tmp/sessions"));
        let sess = test_agent_session(&tmp);
        let hub = sess.approvals().unwrap();
        let dm = make_test_dm_session(sess, Some(hub.clone()));
        let client = test_feishu_client();
        // 缺 id / 非数字 id / 坏档位 / 未知 id
        let r = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve").await.unwrap();
        assert!(r.contains("用法"), "{r}");
        let r = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve abc").await.unwrap();
        assert!(r.contains("用法"), "{r}");
        let r = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve 1 9").await.unwrap();
        assert!(r.contains("未知档位"), "{r}");
        let r = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/approve 999").await.unwrap();
        assert!(r.contains("不存在或已超时"), "{r}");
        let r = dm_slash_command(&state, "main", Some(&dm), &client, "ou_t", "/deny 999").await.unwrap();
        assert!(r.contains("不存在或已超时"), "{r}");
        // 无会话（dm_sess None）→ 当前无会话
        let r = dm_slash_command(&state, "main", None, &client, "ou_t", "/approve 1").await.unwrap();
        assert!(r.contains("当前无会话"), "{r}");
    }

    #[tokio::test]
    async fn test_api_approve_json_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(make_test_state("/tmp/sessions"));
        // 无会话 → ok:false
        let v = api_approve(
            State(state.clone()),
            Json(json!({"id": 1, "decision": "allow", "scope": 1})),
        )
        .await
        .0;
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("无活动会话"), "{v}");
        // 装入会话 → resolve 闭环
        let sess = test_agent_session(&tmp);
        let hub = sess.approvals().unwrap();
        *state.agent.lock().await = Some(sess);
        let t = hub.request("s", "sudo ls", "r");
        let v = api_approve(
            State(state.clone()),
            Json(json!({"id": t.id, "decision": "allow", "scope": 2})),
        )
        .await
        .0;
        assert_eq!(v, json!({"ok": true, "resolved": true}));
        assert_eq!(
            t.rx.await.unwrap(),
            r2_core::approval::Decision::Allow(r2_core::approval::Scope::Session)
        );
        // 已答复的 id 再答 → resolved:false（已超时/不存在）
        let v = api_approve(
            State(state.clone()),
            Json(json!({"id": t.id, "decision": "deny"})),
        )
        .await
        .0;
        assert_eq!(v, json!({"ok": true, "resolved": false}));
        // 坏 decision
        let v = api_approve(
            State(state.clone()),
            Json(json!({"id": 1, "decision": "maybe"})),
        )
        .await
        .0;
        assert_eq!(v["ok"], false);
    }

    #[test]
    fn test_state_json_sandbox_degraded_field() {
        // v0.16.1：/api/state 快照带 sandbox_degraded（无会话 = null）
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default_config();
        config.session.dir = tmp.path().join("sessions").to_string_lossy().to_string();
        let (event_tx, _) = broadcast::channel(EVENT_CAPACITY);
        let state = WebState {
            tools: vec![],
            config: StdMutex::new(config),
            agent: Mutex::new(None),
            steer_tx: StdMutex::new(None),
            pending_prompt: StdMutex::new(None),
            event_tx,
            session_dir: tmp.path().to_string_lossy().to_string(),
            work_dir: tmp.path().to_string_lossy().to_string(),
            current_agent: StdMutex::new(MAIN.to_string()),
            group_running: StdMutex::new(HashMap::new()),
            group_seq: StdMutex::new(0),
            channels: StdMutex::new(HashMap::new()),
            dm_sessions: StdMutex::new(HashMap::new()),
            restarting: std::sync::atomic::AtomicBool::new(false),
            restart_ctx: StdMutex::new(None),
        };
        let v = state_json(&state);
        assert!(v["sandbox_degraded"].is_null(), "{v}");
    }

    // ═══ v0.17.0 重启通道：marker 与 plan 层测试（fire 层不进测试）═══

    #[test]
    fn test_restart_marker_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".r2/restart.marker");
        // 三种 notify 往返
        for notify in [
            RestartNotify::Feishu("ou_x".to_string()),
            RestartNotify::Console,
            RestartNotify::Silent,
        ] {
            write_restart_marker_to(&path, "原因A", &notify).unwrap();
            let (reason, got) = read_restart_marker_from(&path).unwrap();
            assert_eq!(reason, "原因A");
            assert_eq!(got, notify);
        }
        // 原子写不残留临时文件
        assert!(!path.with_extension("tmp").exists());
    }

    #[test]
    fn test_restart_marker_corrupt_and_missing_tolerant() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("restart.marker");
        // 不存在 → None
        assert!(read_restart_marker_from(&path).is_none());
        // 损坏 JSON → None
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_restart_marker_from(&path).is_none());
        // 缺字段 → None
        std::fs::write(&path, r#"{"ts":1}"#).unwrap();
        assert!(read_restart_marker_from(&path).is_none());
        // notify 类型未知 → None
        std::fs::write(&path, r#"{"ts":1,"reason":"r","notify":{"t":"pigeon"}}"#).unwrap();
        assert!(read_restart_marker_from(&path).is_none());
    }

    #[test]
    fn test_clear_restart_marker_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("restart.marker");
        // 不存在时删 = 无错
        clear_restart_marker_at(&path);
        write_restart_marker_to(&path, "r", &RestartNotify::Silent).unwrap();
        assert!(path.exists());
        clear_restart_marker_at(&path);
        assert!(!path.exists());
        // 再删一次仍无错（幂等）
        clear_restart_marker_at(&path);
    }

    #[tokio::test]
    async fn test_schedule_restart_plan_reentrant_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("restart.marker");
        let state = Arc::new(make_test_state("/tmp/sessions"));
        // 第一次成功 + marker 落盘
        assert!(schedule_restart_plan(
            &state,
            &marker,
            "第一次",
            &RestartNotify::Console
        ));
        let (reason, notify) = read_restart_marker_from(&marker).unwrap();
        assert_eq!(reason, "第一次");
        assert_eq!(notify, RestartNotify::Console);
        // 第二次被防重入拦下（false），marker 不被覆盖
        assert!(!schedule_restart_plan(
            &state,
            &marker,
            "第二次",
            &RestartNotify::Silent
        ));
        let (reason, _) = read_restart_marker_from(&marker).unwrap();
        assert_eq!(reason, "第一次");
        // flag 复位后可再调度（模拟 exec 失败恢复路径）
        state
            .restarting
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(schedule_restart_plan(
            &state,
            &marker,
            "第三次",
            &RestartNotify::Silent
        ));
    }

    #[test]
    fn test_restore_restart_ctx_console_clears_marker() {
        // Console/Silent：restore 时直接删 marker，不进 restart_ctx
        let tmp = tempfile::tempdir().unwrap();
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());
        let state = Arc::new(make_test_state("/tmp/sessions"));
        write_restart_marker_to(
            &restart_marker_path(),
            "console 触发",
            &RestartNotify::Console,
        )
        .unwrap();
        restore_restart_ctx(&state);
        assert!(!restart_marker_path().exists());
        assert!(state.restart_ctx.lock().unwrap().is_none());
        // Feishu：进 restart_ctx 等 Connected 回报，marker 保留
        write_restart_marker_to(
            &restart_marker_path(),
            "飞书触发",
            &RestartNotify::Feishu("ou_r".into()),
        )
        .unwrap();
        restore_restart_ctx(&state);
        assert!(restart_marker_path().exists());
        let ctx = state.restart_ctx.lock().unwrap().clone();
        assert_eq!(ctx, Some(("飞书触发".to_string(), RestartNotify::Feishu("ou_r".into()))));
        std::env::set_var("HOME", old_home);
    }

    // ═══ v0.19.0 自升级 ═══

    #[test]
    fn test_upgrade_slash_reply_states() {
        // 三种态 + 重启防重入命中
        let r = upgrade_slash_reply(&UpgradeSlash::Latest("0.19.0".into()));
        assert!(r.contains("已是最新版 0.19.0"), "{r}");
        let r = upgrade_slash_reply(&UpgradeSlash::QueryFailed("连接超时".into()));
        assert!(r.contains("查询失败（网络）"), "{r}");
        assert!(r.contains("连接超时"), "{r}");
        let r = upgrade_slash_reply(&UpgradeSlash::Upgraded("v0.19.0".into(), true));
        assert!(r.contains("已升级到 v0.19.0"), "{r}");
        assert!(r.contains("重启中"), "{r}");
        let r = upgrade_slash_reply(&UpgradeSlash::Upgraded("v0.19.0".into(), false));
        assert!(r.contains("已有重启在进行中"), "{r}");
        let r = upgrade_slash_reply(&UpgradeSlash::Failed("包内找不到 r2".into()));
        assert!(r.contains("升级失败"), "{r}");
        assert!(r.contains("保持当前版本"), "{r}");
    }

    #[test]
    fn test_upgrade_notify_texts() {
        let t = upgrade_notify_text("v0.19.0", "0.18.0");
        assert!(t.contains("📦 发现新版本 v0.19.0（当前 0.18.0）"), "{t}");
        assert!(t.contains("/upgrade"), "{t}");
        assert!(t.contains("upgrade 工具"), "{t}");
        let t = upgrade_auto_start_text("v0.19.0");
        assert!(t.contains("自动升级中"), "{t}");
        let t = upgrade_auto_failed_text("下载不完整");
        assert!(t.contains("自动升级失败：下载不完整"), "{t}");
        assert!(t.contains("保持当前版本"), "{t}");
    }

    #[test]
    fn test_collect_dm_targets() {
        let _g = HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var("HOME").unwrap_or_default();
        std::env::set_var("HOME", tmp.path());

        let state = Arc::new(make_test_state("/tmp/sessions"));
        // 无通道 → 空
        assert!(collect_dm_targets(&state).is_empty());
        // 注册两个通道：cfo 有 dm 目录（2 个 sid + 1 个 .pending + 1 个杂文件），
        // cto 无 dm 目录
        let dm_dir = agents::profile_dir("cfo").join("dm");
        std::fs::create_dir_all(&dm_dir).unwrap();
        std::fs::write(dm_dir.join("ou_1.sid"), "sid1").unwrap();
        std::fs::write(dm_dir.join("ou_2.sid"), "sid2").unwrap();
        std::fs::write(dm_dir.join("ou_3.pending"), "x").unwrap();
        std::fs::write(dm_dir.join("note.txt"), "x").unwrap();
        for name in ["cfo", "cto"] {
            state.channels.lock().unwrap().insert(
                name.to_string(),
                FeishuRuntime {
                    client: test_feishu_client(),
                    app_id: String::new(),
                    app_secret: String::new(),
                    status: ChannelStatus::Connected,
                    startup_recovered: true,
                },
            );
        }
        let mut targets = collect_dm_targets(&state);
        targets.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].0, "cfo");
        assert_eq!(targets[0].1, "ou_1");
        assert_eq!(targets[1].1, "ou_2");
        // .pending / 杂文件不收集；cto 无 dm 目录不收集
        assert!(!targets.iter().any(|t| t.1 == "ou_3"));
        assert!(targets.iter().all(|t| t.0 == "cfo"));

        std::env::set_var("HOME", old_home);
    }
}
