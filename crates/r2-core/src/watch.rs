//! v0.18.0 后台任务监控（spawn/watch 体系）：登记数据结构与纯函数。
//!
//! 目录约定：~/.r2/watch/<task_id>/{reg.json, run.sh, task.log, done, pid,
//! consumed, reminded}
//! - done 文件内容 = 退出码数字（任务写完即完成信号）
//! - consumed = 事件已消费标记（watcher 唤醒前置，防重启重复唤醒；清理延迟依据）
//! - reminded = 超时提醒已发标记
//! watcher 只做机械判定（跑完没有），质量验收由被唤醒的 agent 做（读日志/查产物）。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

/// 归属（谁的会话要被唤醒）——壳层经 AgentSession setter 写入 per-Agent 槽
#[derive(Clone, Debug)]
pub struct WatchNotify {
    pub agent: String,
    pub open_id: String,
}

/// spawn 工具与壳层共享的归属槽：Agent 构造时建槽（先建槽→ExtCtx 带槽→
/// build_tools→槽入 Agent 字段）；None = console 场景（无主动通知通道）
pub type WatchSlot = std::sync::Arc<std::sync::Mutex<Option<WatchNotify>>>;

pub fn new_watch_slot() -> WatchSlot {
    std::sync::Arc::new(std::sync::Mutex::new(None))
}

/// 监控票（~/.r2/watch/<task_id>/reg.json）
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WatchReg {
    /// w + 毫秒时间戳
    pub task_id: String,
    /// agent 给的任务描述（汇报用）
    pub description: String,
    pub command: String,
    /// 归属 agent 名（无槽时 "main"）
    pub agent: String,
    /// 归属 open_id（空 = console/无通知通道）
    pub open_id: String,
    pub session_id: String,
    pub spawned_at: u64,
    /// 后台内层 bash pid（孤儿检测用；0 = 未捕获到，放弃孤儿检测）
    pub pid: u32,
    pub timeout_mins: u64,
}

pub fn watch_dir() -> PathBuf {
    PathBuf::from(crate::config::expand_tilde("~/.r2/watch"))
}

/// shell 单引号转义：' → '\''（cmd 嵌入单引号包裹的 bash -c 串用）
fn sq(s: &str) -> String {
    s.replace('\'', r"'\''")
}

/// 包装命令：外层 bash -c 立即返回，nohup 内层 bash 自写 pidfile 后跑任务，
/// 退出码落 done 文件。内层经 fork 继承外层已装的沙箱 rlimits/清洗后环境。
/// 返回串整体交给 `bash -c` 执行（外层）。
pub fn wrap_command(cmd: &str, pid: &Path, log: &Path, done: &Path) -> String {
    format!(
        "nohup bash -c 'echo $$ > \"{pid}\"; ( {cmd} ) > \"{log}\" 2>&1; echo $? > \"{done}\"' >/dev/null 2>&1 &",
        pid = pid.display(),
        cmd = sq(cmd),
        log = log.display(),
        done = done.display(),
    )
}

/// 原子写 reg.json（tmp + rename，防 watcher 读到半截）
pub fn save_reg(dir: &Path, reg: &WatchReg) -> Result<(), String> {
    let tmp = dir.join("reg.json.tmp");
    let dst = dir.join("reg.json");
    let text = serde_json::to_string_pretty(reg).map_err(|e| format!("reg 序列化失败：{e}"))?;
    std::fs::write(&tmp, text).map_err(|e| format!("reg 写入失败：{e}"))?;
    std::fs::rename(&tmp, &dst).map_err(|e| format!("reg 落盘失败：{e}"))?;
    Ok(())
}

/// 读 reg.json；损坏/缺失容错 None（watcher 跳过该目录）
pub fn load_reg(task_dir: &Path) -> Option<WatchReg> {
    let text = std::fs::read_to_string(task_dir.join("reg.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// 进程存活判定：Linux 看 /proc/<pid>；pid=0（未捕获到）恒 true——
/// 放弃孤儿检测，靠 done/超时兜底。非 Linux 恒 true（降级只靠 done）。
#[cfg(target_os = "linux")]
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(target_os = "linux"))]
pub fn process_alive(pid: u32) -> bool {
    let _ = pid;
    true
}

// ---------- 完成事件 ----------

#[derive(Clone, Debug, PartialEq)]
pub enum WatchEventKind {
    /// 正常收尾（done 文件落盘），附退出码
    Done(i32),
    /// 异常终止：无 done 且进程消失（spawned_at > 60s 后才判，防启动窗口误判）
    Orphan,
    /// 超时提醒（提示级；watcher 不杀任务，杀不杀由 agent/用户决策）
    Timeout,
}

impl WatchEventKind {
    /// 失败级 = 非 0 退出 / 异常终止——组内出现即窗口立即截止（插队）
    pub fn is_failure(&self) -> bool {
        match self {
            WatchEventKind::Done(c) => *c != 0,
            WatchEventKind::Orphan => true,
            WatchEventKind::Timeout => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub task_id: String,
    pub description: String,
    pub agent: String,
    pub open_id: String,
    pub kind: WatchEventKind,
    pub duration_secs: u64,
    pub log_path: String,
}

/// 单任务目录的机械判定（纯函数，IO 由调用方做）：
/// done 退出码 / 孤儿（进程消失）/ 超时提醒，三选一或 None
pub fn classify(
    reg: &WatchReg,
    done_exit: Option<i32>,
    reminded: bool,
    pid_alive: bool,
    now: u64,
) -> Option<WatchEventKind> {
    if let Some(code) = done_exit {
        return Some(WatchEventKind::Done(code));
    }
    let elapsed = now.saturating_sub(reg.spawned_at);
    if !pid_alive && elapsed > 60 {
        return Some(WatchEventKind::Orphan);
    }
    if !reminded && elapsed > reg.timeout_mins.saturating_mul(60) {
        return Some(WatchEventKind::Timeout);
    }
    None
}

// ---------- 聚合窗口（B 档：同会话完成事件攒一条系统消息、一轮模型调用） ----------

/// 聚合分组键 = (agent, open_id)
pub type GroupKey = (String, String);

struct WakeGroup {
    events: Vec<WatchEvent>,
    /// 窗口截止时刻（epoch 秒）；失败插队/频率兜底可改写
    deadline: u64,
    /// 近 60s 唤醒时刻队列（频率兜底依据）
    wakes: VecDeque<u64>,
}

/// 聚合器（内存态，watcher 常驻持有）：120s 窗口 + 失败插队 + 频率兜底。
/// 全 u64 时间戳注入——测试不真等窗口。重启丢失没关系：done 未 consumed
/// 的目录重新扫出即重新进窗口。
#[derive(Default)]
pub struct WatchAggregator {
    groups: HashMap<GroupKey, WakeGroup>,
}

impl WatchAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 进事件：组内首事件开窗口（now + window_secs）
    pub fn add(&mut self, ev: WatchEvent, now: u64, window_secs: u64) {
        let key = (ev.agent.clone(), ev.open_id.clone());
        let g = self.groups.entry(key).or_insert_with(|| WakeGroup {
            events: Vec::new(),
            deadline: now + window_secs,
            wakes: VecDeque::new(),
        });
        // 空组重开窗口（取走过事件的组留着唤醒记录，deadline 是 u64::MAX）
        if g.events.is_empty() {
            g.deadline = now + window_secs;
        }
        g.events.push(ev);
    }

    /// 到期组：窗口期满 或 组内含失败级（立即截止）
    pub fn due(&self, now: u64) -> Vec<GroupKey> {
        self.groups
            .iter()
            .filter(|(_, g)| now >= g.deadline || g.events.iter().any(|e| e.kind.is_failure()))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// 频率兜底：近 60s 已唤醒次数未达上限才放行
    pub fn wake_allowed(&self, key: &GroupKey, now: u64, max_per_min: u32) -> bool {
        let Some(g) = self.groups.get(key) else {
            return true;
        };
        g.wakes.iter().filter(|t| now.saturating_sub(**t) < 60).count() < max_per_min as usize
    }

    /// 取走整组事件并记一次唤醒（唤醒成功后调用）
    pub fn take(&mut self, key: &GroupKey, now: u64) -> Vec<WatchEvent> {
        let Some(g) = self.groups.get_mut(key) else {
            return Vec::new();
        };
        while g.wakes.front().map(|t| now.saturating_sub(*t) >= 60).unwrap_or(false) {
            g.wakes.pop_front();
        }
        g.wakes.push_back(now);
        let events = std::mem::take(&mut g.events);
        if g.wakes.len() > 8 {
            self.groups.remove(key);
        } else {
            g.deadline = u64::MAX; // 空组不再 due，下次 add 重开窗口
        }
        events
    }

    /// 频率兜底拦截：整组延 delay_secs 再试（事件保留）
    pub fn postpone(&mut self, key: &GroupKey, now: u64, delay_secs: u64) {
        if let Some(g) = self.groups.get_mut(key) {
            g.deadline = now + delay_secs;
        }
    }

    /// 组内已有事件数（测试/诊断用）
    pub fn pending_count(&self, key: &GroupKey) -> usize {
        self.groups.get(key).map(|g| g.events.len()).unwrap_or(0)
    }

    /// 任务是否已在某个组里排队（watcher 扫描去重：窗口期内 done 会反复扫出，
    /// 未 consumed 前每 10s 一次，不能重复进组）
    pub fn has_task(&self, task_id: &str) -> bool {
        self.groups
            .values()
            .any(|g| g.events.iter().any(|e| e.task_id == task_id))
    }
}

// ---------- 唤醒消息组装（纯函数；唤醒注入是 web.rs 的事） ----------

/// 描述单行化 + 截断（防唤醒消息被多行描述撑爆）
fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max).collect();
    if flat.chars().count() > max {
        out.push('…');
    }
    out
}

/// 组事件列表 → 唤醒消息文本（一条系统消息、一轮模型调用）
pub fn wake_message(events: &[WatchEvent]) -> String {
    let mut msg = format!("[系统通知] 后台任务完成（{} 项）：", events.len());
    for e in events {
        let desc = one_line(&e.description, 100);
        let mins = e.duration_secs / 60;
        let line = match &e.kind {
            WatchEventKind::Done(0) => {
                format!("· {}「{}」：✅ 成功（{} 分钟）——日志 {}", e.task_id, desc, mins, e.log_path)
            }
            WatchEventKind::Done(c) => {
                format!("· {}「{}」：❌ 失败（退出码 {}）——日志尾部排查 {}", e.task_id, desc, c, e.log_path)
            }
            WatchEventKind::Orphan => {
                format!("· {}「{}」：❌ 异常终止（进程消失，无完成信号）——日志 {}", e.task_id, desc, e.log_path)
            }
            WatchEventKind::Timeout => {
                format!("· {}「{}」：⏰ 超时提醒（已运行 {} 分钟）——日志 {}", e.task_id, desc, mins, e.log_path)
            }
        };
        msg.push('\n');
        msg.push_str(&line);
    }
    msg.push_str("\n请查看结果验收并向用户汇报；需要时继续后续步骤。");
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(task_id: &str) -> WatchReg {
        WatchReg {
            task_id: task_id.to_string(),
            description: "测试任务".to_string(),
            command: "echo hi".to_string(),
            agent: "main".to_string(),
            open_id: "ou_x".to_string(),
            session_id: String::new(),
            spawned_at: 1000,
            pid: 0,
            timeout_mins: 240,
        }
    }

    #[test]
    fn test_wrap_command_shape() {
        let w = wrap_command(
            "echo hello",
            Path::new("/t/w1/pid"),
            Path::new("/t/w1/task.log"),
            Path::new("/t/w1/done"),
        );
        assert!(w.starts_with("nohup bash -c '"));
        assert!(w.contains("echo $$ > \"/t/w1/pid\";"));
        assert!(w.contains("( echo hello ) > \"/t/w1/task.log\" 2>&1;"));
        assert!(w.contains("echo $? > \"/t/w1/done\""));
        assert!(w.ends_with(">/dev/null 2>&1 &"));
    }

    #[test]
    fn test_wrap_command_escapes_single_quotes() {
        let w = wrap_command(
            "echo 'hi'",
            Path::new("/t/pid"),
            Path::new("/t/log"),
            Path::new("/t/done"),
        );
        assert!(w.contains(r"echo '\''hi'\''"));
    }

    #[test]
    fn test_reg_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let r = reg("w123");
        save_reg(tmp.path(), &r).unwrap();
        let back = load_reg(tmp.path()).unwrap();
        assert_eq!(back.task_id, "w123");
        assert_eq!(back.open_id, "ou_x");
        assert_eq!(back.timeout_mins, 240);
    }

    #[test]
    fn test_load_reg_corrupt_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("reg.json"), "{broken").unwrap();
        assert!(load_reg(tmp.path()).is_none());
        assert!(load_reg(tmp.path()).is_none()); // 稳定 None，不 panic
    }

    #[test]
    fn test_process_alive() {
        assert!(process_alive(std::process::id())); // 自己必活
        assert!(process_alive(0)); // 0 = 未捕获，放弃孤儿检测
        #[cfg(target_os = "linux")]
        assert!(!process_alive(4_000_000)); // 超出 pid_max 的不可能存在
    }

    #[test]
    fn test_classify_done_first() {
        let r = reg("w1");
        assert_eq!(
            classify(&r, Some(0), false, false, 2000),
            Some(WatchEventKind::Done(0))
        );
        assert_eq!(
            classify(&r, Some(3), false, true, 2000),
            Some(WatchEventKind::Done(3))
        );
    }

    #[test]
    fn test_classify_orphan_needs_60s_grace() {
        let r = reg("w1");
        // 进程死了但 60s 宽限内：不判孤儿（启动窗口保护）
        assert_eq!(classify(&r, None, false, false, 1030), None);
        assert_eq!(
            classify(&r, None, false, false, 1061),
            Some(WatchEventKind::Orphan)
        );
        // 进程活着：永远不孤儿（已提醒过则超时也不再报）
        assert_eq!(classify(&r, None, true, true, 99999), None);
        assert_eq!(
            classify(&r, None, false, true, 99999),
            Some(WatchEventKind::Timeout)
        );
    }

    #[test]
    fn test_classify_timeout_once() {
        let r = reg("w1"); // timeout 240min = 14400s
        assert_eq!(classify(&r, None, false, true, 1000 + 14400), None);
        assert_eq!(
            classify(&r, None, false, true, 1000 + 14401),
            Some(WatchEventKind::Timeout)
        );
        // 已提醒过：不再提醒
        assert_eq!(classify(&r, None, true, true, 1000 + 14401), None);
    }

    #[test]
    fn test_failure_levels() {
        assert!(!WatchEventKind::Done(0).is_failure());
        assert!(WatchEventKind::Done(1).is_failure());
        assert!(WatchEventKind::Orphan.is_failure());
        assert!(!WatchEventKind::Timeout.is_failure());
    }

    fn ev(task_id: &str, kind: WatchEventKind) -> WatchEvent {
        WatchEvent {
            task_id: task_id.to_string(),
            description: "任务".to_string(),
            agent: "main".to_string(),
            open_id: "ou_x".to_string(),
            kind,
            duration_secs: 300,
            log_path: "/tmp/x/task.log".to_string(),
        }
    }

    #[test]
    fn test_aggregator_window_expiry() {
        let mut agg = WatchAggregator::new();
        let key = ("main".to_string(), "ou_x".to_string());
        agg.add(ev("w1", WatchEventKind::Done(0)), 1000, 120);
        assert!(agg.due(1000).is_empty()); // 窗口未到期
        assert!(agg.due(1119).is_empty());
        assert_eq!(agg.due(1120), vec![key.clone()]);
        let got = agg.take(&key, 1120);
        assert_eq!(got.len(), 1);
        assert!(agg.due(2000).is_empty()); // 取走后不再 due
    }

    #[test]
    fn test_aggregator_groups_by_session() {
        let mut agg = WatchAggregator::new();
        agg.add(ev("w1", WatchEventKind::Done(0)), 1000, 120);
        let mut e2 = ev("w2", WatchEventKind::Done(0));
        e2.open_id = "ou_y".to_string();
        agg.add(e2, 1000, 120);
        let mut due = agg.due(1200);
        due.sort();
        assert_eq!(due.len(), 2); // 不同 open_id 各自成组
        let key = ("main".to_string(), "ou_x".to_string());
        assert_eq!(agg.pending_count(&key), 1);
    }

    #[test]
    fn test_aggregator_failure_cuts_window() {
        let mut agg = WatchAggregator::new();
        let key = ("main".to_string(), "ou_x".to_string());
        agg.add(ev("w1", WatchEventKind::Done(0)), 1000, 120);
        assert!(agg.due(1001).is_empty());
        // 失败事件进组 → 窗口立即截止
        agg.add(ev("w2", WatchEventKind::Done(1)), 1002, 120);
        assert_eq!(agg.due(1003), vec![key.clone()]);
        let got = agg.take(&key, 1003);
        assert_eq!(got.len(), 2); // 成功+失败攒一条消息
    }

    #[test]
    fn test_aggregator_rate_limit_postpone() {
        let mut agg = WatchAggregator::new();
        let key = ("main".to_string(), "ou_x".to_string());
        // 一分钟内已唤醒 2 次（上限 2）
        agg.add(ev("w1", WatchEventKind::Done(0)), 1000, 10);
        agg.take(&key, 1010);
        agg.add(ev("w2", WatchEventKind::Done(0)), 1020, 10);
        agg.take(&key, 1030);
        // 第三次：到期但被兜底拦住
        agg.add(ev("w3", WatchEventKind::Done(0)), 1040, 10);
        assert_eq!(agg.due(1050), vec![key.clone()]);
        assert!(!agg.wake_allowed(&key, 1050, 2));
        agg.postpone(&key, 1050, 60);
        assert!(agg.due(1051).is_empty()); // 延后期间不 due
        // 60s 后第一次唤醒滚出窗口 → 放行
        assert!(agg.wake_allowed(&key, 1110, 2));
        assert_eq!(agg.due(1110), vec![key.clone()]);
        assert_eq!(agg.take(&key, 1110).len(), 1);
    }

    #[test]
    fn test_wake_message_format() {
        let events = vec![
            ev("w111", WatchEventKind::Done(0)),
            ev("w222", WatchEventKind::Done(7)),
            ev("w333", WatchEventKind::Orphan),
        ];
        let msg = wake_message(&events);
        assert!(msg.starts_with("[系统通知] 后台任务完成（3 项）："));
        assert!(msg.contains("· w111「任务」：✅ 成功（5 分钟）——日志 /tmp/x/task.log"));
        assert!(msg.contains("· w222「任务」：❌ 失败（退出码 7）——日志尾部排查"));
        assert!(msg.contains("· w333「任务」：❌ 异常终止（进程消失，无完成信号）"));
        assert!(msg.ends_with("请查看结果验收并向用户汇报；需要时继续后续步骤。"));
    }

    #[test]
    fn test_wake_message_single_line_desc() {
        let mut e = ev("w1", WatchEventKind::Done(0));
        e.description = "第一行\n第二行\r\n第三行".to_string();
        let msg = wake_message(&[e]);
        assert!(msg.contains("「第一行 第二行 第三行」"));
        assert!(!msg.contains("第二行\n"));
    }

    #[test]
    fn test_orphan_detection_real_short_process() {
        // 真起一个短命进程，死后应被判孤儿
        let child = std::process::Command::new("sleep")
            .arg("0.1")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut r = reg("w9");
        r.pid = pid;
        r.spawned_at = 0; // 跳过 60s 宽限（纯函数判定）
        // 进程可能还活：等它退出
        let mut child = child;
        child.wait().unwrap();
        assert!(!process_alive(pid));
        assert_eq!(
            classify(&r, None, false, process_alive(pid), 61),
            Some(WatchEventKind::Orphan)
        );
    }
}
