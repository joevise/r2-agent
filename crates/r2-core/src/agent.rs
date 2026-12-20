//! Agent 循环引擎：用户输入 → 模型流式响应 → 工具执行 → 输出

use crate::config::Config;
use crate::context::ContextManager;
use crate::events::AgentEvent;
#[cfg(feature = "l3-memory")]
use crate::memory::{EmbeddingProvider, MemoryStore};
use crate::model::{create_provider, ChunkStream, ModelProvider, ModelResult};
use crate::session::{Session, SessionEntry};
use crate::tools::ToolRegistry;
use crate::types::{Role, StreamChunk, ToolCall, UsageStats};
use futures_util::StreamExt;
use std::io::Write;

pub(crate) const SYSTEM_PROMPT: &str = "你是 R2，一个极简但可靠的 Rust Agent。";

/// 工具使用规范补充段：既定行为说明，跟随内核核心（不可覆盖）
const TOOL_USAGE_RULES: &str = "\
工具使用规范：
- 文件路径优先用相对 work_dir 的相对路径；不越出 work_dir 读写，除非用户明确要求。
- bash 命令有超时限制（默认 30 秒），长任务请拆分执行。
- 工具输出可能被截断，关键信息缺失时用更精确的范围重读。
- 执行有副作用的命令前，先向用户说明影响。
- 失败的输出也是信息：按错误提示调整策略，不要盲目重试。";

/// 单个人格/上下文文件的最大读取量：超过即截断，防撑爆上下文
const MAX_LAYER_BYTES: usize = 64 * 1024;

/// 在途工具活动探针（v0.12.4）：忙碌状态应答/深度心跳的信息源。
/// 工具执行前写入、结束后清空；cmd_preview 取命令参数前 80 字符。
#[derive(Debug, Clone)]
pub struct Activity {
    pub tool_name: String,
    pub cmd_preview: String,
    pub started_at: std::time::Instant,
}

/// 活动探针共享句柄（宿主在持锁跑 prompt 期间仍可旁路读取）
pub type ActivityHandle = std::sync::Arc<std::sync::Mutex<Option<Activity>>>;
/// 最近事件时间戳共享句柄（深度心跳的"有无新输出"判据）
pub type LastEventHandle = std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>;

/// system prompt 分层结果（壳展示用）：core 恒有，其余层按命中情况填充
#[derive(Debug, Clone, PartialEq)]
pub struct PromptSections {
    pub core: String,
    pub soul: Option<String>,
    pub agents: Option<String>,
    pub custom: Option<String>,
    /// 已安装技能清单（动态扫描 ~/.r2/skills，每次构建 prompt 时刷新）
    pub skills: Option<String>,
    /// 长期记忆 MEMORY.md（work_dir 跨会话持久层，v0.11.0）
    pub memory: Option<String>,
    /// Extension 注入的 prompt 段（title, content），按清单 resolve 序（v0.14.0）
    pub extensions: Vec<(String, String)>,
}

/// 用给定 home 展开路径开头的 ~（测试可注入假 home，隔离真实 ~/.r2）
fn expand_with_home(path: &str, home: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else if path == "~" {
        home.to_string()
    } else {
        path.to_string()
    }
}

/// 读取一个人格/上下文文件：不存在/读失败/全空白 → None；超 64KB 截断并加提示
fn read_layer(path: &str) -> Option<String> {
    let mut content = std::fs::read_to_string(path).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    if content.len() > MAX_LAYER_BYTES {
        // 退到最近的 UTF-8 字符边界再截断，避免切坏多字节字符
        let mut end = MAX_LAYER_BYTES;
        while end > 0 && !content.is_char_boundary(end) {
            end -= 1;
        }
        content.truncate(end);
        content.push_str("\n…（文件超过 64KB，已截断）");
    }
    Some(content)
}

/// 组装三层 system prompt（见 docs/web-harness-plan.md 第三节）：
/// 内核核心（不可覆盖）+ config 自定义（显式覆盖，优先）或 SOUL.md + AGENTS.md
/// 组装三层 system prompt（核心 + SOUL.md + AGENTS.md，可被 config.system_prompt 覆盖）。
/// 返回 (全文, 分段)；web 壳用分段做 PROMPT 面板展示。
pub fn build_system_prompt(config: &Config) -> (String, PromptSections) {
    let home = std::env::var("HOME").unwrap_or_default();
    build_system_prompt_with_home(config, &home)
}


/// 扫描技能目录 → 技能清单文本（system prompt 注入用）。
/// 双层归属（v0.9）：~/.r2/skills 全员共享 + {persona}/skills 个人私有（同名私有优先）。
/// 每个技能一行：名字 + frontmatter description（无则正文首行）。
fn scan_skills_layer(home: &str, persona_dir: Option<&str>) -> Option<String> {
    let mut dirs = Vec::new();
    if let Some(p) = persona_dir {
        dirs.push(format!("{p}/skills")); // 私有在前：同名时先入表
    }
    dirs.push(format!("{home}/.r2/skills"));
    // 收集（先到的同名胜出）
    let mut items: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !seen.insert(name.clone()) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(entry.path().join("SKILL.md")) else {
                continue;
            };
            let desc = skill_frontmatter_desc(&content);
            items.push((name, desc));
        }
    }
    if items.is_empty() {
        return None;
    }
    // read_dir 顺序随文件系统状态漂移，不排序会让 system prompt 前缀抖动、
    // 直接击穿 KV-cache 前缀命中——按名字排序保证跨调用字节级稳定
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let lines: Vec<String> = items.iter().map(|(n, d)| format!("- {n}：{d}")).collect();
    Some(format!(
        "以下技能已安装（共享目录 ~/.r2/skills）。任务匹配时主动使用：\n\
         先 bash 执行 cat ~/.r2/skills/<名字>/SKILL.md 阅读完整流程，再遵循执行。\n\
         安装新技能：写到 ~/.r2/skills/<名字>/SKILL.md（frontmatter 带 name/description）。\n\
         {}",
        lines.join("\n")
    ))
}


/// 提取 SKILL.md 描述：frontmatter description 优先，回退正文首条非空行
fn skill_frontmatter_desc(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.first().map(|l| l.trim()) == Some(&"---") {
        if let Some(end) = lines[1..].iter().position(|l| l.trim() == "---") {
            for l in &lines[1..=end] {
                let t = l.trim();
                if let Some(v) = t.strip_prefix("description:") {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if !v.is_empty() {
                        return v.chars().take(120).collect();
                    }
                }
            }
        }
    }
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
        .chars()
        .take(120)
        .collect()
}

fn build_system_prompt_with_home(config: &Config, home: &str) -> (String, PromptSections) {
    let core = format!("{SYSTEM_PROMPT}\n\n{TOOL_USAGE_RULES}");
    let mut full = core.clone();
    let mut sections = PromptSections {
        core,
        soul: None,
        agents: None,
        custom: None,
        skills: None,
        memory: None,
        extensions: Vec::new(),
    };

    // 技能层：动态扫描 ~/.r2/skills（装了自动可见，删了自动消失，零维护）。
    // 放最前且不受 custom 覆盖——能力感知必须始终可见，
    // 否则 agent 装了 skill 也不知道去哪找（实测病灶：去翻 ~/.claude/skills）。
    let persona_dir = config.agent.persona_dir.as_deref().map(|p| expand_with_home(p, home));
    let skills = scan_skills_layer(home, persona_dir.as_deref());
    if let Some(ref s) = skills {
        full.push_str("\n\n[已安装技能]\n");
        full.push_str(s);
        sections.skills = Some(s.clone());
    }
    // Extension prompt 段（v0.14.0）：原进化认知硬编码段迁为 evolution
    // extension 的 prompt_sections。与 skills 层同原则：能力感知始终可见，
    // custom 覆盖不跳过；注入顺序 = 清单 resolve 序（字节级稳定，防 KV-cache 抖动）
    for ext in crate::extensions::resolve_for(&config.agent) {
        for section in ext.prompt_sections() {
            full.push_str(&format!("\n\n[{}]\n", ext.title()));
            full.push_str(&section);
            sections
                .extensions
                .push((ext.title().to_string(), section));
        }
    }

    // 长期记忆层（v0.11.0）：work_dir/MEMORY.md 跨会话持久，agent 自维护。
    // 文件为空/不存在也注入规则——否则 agent 永远不知道该建立记忆
    // （实测病灶：换会话/重启即失忆，用户问「记得吗」只能瞎编）
    let work_dir = expand_with_home(&config.agent.work_dir, home);
    let mem_text = read_layer(&format!("{work_dir}/MEMORY.md"))
        .unwrap_or_else(|| "（空——遇到值得记住的事，主动建立本文件）".to_string());
    full.push_str("\n\n[长期记忆 MEMORY.md]\n");
    full.push_str(&mem_text);
    sections.memory = Some(mem_text);
    full.push_str(
        "\n\n[记忆规则]\n\
         · 用户身份与偏好、项目背景、重要决策与结论、踩过的坑：主动写入 work_dir/MEMORY.md\
         （用 write/edit 工具追加或编辑，绝不整篇覆盖丢失旧记忆）——它跨会话持久，是你的长期记忆\n\
         · 用户问「之前说过什么 / 你还记得吗」类问题：先用 history 工具查历史会话再回答，禁止凭空编造",
    );

    // config [agent] system_prompt 非空：显式覆盖，SOUL / AGENTS 两层跳过
    let custom = config.agent.system_prompt.trim();
    if !custom.is_empty() {
        full.push_str("\n\n[自定义配置]\n");
        full.push_str(custom);
        sections.custom = Some(custom.to_string());
        return (full, sections);
    }

    // SOUL 层（v0.9）：分身优先自己的 {persona}/SOUL.md（标题随之说明归属），
    // 无个人 SOUL 时回退全局人格——诚实降级，不静默吞掉人格。
    let soul_path = persona_dir
        .as_ref()
        .map(|p| format!("{p}/SOUL.md"))
        .unwrap_or_else(|| expand_with_home("~/.r2/SOUL.md", home));
    let soul_title = if persona_dir.is_some() { "[SOUL.md 分身人格]" } else { "[SOUL.md 全局人格]" };
    if let Some(soul) = read_layer(&soul_path) {
        full.push_str(&format!("\n\n{soul_title}\n"));
        full.push_str(&soul);
        sections.soul = Some(soul);
    }
    if let Some(agents) = read_layer(&format!("{work_dir}/AGENTS.md")) {
        full.push_str("\n\n[AGENTS.md 项目上下文]\n");
        full.push_str(&agents);
        sections.agents = Some(agents);
    }
    (full, sections)
}

/// R2 Agent：Provider + L1 上下文 + 工具注册表 + 配置 + 会话持久化
pub struct Agent {
    provider: Box<dyn ModelProvider>,
    context: ContextManager,
    tools: ToolRegistry,
    config: Config,
    /// 会话持久化（Option：会话目录不可写时不影响主流程，也保持既有测试不炸）
    session: Option<Session>,
    /// L3 跨会话记忆（l3_enabled=false 或打开失败时为 None）
    #[cfg(feature = "l3-memory")]
    memory: Option<MemoryStore>,
    /// L3 嵌入后端（与 memory 同生共死；API 后端失败时降级跳过记忆读写）
    #[cfg(feature = "l3-memory")]
    embedding: Option<Box<dyn EmbeddingProvider>>,
    /// 事件广播（库形态嵌入时由 AgentSession 注入；CLI 下为 None，行为不变）
    emitter: Option<tokio::sync::broadcast::Sender<AgentEvent>>,
    /// 中途转向通道（AgentSession / CLI 注入；未注入时行为与原来完全一致）
    steer_rx: Option<tokio::sync::mpsc::Receiver<String>>,
    /// 静音模式：为 true 时不向 stdout 打印（事件照常广播）
    quiet: bool,
    /// 会话生命周期的累计用量统计
    usage: UsageStats,
    /// 本轮 run 的硬信号采集（反思钩子原料）
    turn_signals: crate::evolution::TurnSignals,
    /// 本轮开始时的目标快照（结尾 diff → goal_set 记账）
    turn_start_goal: Option<String>,
    /// 本轮开始时的技能名快照（结尾 diff → 沉淀记账）
    turn_start_skills: Vec<String>,
    /// 本轮失败过的工具名（重试成功的检测依据）
    failed_tools: std::collections::HashSet<String>,
    /// 组装好的三层 system prompt 全文（壳展示用 effective_system_prompt）
    system_prompt: String,
    /// 最近一条 AgentEvent 的产出时刻（v0.12.4 深度心跳探针；emit 时刷新）
    last_event_at: LastEventHandle,
    /// 在途工具活动（v0.12.4 忙碌应答/深度心跳的信息源）
    activity: ActivityHandle,
    /// 行为钩子注册表（v0.13.0：核心循环只调点位；evolution 为第一个 hook 实现）
    hooks: crate::hooks::HookRegistry,
    /// 权限门中枢（v0.16.0：黄级命令的授权请求/三档答复/白名单/留痕）
    approvals: std::sync::Arc<crate::approval::ApprovalHub>,
    /// 沙箱降级标记：container 档但 namespaces 不可用（构造时探一次）——
    /// 权限门据此把黄级升红级
    sandbox_degraded: bool,
    /// 后台任务归属槽（v0.18.0 spawn/watch）：构造序 = 先建槽 → ExtCtx 带槽 →
    /// build_tools（spawn 工具持克隆）→ 槽入本字段；壳层经 set_watch_notify
    /// 写入 DM 归属，None = console（完成信号落盘但不主动唤醒）
    watch_slot: crate::watch::WatchSlot,
}

impl Agent {
    /// 组装钩子注册表（v0.14.0）：按清单 resolve extensions 收集 hooks。
    /// evolution_enabled=false（v0.13 兼容开关）时 resolve_for 已过滤掉
    /// evolution extension——反思/草稿/技能追踪全关（测试与嵌入宿主的确定性保障）
    fn build_hooks(
        config: &Config,
        approvals: &std::sync::Arc<crate::approval::ApprovalHub>,
    ) -> crate::hooks::HookRegistry {
        let mut hooks = crate::hooks::HookRegistry::new();
        // 权限门（v0.16.0）：approval_enabled 默认 true；先注册先判——
        // 高危/黄级命令在进化等副业 hook 之前短路
        if config.agent.approval_enabled {
            hooks.register(std::sync::Arc::new(crate::approval::ApprovalHook::new(
                approvals.clone(),
            )));
        }
        for ext in crate::extensions::resolve_for(&config.agent) {
            for h in ext.hooks() {
                hooks.register(h);
            }
        }
        hooks
    }

    /// 沙箱降级探测（构造时探一次存字段）：container 档但 namespaces 不可用
    fn probe_sandbox_degraded(config: &Config) -> bool {
        config.sandbox.level == "container" && !crate::namespaces::can_namespace()
    }

    /// 组装工具注册表（v0.14.0）：核心 5 工具恒注册 + 按清单 resolve 的
    /// Extension 工具注入 + MCP 外部工具连接（push_tool 逻辑不动）
    fn build_tools(config: &Config, watch_slot: &crate::watch::WatchSlot) -> ModelResult<ToolRegistry> {
        let mut tools = ToolRegistry::new_core(
            &config.agent.work_dir,
            &config.sandbox,
            &config.session.dir,
        )
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        let binding = config.mcp_write_path();
        let ext_ctx = crate::extensions::ExtCtx {
            work_dir: &config.agent.work_dir,
            session_dir: &config.session.dir,
            config_path: binding.as_deref(),
            watch_slot: Some(watch_slot),
            sandbox: Some(&config.sandbox),
        };
        for ext in crate::extensions::resolve_for(&config.agent) {
            tools.extend(ext.tools(&ext_ctx));
        }
        tools.connect_mcp(&config.mcp);
        Ok(tools)
    }

    pub fn new(config: Config) -> ModelResult<Self> {
        #[cfg(not(feature = "l3-memory"))]
        Self::warn_l3_not_compiled(&config);
        // 直接构造的 Config（未走 load_from_file）也在这里兜底做窗口自动预算
        let mut config = config;
        config.resolve_auto_budget();
        let mut provider = create_provider(&config)?;
        let max_tokens = config.agent.max_total_tokens;
        let (system_prompt, _sections) = build_system_prompt(&config);
        let context = ContextManager::new(&system_prompt, max_tokens, config.context.l1_threshold);
        let watch_slot = crate::watch::new_watch_slot();
        let tools = Self::build_tools(&config, &watch_slot)?;
        let session = Session::create(&crate::config::expand_tilde(&config.session.dir)).ok();
        // 会话 ID 透传给 provider（X-R2-Session 头）：排查假死可按会话聚合网关日志
        if let Some(s) = &session {
            provider.set_session_hint(s.id());
        }
        #[cfg(feature = "l3-memory")]
        let (memory, embedding) = Self::init_memory(&config);
        let approvals = std::sync::Arc::new(crate::approval::ApprovalHub::new());
        let hooks = Self::build_hooks(&config, &approvals);
        let sandbox_degraded = Self::probe_sandbox_degraded(&config);
        if sandbox_degraded {
            eprintln!(
                "⚠️ 沙箱降级：namespaces 不可用（userns 被拒），rlimits-only 模式——黄级操作将直接拒绝"
            );
        }
        Ok(Self {
            provider,
            context,
            tools,
            config,
            session,
            #[cfg(feature = "l3-memory")]
            memory,
            #[cfg(feature = "l3-memory")]
            embedding,
            emitter: None,
            steer_rx: None,
            quiet: false,
            usage: UsageStats::default(),
            turn_signals: crate::evolution::TurnSignals::default(),
            turn_start_goal: None,
            turn_start_skills: Vec::new(),
            failed_tools: std::collections::HashSet::new(),
            system_prompt,
            last_event_at: std::sync::Arc::new(std::sync::Mutex::new(None)),
            activity: std::sync::Arc::new(std::sync::Mutex::new(None)),
            hooks,
            approvals,
            sandbox_degraded,
            watch_slot,
        })
    }

    /// 恢复指定会话：读 JSONL 重建上下文，继续追加写
    pub fn resume(config: Config, session_id: &str) -> ModelResult<Self> {
        #[cfg(not(feature = "l3-memory"))]
        Self::warn_l3_not_compiled(&config);
        let mut config = config;
        config.resolve_auto_budget();
        let mut provider = create_provider(&config)?;
        let max_tokens = config.agent.max_total_tokens;
        let session_dir = crate::config::expand_tilde(&config.session.dir);
        let (session, messages) = Session::recover(&session_dir, session_id)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        provider.set_session_hint(session.id());
        // 累计用量一并恢复（取 JSONL 里最后一条 usage 快照）
        let usage = Session::recover_usage(&session_dir, session_id);
        let count = messages.len();
        let (system_prompt, _sections) = build_system_prompt(&config);
        let context = ContextManager::from_messages(
            &system_prompt,
            messages,
            max_tokens,
            config.context.l1_threshold,
        );
        let watch_slot = crate::watch::new_watch_slot();
        let tools = Self::build_tools(&config, &watch_slot)?;
        println!("已恢复会话 {session_id}（{count} 条历史消息）");
        #[cfg(feature = "l3-memory")]
        let (memory, embedding) = Self::init_memory(&config);
        let approvals = std::sync::Arc::new(crate::approval::ApprovalHub::new());
        let hooks = Self::build_hooks(&config, &approvals);
        let sandbox_degraded = Self::probe_sandbox_degraded(&config);
        let mut agent = Self {
            provider,
            context,
            tools,
            config,
            session: Some(session),
            #[cfg(feature = "l3-memory")]
            memory,
            #[cfg(feature = "l3-memory")]
            embedding,
            emitter: None,
            steer_rx: None,
            quiet: false,
            usage,
            turn_signals: crate::evolution::TurnSignals::default(),
            turn_start_goal: None,
            turn_start_skills: Vec::new(),
            failed_tools: std::collections::HashSet::new(),
            system_prompt,
            last_event_at: std::sync::Arc::new(std::sync::Mutex::new(None)),
            activity: std::sync::Arc::new(std::sync::Mutex::new(None)),
            hooks,
            approvals,
            sandbox_degraded,
            watch_slot,
        };
        // v0.12.6 持久化第一批 A：重启恢复时补写历史里缺结果的 tool_call
        // （崩溃时结果随进程蒸发，不补则下轮请求协议残废）。幂等。
        let patched = agent.interrupt_pending_tools_on_restart();
        if patched > 0 {
            println!("（重启恢复：补写 {patched} 条在途工具结果）");
        }
        Ok(agent)
    }

    /// 从某会话分叉并继续（上下文 = 父会话 upto 点 + 后续新对话）
    ///
    /// 流程：Session::branch 新建分支会话文件 → 继承消息灌入 L1 → 组装 Agent。
    /// 之后对话追加写到新会话文件，不碰父文件。
    pub fn branch_from(config: Config, parent_session_id: &str, upto: Option<usize>) -> ModelResult<Self> {
        #[cfg(not(feature = "l3-memory"))]
        Self::warn_l3_not_compiled(&config);
        let mut config = config;
        config.resolve_auto_budget();
        let mut provider = create_provider(&config)?;
        let max_tokens = config.agent.max_total_tokens;
        let session_dir = crate::config::expand_tilde(&config.session.dir);
        let (session, messages) = Session::branch(&session_dir, parent_session_id, upto)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        provider.set_session_hint(session.id());
        let count = messages.len();
        let new_id = session.id().to_string();
        let (system_prompt, _sections) = build_system_prompt(&config);
        let context = ContextManager::from_messages(
            &system_prompt,
            messages,
            max_tokens,
            config.context.l1_threshold,
        );
        let watch_slot = crate::watch::new_watch_slot();
        let tools = Self::build_tools(&config, &watch_slot)?;
        println!("已从会话 {parent_session_id} 分叉（继承 {count} 条消息，新会话 {new_id}）");
        #[cfg(feature = "l3-memory")]
        let (memory, embedding) = Self::init_memory(&config);
        let approvals = std::sync::Arc::new(crate::approval::ApprovalHub::new());
        let hooks = Self::build_hooks(&config, &approvals);
        let sandbox_degraded = Self::probe_sandbox_degraded(&config);
        let mut agent = Self {
            provider,
            context,
            tools,
            config,
            session: Some(session),
            #[cfg(feature = "l3-memory")]
            memory,
            #[cfg(feature = "l3-memory")]
            embedding,
            emitter: None,
            steer_rx: None,
            quiet: false,
            // 分支会话的用量从头累计（不继承父会话的用量快照）
            usage: UsageStats::default(),
            turn_signals: crate::evolution::TurnSignals::default(),
            turn_start_goal: None,
            turn_start_skills: Vec::new(),
            failed_tools: std::collections::HashSet::new(),
            system_prompt,
            last_event_at: std::sync::Arc::new(std::sync::Mutex::new(None)),
            activity: std::sync::Arc::new(std::sync::Mutex::new(None)),
            hooks,
            approvals,
            sandbox_degraded,
            watch_slot,
        };
        // 分支可能复制了父会话的残缺尾部（有 tool_call 无 tool_result）——同 resume 补写
        let patched = agent.interrupt_pending_tools_on_restart();
        if patched > 0 {
            println!("（分支恢复：补写 {patched} 条在途工具结果）");
        }
        Ok(agent)
    }

    /// 注入事件广播通道（嵌入方使用；CLI 不调用，输出行为不变）
    /// 写入后台任务归属（v0.18.0）：壳层在 DM 会话创建/重建后调用；
    /// spawn 工具 execute 时读槽决定 reg 归属与回执文案
    pub fn set_watch_notify(&self, n: crate::watch::WatchNotify) {
        *self.watch_slot.lock().expect("watch 槽锁中毒") = Some(n);
    }

    pub fn set_emitter(&mut self, emitter: tokio::sync::broadcast::Sender<AgentEvent>) {
        self.emitter = Some(emitter);
    }

    /// 权限门中枢句柄（v0.16.0；壳层审批 UI 经此答复/订阅——批2 接口）
    pub fn approvals(&self) -> std::sync::Arc<crate::approval::ApprovalHub> {
        self.approvals.clone()
    }

    /// 沙箱是否降级（namespaces 不可用 → rlimits-only，黄级操作按红级拒）
    pub fn sandbox_degraded(&self) -> bool {
        self.sandbox_degraded
    }

    /// 显式停全部 MCP 子进程（v0.17.0 进程重启收尾：exec 自替换不跑 Drop，
    /// 宿主 exec 前调用；常规退出路径 Drop 已覆盖，无需调用）
    pub fn shutdown_mcp(&self) {
        self.tools.shutdown_mcp();
    }

    /// 注入 steer 通道（AgentSession / CLI 用）：运行中可接收用户中途转向指令
    pub fn set_steer_channel(&mut self, rx: tokio::sync::mpsc::Receiver<String>) {
        self.steer_rx = Some(rx);
    }

    /// 取走未消费的 steer 消息（run 结束后宿主调用补投递——用户消息绝不静默丢）。
    /// 与 run 开头的排空互补：那边丢"非运行期注入"，这边把"收尾窗口落入"的还回去
    pub fn take_stale_steers(&mut self) -> Vec<String> {
        match self.steer_rx.as_mut() {
            Some(rx) => {
                let mut out = Vec::new();
                while let Ok(x) = rx.try_recv() {
                    out.push(x);
                }
                out
            }
            None => Vec::new(),
        }
    }

    /// 测试注入 Mock Provider（不走 create_provider 工厂）；
    /// 会话 ID 可得时同步 session hint（与构造路径行为一致）
    #[cfg(test)]
    pub(crate) fn set_provider(&mut self, p: Box<dyn ModelProvider>) {
        self.provider = p;
        let sid = self.session_id().map(|s| s.to_string());
        if let Some(sid) = sid {
            self.provider.set_session_hint(&sid);
        }
    }

    /// 静音开关：true 时不向 stdout 打印（事件照常广播）
    pub fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }

    /// 广播一条事件（无订阅者时忽略错误）。
    /// 每产出一条事件即刷新 last_event_at——深度心跳的"有无新输出"判据（v0.12.4）
    fn emit(&self, event: AgentEvent) {
        *self.last_event_at.lock().expect("事件探针锁中毒") = Some(std::time::Instant::now());
        if let Some(tx) = &self.emitter {
            let _ = tx.send(event);
        }
    }

    /// 输出一行提示：quiet 时只发事件不打印；否则打印 + 发事件
    fn notice(&self, text: String) {
        if !self.quiet {
            println!("{text}");
        }
        self.emit(AgentEvent::MessageUpdate(format!("{text}\n")));
    }

    /// 初始化 L3 跨会话记忆 + 嵌入后端：l3_enabled=false 或打开失败时为 (None, None)
    #[cfg(feature = "l3-memory")]
    fn init_memory(config: &Config) -> (Option<MemoryStore>, Option<Box<dyn EmbeddingProvider>>) {
        if !config.context.l3_enabled {
            return (None, None);
        }
        let embedding = crate::memory::build_embedding_provider(config);
        let path = crate::memory::memory_db_path(config);
        match MemoryStore::open(&path, embedding.id()) {
            Ok(m) => (Some(m), Some(embedding)),
            Err(e) => {
                tracing::warn!("L3 记忆库初始化失败（跳过）：{e}");
                (None, None)
            }
        }
    }

    /// 没开 feature 但配置开了 l3_enabled：启动时提示一行
    #[cfg(not(feature = "l3-memory"))]
    fn warn_l3_not_compiled(config: &Config) {
        if config.context.l3_enabled {
            eprintln!("[memory] l3_enabled=true 但 l3-memory 未编译（需 cargo build --features l3-memory），已跳过");
        }
    }

    /// 当前会话 ID（用于提示用户如何恢复）
    /// 会话历史消息（Console 切换/分叉后的 UI 回放用）
    pub fn messages(&self) -> &[crate::types::Message] {
        self.context.history()
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.id())
    }

    /// 当前 L1 中的历史消息条数（不含 system prompt / L2 摘要）
    pub fn history_len(&self) -> usize {
        self.context.history_len()
    }

    /// 清空当前上下文（/clear）：新建会话文件 + 重置 L1。
    /// L3 跨会话记忆（若启用）刻意保留不动——它是跨会话的。
    pub fn reset_context(&mut self) {
        self.session =
            Session::create(&crate::config::expand_tilde(&self.config.session.dir)).ok();
        self.context = ContextManager::new(
            &self.system_prompt,
            self.config.agent.max_total_tokens,
            self.config.context.l1_threshold,
        );
        // 新会话文件：用量统计一并清零
        self.usage = UsageStats::default();
    }

    /// 当前会话的累计用量统计
    pub fn usage(&self) -> &UsageStats {
        &self.usage
    }

    /// 组装好的三层 system prompt 全文（壳展示用）
    pub fn effective_system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// 最近一条 AgentEvent 的产出时刻（无事件 = None）
    pub fn last_event_at(&self) -> Option<std::time::Instant> {
        *self.last_event_at.lock().expect("事件探针锁中毒")
    }

    /// 最近事件时间戳共享句柄（宿主持锁跑 prompt 期间旁路读取用）
    pub fn last_event_handle(&self) -> LastEventHandle {
        self.last_event_at.clone()
    }

    /// 当前在途工具活动（克隆返回；空闲 = None）
    pub fn current_activity(&self) -> Option<Activity> {
        self.activity.lock().expect("activity 锁中毒").clone()
    }

    /// 活动探针共享句柄（宿主持锁跑 prompt 期间旁路读取用）
    pub fn activity_handle(&self) -> ActivityHandle {
        self.activity.clone()
    }

    /// 工具执行前写入在途活动（cmd_preview 取参数前 80 字符）
    fn set_activity(&self, tool_name: &str, arguments: &str) {
        let cmd_preview: String = arguments.chars().take(80).collect();
        *self.activity.lock().expect("activity 锁中毒") = Some(Activity {
            tool_name: tool_name.to_string(),
            cmd_preview,
            started_at: std::time::Instant::now(),
        });
    }

    /// 工具执行结束清空在途活动
    fn clear_activity(&self) {
        *self.activity.lock().expect("activity 锁中毒") = None;
    }

    /// 掐断补写（INCIDENT-20261007-ODIN P0-1）：宿主超时掐断 prompt future 后，
    /// 上下文末尾可能挂着"有 tool_calls 无 tool_result"的 assistant 消息
    /// （在途工具结果随 future 一起蒸发）——下轮请求协议残废，上下文全废。
    /// 扫描历史里所有缺结果的 tool_call，逐条补写合成 tool 消息
    /// （进 L1 上下文 + 走现有 JSONL append 落盘），返回补写条数。
    pub fn interrupt_pending_tools(&mut self) -> usize {
        const SYNTHETIC: &str =
            "（会话超时中断：该命令结果未知。请勿假设成功或失败；如需结果请重新执行或查询）";
        self.patch_pending_tools(SYNTHETIC)
    }

    /// 重启恢复补写（v0.12.6 持久化第一批 A）：进程崩溃/重启后 resume 的会话
    /// 历史里可能挂着"有 tool_call 无 tool_result"的残缺（在途结果随进程蒸发），
    /// 与掐断同构但来源不同——文案标注"进程重启"以区别于超时掐断。
    /// resume/branch_from 构造完成后调用一次；幂等（已补过的不再重复补）。
    pub fn interrupt_pending_tools_on_restart(&mut self) -> usize {
        const SYNTHETIC_RESTART: &str =
            "（进程重启：该命令结果未知。请勿假设成功或失败；如需结果请重新执行或查询）";
        self.patch_pending_tools(SYNTHETIC_RESTART)
    }

    fn patch_pending_tools(&mut self, synthetic: &str) -> usize {
        let history = self.context.history();
        // 已有结果的 call_id 集合
        let answered: std::collections::HashSet<&str> = history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        // 缺结果的 call_id（保持出现顺序，去重）
        let mut missing: Vec<String> = Vec::new();
        for m in history {
            if m.role != Role::Assistant {
                continue;
            }
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    if !answered.contains(c.id.as_str()) && !missing.contains(&c.id) {
                        missing.push(c.id.clone());
                    }
                }
            }
        }
        let mut patched = 0;
        for call_id in missing {
            // 上下文写不进去（如 token 预算满）就不落盘——两边保持一致，不制造新的残缺
            if self.context.add_tool_result(&call_id, synthetic).is_ok() {
                self.log_session(&SessionEntry::tool_result(&call_id, synthetic));
                patched += 1;
            }
        }
        patched
    }

    /// 追加会话记录；失败只告警不中断主流程
    fn log_session(&mut self, entry: &SessionEntry) {
        if let Some(session) = &mut self.session {
            if let Err(e) = session.append(entry) {
                tracing::warn!("会话持久化失败：{e}");
            }
        }
    }

    /// L2 压缩：把旧消息发给模型生成摘要
    ///
    /// v0.1 复用主模型做摘要（config.context.l2_summary_model 暂忽略，
    /// 独立的小模型做摘要是后续优化点）。
    /// 已有摘要时，让模型把旧摘要和新消息合并成一份新摘要。
    async fn summarize(&mut self, old_msgs: &[crate::types::Message]) -> ModelResult<String> {
        // 把待压缩消息转成可读对话文本
        let mut dialogue = String::new();
        for m in old_msgs {
            let role = match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };
            dialogue.push_str(&format!("[{role}] {}\n", m.content));
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    dialogue.push_str(&format!("[tool_call] {}({})\n", c.name, c.arguments));
                }
            }
        }

        let prompt = match self.context.l2_summary() {
            Some(old_summary) => format!(
                "以下是已有的会话历史摘要和新的对话内容。请把它们合并成一份简洁摘要，保留：关键决策、结论、重要文件路径、未完成任务、用户偏好。直接输出摘要内容，不要任何前缀。\n\n【已有摘要】\n{old_summary}\n\n【新对话内容】\n{dialogue}"
            ),
            None => format!(
                "把以下对话历史压缩成简洁摘要，保留：关键决策、结论、重要文件路径、未完成任务、用户偏好。直接输出摘要内容，不要任何前缀。\n\n{dialogue}"
            ),
        };

        let req = vec![crate::types::Message {
            role: Role::User,
            content: prompt,
            tool_calls: None,
            tool_call_id: None,
        }];
        // 摘要请求不带 tools
        // L2 摘要也计入用量：明细标不了就并入总数
        self.usage.input_tokens += crate::context::message_tokens(&req[0]) as u64;
        self.usage.llm_calls += 1;
        let mut stream = self.provider.chat_stream(&req, &[]).await?;
        let mut chunks = Vec::new();
        while let Some(item) = stream.next().await {
            chunks.push(item?);
        }
        let (text, _) = self.provider.parse_response(&chunks)?;
        self.usage.output_tokens += crate::context::estimate_tokens(&text) as u64;
        if text.trim().is_empty() {
            return Err("摘要模型返回空内容".into());
        }
        Ok(text.trim().to_string())
    }

    /// L2 压缩：超阈值时把旧消息交给模型摘要，腾出 L1 空间。
    /// 失败只告警不中断（调用方决定是否继续）。
    async fn compress_if_needed(&mut self) {
        if !self.context.should_compress() {
            return;
        }
        let Some(old_msgs) = self.context.take_compressible() else {
            return;
        };
        match self.summarize(&old_msgs).await {
            Ok(summary) => {
                self.notice(format!(
                    "\n[context] L1 超阈值，已压缩 {} 条历史消息",
                    old_msgs.len()
                ));
                // 摘要落盘：append-only，恢复时由 from_messages 重建
                self.log_session(&SessionEntry::message(
                    Role::System,
                    &format!("{}\n{}", crate::context::SUMMARY_PREFIX, summary),
                ));
                self.context.set_summary(summary);
            }
            Err(e) => {
                tracing::warn!("L2 压缩失败（跳过本轮）：{e}");
            }
        }
    }

    /// 强制压缩一次（v0.12.7 context-too-long 自救）：绕过阈值 take 出旧消息，
    /// 复用 L2 摘要路径（SUMMARY_PREFIX 落盘 + set_summary）。
    /// 摘要失败降级：旧消息直接丢弃，摘要位写截断说明。
    /// 返回是否确有旧消息被压缩（false = 无可压缩内容，调用方走原报错路径）。
    async fn force_compress_for_retry(&mut self) -> bool {
        let Some(old_msgs) = self.context.force_compressible() else {
            return false;
        };
        match self.summarize(&old_msgs).await {
            Ok(summary) => {
                self.notice(format!(
                    "\n[context] 模型报上下文超限，已强制压缩 {} 条历史消息并重试",
                    old_msgs.len()
                ));
                // 摘要落盘：append-only，恢复时由 from_messages 重建
                self.log_session(&SessionEntry::message(
                    Role::System,
                    &format!("{}\n{}", crate::context::SUMMARY_PREFIX, summary),
                ));
                self.context.set_summary(summary);
            }
            Err(e) => {
                tracing::warn!("强压摘要失败（降级为截断）：{e}");
                let placeholder = "（上下文超限，旧消息已截断）".to_string();
                self.notice(format!(
                    "\n[context] 模型报上下文超限，摘要生成失败，已截断 {} 条旧消息并重试",
                    old_msgs.len()
                ));
                self.log_session(&SessionEntry::message(
                    Role::System,
                    &format!("{}\n{}", crate::context::SUMMARY_PREFIX, placeholder),
                ));
                self.context.set_summary(placeholder);
            }
        }
        true
    }

    /// 模型流式调用（v0.12.7）：context-too-long 错误时强制压缩后单次重试。
    /// - 非 context 类错误：原样返回，不触发压缩
    /// - 无可压缩内容 / 重试仍超限：附「无法再压缩」提示后按原路径报错
    /// - 重试遇到其他错误：原样返回
    async fn chat_stream_with_ctx_retry(&mut self, messages: &[crate::types::Message]) -> ModelResult<ChunkStream> {
        match self
            .provider
            .chat_stream(messages, &self.tools.schemas())
            .await
        {
            Ok(s) => Ok(s),
            Err(e) => {
                let err_text = e.to_string();
                if !is_context_too_long_error(&err_text) {
                    return Err(e);
                }
                if !self.force_compress_for_retry().await {
                    return Err(format!(
                        "{err_text}（上下文已无法再压缩，请 /new 开新会话）"
                    )
                    .into());
                }
                // 重试用压缩后的上下文重建消息序列（原 messages 还是超限的那份）
                let retry_messages = self.context.build();
                match self
                    .provider
                    .chat_stream(&retry_messages, &self.tools.schemas())
                    .await
                {
                    Ok(s) => Ok(s),
                    Err(e2) => {
                        if is_context_too_long_error(&e2.to_string()) {
                            Err(format!(
                                "{e2}（上下文已无法再压缩，请 /new 开新会话）"
                            )
                            .into())
                        } else {
                            Err(e2)
                        }
                    }
                }
            }
        }
    }

    /// 处理一次用户输入，流式打印 assistant 输出，返回完整回复文本
    pub async fn run(&mut self, user_input: &str) -> ModelResult<String> {
        self.emit(AgentEvent::AgentStart);
        // 硬信号采集开始（每轮独立）
        self.turn_signals = crate::evolution::TurnSignals::default();
        self.failed_tools.clear();
        // 成长变化基线：本轮开始时的目标与技能（结尾 diff 记账）
        self.turn_start_goal = crate::evolution::read_goal();
        self.turn_start_skills = crate::evolution::list_skill_names();
        // 排空上一轮残留的 steer 消息——非运行时注入的指令不应影响本轮
        if let Some(rx) = self.steer_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }
        // 关键：在 add_user 之前先压缩——否则上下文快满时用户消息会先撞限报错，
        // 压缩永远没机会触发
        self.compress_if_needed().await;

        self.context.add_message(Role::User, user_input)?;
        self.log_session(&SessionEntry::message(Role::User, user_input));

        // L3：检索跨会话记忆（排除当前会话——它已在上下文里）
        #[cfg(feature = "l3-memory")]
        let memory_msg = self.recall_memory(user_input).await;

        let mut final_text = String::new();
        for turn in 0..self.config.agent.max_turns {
            // turn 循环内也保留检查（长回复多轮工具调用时 token 也会涨）
            self.compress_if_needed().await;

            #[allow(unused_mut)]
            let mut messages = self.context.build();
            // 瞬态注入：记忆消息插在 system_prompt 之后（index 1），
            // 不进 context.messages（不污染历史、不落盘 JSONL），只在 turn 0 注入一次
            #[cfg(feature = "l3-memory")]
            if turn == 0 {
                if let Some(msg) = &memory_msg {
                    messages.insert(1, msg.clone());
                }
            }
            // 用量统计：输入 = 本次发给模型的全部消息（含 system prompt / 摘要 / 记忆注入）
            // length 单次重试（v0.15.2）：双空 + finish_reason=length 时调大 max_tokens
            // 重发一次（同一 messages）；每次 attempt 都是一次真实计费调用，用量按次累计
            let mut length_retried = false;
            let (text, tool_calls, server_usage_seen, steered_msg, chunks) = 'attempt: loop {
                self.usage.input_tokens += messages
                    .iter()
                    .map(crate::context::message_tokens)
                    .sum::<usize>() as u64;
                self.usage.llm_calls += 1;
                // 本轮用量基线快照：服务端真实 usage（StreamChunk::Usage）到达时
                // 按「基线 + 服务端值」覆盖本轮估算；cached_tokens 为累计值直接累加
                let turn_base_input = self.usage.input_tokens;
                let turn_base_output = self.usage.output_tokens;
                let mut server_usage_seen = false;
                // context-too-long 时此处内部会强压 + 单次重试（v0.12.7）
                let mut stream = self
                    .chat_stream_with_ctx_retry(&messages)
                    .await
                    .map_err(|e| format!("模型请求失败（第 {} 轮）：{}", turn + 1, e))?;

                let mut chunks: Vec<StreamChunk> = Vec::new();
                // 流收尾原因（v0.15.2）：空响应守卫据此区分 length/content_filter/stop
                let mut last_finish: Option<String> = None;
                // 把 steer 通道临时拿出 self：select 的流分支要借用 self（emit/quiet），
                // 不能同时持有 self.steer_rx 的可变借用。循环结束后放回。
                let mut steer_rx = self.steer_rx.take();
                let mut steered_msg: Option<String> = None;
                loop {
                    tokio::select! {
                        item = stream.next() => match item {
                            Some(Ok(chunk)) => {
                                match &chunk {
                                    StreamChunk::Delta(s) => {
                                        if !self.quiet {
                                            print!("{s}");
                                            let _ = std::io::stdout().flush();
                                        }
                                        self.emit(AgentEvent::MessageUpdate(s.clone()));
                                    }
                                    // 思考流：不打印 stdout（保持 CLI 干净），广播事件给壳层展示，
                                    // 并计入输出用量（思考 token 是计费的）
                                    StreamChunk::Reasoning(s) => {
                                        self.usage.output_tokens +=
                                            crate::context::estimate_tokens(s) as u64;
                                        self.emit(AgentEvent::Thinking(s.clone()));
                                    }
                                    // 服务端真实用量：校正本轮估算（0 值字段不动，
                                    // 兼容 Anthropic start/delta 分块上报）
                                    StreamChunk::Usage {
                                        input_tokens,
                                        output_tokens,
                                        cached_tokens,
                                    } => {
                                        if *input_tokens > 0 {
                                            self.usage.input_tokens =
                                                turn_base_input + input_tokens;
                                        }
                                        if *output_tokens > 0 {
                                            self.usage.output_tokens =
                                                turn_base_output + output_tokens;
                                        }
                                        self.usage.cached_tokens += cached_tokens;
                                        server_usage_seen = true;
                                    }
                                    StreamChunk::Finish(reason) => {
                                        last_finish = Some(reason.clone());
                                    }
                                    _ => {}
                                }
                                chunks.push(chunk);
                            }
                            Some(Err(e)) => {
                                if !self.quiet {
                                    println!();
                                }
                                self.steer_rx = steer_rx;
                                return Err(format!("流式响应中断：{e}").into());
                            }
                            None => break,   // 流正常结束
                        },
                        // 没装 steer 通道时此分支永远 pending，行为与原来完全一致
                        msg = async {
                            match steer_rx.as_mut() {
                                Some(rx) => rx.recv().await,
                                None => std::future::pending().await,
                            }
                        } => match msg {
                            Some(m) => {
                                steered_msg = Some(m);
                                break; // 抛弃当前流（stream drop 即断开连接）
                            }
                            None => steer_rx = None, // 发送端已关闭：当作无 steer 通道
                        },
                    }
                }
                self.steer_rx = steer_rx;
                if !self.quiet {
                    println!();
                }

                // steer 处理：流被放弃后，带着部分输出 + 新指令继续下一轮（不重试）
                if steered_msg.is_some() {
                    break 'attempt (String::new(), vec![], server_usage_seen, steered_msg, chunks);
                }

                let (text, tool_calls) = self
                    .provider
                    .parse_response(&chunks)
                    .map_err(|e| format!("解析模型响应失败：{e}"))?;
                // length 单次重试（v0.15.2）：双空 + finish_reason=length = 思考耗尽输出
                // 预算。max_tokens 翻倍（封顶 65536）重发一次；重试仍空才进守卫报错。
                // 只对 length 生效：content_filter 重试无用，EOF 由 v0.12.7 网络面覆盖
                if text.trim().is_empty()
                    && tool_calls.is_empty()
                    && last_finish.as_deref() == Some("length")
                    && !length_retried
                {
                    length_retried = true;
                    let cur = self.provider.current_max_tokens();
                    let cur = if cur > 0 {
                        cur
                    } else {
                        crate::models::max_output_for(self.config.current_model())
                    };
                    let new = cur.saturating_mul(2).min(65536);
                    self.provider.set_max_tokens_override(new);
                    if !self.quiet {
                        println!("[length] 输出预算被思考耗尽（finish_reason=length），max_tokens 调大到 {new} 自动重试一次…");
                    }
                    continue 'attempt;
                }
                // 空响应守卫（v0.5.3）：流被提前掐断时正文与工具调用双空。
                // 已知触发：GLM 内容审查（code 1301）在思考阶段掐流——HTTP 200、
                // reasoning_content 正常流动、无 finish_reason 直接 EOF；工具结果
                // （如新闻检索）含敏感内容时必触发，且该内容留在会话历史里会
                // 持续触发。不拦截的话回合循环会静默写空消息结束——用户侧表现为
                // "调了工具但不回复"。v0.15.2：带 finish_reason 证据化分支文案
                validate_turn_output(&text, &tool_calls, last_finish.as_deref())?;
                break 'attempt (text, tool_calls, server_usage_seen, steered_msg, chunks);
            };

            // steer 处理：流被放弃后，带着部分输出 + 新指令继续下一轮
            if let Some(steer) = steered_msg {
                self.handle_steer(&chunks, &steer)?;
                continue;
            }
            // 用量统计：输出 = 回复文本 + 工具调用参数
            // （服务端已上报真实 output 时跳过估算，避免双计）
            if !server_usage_seen {
                self.usage.output_tokens += crate::context::estimate_tokens(&text) as u64;
                for tc in &tool_calls {
                    self.usage.output_tokens += (crate::context::estimate_tokens(&tc.arguments)
                        + crate::context::estimate_tokens(&tc.name))
                        as u64;
                }
            }
            self.context.add_assistant_with_tools(&text, tool_calls.clone())?;
            self.log_session(&SessionEntry::assistant(&text, tool_calls.clone()));
            final_text = text;

            if tool_calls.is_empty() {
                break;
            }

            // 逐个执行工具调用，结果回灌上下文后继续下一轮循环
            // 权限门需要真实 session_id（session 白名单 keyed by session_id）——
            // 提前取出避免与 &mut provider 借用冲突
            let tool_session_id = self.session_id().unwrap_or("").to_string();
            for call in &tool_calls {
                self.emit(AgentEvent::ToolCall {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                self.set_activity(&call.name, &call.arguments);
                // 钩子点位（工具前）：返回 Some(文案) = 拦截，文案直接作为工具结果
                let intercepted = {
                    let ctx = crate::hooks::HookCtx {
                        provider: &mut *self.provider,
                        signals: &self.turn_signals,
                        task_summary: "",
                        work_dir: &self.config.agent.work_dir,
                        session_id: &tool_session_id,
                        emitter: self.emitter.as_ref(),
                        goal_baseline: None,
                        skills_baseline: &[],
                        sandbox_degraded: self.sandbox_degraded,
                    };
                    self.hooks.fire_tool_start(call, &ctx).await
                };
                let result = match intercepted {
                    Some(text) => {
                        self.clear_activity();
                        text
                    }
                    None => {
                        let r = self.tools.execute(call).await;
                        self.clear_activity();
                        r
                    }
                };
                let tool_ok = !result.starts_with("ERROR");
                // 钩子点位（工具后）：技能使用追踪等（evolution hook 在此记账）
                {
                    let ctx = crate::hooks::HookCtx {
                        provider: &mut *self.provider,
                        signals: &self.turn_signals,
                        task_summary: "",
                        work_dir: &self.config.agent.work_dir,
                        session_id: &tool_session_id,
                        emitter: self.emitter.as_ref(),
                        goal_baseline: None,
                        skills_baseline: &[],
                        sandbox_degraded: self.sandbox_degraded,
                    };
                    self.hooks.fire_tool_end(call, tool_ok, &ctx).await;
                }
                // 硬信号采集：ERROR 前缀 = 工具失败；曾失败的工具成功 = 重试爬出
                if result.starts_with("ERROR") {
                    let preview_e: String = result.chars().take(160).collect();
                    self.turn_signals.tool_errors.push((call.name.clone(), preview_e));
                    self.failed_tools.insert(call.name.clone());
                } else if self.failed_tools.remove(call.name.as_str()) {
                    self.turn_signals.retries_recovered += 1;
                }
                let preview: String = result.chars().take(80).collect();
                if !self.quiet {
                    println!("\n[tool] {} → {}...", call.name, preview);
                }
                self.emit(AgentEvent::ToolResult {
                    name: call.name.clone(),
                    output: result.clone(),
                });
                self.context.add_tool_result(&call.id, &result)?;
                self.log_session(&SessionEntry::tool_result(&call.id, &result));
            }
            // 每轮结束落一个检查点
            self.log_session(&SessionEntry::checkpoint(turn + 1));

            // 工具间隙检查 steer（非阻塞）。刻意放在整轮工具执行完之后检查：
            // 中途丢弃剩余 tool_calls 会让 assistant 消息挂着没结果的工具调用，
            // 破坏上下文完整性。语义：本轮全部工具结果已入上下文，
            // steer 作为新 user 消息追加后直接继续外层 turn 循环。
            let mut gap_msgs: Vec<String> = Vec::new();
            if let Some(rx) = self.steer_rx.as_mut() {
                while let Ok(msg) = rx.try_recv() {
                    gap_msgs.push(msg);
                }
            }
            if !gap_msgs.is_empty() {
                self.handle_steer(&[], &gap_msgs.join("\n"))?;
                continue;
            }
        }

        // L3：存一轮 Q&A（session 可能为 None——持久化失败场景，用 "unknown" 代替）
        #[cfg(feature = "l3-memory")]
        if let (Some(memory), Some(embedding)) = (&self.memory, &self.embedding) {
            let session_id = self.session_id().unwrap_or("unknown");
            // query / answer 两次嵌入并行；API 后端失败时降级：本轮不存，不阻塞主流程
            let (qv, av) = tokio::join!(
                embedding.embed(user_input),
                embedding.embed(&final_text)
            );
            match (qv, av) {
                (Ok(qv), Ok(av)) => {
                    if let Err(e) = memory
                        .store(
                            session_id,
                            user_input,
                            &final_text,
                            &qv,
                            &av,
                            self.config.context.embedding.supersede_threshold,
                        )
                        .await
                    {
                        tracing::warn!("L3 记忆写入失败：{e}");
                    }
                }
                (q, a) => {
                    let err = q.err().or_else(|| a.err()).unwrap_or_default();
                    tracing::warn!("L3 嵌入计算失败（本轮不写入记忆）：{err}");
                }
            }
        }
        // 用量：UsageUpdate 事件在 Done 前发出（嵌入方可订阅），累计值落盘 JSONL
        self.emit(AgentEvent::UsageUpdate(self.usage.clone()));
        self.log_session(&SessionEntry::usage(&self.usage));
        self.emit(AgentEvent::Done {
            final_text: final_text.clone(),
        });
        if !self.quiet {
            println!("[usage] {}", self.usage_line());
        }
        // 收尾钩子点位：Done 之后跑（用户已见到回复）。EvolutionHook 在此做
        // 反思（教训落进化流）→ 聚类起草（无条件检查，幂等保护 = 同名技能已存在时
        // write_draft_skill 拒绝）→ 成长变化记账（目标/技能 diff → 事件 + git 快照）。
        let task_summary: String = user_input.chars().take(200).collect();
        let session_id = self.session_id().unwrap_or("unknown").to_string();
        // 收尾钩子 30s 上限：副业（进化）不得无限占用会话锁——
        // 8/23 大Joe 实测：回复已显示，但钩子的 LLM 调用还在锁内跑，
        // 此时发消息吃 "prompt in flight" 闭门羹
        let mut ctx = crate::hooks::HookCtx {
            provider: &mut *self.provider,
            signals: &self.turn_signals,
            task_summary: &task_summary,
            work_dir: &self.config.agent.work_dir,
            session_id: &session_id,
            emitter: self.emitter.as_ref(),
            goal_baseline: self.turn_start_goal.as_deref(),
            skills_baseline: &self.turn_start_skills,
            sandbox_degraded: self.sandbox_degraded,
        };
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.hooks.fire_turn_end(&mut ctx),
        )
        .await;
        Ok(final_text)
    }

    /// 组装 [usage] 行：token 统计恒有；命中注册表时追加成本估算
    fn usage_line(&self) -> String {
        let base = format!(
            "输入 {} tok · 输出 {} tok · 调用 {} 次",
            crate::models::format_tokens(self.usage.input_tokens),
            crate::models::format_tokens(self.usage.output_tokens),
            self.usage.llm_calls
        );
        match crate::models::estimate_cost(self.config.current_model(), &self.usage) {
            Some(cost) => format!("{base} · 累计成本 ≈ ¥{cost:.2}"),
            None => base, // 未知模型只显示 token 不显示价格
        }
    }

    /// steer 统一处理：保留已收到的文本部分（半截工具调用 JSON 不可用，全部丢弃），
    /// 追加中断标注和 [用户中途指令] 消息，广播 Steered 事件
    fn handle_steer(&mut self, chunks: &[StreamChunk], steer: &str) -> ModelResult<()> {
        // 用户中途转向 = 最强纠正信号（反思原料）
        self.turn_signals.steers.push(steer.to_string());
        // 只取文本部分拼 partial_text
        let partial_text: String = chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Delta(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        if !partial_text.trim().is_empty() {
            // 追加标注——让模型知道上次没说完
            let annotated = format!("{}\n(此回复被用户中途打断)", partial_text);
            self.context.add_assistant_with_tools(&annotated, vec![])?;
            self.log_session(&SessionEntry::assistant(&annotated, vec![]));
        }
        let steer_msg = format!("[用户中途指令] {steer}");
        self.context.add_message(Role::User, &steer_msg)?;
        self.log_session(&SessionEntry::message(Role::User, &steer_msg));
        self.emit(AgentEvent::Steered(steer.to_string()));
        if !self.quiet {
            println!("\n[steer] 收到中途指令，转向中…");
        }
        Ok(())
    }

    /// L3：检索跨会话记忆，非空则构造一条注入消息（不进 context.messages）
    ///
    /// 嵌入/检索失败（含模型签名不匹配）只告警并跳过——记忆是增强不是依赖。
    #[cfg(feature = "l3-memory")]
    async fn recall_memory(&self, user_input: &str) -> Option<crate::types::Message> {
        let memory = self.memory.as_ref()?;
        let embedding = self.embedding.as_ref()?;
        let current = self.session_id().unwrap_or("unknown");
        let qv = match embedding.embed(user_input).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("L3 查询嵌入失败（跳过记忆检索）：{e}");
                return None;
            }
        };
        let hits = match memory.search(&qv, 3, 0.30, current).await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("L3 记忆检索失败：{e}");
                return None;
            }
        };
        if hits.is_empty() {
            return None;
        }
        self.notice(format!("\n[memory] 唤起 {} 条跨会话记忆", hits.len()));
        let mut content = String::from("【跨会话记忆】以下是你（R2）在之前会话中的相关经历：");
        for hit in &hits {
            let answer: String = hit.answer.chars().take(400).collect();
            content.push_str(&format!("\n- 用户曾问：{}\n  你答：{}", hit.query, answer));
        }
        Some(crate::types::Message {
            role: Role::System,
            content,
            tool_calls: None,
            tool_call_id: None,
        })
    }
}


/// provider 错误是否为 context 超限（v0.12.7）：两 provider 文案 + Kimi/智谱变体，
/// 不区分大小写、子串匹配。命中时 run 循环走强压重试路径。
fn is_context_too_long_error(e: &str) -> bool {
    let s = e.to_lowercase();
    const PATTERNS: &[&str] = &[
        // OpenAI 系
        "context_length_exceeded",
        "maximum context length",
        // Anthropic 系
        "prompt is too long",
        "context window",
        // Kimi/智谱常见变体
        "input length and max_tokens exceed context limit",
    ];
    PATTERNS.iter().any(|p| s.contains(p))
}

/// 空响应守卫：正文与工具调用双空 = 流被掐断的显式错误（不静默成功）。
/// 已知触发：GLM 内容审查（1301）在思考阶段掐流——HTTP 200、reasoning 正常、
/// 无 finish_reason 直接 EOF；工具结果（如新闻检索）含敏感内容时必触发，
/// 且该内容留在会话历史会持续触发。不拦截则回合循环静默写空消息——
/// 用户侧表现为"调了工具但不回复"。
/// v0.15.2：带 finish_reason 证据化分支（length/content_filter/stop 各给真凶文案；
/// length 分支到达此处说明自动调大重试已失败）
fn validate_turn_output(
    text: &str,
    tool_calls: &[ToolCall],
    last_finish: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if text.trim().is_empty() && tool_calls.is_empty() {
        let msg = match last_finish {
            Some("length") => "模型返回空响应（正文与工具调用均为空）。\n\
                真凶：输出预算被思考耗尽（finish_reason=length，已自动调大 max_tokens 重试仍空）——\n\
                请在 config 调大 [model.openai_compat].max_output_tokens 或换思考预算更省的模型"
                .to_string(),
            Some("content_filter") => "模型返回空响应（正文与工具调用均为空）。\n\
                确认内容审查拦截（finish_reason=content_filter）——上下文含敏感内容，新建会话可恢复"
                .to_string(),
            Some("stop") => "模型返回空响应（正文与工具调用均为空）。\n\
                模型空思考即停（finish_reason=stop）——直接重试即可"
                .to_string(),
            _ => "模型返回空响应（正文与工具调用均为空）。常见原因：\n\
                 1) 内容审查拦截（如 GLM 1301：会话上下文可能含敏感内容，例如新闻/检索结果——新建会话即可恢复，旧会话历史会持续触发）\n\
                 2) 流被网络中断提前掐断（直接重试即可）"
                .to_string(),
        };
        return Err(msg.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_validate_turn_output_empty_rejected() {
        // 双空 = 掐流，必须显式报错（不静默）
        let r = validate_turn_output("", &[], None);
        assert!(r.is_err(), "双空必须报错");
        let msg = r.unwrap_err().to_string();
        assert!(
            msg.contains("内容审查") && msg.contains("新建会话"),
            "错误信息要给出路：{msg}"
        );
    }

    #[test]
    fn test_validate_turn_output_valid_passes() {
        // 有正文 / 有工具调用 / 两者都有 → 均通过
        assert!(validate_turn_output("你好", &[], None).is_ok());
        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        };
        assert!(validate_turn_output("", std::slice::from_ref(&call), None).is_ok());
        // 纯空白正文 + 无调用 = 仍算空
        assert!(validate_turn_output("   \n  ", &[], None).is_err());
        // 有 finish 证据但正文非空：照常通过（证据只用于双空分支）
        assert!(validate_turn_output("你好", &[], Some("length")).is_ok());
    }

    /// v0.15.2：守卫四分支证据化文案
    #[test]
    fn test_validate_turn_output_finish_branches() {
        // length：点名思考耗尽 + 出路（调 config 或换模型）
        let msg = validate_turn_output("", &[], Some("length"))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("输出预算被思考耗尽"), "{msg}");
        assert!(msg.contains("finish_reason=length"), "{msg}");
        assert!(msg.contains("max_output_tokens"), "{msg}");
        // content_filter：确认审查 + 新建会话出路
        let msg = validate_turn_output("", &[], Some("content_filter"))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("内容审查拦截"), "{msg}");
        assert!(msg.contains("content_filter"), "{msg}");
        assert!(msg.contains("新建会话"), "{msg}");
        // stop：空思考即停，直接重试
        let msg = validate_turn_output("", &[], Some("stop"))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("空思考即停"), "{msg}");
        assert!(msg.contains("直接重试"), "{msg}");
        // 未知 finish 值：回退通用双因文案
        let msg = validate_turn_output("", &[], Some("tool_calls"))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("内容审查") && msg.contains("网络"), "{msg}");
    }

    use super::*;
    use crate::model::ChunkStream;
    use crate::types::{Message, ToolCall, ToolSchema};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Mock Provider：第 0 次调用先吐"第一段"再挂起等 gate（steer 测试在此打断）；
    /// 后续调用直接吐"最终回复"结束。parse_response 只聚合文本（不产生工具调用）。
    struct MockProvider {
        gate: tokio::sync::watch::Receiver<bool>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for MockProvider {
        fn id(&self) -> &str {
            "mock"
        }

        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
        ) -> ModelResult<ChunkStream> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.clone();
            let stream = futures_util::stream::unfold((n, 0usize), move |(n, step)| {
                let mut gate = gate.clone();
                async move {
                    match (n, step) {
                        (0, 0) => Some((Ok(StreamChunk::Delta("第一段".to_string())), (n, 1))),
                        (0, 1) => {
                            // 挂起等 gate 打开；steer 打断时这里永远不会恢复
                            while !*gate.borrow() {
                                if gate.changed().await.is_err() {
                                    break; // 发送端关闭：放行，避免挂死
                                }
                            }
                            Some((Ok(StreamChunk::Delta("第二段".to_string())), (n, 2)))
                        }
                        (0, 2) => Some((Ok(StreamChunk::Done), (n, 3))),
                        (_, 0) => Some((Ok(StreamChunk::Delta("最终回复".to_string())), (n, 1))),
                        (_, 1) => Some((Ok(StreamChunk::Done), (n, 2))),
                        _ => None,
                    }
                }
            });
            Ok(Box::pin(stream))
        }

        fn parse_response(&self, chunks: &[StreamChunk]) -> ModelResult<(String, Vec<ToolCall>)> {
            let text: String = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::Delta(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            Ok((text, vec![]))
        }
    }

    fn test_agent(tmp: &tempfile::TempDir, gate: tokio::sync::watch::Receiver<bool>) -> Agent {
        let mut config = Config::default_config();
        config.session.dir = tmp.path().to_string_lossy().to_string();
        // work_dir 也指向临时目录：避免拾取仓库根 AGENTS.md 污染 system prompt 相关断言
        config.agent.work_dir = tmp.path().to_string_lossy().to_string();
        // v0.13.0：测试关进化钩子——收尾不再有意外模型调用，调用计数断言恢复精确
        config.agent.evolution_enabled = false;
        let mut agent = Agent::new(config).unwrap();
        agent.set_provider(Box::new(MockProvider {
            gate,
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        agent.set_quiet(true);
        agent
    }

    #[tokio::test]
    async fn test_steer_during_stream() {
        let tmp = tempfile::tempdir().unwrap();
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
        let mut agent = test_agent(&tmp, gate_rx);
        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel(32);
        agent.set_steer_channel(steer_rx);

        // 用块包裹：run future 持有 agent 的可变借用，出块即释放
        let reply = {
            let run = agent.run("任务");
            tokio::pin!(run);
            let driver = async {
                // 等 run 进入流式等待 gate，再注入 steer
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                steer_tx.send("改口令".to_string()).await.unwrap();
                // 兜底：即使 steer 没生效也打开 gate 让流程走完（断言失败而不是挂死）
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let _ = gate_tx.send(true);
            };
            let (result, _) = tokio::join!(run, driver);
            result.expect("run 应成功完成")
        };
        assert_eq!(reply, "最终回复");

        let messages = agent.context.build();
        assert!(
            messages
                .iter()
                .any(|m| m.role == Role::User && m.content == "[用户中途指令] 改口令"),
            "上下文应包含 [用户中途指令]，实际：{messages:?}"
        );
        assert!(
            messages.iter().any(|m| m.role == Role::Assistant
                && m.content.contains("第一段")
                && m.content.contains("(此回复被用户中途打断)")),
            "上下文应保留半截文本并带中断标注，实际：{messages:?}"
        );
    }

    #[tokio::test]
    async fn test_stale_steer_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        // gate 常开：流不挂起，run 正常走完
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let mut agent = test_agent(&tmp, gate_rx);
        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel(32);
        agent.set_steer_channel(steer_rx);
        // 无 run 时注入一条——应被 run 开头排空丢弃
        steer_tx.send("陈旧指令".to_string()).await.unwrap();

        let reply = agent.run("正常任务").await.expect("run 应成功");
        assert_eq!(reply, "第一段第二段");
        let messages = agent.context.build();
        assert!(
            !messages.iter().any(|m| m.content.contains("陈旧指令")),
            "陈旧 steer 不应进入上下文，实际：{messages:?}"
        );
    }

    // 注：工具间隙 steer 的确定性测试需要 mock 出完整工具调用 JSON + ToolRegistry 配合，
    // 构造复杂度高、收益低，v0.2 跳过。

    #[tokio::test]
    async fn test_usage_stats_and_jsonl_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        // gate 常开：一轮直接走完（1 次模型调用）
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let mut agent = test_agent(&tmp, gate_rx);
        let session_id = agent.session_id().unwrap().to_string();

        agent.run("统计用量").await.expect("run 应成功");
        assert!(agent.usage().input_tokens > 0);
        assert!(agent.usage().output_tokens > 0);
        assert_eq!(agent.usage().llm_calls, 1);

        // usage 记录已落盘 JSONL（每轮结束 append 累计值）
        let dir = tmp.path().to_string_lossy().to_string();
        let disk = Session::recover_usage(&dir, &session_id);
        assert_eq!(disk.llm_calls, 1);
        assert_eq!(disk.input_tokens, agent.usage().input_tokens);
        assert_eq!(disk.output_tokens, agent.usage().output_tokens);

        // 恢复会话：usage 一并恢复，再跑一轮在累计值上继续
        let mut config = Config::default_config();
        config.session.dir = dir;
        config.agent.evolution_enabled = false; // 收尾钩子不调模型，计数精确
        let mut agent2 = Agent::resume(config, &session_id).expect("resume 应成功");
        assert_eq!(agent2.usage().llm_calls, 1);
        let (_g2, gate_rx2) = tokio::sync::watch::channel(true);
        agent2.set_provider(Box::new(MockProvider {
            gate: gate_rx2,
            calls: Arc::new(AtomicUsize::new(1)), // 直接走"最终回复"分支
        }));
        agent2.set_quiet(true);
        agent2.run("继续").await.expect("run 应成功");
        assert_eq!(agent2.usage().llm_calls, 2);
        assert!(agent2.usage().input_tokens > disk.input_tokens);
    }

    #[test]
    fn test_interrupt_pending_tools() {
        // INCIDENT-20261007-ODIN P0-1：掐断后挂空的 tool_calls 补写合成 tool_result
        let tmp = tempfile::tempdir().unwrap();
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let mut agent = test_agent(&tmp, gate_rx);
        let sid = agent.session_id().unwrap().to_string();
        // 构造假死现场：assistant 挂两个 tool_calls，只有 c1 有结果（c2 在途蒸发）
        agent
            .context
            .add_message(Role::User, "跑两个命令")
            .expect("加消息应成功");
        agent
            .context
            .add_assistant_with_tools(
                "好的",
                vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                ],
            )
            .expect("加 assistant 应成功");
        agent.context.add_tool_result("c1", "ok").expect("加结果应成功");

        let n = agent.interrupt_pending_tools();
        assert_eq!(n, 1, "只补写缺结果的 c2");

        // 合成消息存在、call_id 对应
        let history = agent.context.history();
        let synth: Vec<_> = history
            .iter()
            .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c2"))
            .collect();
        assert_eq!(synth.len(), 1, "合成消息应恰好一条：{history:?}");
        assert!(synth[0].content.contains("会话超时中断"));

        // 协议完整：每个 tool_call 都有对应 result
        let answered: std::collections::HashSet<&str> = history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        for m in history {
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    assert!(answered.contains(c.id.as_str()), "{} 缺 tool_result", c.id);
                }
            }
        }

        // 幂等：再调一次无补写
        assert_eq!(agent.interrupt_pending_tools(), 0);

        // 合成结果已走 JSONL 落盘（recover 可见）
        let dir = tmp.path().to_string_lossy().to_string();
        let (_s, msgs) = Session::recover(&dir, &sid).expect("recover 应成功");
        assert!(
            msgs.iter()
                .any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c2")),
            "合成 tool_result 应落盘：{msgs:?}"
        );
    }

    #[test]
    fn test_resume_patches_pending_tools_on_restart() {
        // v0.12.6 持久化第一批 A：resume 路径自动补写"有 tool_call 无 tool_result"的
        // 残缺（崩溃时在途结果随进程蒸发），文案标注"进程重启"；再 resume 幂等不重复补
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        // 构造崩溃现场会话文件：assistant 挂 c1/c2，只有 c1 有结果（c2 随进程蒸发）
        let mut session = Session::create(&dir).expect("建会话应成功");
        let sid = session.id().to_string();
        session
            .append(&SessionEntry::message(Role::User, "跑两个命令"))
            .expect("append 应成功");
        session
            .append(&SessionEntry::assistant(
                "好的",
                vec![
                    ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() },
                    ToolCall { id: "c2".into(), name: "bash".into(), arguments: "{}".into() },
                ],
            ))
            .expect("append 应成功");
        session
            .append(&SessionEntry::tool_result("c1", "ok"))
            .expect("append 应成功");
        drop(session);

        let mut config = Config::default_config();
        config.session.dir = dir.clone();
        let agent = Agent::resume(config, &sid).expect("resume 应成功");

        // 补写完成：c2 有合成结果，文案标注进程重启（非超时掐断）
        let history = agent.context.history();
        let synth: Vec<_> = history
            .iter()
            .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c2"))
            .collect();
        assert_eq!(synth.len(), 1, "合成消息应恰好一条：{history:?}");
        assert!(synth[0].content.contains("进程重启"), "文案应标注重启来源：{synth:?}");

        // 协议完整：每个 tool_call 都有对应 result
        let answered: std::collections::HashSet<&str> = history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        for m in history {
            if let Some(calls) = &m.tool_calls {
                for c in calls {
                    assert!(answered.contains(c.id.as_str()), "{} 缺 tool_result", c.id);
                }
            }
        }

        // 合成结果已落盘
        let (_s, msgs) = Session::recover(&dir, &sid).expect("recover 应成功");
        let disk_synth = msgs
            .iter()
            .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c2"))
            .count();
        assert_eq!(disk_synth, 1, "合成 tool_result 应落盘且仅一条：{msgs:?}");

        // 幂等：再 resume 一次不重复补
        let mut config2 = Config::default_config();
        config2.session.dir = dir;
        let agent2 = Agent::resume(config2, &sid).expect("再 resume 应成功");
        let history2 = agent2.context.history();
        let synth2 = history2
            .iter()
            .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c2"))
            .count();
        assert_eq!(synth2, 1, "再 resume 不应重复补写：{history2:?}");
    }

    #[test]
    fn test_current_activity_lifecycle() {
        // v0.12.4：在途活动探针 写入/读取/清除
        let tmp = tempfile::tempdir().unwrap();
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let agent = test_agent(&tmp, gate_rx);
        assert!(agent.current_activity().is_none(), "初始无在途活动");
        agent.set_activity("bash", "ls -la /tmp");
        let act = agent.current_activity().expect("写入后应可读");
        assert_eq!(act.tool_name, "bash");
        assert_eq!(act.cmd_preview, "ls -la /tmp");
        assert!(act.started_at.elapsed().as_secs() < 5);
        // 句柄与访问器同源（宿主旁路读取路径）
        assert!(agent.activity_handle().lock().unwrap().is_some());
        agent.clear_activity();
        assert!(agent.current_activity().is_none(), "清除后应为 None");
        assert!(agent.activity_handle().lock().unwrap().is_none());
    }

    #[test]
    fn test_activity_cmd_preview_truncated_80() {
        // cmd_preview 取命令参数前 80 字符
        let tmp = tempfile::tempdir().unwrap();
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let agent = test_agent(&tmp, gate_rx);
        let long = "x".repeat(200);
        agent.set_activity("bash", &long);
        let act = agent.current_activity().unwrap();
        assert_eq!(act.cmd_preview.chars().count(), 80);
        // 短参数不截断
        agent.set_activity("read", "a.md");
        assert_eq!(agent.current_activity().unwrap().cmd_preview, "a.md");
    }

    #[tokio::test]
    async fn test_last_event_at_refreshed_by_run() {
        // v0.12.4：run 产出事件后 last_event_at 应被刷新
        let tmp = tempfile::tempdir().unwrap();
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let mut agent = test_agent(&tmp, gate_rx);
        assert!(agent.last_event_at().is_none(), "未跑时无事件");
        agent.run("任务").await.expect("run 应成功");
        let t = agent.last_event_at().expect("run 后应有事件时间戳");
        assert!(t.elapsed().as_secs() < 5);
        // 句柄与访问器同源
        assert_eq!(agent.last_event_handle().lock().unwrap().is_some(), true);
    }

    #[test]
    fn test_agent_construction() {
        let config = Config::default_config();
        let agent = Agent::new(config);
        assert!(agent.is_ok());
    }

    #[test]
    fn test_agent_construction_bad_provider() {
        let mut config = Config::default_config();
        config.model.provider = "unknown".to_string();
        assert!(Agent::new(config).is_err());
    }

    /// 造一个 work_dir 指向临时目录的配置，home 用另一个临时目录隔离真实 ~/.r2
    fn prompt_fixture() -> (tempfile::TempDir, tempfile::TempDir, Config) {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut config = Config::default_config();
        config.agent.work_dir = work.path().to_string_lossy().to_string();
        (home, work, config)
    }

    #[test]
    fn test_prompt_core_only() {
        // 无 SOUL / AGENTS / 自定义配置 → 只有内核核心段
        let (home, _work, config) = prompt_fixture();
        let (full, sections) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert!(full.starts_with(SYSTEM_PROMPT));
        assert!(full.contains("工具使用规范"));
        assert!(!full.contains("[SOUL.md"));
        assert!(!full.contains("[AGENTS.md"));
        assert!(!full.contains("[自定义配置]"));
        // 默认清单下 evolution extension 恒附 prompt 段（fixture 无技能目录）：
        // core 是前缀而非全部
        assert!(full.starts_with(sections.core.as_str()), "内核段必须是前缀");
        assert_eq!(sections.extensions.len(), 1, "默认应注入 evolution 段");
        let (title, content) = &sections.extensions[0];
        assert!(full.contains(&format!("\n\n[{title}]\n{content}")));
        assert!(sections.soul.is_none() && sections.agents.is_none() && sections.custom.is_none());
    }

    /// v0.14.0 字节级等价 golden：默认配置（全装 extensions、无技能/SOUL/AGENTS/记忆文件）
    /// 下 build_system_prompt 输出必须与 v0.13 内嵌实现逐字节一致。
    /// golden 文件从 v0.13.0 实跑抓取（1655 字节，无尾部换行；勿用编辑器重存防加换行）。
    const DEFAULT_PROMPT_GOLDEN: &str = include_str!("../tests/golden/default_system_prompt.txt");

    #[test]
    fn test_prompt_default_golden_bytes() {
        let (home, _work, config) = prompt_fixture();
        let (full, _) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert_eq!(full, DEFAULT_PROMPT_GOLDEN, "默认 prompt 字节级漂移");
    }

    #[test]
    fn test_prompt_evolution_disabled_drops_extension_section() {
        // evolution_enabled=false（v0.13 兼容开关）：evolution 被过滤，
        // 无 prompt 段注入（v0.13 关开关行为保持）
        let (home, _work, mut config) = prompt_fixture();
        config.agent.evolution_enabled = false;
        let (_full, sections) =
            build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert!(sections.extensions.is_empty());
    }

    #[test]
    fn test_prompt_with_soul() {
        let (home, _work, config) = prompt_fixture();
        std::fs::create_dir_all(home.path().join(".r2")).unwrap();
        std::fs::write(home.path().join(".r2/SOUL.md"), "温和而坚定").unwrap();
        let (full, sections) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert!(full.contains("[SOUL.md 全局人格]\n温和而坚定"));
        assert_eq!(sections.soul.as_deref(), Some("温和而坚定"));
        assert!(sections.agents.is_none());
    }

    #[test]
    fn test_prompt_with_agents() {
        let (home, work, config) = prompt_fixture();
        std::fs::write(work.path().join("AGENTS.md"), "本项目用 Rust").unwrap();
        let (full, sections) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert!(full.contains("[AGENTS.md 项目上下文]\n本项目用 Rust"));
        assert_eq!(sections.agents.as_deref(), Some("本项目用 Rust"));
        assert!(sections.soul.is_none());
    }

    #[test]
    fn test_prompt_soul_then_agents_order() {
        // 两层都有：SOUL 在前，AGENTS 在后
        let (home, work, config) = prompt_fixture();
        std::fs::create_dir_all(home.path().join(".r2")).unwrap();
        std::fs::write(home.path().join(".r2/SOUL.md"), "人格").unwrap();
        std::fs::write(work.path().join("AGENTS.md"), "项目").unwrap();
        let (full, _) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        let i_soul = full.find("[SOUL.md 全局人格]").unwrap();
        let i_agents = full.find("[AGENTS.md 项目上下文]").unwrap();
        assert!(i_soul < i_agents, "SOUL 段应在 AGENTS 段之前：{full}");
    }

    #[test]
    fn test_prompt_custom_overrides_layers() {
        // system_prompt 配置非空：只留 核心+[自定义配置]，SOUL/AGENTS 被跳过
        let (home, work, mut config) = prompt_fixture();
        std::fs::create_dir_all(home.path().join(".r2")).unwrap();
        std::fs::write(home.path().join(".r2/SOUL.md"), "人格").unwrap();
        std::fs::write(work.path().join("AGENTS.md"), "项目").unwrap();
        config.agent.system_prompt = "只听我\u{7684}".to_string();
        let (full, sections) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert!(full.contains("[自定义配置]\n只听我\u{7684}"));
        assert!(!full.contains("[SOUL.md"));
        assert!(!full.contains("[AGENTS.md"));
        assert_eq!(sections.custom.as_deref(), Some("只听我\u{7684}"));
        assert!(sections.soul.is_none() && sections.agents.is_none());
    }

    #[test]
    fn test_prompt_layer_truncated_at_64kb() {
        // 超过 64KB 的文件截断并带提示
        let (home, work, config) = prompt_fixture();
        std::fs::write(work.path().join("AGENTS.md"), "a".repeat(100 * 1024)).unwrap();
        let (full, sections) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        let agents = sections.agents.expect("应有 AGENTS 段");
        assert!(agents.len() <= MAX_LAYER_BYTES + 64, "截断后超长：{}", agents.len());
        assert!(agents.ends_with("已截断）"));
        // extension prompt 段（~400B）+ 记忆规则块（~500B）恒定附加于 core 之后：
        // 边界放宽到 +2048 覆盖恒定段（v0.11.0 记忆层）
        assert!(full.len() < sections.core.len() + MAX_LAYER_BYTES + 2048);
    }

    #[test]
    fn test_prompt_work_dir_tilde_expand() {
        // work_dir = "~/proj" 时用注入的 home 展开并读到 AGENTS.md
        let (home, _work, mut config) = prompt_fixture();
        config.agent.work_dir = "~/proj".to_string();
        std::fs::create_dir_all(home.path().join("proj")).unwrap();
        std::fs::write(home.path().join("proj/AGENTS.md"), "家目录项目").unwrap();
        let (full, sections) = build_system_prompt_with_home(&config, &home.path().to_string_lossy());
        assert!(full.contains("家目录项目"));
        assert!(sections.agents.is_some());
        // 纯函数自身的展开行为
        assert_eq!(expand_with_home("~/x", "/h"), "/h/x");
        assert_eq!(expand_with_home("~", "/h"), "/h");
        assert_eq!(expand_with_home("./rel", "/h"), "./rel");
    }

    #[test]
    fn test_agent_effective_system_prompt() {
        // Agent 构造后可通过访问器拿到拼好的全文
        let tmp = tempfile::tempdir().unwrap();
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let agent = test_agent(&tmp, gate_rx);
        assert!(agent.effective_system_prompt().starts_with(SYSTEM_PROMPT));
        assert!(agent.effective_system_prompt().contains("工具使用规范"));
    }

    #[test]
    fn test_reset_context() {
        // 会话目录指向临时目录，避免污染真实数据
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default_config();
        config.session.dir = tmp.path().to_string_lossy().to_string();
        let mut agent = Agent::new(config).unwrap();
        let old_id = agent.session_id().map(|s| s.to_string());
        agent
            .context
            .add_message(Role::User, "你好")
            .expect("加消息应成功");
        agent.reset_context();
        // 上下文已清空（build 只剩 system prompt 一条）
        assert_eq!(agent.context.build().len(), 1);
        // 会话换成了新 id，且新文件已创建
        let new_id = agent.session_id().expect("reset 后应有新会话");
        assert!(old_id.as_deref() != Some(new_id));
        assert!(tmp.path().join(format!("{new_id}.jsonl")).exists());
    }

    #[test]
    fn test_is_context_too_long_error_patterns() {
        // OpenAI 系
        assert!(is_context_too_long_error(
            "This model's maximum context length is 8192 tokens"
        ));
        assert!(is_context_too_long_error("error code: context_length_exceeded"));
        // Anthropic 系（大小写不敏感）
        assert!(is_context_too_long_error(
            "Prompt is too long: 234567 tokens > 200000 maximum"
        ));
        assert!(is_context_too_long_error("input exceeds the Context Window"));
        // Kimi/智谱变体
        assert!(is_context_too_long_error(
            "Input length and max_tokens exceed context limit: 130000 > 128000"
        ));
        // 普通错误不命中
        assert!(!is_context_too_long_error("connection reset by peer"));
        assert!(!is_context_too_long_error("rate limit exceeded"));
        assert!(!is_context_too_long_error("invalid api key"));
    }

    /// 脚本化 MockProvider（v0.12.7 ctx-retry 测试用）：按调用次序消费脚本，
    /// Ok(文本) → 吐 Delta+Done 流；Err(文案) → chat_stream 直接报错。
    /// 脚本耗尽后复用最后一条。
    struct ScriptedProvider {
        calls: Arc<AtomicUsize>,
        script: Vec<Result<String, String>>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for ScriptedProvider {
        fn id(&self) -> &str {
            "scripted"
        }

        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
        ) -> ModelResult<ChunkStream> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.script[n.min(self.script.len() - 1)] {
                Err(e) => Err(e.clone().into()),
                Ok(text) => {
                    let text = text.clone();
                    let stream = futures_util::stream::iter(vec![
                        Ok(StreamChunk::Delta(text)),
                        Ok(StreamChunk::Done),
                    ]);
                    Ok(Box::pin(stream))
                }
            }
        }

        fn parse_response(&self, chunks: &[StreamChunk]) -> ModelResult<(String, Vec<ToolCall>)> {
            let text: String = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::Delta(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            Ok((text, vec![]))
        }
    }

    fn scripted_agent(
        tmp: &tempfile::TempDir,
        script: Vec<Result<String, String>>,
    ) -> (Agent, Arc<AtomicUsize>) {
        let mut config = Config::default_config();
        config.session.dir = tmp.path().to_string_lossy().to_string();
        config.agent.work_dir = tmp.path().to_string_lossy().to_string();
        // v0.13.0：测试关进化钩子——收尾不再有意外模型调用，调用计数断言恢复精确
        config.agent.evolution_enabled = false;
        let mut agent = Agent::new(config).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        agent.set_provider(Box::new(ScriptedProvider {
            calls: calls.clone(),
            script,
        }));
        agent.set_quiet(true);
        (agent, calls)
    }

    /// 带 finish_reason 的脚本化 Provider（v0.15.2 空响应守卫/length 重试测试用）：
    /// 每次调用按脚本产出 [Delta(正文)?, Finish(原因), Done]；脚本耗尽复用最后一条。
    /// 记录 set_max_tokens_override 写入值；current_max_tokens 固定报 32768。
    struct FinishProvider {
        calls: Arc<AtomicUsize>,
        override_seen: Arc<std::sync::Mutex<usize>>,
        script: Vec<(String, String)>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for FinishProvider {
        fn id(&self) -> &str {
            "finish-scripted"
        }

        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
        ) -> ModelResult<ChunkStream> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let (finish, text) = self.script[n.min(self.script.len() - 1)].clone();
            let mut chunks = Vec::new();
            if !text.is_empty() {
                chunks.push(Ok(StreamChunk::Delta(text)));
            }
            chunks.push(Ok(StreamChunk::Finish(finish)));
            chunks.push(Ok(StreamChunk::Done));
            Ok(Box::pin(futures_util::stream::iter(chunks)))
        }

        fn parse_response(&self, chunks: &[StreamChunk]) -> ModelResult<(String, Vec<ToolCall>)> {
            let text: String = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::Delta(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            Ok((text, vec![]))
        }

        fn set_max_tokens_override(&mut self, n: usize) {
            *self.override_seen.lock().unwrap() = n;
        }

        fn current_max_tokens(&self) -> usize {
            32768
        }
    }

    fn finish_agent(
        tmp: &tempfile::TempDir,
        script: Vec<(String, String)>,
    ) -> (Agent, Arc<AtomicUsize>, Arc<std::sync::Mutex<usize>>) {
        let mut config = Config::default_config();
        config.session.dir = tmp.path().to_string_lossy().to_string();
        config.agent.work_dir = tmp.path().to_string_lossy().to_string();
        config.agent.evolution_enabled = false;
        let mut agent = Agent::new(config).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let override_seen = Arc::new(std::sync::Mutex::new(0usize));
        agent.set_provider(Box::new(FinishProvider {
            calls: calls.clone(),
            override_seen: override_seen.clone(),
            script,
        }));
        agent.set_quiet(true);
        (agent, calls, override_seen)
    }

    /// v0.15.2 核心场景：首次 length + 双空 → max_tokens 翻倍（32768→65536 封顶）
    /// 自动重试一次 → 成功。恰好 2 次模型调用
    #[tokio::test]
    async fn test_length_empty_retry_once_then_success() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls, override_seen) = finish_agent(
            &tmp,
            vec![
                ("length".into(), String::new()),   // 首次：思考耗尽，双空
                ("stop".into(), "恢复回复".into()), // 重试：正常输出
            ],
        );
        let reply = agent.run("任务").await.expect("length 重试后 run 应成功");
        assert_eq!(reply, "恢复回复");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "首 length 空 + 重试成功 = 恰好 2 次调用"
        );
        assert_eq!(
            *override_seen.lock().unwrap(),
            65536,
            "max_tokens 应翻倍并封顶 65536"
        );
    }

    /// 重试仍 length + 双空 → 守卫报错点名真凶；只重试一次（共 2 次调用）
    #[tokio::test]
    async fn test_length_retry_still_empty_reports_culprit() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls, _) = finish_agent(
            &tmp,
            vec![
                ("length".into(), String::new()),
                ("length".into(), String::new()),
            ],
        );
        let err = agent.run("任务").await.expect_err("重试仍空应报错");
        let msg = err.to_string();
        assert!(msg.contains("输出预算被思考耗尽"), "{msg}");
        assert!(msg.contains("max_output_tokens"), "{msg}");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "只自动重试一次");
    }

    /// content_filter 不自动重试：一次调用直接报错，文案确认审查
    #[tokio::test]
    async fn test_content_filter_no_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls, _) =
            finish_agent(&tmp, vec![("content_filter".into(), String::new())]);
        let err = agent.run("任务").await.expect_err("content_filter 应报错");
        assert!(err.to_string().contains("content_filter"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "content_filter 不重试");
    }

    fn fill_history(agent: &mut Agent, n: usize) {
        for i in 0..n {
            let role = if i % 2 == 0 { Role::User } else { Role::Assistant };
            agent
                .context
                .add_message(role, &format!("历史消息 {i}"))
                .expect("加历史消息应成功");
        }
    }

    /// 场景 1：首次调用报 context-too-long → 触发强压（摘要落盘/token 下降）→ 重试成功
    #[tokio::test]
    async fn test_ctx_too_long_force_compress_then_retry_success() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls) = scripted_agent(
            &tmp,
            vec![
                Err("This model's maximum context length is 8192 tokens".into()),
                Ok("历史摘要".into()), // 强压的摘要调用
                Ok("最终回复".into()), // 重试
            ],
        );
        fill_history(&mut agent, 20);
        let tokens_before = agent.context.token_count();
        let sid = agent.session_id().unwrap().to_string();

        let reply = agent.run("继续").await.expect("强压重试后 run 应成功");
        assert_eq!(reply, "最终回复");
        // 恰好 3 次模型调用：首错 + 摘要 + 重试（测试关进化钩子，收尾零追加调用）
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // 触发了压缩：摘要就位、上下文 token 下降
        assert_eq!(agent.context.l2_summary(), Some("历史摘要"));
        assert!(agent.context.token_count() < tokens_before);
        // 摘要消息已走 SUMMARY_PREFIX 落盘
        let dir = tmp.path().to_string_lossy().to_string();
        let (_s, msgs) = Session::recover(&dir, &sid).expect("recover 应成功");
        assert!(
            msgs.iter().any(|m| m.role == Role::System
                && m.content.starts_with(crate::context::SUMMARY_PREFIX)),
            "摘要应落盘：{msgs:?}"
        );
    }

    /// 场景 2：重试仍报 context-too-long → 原路径报错，错误信息含「无法再压缩」提示
    #[tokio::test]
    async fn test_ctx_too_long_retry_still_fails_reports_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls) = scripted_agent(
            &tmp,
            vec![
                Err("prompt is too long: 234567 tokens > 200000 maximum".into()),
                Ok("历史摘要".into()),
                Err("prompt is too long: 200001 tokens > 200000 maximum".into()),
            ],
        );
        fill_history(&mut agent, 20);

        let err = agent.run("继续").await.expect_err("重试仍超限应报错");
        let msg = err.to_string();
        assert!(msg.contains("无法再压缩"), "错误应含降级提示：{msg}");
        assert!(msg.contains("/new"), "错误应提示开新会话：{msg}");
        // 首错 + 摘要 + 重试 = 3 次，且只重试一次
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // 压缩确实发生过
        assert!(agent.context.l2_summary().is_some());
    }

    /// 场景 3（回归）：普通错误不触发压缩、不重试
    #[tokio::test]
    async fn test_non_ctx_error_no_compress_no_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls) =
            scripted_agent(&tmp, vec![Err("connection reset by peer".into())]);
        fill_history(&mut agent, 20);

        let err = agent.run("继续").await.expect_err("普通错误应报错");
        assert!(err.to_string().contains("connection reset"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "普通错误不重试");
        assert!(agent.context.l2_summary().is_none(), "普通错误不压缩");
        // 20 条历史 + run 加入的 1 条 user 消息，均未被动过
        assert_eq!(agent.context.history_len(), 21);
    }

    /// 摘要生成失败的降级路径：旧消息截断，摘要位写占位说明，重试照常进行
    #[tokio::test]
    async fn test_ctx_too_long_summary_fails_fallback_truncation() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls) = scripted_agent(
            &tmp,
            vec![
                Err("context_length_exceeded".into()),
                Err("summary model exploded".into()), // 摘要调用失败
                Ok("最终回复".into()),                // 重试
            ],
        );
        fill_history(&mut agent, 20);

        let reply = agent.run("继续").await.expect("降级截断后重试应成功");
        assert_eq!(reply, "最终回复");
        // 首错 + 失败的摘要 + 重试 = 恰好 3（测试关进化钩子，收尾零追加调用）
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            agent.context.l2_summary(),
            Some("（上下文超限，旧消息已截断）"),
            "摘要失败应写截断占位"
        );
    }

    // ── v0.13.0：hooks 体系 ──

    #[test]
    fn test_evolution_hook_registered_by_default_and_disabled_by_config() {
        // 默认注册 ApprovalHook(v0.16.0) + EvolutionHook（与 v0.12.x 内嵌行为等价）
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default_config();
        config.session.dir = tmp.path().to_string_lossy().to_string();
        let agent = Agent::new(config).unwrap();
        assert_eq!(agent.hooks.len(), 2, "默认应注册 ApprovalHook + EvolutionHook");

        // evolution_enabled=false：只剩权限门
        let mut config2 = Config::default_config();
        config2.session.dir = tmp.path().to_string_lossy().to_string();
        config2.agent.evolution_enabled = false;
        let agent2 = Agent::new(config2).unwrap();
        assert_eq!(agent2.hooks.len(), 1);

        // approval_enabled=false + evolution_enabled=false：注册表为空
        let mut config3 = Config::default_config();
        config3.session.dir = tmp.path().to_string_lossy().to_string();
        config3.agent.evolution_enabled = false;
        config3.agent.approval_enabled = false;
        let agent3 = Agent::new(config3).unwrap();
        assert_eq!(agent3.hooks.len(), 0);
        assert!(agent3.hooks.is_empty());
    }

    #[tokio::test]
    async fn test_evolution_disabled_turn_end_makes_zero_model_calls() {
        // 关进化：一次普通 run 全程恰好 1 次模型调用（收尾钩子不存在）
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, calls) = scripted_agent(&tmp, vec![Ok("回复".into())]);
        let reply = agent.run("任务").await.expect("run 应成功");
        assert_eq!(reply, "回复");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "evolution_enabled=false 时收尾不得追加模型调用"
        );
    }

    /// 首轮返回一个 bash 工具调用、次轮返回纯文本的 Provider（拦截测试用）
    struct ToolCallingProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for ToolCallingProvider {
        fn id(&self) -> &str {
            "tool-calling"
        }

        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
        ) -> ModelResult<ChunkStream> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let text = if n == 0 { "调用工具" } else { "完成" };
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::Delta(text.to_string())),
                Ok(StreamChunk::Done),
            ])))
        }

        fn parse_response(&self, chunks: &[StreamChunk]) -> ModelResult<(String, Vec<ToolCall>)> {
            let text: String = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::Delta(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            if text.contains("调用工具") {
                Ok((
                    text,
                    vec![ToolCall {
                        id: "t1".into(),
                        name: "bash".into(),
                        arguments: "{\"command\":\"touch INTERCEPTED_MARKER\"}".into(),
                    }],
                ))
            } else {
                Ok((text, vec![]))
            }
        }
    }

    /// 防护型 hook：拦截一切 bash 调用
    struct InterceptHook;

    #[async_trait::async_trait]
    impl crate::hooks::Hook for InterceptHook {
        fn name(&self) -> &str {
            "intercept"
        }
        async fn on_tool_start(
            &self,
            call: &ToolCall,
            _ctx: &crate::hooks::HookCtx<'_>,
        ) -> Option<String> {
            (call.name == "bash").then(|| "【防护】bash 调用已被拦截".to_string())
        }
    }

    #[tokio::test]
    async fn test_tool_start_hook_intercepts_execution() {
        // on_tool_start 返回 Some(文案)：工具不执行，文案直接作为工具结果
        let tmp = tempfile::tempdir().unwrap();
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let mut agent = test_agent(&tmp, gate_rx);
        let calls = Arc::new(AtomicUsize::new(0));
        agent.set_provider(Box::new(ToolCallingProvider { calls: calls.clone() }));
        agent.hooks.register(Arc::new(InterceptHook));

        let reply = agent.run("跑个命令").await.expect("run 应成功");
        assert_eq!(reply, "完成");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "工具循环两轮 = 2 次模型调用");
        // 工具未执行：marker 文件不存在
        assert!(
            !tmp.path().join("INTERCEPTED_MARKER").exists(),
            "被拦截的工具不得执行"
        );
        // 拦截文案作为工具结果入上下文（协议完整：tool_call 有对应 tool_result）
        let history = agent.context.history();
        assert!(
            history.iter().any(|m| m.role == Role::Tool
                && m.tool_call_id.as_deref() == Some("t1")
                && m.content.contains("已被拦截")),
            "拦截文案应作为工具结果：{history:?}"
        );
    }

    /// 权限门端到端（v0.16.0）：按调用序消费 bash 命令脚本，耗尽后回纯文本
    struct CmdSeqProvider {
        calls: Arc<AtomicUsize>,
        commands: Vec<String>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for CmdSeqProvider {
        fn id(&self) -> &str {
            "cmd-seq"
        }
        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSchema],
        ) -> ModelResult<ChunkStream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::Delta("go".to_string())),
                Ok(StreamChunk::Done),
            ])))
        }
        fn parse_response(&self, chunks: &[StreamChunk]) -> ModelResult<(String, Vec<ToolCall>)> {
            let idx = self.calls.load(Ordering::SeqCst) - 1;
            if let Some(cmd) = self.commands.get(idx) {
                return Ok((
                    "go".into(),
                    vec![ToolCall {
                        id: format!("t{idx}"),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": cmd}).to_string(),
                    }],
                ));
            }
            Ok(("完成".into(), vec![]))
        }
    }

    /// 端到端 fixture：level=off（降级联动不干扰断言）+ tmp HOME（Hub 不碰真实 ~/.r2）
    fn approval_e2e_agent(tmp: &tempfile::TempDir, commands: Vec<String>) -> (Agent, Arc<AtomicUsize>) {
        let mut config = Config::default_config();
        config.session.dir = tmp.path().join("sess").to_string_lossy().to_string();
        config.agent.work_dir = tmp.path().to_string_lossy().to_string();
        config.agent.evolution_enabled = false;
        config.sandbox.level = "off".to_string();
        let mut agent = Agent::new(config).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        agent.set_provider(Box::new(CmdSeqProvider {
            calls: calls.clone(),
            commands,
        }));
        agent.set_quiet(true);
        (agent, calls)
    }

    /// 黄级命令 + 无审批通道 → 默认拒（文案含"无审批通道"），命令不执行
    #[tokio::test]
    async fn test_approval_gate_no_channel_default_deny_e2e() {
        let _guard = crate::testutil::HOME_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", tmp.path());
        let (mut agent, _calls) =
            approval_e2e_agent(&tmp, vec!["tee DENIED_MARK ~/.bashrc </dev/null".into()]);

        let reply = agent.run("跑").await.expect("run 应成功");
        assert_eq!(reply, "完成");
        assert!(
            !tmp.path().join("DENIED_MARK").exists(),
            "无通道默认拒：命令不得执行"
        );
        let history = agent.context.history();
        assert!(
            history
                .iter()
                .any(|m| m.role == Role::Tool && m.content.contains("无审批通道")),
            "工具结果应含无通道文案：{history:?}"
        );
        // 留痕：no-channel-deny 落 approvals.log（HOME=tmp）
        let log = std::fs::read_to_string(tmp.path().join(".r2/approvals.log")).unwrap();
        assert!(log.contains("no-channel-deny"), "{log}");
    }

    /// 黄级命令 + 订阅通道 + Allow(Session) → 真执行（marker 落盘）；
    /// 第二条同规则命令免问直接放行（session 白名单生效，无第二次请求）
    #[tokio::test]
    async fn test_approval_gate_session_allow_e2e() {
        let _guard = crate::testutil::HOME_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", tmp.path());
        let (mut agent, _calls) = approval_e2e_agent(
            &tmp,
            vec![
                "tee E2E_MARK1 ~/.bashrc </dev/null".into(),
                "tee E2E_MARK2 ~/.bashrc </dev/null".into(),
            ],
        );
        let hub = agent.approvals();
        let mut rx = hub.subscribe();
        let reqs = Arc::new(AtomicUsize::new(0));
        let hub2 = hub.clone();
        let reqs2 = reqs.clone();
        let resolver = tokio::spawn(async move {
            while let Ok(req) = rx.recv().await {
                reqs2.fetch_add(1, Ordering::SeqCst);
                hub2.resolve(req.id, crate::approval::Decision::Allow(crate::approval::Scope::Session));
            }
        });

        agent.run("第一条").await.expect("run1");
        assert!(tmp.path().join("E2E_MARK1").exists(), "授权后应真执行");
        assert_eq!(reqs.load(Ordering::SeqCst), 1, "第一条应产生一次审批请求");

        agent.run("第二条").await.expect("run2");
        assert!(tmp.path().join("E2E_MARK2").exists(), "白名单放行应真执行");
        assert_eq!(
            reqs.load(Ordering::SeqCst),
            1,
            "第二条同规则命令应免问（session 白名单）"
        );
        resolver.abort();
        // 留痕：allow/session + whitelist 各一条
        let log = std::fs::read_to_string(tmp.path().join(".r2/approvals.log")).unwrap();
        assert!(log.contains("\"decision\":\"allow\""), "{log}");
        assert!(log.contains("\"scope\":\"session\""), "{log}");
        assert!(log.contains("whitelist"), "{log}");
    }
}
