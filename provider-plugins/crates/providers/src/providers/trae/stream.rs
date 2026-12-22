//! 上游 SOLO SSE → OpenAI 形状的转换，以及非流式聚合。
//!
//! ── 两套方言，一套代码 ──────────────────────────────────────
//! 旧通道（`llm_utils_chat`，2026-12 起恒 4011）与新通道（`create_agent_task`）
//! 的事件名不同，这里用同一个解析器把两者都收进 `SoloEvent`：
//!
//! | 事件 | 旧通道 | 新通道 |
//! |---|---|---|
//! | 正文 / 思考 | `output`（`response` + **累积式** `reasoning_content`） | `thought`（**增量** `thought` + **增量** `reasoning_content`） |
//! | 工具调用 | `tool_calls`（随正文一帧） | `tool_call`（独立事件，参数是**值级分片**） |
//! | 结束 | `event: done` | `event: turn_completion` |
//!
//! 新通道的两种增量语义**不能混用**：旧通道的 `reasoning_content` 是累积式，
//! 要走去重；新通道的是增量式，走同一套去重会把连续两帧相同的正文吃掉。
//! 所以 `Thought` 与 `Output` 是两个变体，不是一个。
//!
//! ── 这条流上有三件事必须先想清楚再写代码 ──────────────────
//! 1. **上游不发 `[DONE]`**（两套方言都不发）。结束帧旧通道是 `event: done`、
//!    新通道是 `event: turn_completion`，`[DONE]` 都是这里补的；
//!    上游中途断掉（没有终止帧）也要补，否则客户端永远等在最后一片上。
//! 2. **业务错误藏在 200 的流里**（`event: error`）。它不是 chunk，
//!    而是一条 `event: error` + `[DONE]`；分类见 `errors.rs`。
//! 3. `token_usage` 随下一帧发送；EOF 或传输失败时仍须冲刷已收到的用量。
//!
//! 帧的**键顺序**不是契约（Go 的 map 序列化按 key 排序，serde 按插入顺序），
//! 所以测试比的是解析后的 JSON；`id` 与 `created` 每次运行都不同，
//! 向量里已归一成 `<ID>` / `<CREATED>`。

use serde_json::{json, Value};

use super::dsml::{DsmlCall, DsmlSplitter, Piece};
use super::errors::{error_event_fields, stream_error_kind, ErrorKind};

/// 一条已解析的上游事件。`metadata` / `timing_cost` / `extra_info` / 未知名
/// 都归到 `Other`：当前实现**不处理**它们（`extra_info` 在两个 switch 里都落空，
/// 这是参考实现的既有行为，向量 `extra_info 帧（当前实现不处理）` 钉着）。
#[derive(Clone, Debug, PartialEq)]
pub enum SoloEvent {
    Output {
        response: String,
        reasoning: String,
        tool_calls: Option<Value>,
    },
    TokenUsage(Value),
    /// 新通道（`create_agent_task`）的 `event: thought`：**两个字段都是增量的**。
    ///
    /// `text` 是本轮正文片段，`reasoning` 是思考片段 —— 实测同一帧里两者
    /// 只会有一边非空（`{"first_data":false,"reasoning_content":"The","thought":""}`
    /// 接着 `{"first_data":false,"reasoning_content":"","thought":"Alice"}`）。
    ///
    /// 刻意与 `Output` 分开：旧通道的 `reasoning_content` 是**累积式**的，
    /// 要走去重；这里是**增量式**的，走同一套去重会把连续两帧相同的正文吃掉。
    Thought {
        text: String,
        reasoning: String,
    },
    /// 新通道（`create_agent_task`）的 `event: tool_call`：上游**自己**的
    /// 内置工具调用 —— 客户端自己传的 `tools` 上游不采纳（见 `payload.rs`）。
    ///
    /// `arguments` 是**值级分片**：每一帧都带一个完整的 JSON，但里面的字符串
    /// 值只到一半（实测 `{"file_path":"c:\\Users\\y"}` 接着
    /// `{"file_path":"iyiyoyo\\.trae-cn\\att"}`）。整段直接拼会得到坏 JSON，
    /// 得按字段把值接起来（见 `SoloStream::merge_tool_arguments`）。
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    Done {
        finish_reason: String,
    },
    Error {
        code: i64,
        message: String,
    },
    Other,
}

/// 解析一条完整事件（`data` 是同一事件内多行 `data:` 累加后的结果）。
/// JSON 不合法时返回 `None` —— 参考实现是"忽略这一帧"，不是"报错断流"。
pub fn parse_solo_event(event: &str, data: &str) -> Option<SoloEvent> {
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return Some(match event {
            "done" | "response_done" | "stream_done" => SoloEvent::Done {
                finish_reason: "stop".to_string(),
            },
            _ if data.trim() == "[DONE]" => SoloEvent::Done {
                finish_reason: "stop".to_string(),
            },
            _ => SoloEvent::Other,
        });
    }
    let mut parsed: Value = serde_json::from_str(data).ok()?;
    if let Some(inner) = parsed
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
    {
        if inner.is_object() {
            parsed = inner;
        }
    }
    let event = if event.is_empty() {
        parsed
            .get("event")
            .or_else(|| parsed.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    } else {
        event
    };
    let (code, message) = error_event_fields(&parsed);
    if event == "error"
        || parsed.get("error").is_some_and(|error| !error.is_null())
        || (code != 0
            && !message.is_empty()
            && !parsed.get("response").is_some_and(Value::is_string))
    {
        return Some(SoloEvent::Error { code, message });
    }
    Some(match event {
        "" | "output" | "message" | "delta" | "content" | "text" | "answer" | "chunk"
        | "output_delta" | "message_delta" => {
            let empty = Value::Null;
            let delta = parsed
                .get("delta")
                .filter(|value| value.is_object())
                .unwrap_or(&empty);
            let response = first_text(&[
                parsed.get("response"),
                parsed.get("content"),
                delta.get("content"),
                parsed.get("delta"),
                parsed.get("text"),
                parsed.get("message"),
            ]);
            let reasoning = first_text(&[
                parsed.get("reasoning_content"),
                parsed.get("reasoning"),
                delta.get("reasoning_content"),
                delta.get("reasoning"),
            ]);
            SoloEvent::Output {
                response,
                reasoning,
                tool_calls: parsed
                    .get("tool_calls")
                    .or_else(|| delta.get("tool_calls"))
                    .cloned()
                    .filter(|value| !value.is_null()),
            }
        }
        "token_usage" => SoloEvent::TokenUsage(parsed.get("usage").cloned().unwrap_or(parsed)),
        // 新通道（`create_agent_task`）的正文与思考。**两个字段都是增量**，
        // 一帧里通常只有一边非空。
        "thought" => SoloEvent::Thought {
            text: parsed
                .get("thought")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            reasoning: parsed
                .get("reasoning_content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        "tool_call" => SoloEvent::ToolCall {
            id: parsed
                .get("toolcall_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: parsed
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            arguments: parsed
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        // 新通道的终止帧：既没有 `event: done` 也没有 `[DONE]`。
        // `task_completion:false` 表示上游还在等本地工具执行的结果 —— 对客户端
        // 来说那一轮不是「答完了」而是「该你动手了」，所以落 `tool_calls`。
        "turn_completion" => SoloEvent::Done {
            finish_reason: if parsed
                .get("task_completion")
                .and_then(Value::as_bool)
                .is_some_and(|done| !done)
            {
                "tool_calls".to_string()
            } else {
                "stop".to_string()
            },
        },
        "done" | "response_done" | "stream_done" => SoloEvent::Done {
            finish_reason: finish_reason(&parsed),
        },
        _ => SoloEvent::Other,
    })
}

fn first_text(values: &[Option<&Value>]) -> String {
    values
        .iter()
        .filter_map(|value| value.and_then(Value::as_str))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn finish_reason(value: &Value) -> String {
    let reason = value
        .get("finish_reason")
        .or_else(|| value.get("stop_reason"))
        .or_else(|| value.get("finishReason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");
    match reason {
        "max_tokens" | "max_output_tokens" | "max_length" => "length",
        "sensitive" => "content_filter",
        "" => "stop",
        other => other,
    }
    .to_string()
}

/// 一行一行的 SSE 状态机（跨行累积 `event:` 与多个 `data:`）。
#[derive(Default, Debug)]
pub struct SseScanner {
    event: String,
    data: String,
}

impl SseScanner {
    /// 喂一行（不含行尾换行）。返回该行**触发**的事件；一行可以触发一个，
    /// 也可以像大多数行那样返回 `None`（累积中）。
    pub fn feed_line(&mut self, line: &str) -> Option<SoloEvent> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            if self.event.is_empty() && self.data.is_empty() {
                self.reset();
                return None;
            }
            let event = parse_solo_event(&self.event, &self.data);
            self.reset();
            return event;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            // 刻意不 trim：参考实现是**直接拼接**，多行 data 之间因此留下
            // 一个空格（`{"response":` + ` "y"}`），拼出来才是合法 JSON。
            self.data.push_str(rest);
        }
        // `:` 开头是注释行，忽略；其它前缀（含 `id:`）同样忽略。
        None
    }

    fn finish(&mut self) -> Option<SoloEvent> {
        let event = parse_solo_event(&self.event, &self.data);
        self.reset();
        event
    }

    fn reset(&mut self) {
        self.event.clear();
        self.data.clear();
    }
}

/// 转换后的一帧出站内容。
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    /// 一个 OpenAI chunk（`data: {…}`）。
    Chunk(Value),
    /// 流内业务错误：`event: error` + 一句转义后的文案。
    Error {
        code: i64,
        message: String,
        kind: ErrorKind,
    },
    /// `data: [DONE]`
    Done,
}

impl Frame {
    /// 落到线上的字节（不含结尾的两个换行，由调用方补分隔）。
    ///
    /// `#[allow(dead_code)]`：生产路径走 `forward::render`（它要额外把 `model`
    /// 改写成客户端请求的名字），这里是**参考实现的逐字形态**，对拍与排障时
    /// 拿它做基准。
    #[allow(dead_code)]
    pub fn wire(&self) -> String {
        match self {
            Self::Chunk(chunk) => format!("data: {chunk}"),
            Self::Error { code, message, .. } => {
                // 与参考实现同一条文案：`solo error code=<码> msg=<文案>`，
                // 载荷是**一个 JSON 字符串**而不是对象。
                format!(
                    "event: error\ndata: {}",
                    json!(format!("solo error code={code} msg={message}"))
                )
            }
            Self::Done => "data: [DONE]".to_string(),
        }
    }
}

/// 一条上游工具调用的累积槽。
///
/// 上游的 `arguments` 是**值级分片**：每帧都带一个完整 JSON，但里面的字符串
/// 值只到一半。所以这里按字段累积，而不是把整段字符串拼起来。
#[derive(Clone, Debug, Default)]
struct ToolSlot {
    /// 上游的 `toolcall_id`。
    id: String,
    /// 工具名。
    name: String,
    /// 累积后的参数（按字段拼接上游的分片）。
    arguments: serde_json::Map<String, Value>,
    /// 不是 JSON 时的原样兜底（上游偶尔这么发）。
    raw: String,
    /// 客户端侧看到的 `index`。
    index: usize,
}

/// 流式转换器。
pub struct SoloStream {
    id: String,
    created: i64,
    scanner: SseScanner,
    /// `token_usage` 读到后欠着，随下一帧一起发。
    pending_usage: Option<Value>,
    reasoning: String,
    last_reasoning: String,
    had_error: bool,
    saw_output: bool,
    tool_calls_seen: bool,
    /// 正在累积的上游工具调用（攒到结束才发，见 [`SoloStream::flush_tool`]）。
    pending_tool: Option<ToolSlot>,
    /// 正文里的 DSML 工具调用文本（`<｜｜DSML｜｜ calls>`）的跨帧拆分器。
    /// 见 `dsml.rs`：新通道的模型会把工具调用写进 `thought` 正文，这里拆出来
    /// 转成 OpenAI `delta.tool_calls`。
    dsml: DsmlSplitter,
    /// 已分配出去的工具调用序号。
    tool_index: usize,
    saw_done: bool,
    completed: bool,
}

impl SoloStream {
    pub fn new(id: String, created: i64) -> Self {
        Self {
            id,
            created,
            scanner: SseScanner::default(),
            pending_usage: None,
            reasoning: String::new(),
            last_reasoning: String::new(),
            had_error: false,
            saw_output: false,
            tool_calls_seen: false,
            pending_tool: None,
            dsml: DsmlSplitter::new(),
            tool_index: 0,
            saw_done: false,
            completed: false,
        }
    }

    /// 喂一行，返回该行产生的帧。
    pub fn feed_line(&mut self, line: &str) -> Vec<Frame> {
        if self.completed {
            return Vec::new();
        }
        let Some(event) = self.scanner.feed_line(line) else {
            return Vec::new();
        };
        self.apply(event)
    }

    fn apply(&mut self, event: SoloEvent) -> Vec<Frame> {
        match event {
            SoloEvent::Output {
                response,
                reasoning,
                tool_calls,
            } => {
                if self.had_error {
                    return Vec::new();
                }
                let mut delta = serde_json::Map::new();
                if !response.is_empty() {
                    delta.insert("content".to_string(), json!(response));
                }
                let reasoning = self.reasoning_delta(reasoning);
                if !reasoning.is_empty() {
                    delta.insert("reasoning_content".to_string(), json!(reasoning));
                }
                if let Some(calls) = tool_calls {
                    let calls = normalize_stream_tool_calls(calls);
                    if calls.as_array().is_some_and(|calls| !calls.is_empty()) {
                        self.tool_calls_seen = true;
                        delta.insert("tool_calls".to_string(), calls);
                    }
                }
                if delta.is_empty() {
                    return Vec::new();
                }
                self.saw_output = true;
                vec![self.chunk(Value::Object(delta), None)]
            }
            // 新通道的正文 / 思考增量。**不去重**：上游给的就是增量片段，
            // 连续两帧内容相同是正常的（"Alice" 之后再来一个 "Alice"）。
            //
            // 正文里可能夹着 DSML 工具调用块（`dsml.rs`）：块内文本要从
            // `delta.content` 里拿掉、转成 OpenAI `delta.tool_calls`，其余正文
            // 照旧原样出。块没闭合时正文片段会留在拆分器缓冲里等下一帧。
            SoloEvent::Thought { text, reasoning } => {
                if self.had_error {
                    return Vec::new();
                }
                let reasoning_delta = if reasoning.is_empty() {
                    String::new()
                } else {
                    self.reasoning_delta(reasoning)
                };
                if text.is_empty() {
                    if reasoning_delta.is_empty() {
                        return Vec::new();
                    }
                    self.saw_output = true;
                    return vec![self.chunk(json!({"reasoning_content": reasoning_delta}), None)];
                }
                let pieces = self.dsml.feed(&text);
                let mut frames = Vec::new();
                let mut reasoning_pending = Some(reasoning_delta);
                for piece in pieces {
                    match piece {
                        Piece::Text(segment) => {
                            let mut delta = serde_json::Map::new();
                            if let Some(r) = reasoning_pending.take() {
                                if !r.is_empty() {
                                    delta.insert("reasoning_content".to_string(), json!(r));
                                }
                            }
                            if !segment.is_empty() {
                                delta.insert("content".to_string(), json!(segment));
                            }
                            if delta.is_empty() {
                                continue;
                            }
                            self.saw_output = true;
                            frames.push(self.chunk(Value::Object(delta), None));
                        }
                        Piece::Calls(calls) => {
                            if let Some(r) = reasoning_pending.take() {
                                if !r.is_empty() {
                                    self.saw_output = true;
                                    frames.push(self.chunk(
                                        json!({"reasoning_content": r}),
                                        None,
                                    ));
                                }
                            }
                            // 上游结构化 `tool_call` 事件若还挂着，先收尾再发 DSML 调用。
                            if let Some(frame) = self.flush_tool() {
                                frames.push(frame);
                            }
                            for call in calls {
                                frames.push(self.dsml_call_chunk(call));
                            }
                        }
                    }
                }
                // 拆片后全留在缓冲里（标记跨帧）：思考先发，不等正文。
                if let Some(r) = reasoning_pending.take() {
                    if !r.is_empty() {
                        self.saw_output = true;
                        frames.push(self.chunk(json!({"reasoning_content": r}), None));
                    }
                }
                frames
            }
            SoloEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                if self.had_error {
                    return Vec::new();
                }
                let mut frames = Vec::new();
                // 换了 `toolcall_id` ⇒ 上一个调用已经结束，先把它发出去。
                // 先把判断结果算成 bool 再去拿可变借用（避免与下面的
                // `self.pending_tool.as_mut()` 撞车）。
                let switched = self
                    .pending_tool
                    .as_ref()
                    .is_some_and(|slot| slot.id != id);
                if switched {
                    if let Some(frame) = self.flush_tool() {
                        frames.push(frame);
                    }
                }
                if self.pending_tool.is_none() {
                    let index = self.tool_index;
                    self.tool_index += 1;
                    self.pending_tool = Some(ToolSlot {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: serde_json::Map::new(),
                        raw: String::new(),
                        index,
                    });
                }
                if let Some(slot) = self.pending_tool.as_mut() {
                    if slot.name.is_empty() && !name.is_empty() {
                        slot.name = name.clone();
                    }
                    merge_tool_arguments(slot, &arguments);
                }
                frames
            }
            SoloEvent::TokenUsage(usage) => {
                self.pending_usage = Some(usage);
                Vec::new()
            }
            SoloEvent::Done { finish_reason } => {
                self.completed = true;
                let sent = self.saw_done;
                self.saw_done = true;
                // 正在累积的工具调用先收尾 —— 它属于本轮内容的一部分，
                // 得在收尾帧之前发出去。
                // 收尾前先把正文拆分器里残留的文本冲出来（未闭合的 DSML 块会
                // 原样当正文发出，不吞内容）；`tool_calls_seen` 因此也在这里定下。
                let pending = self.dsml.flush();
                let mut frames = self.emit_dsml_pieces(pending);
                if let Some(frame) = self.flush_tool() {
                    frames.push(frame);
                }
                let finish = if finish_reason == "stop" && self.tool_calls_seen {
                    "tool_calls".to_string()
                } else if finish_reason == "tool_calls" && !self.tool_calls_seen {
                    // 上游说"还没完"但实际没发过工具调用：按答完了收，
                    // 别给客户端一个它无法处理的 finish_reason。
                    "stop".to_string()
                } else {
                    finish_reason
                };
                let tail = if self.had_error {
                    if self.pending_usage.is_some() {
                        vec![self.chunk(json!({}), None)]
                    } else {
                        Vec::new()
                    }
                } else {
                    vec![self.chunk(json!({}), Some(finish))]
                };
                frames.extend(tail);
                if !sent {
                    frames.push(Frame::Done);
                }
                frames
            }
            SoloEvent::Error { code, message } => {
                self.had_error = true;
                let kind = stream_error_kind(code, &message);
                // error 后仍读取可能到来的用量；只有完整 done 事件结束读取。
                vec![Frame::Error {
                    code,
                    message,
                    kind,
                }]
            }
            SoloEvent::Other => Vec::new(),
        }
    }

    /// 上一个工具调用结束 → 把它作为 OpenAI 的 `tool_calls` 增量发出去。
    ///
    /// ── 为什么攒到结束才发，而不是每帧发一截 ─────────────────
    /// 上游的 `arguments` 是**值级分片**（每帧一个完整 JSON，字符串值只到一半），
    /// 整段拼起来才是合法 JSON。拆开发给客户端，客户端按 OpenAI「字符串拼接」
    /// 的约定会拼出坏 JSON。发**一整段**是合法的：客户端拼一次就得到完整 JSON。
    fn flush_tool(&mut self) -> Option<Frame> {
        let slot = self.pending_tool.take()?;
        if slot.id.is_empty() && slot.name.is_empty() {
            return None;
        }
        self.tool_calls_seen = true;
        self.saw_output = true;
        let fallback = slot.raw.clone();
        let arguments = if slot.arguments.is_empty() {
            fallback
        } else {
            let merged = Value::Object(slot.arguments);
            serde_json::to_string(&merged).unwrap_or(fallback)
        };
        let call = json!({
            "index": slot.index,
            "id": slot.id,
            "type": "function",
            "function": {"name": slot.name, "arguments": arguments},
        });
        let mut delta = serde_json::Map::new();
        delta.insert("tool_calls".to_string(), json!([call]));
        Some(self.chunk(Value::Object(delta), None))
    }

    /// 把 DSML 拆分器吐出的片段落成帧。
    ///
    /// `Piece::Text` → 正文 chunk；`Piece::Calls` → 每个调用一帧
    /// `delta.tool_calls`（arguments 一次给完整 JSON，客户端拼一次就合法）。
    fn emit_dsml_pieces(&mut self, pieces: Vec<Piece>) -> Vec<Frame> {
        let mut frames = Vec::new();
        for piece in pieces {
            match piece {
                Piece::Text(text) => {
                    if text.is_empty() {
                        continue;
                    }
                    self.saw_output = true;
                    frames.push(self.chunk(json!({"content": text}), None));
                }
                Piece::Calls(calls) => {
                    for call in calls {
                        // 上游结构化 `tool_call` 若还挂着，先收尾再发 DSML 调用。
                        if let Some(frame) = self.flush_tool() {
                            frames.push(frame);
                        }
                        frames.push(self.dsml_call_chunk(call));
                    }
                }
            }
        }
        frames
    }

    /// 一个 DSML 工具调用 → OpenAI `delta.tool_calls` 帧。
    ///
    /// `id` 上游没给（DSML 文本里没有调用 id），按 `call_dsml_<时刻>_<序号>`
    /// 现造一个：客户端要拿它和下一轮 `role:"tool"` 的 `tool_call_id` 对上，
    /// 序号与上游 `tool_call` 事件共用 `tool_index`，两类调用不撞号。
    fn dsml_call_chunk(&mut self, call: DsmlCall) -> Frame {
        self.tool_calls_seen = true;
        self.saw_output = true;
        let index = self.tool_index;
        self.tool_index += 1;
        let id = format!("call_dsml_{:x}_{index}", crate::logging::now_ms());
        let call = json!({
            "index": index,
            "id": id,
            "type": "function",
            "function": { "name": call.name, "arguments": call.arguments },
        });
        self.chunk(json!({ "tool_calls": [call] }), None)
    }

    fn reasoning_delta(&mut self, incoming: String) -> String {
        let duplicate = (incoming == self.last_reasoning && incoming.chars().count() >= 8)
            || (self.reasoning.chars().count() >= 16
                && incoming.chars().count() >= 16
                && self.reasoning.ends_with(&incoming));
        self.last_reasoning = incoming.clone();
        if duplicate {
            return String::new();
        }
        let delta = if self.reasoning.chars().count() >= 16 {
            incoming
                .strip_prefix(&self.reasoning)
                .unwrap_or(&incoming)
                .to_string()
        } else {
            incoming
        };
        self.reasoning.push_str(&delta);
        delta
    }

    pub fn completed(&self) -> bool {
        self.completed
    }

    /// 补发的 [DONE] 只供客户端收尾，不代表上游正常结束；判定前须冲刷尾事件。
    pub fn missing_terminal(&self) -> bool {
        self.saw_output && !self.completed && !self.had_error
    }

    pub fn flush_pending(&mut self) -> Vec<Frame> {
        let mut frames = match self.scanner.finish() {
            Some(event) => self.apply(event),
            None => Vec::new(),
        };
        // 无终止帧的 EOF：DSML 块若没闭合，把原文当正文吐出（不吞内容）。
        let pending = self.dsml.flush();
        frames.extend(self.emit_dsml_pieces(pending));
        // 上游的工具调用可能在 EOF 前没收尾：收掉它，别把上游的动作丢掉。
        if let Some(frame) = self.flush_tool() {
            frames.push(frame);
        }
        if self.pending_usage.is_some() {
            frames.push(self.chunk(json!({}), None));
        }
        frames
    }

    /// EOF 时保留已收到的尾数据与用量，结束标记只发一次。
    pub fn finish(&mut self) -> Vec<Frame> {
        let mut frames = self.flush_pending();
        if !self.saw_done {
            frames.push(Frame::Done);
        }
        self.saw_done = true;
        frames
    }

    fn chunk(&mut self, delta: Value, finish_reason: Option<String>) -> Frame {
        let mut choice = serde_json::Map::new();
        choice.insert("index".to_string(), json!(0));
        choice.insert("delta".to_string(), delta);
        if let Some(reason) = finish_reason {
            choice.insert("finish_reason".to_string(), json!(reason));
        }
        let mut chunk = serde_json::Map::new();
        chunk.insert("id".to_string(), json!(self.id));
        chunk.insert("object".to_string(), json!("chat.completion.chunk"));
        chunk.insert("created".to_string(), json!(self.created));
        chunk.insert("model".to_string(), json!(""));
        chunk.insert(
            "choices".to_string(),
            Value::Array([Value::Object(choice)].to_vec()),
        );
        if let Some(usage) = self.pending_usage.take() {
            chunk.insert("usage".to_string(), usage);
        }
        Frame::Chunk(Value::Object(chunk))
    }
}

/// 流式 tool_call 片段的字段整形：`function_call` → `function`，
/// 并剥掉 SOLO 专属的 `namespace` / `partial_arguments`（上游带着它们）。
fn normalize_stream_tool_calls(calls: Value) -> Value {
    let Value::Array(list) = calls else {
        return if calls.is_object() {
            Value::Array(vec![normalize_one_call(calls)])
        } else {
            json!([])
        };
    };
    Value::Array(
        list.into_iter()
            .filter(|call| call.is_object())
            .map(normalize_one_call)
            .collect(),
    )
}

fn normalize_one_call(call: Value) -> Value {
    let Value::Object(mut call) = call else {
        return call;
    };
    if let Some(function) = call.remove("function_call") {
        call.insert("function".to_string(), strip_solo_only_fields(function));
    } else if let Some(function) = call.get("function").cloned() {
        call.insert("function".to_string(), strip_solo_only_fields(function));
    }
    Value::Object(call)
}

fn strip_solo_only_fields(function: Value) -> Value {
    let Value::Object(mut function) = function else {
        return function;
    };
    function.remove("namespace");
    function.remove("partial_arguments");
    Value::Object(function)
}

pub fn aggregate_chunks(chunks: &[Value], requested: &str) -> Value {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    let mut finish = "stop".to_string();
    let mut usage = None;
    for chunk in chunks {
        let choice = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first());
        let delta = choice.and_then(|choice| choice.get("delta"));
        if let Some(text) = delta
            .and_then(|delta| delta.get("content"))
            .and_then(Value::as_str)
        {
            content.push_str(text);
        }
        if let Some(text) = delta
            .and_then(|delta| delta.get("reasoning_content"))
            .and_then(Value::as_str)
        {
            reasoning.push_str(text);
        }
        if let Some(incoming) = delta.and_then(|delta| delta.get("tool_calls")) {
            merge_tool_calls(&mut calls, incoming.clone());
        }
        if let Some(reason) = choice
            .and_then(|choice| choice.get("finish_reason"))
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            finish = reason.to_string();
        }
        if let Some(value) = chunk.get("usage") {
            usage = Some(value.clone());
        }
    }
    let mut message = json!({ "role": "assistant", "content": content });
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
        if finish == "stop" {
            finish = "tool_calls".to_string();
        }
    }
    let first = chunks.first();
    let mut response = json!({
        "id": first.and_then(|chunk| chunk.get("id")).cloned().unwrap_or(Value::Null),
        "object": "chat.completion",
        "created": first.and_then(|chunk| chunk.get("created")).cloned().unwrap_or(Value::Null),
        "model": requested,
        "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
    });
    if let Some(usage) = usage {
        response["usage"] = usage;
    }
    response
}

/// 把上游一帧的 `arguments` 并进累积槽。
///
/// ── 上游的分片规则（2026-12-22 抓包实测）─────────────────────
/// 每帧的 `arguments` 都是一个**完整**的 JSON 对象，但里面的**字符串值**只到
/// 下一段：`{"file_path":"c:\\Users\\y"}` 接着 `{"file_path":"iyiyoyo\\.trae-cn\\att"}`
/// 接着 `{"file_path":"achments\\c68dd13a-b4cb"}` … 接起来才是那个完整路径。
///
/// 所以规则是：**字符串值接在已有值后面；非字符串（数字 / 布尔 / 对象）直接覆盖**。
/// 不是 JSON 的片段退回 `raw` 原样攒着（上游偶尔这么发）。
fn merge_tool_arguments(slot: &mut ToolSlot, fragment: &str) {
    let text = fragment.trim();
    if text.is_empty() {
        return;
    }
    let Ok(Value::Object(incoming)) = serde_json::from_str::<Value>(text) else {
        slot.raw.push_str(text);
        return;
    };
    for (key, value) in incoming {
        // 两个分支都拿到**所有权**再匹配：避免在 match 里移动被借用方。
        let merged = match (slot.arguments.get(&key).cloned(), value) {
            (Some(Value::String(previous)), Value::String(incoming)) => {
                Value::String(format!("{previous}{incoming}"))
            }
            (_, other) => other,
        };
        slot.arguments.insert(key, merged);
    }
}

/// 按 `index` 合并流式 tool_call 片段：`id` / `type` / `function.name` 直覆盖，
/// `function.arguments` **拼接**。
fn merge_tool_calls(calls: &mut Vec<Value>, incoming: Value) {
    let list: Vec<Value> = match incoming {
        Value::Array(items) => items,
        Value::Object(one) => vec![Value::Object(one)],
        _ => return,
    };
    for call in list {
        let Value::Object(call) = call else { continue };
        let index = call.get("index").and_then(Value::as_i64).unwrap_or(0);
        let slot = match calls
            .iter_mut()
            .find(|existing| existing.get("index").and_then(Value::as_i64).unwrap_or(0) == index)
        {
            Some(existing) => existing,
            None => {
                calls.push(json!({"index": index}));
                match calls.last_mut() {
                    Some(slot) => slot,
                    None => continue,
                }
            }
        };
        let Some(target) = slot.as_object_mut() else {
            continue;
        };
        if let Some(id) = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            target.insert("id".to_string(), json!(id));
        }
        if let Some(kind) = call
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            target.insert("type".to_string(), json!(kind));
        }
        let delta_function = call
            .get("function")
            .or_else(|| call.get("function_call"))
            .cloned()
            .map(strip_solo_only_fields)
            .and_then(|value| value.as_object().cloned());
        let Some(delta_function) = delta_function else {
            continue;
        };
        let merged = target
            .entry("function".to_string())
            .or_insert_with(|| json!({}));
        let Some(merged) = merged.as_object_mut() else {
            continue;
        };
        if let Some(name) = delta_function
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            merged.insert("name".to_string(), json!(name));
        }
        if let Some(arguments) = delta_function
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            let previous = merged
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default();
            merged.insert(
                "arguments".to_string(),
                json!(format!("{previous}{arguments}")),
            );
        }
    }
}

#[cfg(test)]
mod agent_task_stream_tests {
    use super::*;

    /// 新通道（`create_agent_task`）的事件方言：正文 / 工具 / 终止帧。
    ///
    /// 这三条是 2026-12-22 抓包 + 实测钉下来的形状，改协议时先改这里。
    #[test]
    fn thought_event_carries_incremental_text() {
        let event = parse_solo_event(
            "thought",
            r#"{"first_data":false,"reasoning_content":"","thought":"Alice"}"#,
        );
        assert_eq!(
            event,
            Some(SoloEvent::Thought {
                text: "Alice".to_string(),
                reasoning: String::new(),
            })
        );
    }

    #[test]
    fn tool_call_event_is_parsed() {
        let event = parse_solo_event(
            "tool_call",
            r#"{"toolcall_id":"call_1","tool_name":"Read","arguments":"{}","require_local_execution":true}"#,
        );
        assert_eq!(
            event,
            Some(SoloEvent::ToolCall {
                id: "call_1".to_string(),
                name: "Read".to_string(),
                arguments: "{}".to_string(),
            })
        );
    }

    #[test]
    fn turn_completion_reports_whether_the_agent_is_done() {
        // `task_completion:false` = 上游还在等本地工具执行的结果。
        let event = parse_solo_event("turn_completion", r#"{"task_completion":false}"#);
        assert_eq!(
            event,
            Some(SoloEvent::Done {
                finish_reason: "tool_calls".to_string()
            })
        );
        let event = parse_solo_event("turn_completion", r#"{"task_completion":true}"#);
        assert_eq!(
            event,
            Some(SoloEvent::Done {
                finish_reason: "stop".to_string()
            })
        );
    }

    /// 上游的 `arguments` 是**值级分片**：每帧一个完整 JSON，字符串值只到一半。
    #[test]
    fn tool_arguments_merge_by_field() {
        let mut slot = ToolSlot::default();
        merge_tool_arguments(&mut slot, r#"{"file_path":"c://Users//y"}"#);
        merge_tool_arguments(&mut slot, r#"{"file_path":"iyiyoyo\\.trae-cn"}"#);
        let merged = Value::Object(slot.arguments);
        let path = merged["file_path"].as_str().unwrap_or_default().to_string();
        assert_eq!(path, r"c:/Users/yiyiyoyo/.trae-cn");
    }

    /// 不是 JSON 的片段退回原样攒着，不能整段丢掉。
    #[test]
    fn tool_arguments_fall_back_to_raw() {
        let mut slot = ToolSlot::default();
        merge_tool_arguments(&mut slot, "not-json");
        merge_tool_arguments(&mut slot, "-tail");
        assert_eq!(slot.raw, "not-json-tail");
    }

    /// 喂一整条 SSE 事件（`event:` + `data:` + 空行）。
    fn feed_solo(stream: &mut SoloStream, event: &str, data: &Value) -> Vec<Frame> {
        let mut frames = stream.feed_line(&format!("event:{event}"));
        frames.extend(stream.feed_line(&format!(
            "data:{}",
            serde_json::to_string(data).expect("data 必须可序列化")
        )));
        frames.extend(stream.feed_line(""));
        frames
    }

    fn chunk_strings(chunks: &[Value], key: &str) -> String {
        chunks
            .iter()
            .map(|chunk| {
                chunk["choices"][0]["delta"][key]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    /// `thought` 正文里的 DSML 块 → `delta.tool_calls`，块外的正文照常进
    /// `delta.content`；`turn_completion` 的 `finish_reason` 变 `tool_calls`。
    #[test]
    fn dsml_thought_stream_becomes_tool_calls() {
        let o = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
        let c = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
        let block = format!(
            "前面\n{o} calls>\n{o} invoke name=\"Bash\">\n{o} parameter name=\"command\" string=\"true\">ls -la \"D:/x\"{c} parameter>\n{o} parameter name=\"description\" string=\"true\">列目录{c} parameter>\n{c} invoke>\n{c} calls>\n后面"
        );
        // 把开标记从中间切开喂（跨帧缓冲的关键路径）
        let cut = block.find('<').map(|idx| idx + 1).unwrap_or(block.len());
        let mut stream = SoloStream::new("id-test".to_string(), 1);
        let mut frames = feed_solo(
            &mut stream,
            "thought",
            &json!({"thought": &block[..cut], "reasoning_content": ""}),
        );
        frames.extend(feed_solo(
            &mut stream,
            "thought",
            &json!({"thought": &block[cut..], "reasoning_content": ""}),
        ));
        frames.extend(feed_solo(
            &mut stream,
            "turn_completion",
            &json!({"task_completion": true}),
        ));
        frames.extend(stream.finish());

        let chunks: Vec<Value> = frames
            .iter()
            .filter_map(|frame| match frame {
                Frame::Chunk(chunk) => Some(chunk.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(chunk_strings(&chunks, "content"), "前面\n\n后面");
        let calls: Vec<Value> = chunks
            .iter()
            .filter_map(|chunk| {
                chunk["choices"][0]["delta"]["tool_calls"]
                    .as_array()
                    .cloned()
            })
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "应恰好一个 tool_call：{calls:?}");
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "Bash");
        let id = calls[0]["id"].as_str().unwrap_or_default();
        assert!(id.starts_with("call_dsml_"), "id 应现造且可辨识：{id}");
        let args: Value = serde_json::from_str(
            calls[0]["function"]["arguments"]
                .as_str()
                .unwrap_or_default(),
        )
        .expect("arguments 必须是合法 JSON 串");
        assert_eq!(args["command"], "ls -la \"D:/x\"");
        assert_eq!(args["description"], "列目录");
        let finishes: Vec<&str> = chunks
            .iter()
            .filter_map(|chunk| chunk["choices"][0]["finish_reason"].as_str())
            .collect();
        assert_eq!(finishes.last().copied(), Some("tool_calls"));
        assert!(stream.completed());
    }

    /// 块没闭合就收到终止帧：残留原文当正文吐出，不产 tool_calls、不吞内容。
    #[test]
    fn unclosed_dsml_at_done_is_flushed_as_content() {
        let o = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
        let partial = format!(
            "{o} calls>\n{o} invoke name=\"Bash\">\n{o} parameter name=\"command\" string=\"true\">pw"
        );
        let mut stream = SoloStream::new("id-test".to_string(), 1);
        let mut frames = feed_solo(
            &mut stream,
            "thought",
            &json!({"thought": partial, "reasoning_content": ""}),
        );
        frames.extend(feed_solo(
            &mut stream,
            "turn_completion",
            &json!({"task_completion": true}),
        ));
        frames.extend(stream.finish());
        let chunks: Vec<Value> = frames
            .iter()
            .filter_map(|frame| match frame {
                Frame::Chunk(chunk) => Some(chunk.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(chunk_strings(&chunks, "content"), partial);
        assert!(chunks.iter().all(|chunk| {
            chunk["choices"][0]["delta"]
                .get("tool_calls")
                .is_none()
        }));
        let finishes: Vec<&str> = chunks
            .iter()
            .filter_map(|chunk| chunk["choices"][0]["finish_reason"].as_str())
            .collect();
        assert_eq!(finishes.last().copied(), Some("stop"));
    }

    /// 普通 `thought`（无 DSML）的形态保持原样：同帧的正文与思考仍是一个 chunk。
    #[test]
    fn plain_thought_still_emits_one_merged_chunk() {
        let mut stream = SoloStream::new("id-test".to_string(), 1);
        let frames = feed_solo(
            &mut stream,
            "thought",
            &json!({"thought": "Alice", "reasoning_content": "Think"}),
        );
        assert_eq!(frames.len(), 1);
        let Frame::Chunk(chunk) = &frames[0] else {
            panic!("应为一个 chunk");
        };
        assert_eq!(chunk["choices"][0]["delta"]["content"], "Alice");
        assert_eq!(chunk["choices"][0]["delta"]["reasoning_content"], "Think");
    }
}
