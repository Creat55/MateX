// =====================================================================
//  mail_state.rs
//  ---------------------------------------------------------------------
//  邮件状态管理 + 轮询/IDLE 线程
//
//  线程模型：
//    PollThread：根据邮箱能力选择 IDLE 或轮询模式
//      - IDLE 模式：连接 → IDLE 等待 → 有新邮件通知 → FETCH → 通知宿主
//      - 轮询模式：定时（如 60s）连接 → FETCH 最近邮件 → 比对 UID → 通知宿主
//
//  通知机制：
//    新邮件 → 写入 latest_mail Arc<Mutex<Option<MailSummary>>> → 设 dirty
//    → request_redraw / request_layout_change
//
//  显示超时：
//    新邮件到达后开始计时，超过 display_duration 秒自动隐藏 tile
// =====================================================================

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::imap::{ImapClient, MailSummary};

/// 邮件显示状态
pub struct MailState {
    /// 最新一封新邮件（None = 无新邮件，tile 隐藏）
    pub latest_mail: Option<MailSummary>,
    /// 新邮件到达时间（用于超时自动隐藏）
    pub arrived_at: Option<Instant>,
    /// 连接错误信息（None = 正常，Some = 连接失败等）
    pub error: Option<String>,
}

impl MailState {
    pub fn new() -> Self {
        Self {
            latest_mail: None,
            arrived_at: None,
            error: None,
        }
    }

    /// 是否需要显示 tile（有新邮件且未超时）
    pub fn should_show(&self, display_duration: Duration) -> bool {
        if let Some(arrived) = self.arrived_at {
            return arrived.elapsed() < display_duration;
        }
        false
    }

    /// 获取显示文本（发件人 + 主题）
    pub fn display_text(&self) -> Option<(String, String)> {
        self.latest_mail
            .as_ref()
            .map(|m| (m.from.clone(), m.subject.clone()))
    }
}

/// 轮询/IDLE 线程管理器
pub struct PollThread {
    handle: Option<JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
}

impl PollThread {
    /// 启动邮件监控线程
    ///
    /// 参数：
    /// - config: 邮箱配置（host/port/username/password）
    /// - poll_interval: 轮询间隔（秒），用于不支持 IDLE 的邮箱或 IDLE 超时后
    /// - display_duration: 新邮件显示时长（秒）
    /// - state: 共享邮件状态
    /// - on_new_mail: 新邮件回调（调 request_redraw / request_layout_change）
    pub fn start<F>(
        config: MailAccountConfig,
        poll_interval_secs: u64,
        display_duration_secs: u64,
        state: Arc<Mutex<MailState>>,
        on_new_mail: F,
    ) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_clone = shutdown.clone();
        let on_new_mail = Arc::new(on_new_mail);

        let handle = thread::Builder::new()
            .name("email-poll".into())
            .spawn(move || {
                poll_loop(
                    &config,
                    poll_interval_secs,
                    display_duration_secs,
                    state,
                    on_new_mail,
                    shutdown_clone,
                );
            })
            .ok();

        Self { handle, shutdown }
    }

    /// 停止轮询线程
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 邮箱配置（轮询线程用）
#[derive(Clone)]
pub struct MailAccountConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

/// 轮询/IDLE 主循环
fn poll_loop(
    config: &MailAccountConfig,
    poll_interval_secs: u64,
    display_duration_secs: u64,
    state: Arc<Mutex<MailState>>,
    on_new_mail: Arc<dyn Fn() + Send + Sync>,
    shutdown: Arc<AtomicBool>,
) {
    let display_duration = Duration::from_secs(display_duration_secs);
    let poll_interval = Duration::from_secs(poll_interval_secs);
    let idle_timeout = Duration::from_secs(60); // IDLE 每 60 秒超时一次（比 RFC 2177 建议的 29 分钟短，方便快速检测断线）
    let reconnect_delay = Duration::from_secs(30);

    // 已知的邮件 UID 集合（用于去重）
    let mut seen_uids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut first_run = true;

    while !shutdown.load(Ordering::Relaxed) {
        // 尝试连接
        let mut client = match ImapClient::connect(
            &config.host,
            config.port,
            &config.username,
            &config.password,
        ) {
            Ok(c) => {
                // 清除错误状态
                if let Ok(mut s) = state.lock() {
                    s.error = None;
                }
                c
            }
            Err(e) => {
                if let Ok(mut s) = state.lock() {
                    s.error = Some(e);
                }
                sleep_with_shutdown(&shutdown, reconnect_delay);
                continue;
            }
        };

        // 首次运行：获取当前邮件列表作为基线（不算新邮件）
        if first_run {
            if let Ok(mails) = client.fetch_recent(20) {
                for m in &mails {
                    seen_uids.insert(m.uid);
                }
            }
            first_run = false;
        }

        let supports_idle = client.has_idle();

        while !shutdown.load(Ordering::Relaxed) {
            if supports_idle {
                // IDLE 模式：等待服务器推送
                match client.idle_wait(idle_timeout.as_secs()) {
                    Ok(true) => {
                        // 有新邮件通知，FETCH 最新邮件
                        if let Ok(mails) = client.fetch_recent(5) {
                            let new_mails: Vec<&MailSummary> = mails
                                .iter()
                                .filter(|m| !seen_uids.contains(&m.uid))
                                .collect();

                            if let Some(latest) = new_mails.last() {
                                if let Ok(mut s) = state.lock() {
                                    s.latest_mail = Some((*latest).clone());
                                    s.arrived_at = Some(Instant::now());
                                }
                                on_new_mail();
                            }

                            for m in &mails {
                                seen_uids.insert(m.uid);
                            }
                        }
                    }
                    Ok(false) => {
                        // IDLE 超时，继续下一轮
                        continue;
                    }
                    Err(_) => {
                        // IDLE 出错，退出内层循环，重连
                        break;
                    }
                }
            } else {
                // 轮询模式：定时 FETCH
                match client.fetch_recent(5) {
                    Ok(mails) => {
                        let new_mails: Vec<&MailSummary> = mails
                            .iter()
                            .filter(|m| !seen_uids.contains(&m.uid))
                            .collect();

                        if let Some(latest) = new_mails.last() {
                            if let Ok(mut s) = state.lock() {
                                s.latest_mail = Some((*latest).clone());
                                s.arrived_at = Some(Instant::now());
                            }
                            on_new_mail();
                        }

                        for m in &mails {
                            seen_uids.insert(m.uid);
                        }
                    }
                    Err(_) => break, // 重连
                }

                sleep_with_shutdown(&shutdown, poll_interval);
            }
        }

        // 连接断开，等待重连
        if !shutdown.load(Ordering::Relaxed) {
            sleep_with_shutdown(&shutdown, reconnect_delay);
        }
    }
}

/// 可被 shutdown 中断的 sleep
fn sleep_with_shutdown(shutdown: &AtomicBool, duration: Duration) {
    let step = Duration::from_millis(200);
    let mut remaining = duration;
    while remaining > Duration::ZERO && !shutdown.load(Ordering::Relaxed) {
        let sleep_time = remaining.min(step);
        std::thread::sleep(sleep_time);
        remaining = remaining.saturating_sub(sleep_time);
    }
}

/// 主线程定时检查：新邮件显示超时后自动隐藏
pub fn check_display_timeout(
    state: &Arc<Mutex<MailState>>,
    display_duration: Duration,
) -> bool {
    if let Ok(s) = state.lock() {
        if !s.should_show(display_duration) && s.latest_mail.is_some() {
            return true; // 需要隐藏
        }
    }
    false
}
