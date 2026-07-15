// =====================================================================
//  imap.rs
//  ---------------------------------------------------------------------
//  手写 IMAP4rev1 客户端：支持主流邮箱的 IMAP over TLS 连接。
//
//  为什么手写而非用 imap crate：
//    - imap crate 的 IDLE 实现 blocking，无法配合超时控制
//    - 手写更轻量，精确控制 TLS 连接和 IMAP 命令交互
//    - 支持主流邮箱：Gmail / Outlook / QQ / 163 / 126 等
//
//  协议流程：
//    1. TLS 连接到 IMAP 服务器（通常 993 端口）
//    2. 登录（LOGIN 命令，明文在 TLS 通道内传输）
//    3. SELECT INBOX
//    4. FETCH 获取邮件头（FROM / SUBJECT / DATE）
//    5. IDLE 进入推送等待（Gmail / Outlook 等支持）
//    6. 国 内邮箱（QQ / 163）可能不支持 IDLE，用定时轮询
//
//  邮件编码处理：
//    - FROM/SUBJECT 可能是 RFC 2047 encoded-word（=?charset?B?...?= 或 =?charset?Q?...?=）
//    - 用 decode_rfc2047 解码为 UTF-8
// =====================================================================

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use native_tls::TlsStream;

/// 邮件摘要：新邮件的基本信息
#[derive(Debug, Clone)]
pub struct MailSummary {
    /// 发件人显示名（解码后），如 "张三" 或 "zhangsan@qq.com"
    pub from: String,
    /// 邮件主题（解码后）
    pub subject: String,
    /// 邮件 UID（用于去重，同一封邮件 UID 不变）
    pub uid: u32,
}

/// IMAP 客户端：封装 TLS 连接 + IMAP 命令交互
pub struct ImapClient {
    stream: TlsStream<TcpStream>,
    /// IMAP 命令标签计数器（每次命令递增，如 A1, A2, A3...）
    tag: u32,
    /// 服务器是否支持 IDLE 能力
    supports_idle: bool,
}

impl ImapClient {
    /// 连接并登录到 IMAP 服务器
    pub fn connect(host: &str, port: u16, username: &str, password: &str) -> Result<Self, String> {
        let addr = format!("{host}:{port}");
        let socket_addrs = addr
            .to_socket_addrs()
            .map_err(|e| format!("DNS 解析失败 {addr}: {e}"))?
            .next()
            .ok_or_else(|| format!("无有效地址: {addr}"))?;

        let tcp = TcpStream::connect_timeout(&socket_addrs, Duration::from_secs(10))
            .map_err(|e| format!("TCP 连接失败 {addr}: {e}"))?;
        tcp.set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| format!("设置读超时失败: {e}"))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| format!("设置写超时失败: {e}"))?;

        let tls_connector = native_tls::TlsConnector::new()
            .map_err(|e| format!("TLS 初始化失败: {e}"))?;
        let stream = tls_connector
            .connect(host, tcp)
            .map_err(|e| format!("TLS 握手失败: {e}"))?;

        let mut client = Self {
            stream,
            tag: 0,
            supports_idle: false,
        };

        // 读取服务器问候语
        client.read_response()?;

        // 登录
        let login_tag = client.next_tag();
        client.send_cmd(&format!("{login_tag} LOGIN \"{username}\" \"{password}\""))?;
        let resp = client.read_response()?;
        if !resp.contains("OK") {
            return Err(format!("登录失败: {resp}"));
        }

        // 查询能力（检测 IDLE 支持）
        let cap_tag = client.next_tag();
        client.send_cmd(&format!("{cap_tag} CAPABILITY"))?;
        let cap_resp = client.read_response()?;
        client.supports_idle = cap_resp.contains("IDLE");

        Ok(client)
    }

    /// 服务器是否支持 IDLE 推送
    pub fn has_idle(&self) -> bool {
        self.supports_idle
    }

    /// 获取 INBOX 中最新 N 封邮件的摘要（发件人 + 主题）
    pub fn fetch_recent(&mut self, count: u32) -> Result<Vec<MailSummary>, String> {
        // SELECT INBOX
        let select_tag = self.next_tag();
        self.send_cmd(&format!("{select_tag} SELECT INBOX"))?;
        let select_resp = self.read_response()?;
        if !select_resp.contains("OK") {
            return Err(format!("SELECT INBOX 失败: {select_resp}"));
        }

        // 从 SELECT 响应中提取 EXISTS 值（邮件总数）
        let exists = parse_exists(&select_resp);

        if exists == 0 {
            return Ok(Vec::new());
        }

        // 计算要 FETCH 的起始序号
        let start = exists.saturating_sub(count - 1).max(1);
        let range = format!("{start}:{exists}");

        // FETCH UID + BODY[HEADER.FIELDS (FROM SUBJECT)]
        let fetch_tag = self.next_tag();
        self.send_cmd(&format!(
            "{fetch_tag} FETCH {range} (UID BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)])"
        ))?;

        let resp = self.read_response()?;
        if !resp.contains("OK") {
            return Err(format!("FETCH 失败: {resp}"));
        }

        Ok(parse_fetch_response(&resp))
    }

    /// 进入 IDLE 等待状态。返回时表示有新邮件通知或超时。
    /// `timeout_secs` = IDLE 超时时间（RFC 2177 建议 29 分钟，这里用较短时间方便重连）
    /// 返回 true 表示有新邮件，false 表示超时或退出
    pub fn idle_wait(&mut self, timeout_secs: u64) -> Result<bool, String> {
        if !self.supports_idle {
            return Ok(false);
        }

        // SELECT INBOX 确保 IDLE 监听正确文件夹
        let select_tag = self.next_tag();
        self.send_cmd(&format!("{select_tag} SELECT INBOX"))?;
        self.read_response()?;

        // 进入 IDLE
        let idle_tag = self.next_tag();
        self.send_cmd(&format!("{idle_tag} IDLE"))?;

        // 等待 continuation（+ idling）
        // 通过底层 TcpStream 设置读超时（TlsStream 不直接暴露 set_read_timeout）
        self.stream.get_ref().set_read_timeout(Some(Duration::from_secs(timeout_secs)))
            .map_err(|e| format!("设置 IDLE 读超时失败: {e}"))?;

        let mut buf = [0u8; 4096];
        let n = match self.stream.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
                // 超时：发送 DONE 退出 IDLE
                self.send_raw("DONE")?;
                self.read_response()?;
                return Ok(false);
            }
            Err(e) => {
                return Err(format!("IDLE 读取出错: {e}"));
            }
        };

        let data = String::from_utf8_lossy(&buf[..n]);

        // 检查是否有 EXISTS 通知（新邮件）
        let has_new_mail = data.contains("EXISTS");

        // 退出 IDLE
        self.send_raw("DONE")?;
        self.read_response()?;

        Ok(has_new_mail)
    }

    /// 保持连接活跃（NOOP）
    pub fn noop(&mut self) -> Result<(), String> {
        let tag = self.next_tag();
        self.send_cmd(&format!("{tag} NOOP"))?;
        self.read_response()?;
        Ok(())
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("A{}", self.tag)
    }

    fn send_cmd(&mut self, cmd: &str) -> Result<(), String> {
        self.send_raw(cmd)
    }

    fn send_raw(&mut self, data: &str) -> Result<(), String> {
        self.stream
            .write_all(data.as_bytes())
            .and_then(|_| self.stream.write_all(b"\r\n"))
            .map_err(|e| format!("发送失败: {e}"))
    }

    /// 读取 IMAP 响应，直到遇到 tagged OK/BAD/NO
    fn read_response(&mut self) -> Result<String, String> {
        let mut result = String::new();
        let mut buf = [0u8; 8192];

        // 重置读超时为正常值（通过底层 TcpStream）
        self.stream.get_ref().set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| format!("设置读超时失败: {e}"))?;

        loop {
            let n = self.stream.read(&mut buf).map_err(|e| format!("读取失败: {e}"))?;
            if n == 0 {
                return Err("连接已关闭".into());
            }
            result.push_str(&String::from_utf8_lossy(&buf[..n]));

            // 检查是否收到 tagged 响应（A<n> OK / A<n> BAD / A<n> NO）
            let last_tag = format!("A{}", self.tag);
            if result.contains(&format!("{last_tag} OK"))
                || result.contains(&format!("{last_tag} BAD"))
                || result.contains(&format!("{last_tag} NO"))
            {
                break;
            }
        }

        Ok(result)
    }
}

/// 从 SELECT 响应中提取 EXISTS 值
fn parse_exists(resp: &str) -> u32 {
    for line in resp.lines() {
        let line = line.trim();
        if line.ends_with("EXISTS") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(n) = parts[0].parse::<u32>() {
                    return n;
                }
            }
        }
    }
    0
}

/// 解析 FETCH 响应，提取邮件摘要
fn parse_fetch_response(resp: &str) -> Vec<MailSummary> {
    let mut results = Vec::new();

    // FETCH 响应格式：
    // * N FETCH (UID 12345 BODY[HEADER.FIELDS (FROM SUBJECT)] {len}
    // From: =?UTF-8?B?...?= <email@example.com>
    // Subject: =?UTF-8?B?...?=
    //
    // )
    let lines: Vec<&str> = resp.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();

        // 匹配 FETCH 响应行
        if line.starts_with("* ") && line.contains("FETCH") {
            let mut uid = 0u32;
            let mut from = String::new();
            let mut subject = String::new();

            // 提取 UID
            if let Some(uid_start) = line.find("UID ") {
                let uid_part = &line[uid_start + 4..];
                let uid_end = uid_part.find(' ').unwrap_or(uid_part.len());
                let uid_str = &uid_part[..uid_end];
                if let Ok(u) = uid_str.trim_end_matches(')').parse::<u32>() {
                    uid = u;
                }
            }

            // 在后续行中查找 From: 和 Subject:
            let mut j = i + 1;
            while j < lines.len() {
                let hdr = lines[j].trim();
                if hdr.starts_with("From:") {
                    from = hdr[5..].trim().to_string();
                } else if hdr.starts_with("Subject:") {
                    subject = hdr[8..].trim().to_string();
                } else if hdr == ")" || (hdr.starts_with("* ") && hdr.contains("FETCH")) {
                    break;
                }
                j += 1;
            }

            // 解码 RFC 2047 encoded-word
            from = decode_rfc2047(&from);
            subject = decode_rfc2047(&subject);

            // 提取发件人显示名（去掉尖括号内的邮箱地址）
            from = extract_display_name(&from);

            if !subject.is_empty() || !from.is_empty() {
                results.push(MailSummary { from, subject, uid });
            }

            i = j;
        } else {
            i += 1;
        }
    }

    results
}

/// 从 "Display Name <email@example.com>" 中提取显示名
/// 如果没有显示名，返回邮箱地址
fn extract_display_name(raw: &str) -> String {
    if let Some(lt) = raw.find('<') {
        let name = raw[..lt].trim().trim_matches('"');
        if !name.is_empty() {
            return name.to_string();
        }
        // 没有显示名，提取邮箱地址
        if let Some(gt) = raw.find('>') {
            return raw[lt + 1..gt].trim().to_string();
        }
    }
    raw.trim().to_string()
}

/// 解码 RFC 2047 encoded-word：=?charset?encoding?text?=
/// 支持 B (Base64) 和 Q (Quoted-Printable) 编码
fn decode_rfc2047(input: &str) -> String {
    let mut result = String::new();
    let mut remaining = input;

    while !remaining.is_empty() {
        if let Some(start) = remaining.find("=?") {
            // 添加 encoded-word 之前的明文
            result.push_str(&remaining[..start]);

            let after_start = &remaining[start + 2..];
            if let Some(end) = after_start.find("?=") {
                let encoded = &after_start[..end];
                // 格式：charset?encoding?text
                let parts: Vec<&str> = encoded.splitn(3, '?').collect();
                if parts.len() == 3 {
                    let _charset = parts[0];
                    let encoding = parts[1].to_uppercase();
                    let text = parts[2];

                    let decoded_bytes = match encoding.as_str() {
                        "B" => base64_decode(text),
                        "Q" => qp_decode(text),
                        _ => None,
                    };

                    if let Some(bytes) = decoded_bytes {
                        if let Ok(s) = String::from_utf8(bytes.clone()) {
                            result.push_str(&s);
                        } else {
                            // 非 UTF-8，尝试 latin-1 兜底
                            result.push_str(&String::from_utf8_lossy(&bytes));
                        }
                    }
                }
                remaining = &after_start[end + 2..];
            } else {
                // 没有匹配的 ?=，直接添加剩余
                result.push_str(remaining);
                break;
            }
        } else {
            result.push_str(remaining);
            break;
        }
    }

    result
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    STANDARD.decode(input).ok()
}

/// Q 编码解码：=XX 十六进制转义，_ 表示空格
fn qp_decode(input: &str) -> Option<Vec<u8>> {
    let mut result = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            result.push(b' ');
            i += 1;
        } else if bytes[i] == b'=' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            result.push(byte);
            i += 3;
        } else {
            result.push(bytes[i]);
            i += 1;
        }
    }
    Some(result)
}
