// =====================================================================
//  smzdm_plugin/src/rss.rs
//  ---------------------------------------------------------------------
//  RSS 拉取 + XML 解析。
//
//  RSS 源：https://feed.smzdm.com（什么值得买好价推送）
//
//  XML 解析采用手写字符串查找而非 quick-xml，避免引入依赖增加 DLL 体积。
//  什么值得买 RSS 的 <title> 和 <link> 都用 CDATA 包裹，解析简单。
// =====================================================================

use std::time::Instant;

// ==================== 数据结构 ====================

/// 一条好价
#[derive(Clone)]
pub struct DealItem {
    /// 原始标题
    pub title: String,
    /// 商品链接
    pub link: String,
    /// 提取的价格（如 "8.8元"、"254元"），无价格则为空
    pub price: String,
}

/// RSS 缓存
pub struct RssCache {
    pub items: Vec<DealItem>,
    pub fetched_at: Instant,
}

// ==================== 拉取入口 ====================

/// 拉取 RSS 并解析。
/// 成功返回 RssCache，失败返回错误信息字符串（供 UI 显示，帮助排查）。
pub fn fetch_rss(url: &str) -> Result<RssCache, String> {
    let body = http_get(url)?;
    eprintln!("[smzdm] RSS 响应 {} 字节", body.len());

    let text = String::from_utf8_lossy(&body).into_owned();
    let items = parse_rss(&text);
    if items.is_empty() {
        // 诊断：显示 body 前几个字节，判断是 gzip 还是 HTML 错误页
        let preview = diagnose_body(&body);
        return Err(format!("解析空 {}字节 {}", body.len(), preview));
    }
    eprintln!("[smzdm] 解析到 {} 条好价", items.len());
    Ok(RssCache {
        items,
        fetched_at: Instant::now(),
    })
}

/// 诊断响应体：判断是 gzip / HTML / 还是其他
fn diagnose_body(body: &[u8]) -> String {
    if body.len() >= 2 && body[0] == 0x1f && body[1] == 0x8b {
        return "gzip压缩".to_string();
    }
    // 16 进制前 8 字节 + UTF-8 lossy 前 20 字节
    let hex: String = body[..body.len().min(8)]
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join(" ");
    let preview = String::from_utf8_lossy(&body[..body.len().min(40)]);
    let clean: String = preview
        .chars()
        .filter(|c| !c.is_control())
        .take(20)
        .collect();
    format!("hex[{}] {}", hex, clean)
}

// ==================== HTTP GET（WinHTTP）====================

/// 真实浏览器 User-Agent（Chrome 131），避免被服务端反爬拒绝
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 用 WinHTTP 发送 HTTPS GET 请求，返回响应体。
/// 失败时返回 Err(String)，包含 WinHTTP 错误码供 UI 显示。
///
/// 代理策略：先尝试 AUTOMATIC_PROXY（系统代理/WPAD），失败后回退 NO_PROXY 直连。
/// 这样即使 WPAD 检测超时也能正常工作。
fn http_get(url: &str) -> Result<Vec<u8>, String> {
    // 先尝试系统代理
    match http_get_with_proxy(url, true) {
        Ok(body) => Ok(body),
        Err(e1) => {
            eprintln!("[smzdm] 代理模式失败: {}, 尝试直连", e1);
            // 回退到直连
            match http_get_with_proxy(url, false) {
                Ok(body) => Ok(body),
                Err(e2) => Err(format!("{}|直连:{}", e1, e2)),
            }
        }
    }
}

/// 实际的 HTTP GET 实现，use_automatic_proxy 控制代理策略
fn http_get_with_proxy(url: &str, use_automatic_proxy: bool) -> Result<Vec<u8>, String> {
    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::*;
    use windows::Win32::Foundation::GetLastError;

    let (host, port, path, secure) = parse_url(url)
        .ok_or_else(|| format!("URL解析失败:{}", url))?;
    eprintln!("[smzdm] GET host={} port={} path={} secure={} proxy={}", host, port, path, secure, use_automatic_proxy);

    let user_agent = to_wide(USER_AGENT);
    let host_wide = to_wide(&host);
    let path_wide = to_wide(&path);

    unsafe {
        // 1. 创建会话
        let access_type = if use_automatic_proxy {
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_NO_PROXY
        };
        let h_session = WinHttpOpen(
            PCWSTR(user_agent.as_ptr()),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if h_session.is_null() {
            return Err(format!("Open失败 err={}", GetLastError().0));
        }
        let h_session = SafeHandle(h_session);
        let _ = WinHttpSetTimeouts(h_session.0, 0, 10_000, 10_000, 10_000);

        // 2. 连接服务器
        let h_connect = WinHttpConnect(h_session.0, PCWSTR(host_wide.as_ptr()), port, 0);
        if h_connect.is_null() {
            return Err(format!("Connect失败 err={}", GetLastError().0));
        }
        let h_connect = SafeHandle(h_connect);

        // 3. 创建请求
        let flags = if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let h_request = WinHttpOpenRequest(
            h_connect.0,
            windows::core::w!("GET"),
            PCWSTR(path_wide.as_ptr()),
            windows::core::w!("HTTP/1.1"),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if h_request.is_null() {
            return Err(format!("OpenRequest失败 err={}", GetLastError().0));
        }
        let h_request = SafeHandle(h_request);

        // 4. 添加完整浏览器请求头，避免被反爬拦截返回 HTML 拒绝页
        //    之前只发 Accept-Encoding 被返回 548 字节 <html> 拦截页
        let headers = concat!(
            "Accept: application/rss+xml,application/xml,text/xml;q=0.9,*/*;q=0.8\r\n",
            "Accept-Language: zh-CN,zh;q=0.9,en;q=0.8\r\n",
            "Accept-Encoding: identity\r\n",
            "Cache-Control: no-cache\r\n",
            "Pragma: no-cache\r\n",
        );
        let headers_w: Vec<u16> = headers.encode_utf16().collect();
        let _ = WinHttpAddRequestHeaders(
            h_request.0,
            &headers_w,
            WINHTTP_ADDREQ_FLAG_REPLACE,
        );

        // 5. 发送请求
        if WinHttpSendRequest(h_request.0, None, None, 0, 0, 0).is_err() {
            return Err(format!("SendRequest失败 err={}", GetLastError().0));
        }

        // 5. 接收响应
        if WinHttpReceiveResponse(h_request.0, std::ptr::null_mut()).is_err() {
            return Err(format!("ReceiveResponse失败 err={}", GetLastError().0));
        }

        // 6. 循环读取响应体
        let mut body = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let mut bytes_read: u32 = 0;
            if WinHttpReadData(
                h_request.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut bytes_read,
            )
            .is_err()
            {
                break;
            }
            if bytes_read == 0 {
                break;
            }
            body.extend_from_slice(&buf[..bytes_read as usize]);
        }

        if body.is_empty() {
            Err("响应体为空".to_string())
        } else {
            Ok(body)
        }
    }
}

/// 简单 URL 解析：scheme://host[:port]/path?query
/// 返回 (host, port, path_with_query, is_secure)
fn parse_url(url: &str) -> Option<(String, u16, String, bool)> {
    let (scheme, rest) = url.split_once("://")?;
    let secure = scheme.eq_ignore_ascii_case("https");
    let default_port: u16 = if secure { 443 } else { 80 };

    let (host_port, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{}", p)),
        None => (rest, "/".to_string()),
    };

    let (host, port) = match host_port.split_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(default_port)),
        None => (host_port.to_string(), default_port),
    };

    Some((host, port, path, secure))
}

/// 字符串 → UTF-16 + NUL
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// WinHTTP HINTERNET RAII 包装
struct SafeHandle(*mut std::ffi::c_void);

impl Drop for SafeHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = windows::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

// ==================== XML 解析 ====================

/// 解析 RSS XML，提取所有 <item> 的 title 和 link
fn parse_rss(xml: &str) -> Vec<DealItem> {
    let mut items = Vec::new();
    let mut search_from = 0;

    while let Some(item_start) = xml[search_from..].find("<item>") {
        let abs_start = search_from + item_start + "<item>".len();
        let Some(rel_end) = xml[abs_start..].find("</item>") else { break };
        let item_xml = &xml[abs_start..abs_start + rel_end];

        let title = extract_cdata_field(item_xml, "title").unwrap_or_default();
        let link = extract_cdata_field(item_xml, "link").unwrap_or_default();

        if !title.is_empty() && !link.is_empty() {
            let price = extract_price(&title).unwrap_or_default();
            items.push(DealItem { title, link, price });
        }

        search_from = abs_start + rel_end + "</item>".len();
    }

    items
}

/// 提取 <field><![CDATA[...]]></field> 或 <field>text</field> 的内容
fn extract_cdata_field(xml: &str, field: &str) -> Option<String> {
    let open = format!("<{}>", field);
    let close = format!("</{}>", field);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let raw = &xml[start..end];

    // 去 CDATA 包裹
    if raw.starts_with("<![CDATA[") && raw.ends_with("]]>") {
        Some(raw["<![CDATA[".len()..raw.len() - "]]>".len()].to_string())
    } else {
        Some(raw.to_string())
    }
}

/// 从标题中提取价格（X元 / X.X元）。
///
/// 策略：从末尾往前找 "元" 字，再往前提取连续的数字和小数点。
/// "元" 在 UTF-8 中是 3 字节。
///
/// 示例：
///   "大希地 牛肉串120g 8.8元（需买5件，需用券）" → "8.8元"
///   "拓路者 羽绒服 254元" → "254元"
///   "萧邦 半框眼镜 1265.26元含税直邮" → "1265.26元"
fn extract_price(s: &str) -> Option<String> {
    let yuan_str = "元";
    let mut search_end = s.len();
    loop {
        let pos = s[..search_end].rfind(yuan_str)?;
        // 往前提取数字和小数点
        let mut start = pos;
        let bytes = s.as_bytes();
        while start > 0 {
            let b = bytes[start - 1];
            if b.is_ascii_digit() || b == b'.' {
                start -= 1;
            } else {
                break;
            }
        }
        // 确保至少有一个数字
        if start < pos {
            return Some(s[start..pos + yuan_str.len()].to_string());
        }
        // 这个 "元" 前面没数字，继续往前找
        if pos == 0 {
            return None;
        }
        search_end = pos;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rss() {
        let xml = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
<item>
<title><![CDATA[大希地 牛肉串120g 8.8元（需用券）]]></title>
<link><![CDATA[https://www.smzdm.com/p/123/]]></link>
</item>
<item>
<title><![CDATA[拓路者 羽绒服 254元]]></title>
<link><![CDATA[https://www.smzdm.com/p/456/]]></link>
</item>
</channel></rss>"#;
        let items = parse_rss(xml);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "大希地 牛肉串120g 8.8元（需用券）");
        assert_eq!(items[0].link, "https://www.smzdm.com/p/123/");
        assert_eq!(items[0].price, "8.8元");
        assert_eq!(items[1].title, "拓路者 羽绒服 254元");
        assert_eq!(items[1].price, "254元");
    }

    #[test]
    fn test_extract_price() {
        assert_eq!(extract_price("羽绒服 254元").unwrap(), "254元");
        assert_eq!(extract_price("牛肉串120g 8.8元（需买5件）").unwrap(), "8.8元");
        assert_eq!(extract_price("眼镜 1265.26元含税直邮").unwrap(), "1265.26元");
        assert!(extract_price("无价格标题").is_none());
    }

    #[test]
    fn test_parse_url() {
        let (host, port, path, secure) = parse_url("http://feed.smzdm.com").unwrap();
        assert_eq!(host, "feed.smzdm.com");
        assert_eq!(port, 80);
        assert_eq!(path, "/");
        assert!(!secure);
    }
}
