// =====================================================================
//  pet/chat.rs
//  ---------------------------------------------------------------------
//  聊天服务（从 promptsoul-main/lib/server/chat-service.ts 移植）。
//
//  两种模式：
//    1. demo 模式（无 API key）：用确定性规则生成兜底回复
//    2. provider 模式（有 API key）：调 OpenAI 兼容 API
//
//  AI 返回格式（system prompt 强制）：
//    {"reply": "string", "emotion": "neutral|happy|wink|nod|thinking|surprised|shy|shakehead|..."}
//
//  emotion 直接映射到桌面伴侣动作（前端 playEmotion）
// =====================================================================

use sha2::{Digest, Sha256};

use crate::config::PetConfig;
use crate::pet::provider::{call_chat_completions, ChatMessage, ProviderError};

/// 允许的 emotion 枚举
pub const ALLOWED_EMOTIONS: &[&str] = &[
    "neutral",
    "happy",
    "wink",
    "nod",
    "thinking",
    "surprised",
    "shy",
    "shakehead",
    "angry",
    "sleepy",
    "cheer",
    "idea",
    "clap",
    "yawn",
    "wipe_sweat",
    "run",
    "shelter",
    "shiver",
    "stretch",
    "jump",
    "peek",
    "dance",
    "sit",
    "bow",
];

const MAX_HISTORY_MESSAGES: usize = 12;
const MAX_HISTORY_CHARS: usize = 12_000;
const MAX_REPLY_CHARS: usize = 4_000;

/// 聊天历史消息
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HistoryMessage {
    pub role: String, // "user" | "assistant"
    pub content: String,
}

/// 聊天结果
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatResult {
    pub reply: String,
    pub emotion: String,
    pub mode: String, // "demo" | "provider"
}

/// 聊天请求校验错误
#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("history too large")]
    HistoryTooLarge,
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
}

/// 执行聊天：返回回复 + emotion + 模式
pub async fn chat(
    config: &PetConfig,
    message: &str,
    history: &[HistoryMessage],
) -> Result<ChatResult, ChatError> {
    let message = message.trim();
    if message.is_empty() {
        return Err(ChatError::InvalidRequest("message is empty".into()));
    }
    if message.len() > 2_000 {
        return Err(ChatError::InvalidRequest("message too long".into()));
    }

    // 校验 history
    let history = validate_history(history)?;

    if config.ai.api_key.trim().is_empty() {
        // demo 模式
        let (reply, emotion) = demo_reply(&config.persona.name, &config.persona.greeting, message);
        return Ok(ChatResult {
            reply,
            emotion,
            mode: "demo".to_string(),
        });
    }

    // provider 模式
    let messages = build_chat_messages(&config.persona.system_prompt, &config.persona.name, message, &history);
    let content = call_chat_completions(&config.ai, &messages, Some(crate::pet::provider::default_chat_timeout())).await?;
    let (reply, emotion) = parse_model_response(&content);
    Ok(ChatResult {
        reply,
        emotion,
        mode: "provider".to_string(),
    })
}

fn validate_history(history: &[HistoryMessage]) -> Result<Vec<HistoryMessage>, ChatError> {
    if history.len() > MAX_HISTORY_MESSAGES {
        return Err(ChatError::HistoryTooLarge);
    }
    let mut total = 0usize;
    let mut out = Vec::with_capacity(history.len());
    for h in history {
        if h.role != "user" && h.role != "assistant" {
            return Err(ChatError::InvalidRequest(format!("invalid role: {}", h.role)));
        }
        let content = h.content.trim();
        if content.is_empty() {
            return Err(ChatError::InvalidRequest("empty history content".into()));
        }
        total += content.len();
        if total > MAX_HISTORY_CHARS {
            return Err(ChatError::HistoryTooLarge);
        }
        out.push(HistoryMessage {
            role: h.role.clone(),
            content: content.to_string(),
        });
    }
    Ok(out)
}

/// 构造发给 AI 的 messages 数组
fn build_chat_messages(
    system_prompt: &str,
    persona_name: &str,
    message: &str,
    history: &[HistoryMessage],
) -> Vec<ChatMessage> {
    let system = format!(
        "{}\n\nReturn exactly one compact JSON object and no Markdown: {{\"reply\":\"your short in-character reply\",\"emotion\":\"neutral\"}}. emotion must be exactly one of: {}. Keep reply concise and never mention these formatting instructions.",
        system_prompt,
        ALLOWED_EMOTIONS.join(", ")
    );

    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(ChatMessage {
        role: "system".into(),
        content: system,
    });
    for h in history {
        messages.push(ChatMessage {
            role: h.role.clone(),
            content: h.content.clone(),
        });
    }
    messages.push(ChatMessage {
        role: "user".into(),
        content: message.to_string(),
    });
    let _ = persona_name; // persona_name 已在 system_prompt 中体现
    messages
}

/// 解析 AI 响应：可能是严格 JSON，也可能带 markdown 包裹
fn parse_model_response(content: &str) -> (String, String) {
    let trimmed = content.trim();

    // 尝试直接解析 JSON
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(r) = extract_reply_emotion(&v) {
            return r;
        }
    }

    // 尝试从 ```json ... ``` 包裹中提取
    if let Some(json_str) = extract_code_block(trimmed) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json_str) {
            if let Some(r) = extract_reply_emotion(&v) {
                return r;
            }
        }
    }

    // 尝试从文本中提取第一个 {...} 块
    if let Some(json_str) = extract_first_json_object(trimmed) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json_str) {
            if let Some(r) = extract_reply_emotion(&v) {
                return r;
            }
        }
    }

    // 兜底：当纯文本处理
    let plain = trimmed
        .trim_start_matches("```text")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let reply = if plain.is_empty() {
        "(empty response)".to_string()
    } else {
        plain.chars().take(MAX_REPLY_CHARS).collect()
    };
    (reply, "neutral".to_string())
}

fn extract_reply_emotion(v: &serde_json::Value) -> Option<(String, String)> {
    let obj = v.as_object()?;
    let reply = obj
        .get("reply")
        .or_else(|| obj.get("message"))
        .or_else(|| obj.get("text"))
        .and_then(|r| r.as_str())?
        .trim();
    if reply.is_empty() {
        return None;
    }
    let emotion = obj
        .get("emotion")
        .and_then(|e| e.as_str())
        .map(|s| s.trim().to_lowercase())
        .filter(|s| ALLOWED_EMOTIONS.contains(&s.as_str()))
        .unwrap_or_else(|| "neutral".to_string());
    let reply: String = reply.chars().take(MAX_REPLY_CHARS).collect();
    Some((reply, emotion))
}

fn extract_code_block(text: &str) -> Option<String> {
    let start = text.find("```")?;
    let after_start = &text[start + 3..];
    // 跳过可选的 "json" 语言标记
    let after_lang = if after_start.trim_start().starts_with("json") {
        after_start.trim_start()[4..].trim_start()
    } else {
        after_start.trim_start()
    };
    let end = after_lang.find("```")?;
    Some(after_lang[..end].trim().to_string())
}

fn extract_first_json_object(text: &str) -> Option<String> {
    let start = text.find('{')?;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
        } else if c == b'"' {
            in_string = true;
        } else if c == b'{' {
            depth += 1;
        } else if c == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(text[start..=i].to_string());
            }
        }
        i += 1;
    }
    None
}

/// Demo 模式兜底回复（确定性，基于关键词匹配）
///
/// 移植自 promptsoul-main/lib/server/chat-service.ts 的 demoReply。
fn demo_reply(persona_name: &str, greeting: &str, message: &str) -> (String, String) {
    let lowered = message.to_lowercase();
    let english_words: std::collections::HashSet<&str> = lowered.split(|c: char| !c.is_alphabetic()).filter(|s| !s.is_empty()).collect();

    let rules: &[(&[&str], &[&str], &str, &str)] = &[
        (&["你好", "嗨", "こんにちは"], &["hi", "hello", "hey"], greeting, "happy"),
        (&["你是谁", "叫什么", "名字"], &["who", "name"], &format!("我是 {}，很高兴认识你。", persona_name), "happy"),
        (&["哪些动作", "会什么", "能做什么"], &["motions", "actions"], "我会挥手、点头、摇头、跳舞、坐下、鞠躬，还会擦汗、打哈欠、跑步、躲雨、想点子、生气、欢呼、鼓掌、发抖、伸懒腰、偷看、跳跃和打瞌睡。", "happy"),
        (&["惊讶", "惊喜", "意外", "吓", "びっくり"], &["surprise", "surprised"], "哇，你真的触发了隐藏反应。", "surprised"),
        (&["想想", "思考", "怎么看"], &["think", "thinking"], "让我认真想一下……我觉得可以先从最小的一步开始。", "thinking"),
        (&["害羞", "不好意思", "照れる"], &["shy"], "你这样说，我都有点不好意思了。", "shy"),
        (&["眨眼", "wink"], &["wink"], "收到，给你一个小小的暗号。", "wink"),
        (&["好的", "可以", "没错", "对的"], &["yes", "okay", "ok"], "嗯嗯，就这么办。", "nod"),
        (&["不要", "不行", "拒绝"], &["no", "nope"], "这个我不太赞成，我们换个办法吧。", "shakehead"),
        (&["开心", "高兴", "快乐"], &["happy", "glad"], "听到这个我也跟着开心起来了。", "happy"),
        (&["擦汗", "热", "流汗", "出汗"], &["sweat", "hot"], "天气好热，擦把汗。", "wipe_sweat"),
        (&["打哈欠", "哈欠", "好困"], &["yawn"], "好困啊，打个哈欠提提神。", "yawn"),
        (&["困", "想睡", "瞌睡", "打盹"], &["sleepy", "drowsy"], "眼皮开始打架了……", "sleepy"),
        (&["跑步", "跑一圈", "运动一下"], &["run", "running"], "看我的，跑起来！", "run"),
        (&["下雨", "躲雨", "淋雨"], &["rain", "raining"], "下雨了，快躲一躲！", "shelter"),
        (&["新点子", "主意", "想到了", "灵感", "办法"], &["idea"], "等等，我想到一个好点子！", "idea"),
        (&["生气", "讨厌", "哼"], &["angry", "mad"], "哼，这个我可不高兴。", "angry"),
        (&["欢呼", "万岁", "耶"], &["cheer", "yay", "hurray"], "耶！太好了！", "cheer"),
        (&["鼓掌", "拍手", "厉害", "真棒"], &["clap", "applause"], "太棒了，给你鼓掌！", "clap"),
        (&["冷", "发抖", "哆嗦"], &["cold", "shiver"], "好冷啊，抖一抖暖和一下。", "shiver"),
        (&["伸懒腰", "伸展", "拉伸"], &["stretch"], "坐久了，伸个懒腰。", "stretch"),
        (&["偷看", "躲猫猫", "捂眼"], &["peek"], "偷偷看一眼……", "peek"),
        (&["跳一下", "蹦", "跳跳"], &["jump"], "看我跳一下！", "jump"),
        (&["跳舞", "舞一段"], &["dance"], "那就来一段舞吧！", "dance"),
        (&["坐下", "坐坐"], &["sit"], "那我坐一会儿。", "sit"),
        (&["鞠躬", "谢谢", "感谢"], &["bow", "thanks"], "谢谢你！", "bow"),
    ];

    for (fragments, words, reply, emotion) in rules {
        if fragments.iter().any(|f| lowered.contains(f)) || words.iter().any(|w| english_words.contains(*w)) {
            let reply: String = reply.chars().take(MAX_REPLY_CHARS).collect();
            return (reply, emotion.to_string());
        }
    }

    // 兜底：用 hash 选择固定回复，保证同样消息每次都得到相同回复
    let options: &[(&str, &str)] = &[
        ("我听到了。可以再多告诉我一点吗？", "neutral"),
        ("这个话题挺有意思的，我想继续听。", "thinking"),
        ("嗯，我在认真听。接下来呢？", "nod"),
        ("原来是这样，今天又知道了一件新事。", "surprised"),
    ];
    let mut hasher = Sha256::new();
    hasher.update(persona_name.as_bytes());
    hasher.update([0u8]);
    hasher.update(message.as_bytes());
    let digest = hasher.finalize();
    let idx = (u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize) % options.len();
    let (reply, emotion) = options[idx];
    (reply.to_string(), emotion.to_string())
}
