//! Trae `chat_v3` 通道的 **DSML 工具调用文本** → OpenAI `tool_calls`。
//!
//! ── 为什么需要这一层 ─────────────────────────────────────────
//! `create_agent_task` 不采纳客户端自定义的 `tools`（见 `payload.rs`），但
//! 模型（`deepseek-v4.1-flash-1214__max` 等）仍会按 DeepSeek 的 DSML 方言在
//! 正文里写出工具调用意图：
//!
//! ```text
//! <｜｜DSML｜｜ calls>
//! <｜｜DSML｜｜ invoke name="Bash">
//! <｜｜DSML｜｜ parameter name="command" string="true">ls -la</｜｜DSML｜｜ parameter>
//! <｜｜DSML｜｜ parameter name="description" string="true">列出目录</｜｜DSML｜｜ parameter>
//! </｜｜DSML｜｜ invoke>
//! </｜｜DSML｜｜ calls>
//! ```
//!
//! 2026-12-22 实测（真机 WorkBuddy 请求 + 探针）：
//! - 这些标记出现在 SSE 的 `event: thought` 的 `thought` 字段（正文增量）里；
//! - **标记会被任意切开**：`<｜｜DSML｜｜` 本身可能拆成 `<｜｜` + `DSML｜｜` 两帧；
//! - 标记由 U+FF5C（全角竖线，下称 `｜`）**双写**包裹 `DSML`，不是单竖线；
//! - `parameter` 有 `name="…"` 与 `string="true|false"` 两个属性。
//!
//! 所以这里做跨帧缓冲状态机：
//! - 正文里发现 `CALLS_OPEN` 之前，把**可能是标记前缀的尾巴**留着等下一帧，
//!   其余文本立刻作为 [`Piece::Text`] 放行（不拖慢正常输出）；
//! - 进入块内后整段攒到 `CALLS_CLOSE`，闭合后解析为 [`DsmlCall`] 列表；
//! - 流结束（或 `turn_completion` 已到）块仍未闭合：把原文**原样**当正文吐出，
//!   不吞任何用户可见内容。
//!
//! 参数值不做转义解码（原样取标签之间的文本）；`string="false"` 时尝试按 JSON
//! 字面量（布尔 / 数字 / null / 数组 / 对象）还原，其余当字符串。

use serde_json::{Map, Value};

/// 块开始标记：`<｜｜DSML｜｜ calls>`（`｜` = U+FF5C）。
pub const CALLS_OPEN: &str = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} calls>";
/// 块结束标记：`</｜｜DSML｜｜ calls>`。
pub const CALLS_CLOSE: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} calls>";
/// `invoke` 开标签前缀（属性 `name="…"` 到 `>` 之前）。
const INVOKE_OPEN: &str = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} invoke ";
/// `invoke` 结束标签。
const INVOKE_CLOSE: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} invoke>";
/// `parameter` 开标签前缀（属性 `name="…" [string="…"]` 到 `>` 之前）。
const PARAM_OPEN: &str = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} parameter ";
/// `parameter` 结束标签。
const PARAM_CLOSE: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} parameter>";

/// 一个从 DSML 块里解析出来的工具调用。
#[derive(Clone, Debug, PartialEq)]
pub struct DsmlCall {
    /// 工具名（`invoke` 的 `name` 属性）。
    pub name: String,
    /// 序列化后的 JSON 对象字符串（OpenAI `function.arguments`）。
    pub arguments: String,
}

/// [`DsmlSplitter::feed`] / [`DsmlSplitter::flush`] 的产物。
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    /// 普通正文（原样给 `delta.content`）。
    Text(String),
    /// 一个完整 DSML 块解析出来的调用（可能 0 个 invoke，此时不会产出）。
    Calls(Vec<DsmlCall>),
}

/// 状态机：正文态（找 `CALLS_OPEN`）/ 块内态（攒到 `CALLS_CLOSE`）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    InCalls,
}

impl Default for State {
    fn default() -> Self {
        Self::Text
    }
}

/// 把正文增量里的 DSML 块拆出来的跨帧状态机。
#[derive(Default)]
pub struct DsmlSplitter {
    state: State,
    /// 正文态：已收到但尚未判定（尾巴可能是标记前缀）的文本。
    pending: String,
    /// 块内态：`CALLS_OPEN` 之后、`CALLS_CLOSE` 之前的整段（含 `CALLS_CLOSE`
    /// 的一部分时也都留在这里，否则跨帧的闭标记会漏）。
    block: String,
}

impl DsmlSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否正在一个 DSML 块内部。
    pub fn in_calls(&self) -> bool {
        matches!(self.state, State::InCalls)
    }

    /// 喂一段正文增量。返回可以直接发下去的正文 / 已闭合的工具调用。
    pub fn feed(&mut self, text: &str) -> Vec<Piece> {
        let mut out = Vec::new();
        let mut rest = text;
        loop {
            match self.state {
                State::Text => {
                    if !rest.is_empty() {
                        self.pending.push_str(rest);
                        rest = "";
                    }
                    if self.pending.is_empty() {
                        break;
                    }
                    if let Some(idx) = self.pending.find(CALLS_OPEN) {
                        if idx > 0 {
                            out.push(Piece::Text(self.pending[..idx].to_string()));
                        }
                        let after = self.pending[idx + CALLS_OPEN.len()..].to_string();
                        self.pending.clear();
                        self.block.clear();
                        self.block.push_str(&after);
                        self.state = State::InCalls;
                        continue;
                    }
                    // 没发现完整开标记：只放行「不可能是开标记前缀」的前缀部分。
                    let keep = pending_prefix_len(&self.pending, CALLS_OPEN);
                    let emit = self.pending.len() - keep;
                    if emit > 0 {
                        out.push(Piece::Text(self.pending[..emit].to_string()));
                        self.pending.drain(..emit);
                    }
                    break;
                }
                State::InCalls => {
                    if !rest.is_empty() {
                        self.block.push_str(rest);
                        rest = "";
                    }
                    // 闭标记可能横跨两帧，所以 block 整段留着，直到完整出现。
                    if let Some(idx) = self.block.find(CALLS_CLOSE) {
                        let body = self.block[..idx].to_string();
                        let after = self.block[idx + CALLS_CLOSE.len()..].to_string();
                        self.block.clear();
                        self.state = State::Text;
                        let calls = parse_calls_block(&body);
                        if !calls.is_empty() {
                            out.push(Piece::Calls(calls));
                        }
                        self.pending.push_str(&after);
                        // 后面可能还有正文 / 下一个块：回正文态继续消化。
                        continue;
                    }
                    break;
                }
            }
        }
        out
    }

    /// 流结束（或终止帧已到）：把缓冲里的残留冲出来。
    ///
    /// 块内未闭合时**原样**吐回（含开标记）——宁可让用户看到原始标记，也不能
    /// 把模型已经写出来的文本吞掉。
    pub fn flush(&mut self) -> Vec<Piece> {
        let mut out = Vec::new();
        match self.state {
            State::Text => {
                if !self.pending.is_empty() {
                    out.push(Piece::Text(std::mem::take(&mut self.pending)));
                }
            }
            State::InCalls => {
                let mut raw = String::with_capacity(CALLS_OPEN.len() + self.block.len());
                raw.push_str(CALLS_OPEN);
                raw.push_str(&self.block);
                self.block.clear();
                self.state = State::Text;
                out.push(Piece::Text(raw));
            }
        }
        out
    }
}

/// `text` 的最长后缀、且是 `marker` 的**真前缀**的字节长度（按字符边界）。
fn pending_prefix_len(text: &str, marker: &str) -> usize {
    let max = text.len().min(marker.len().saturating_sub(1));
    for len in (1..=max).rev() {
        if !text.is_char_boundary(text.len() - len) {
            continue;
        }
        if marker.starts_with(&text[text.len() - len..]) {
            return len;
        }
    }
    0
}

/// 从块体（开闭标记之间）解析出所有 `invoke`。
fn parse_calls_block(body: &str) -> Vec<DsmlCall> {
    let mut calls = Vec::new();
    let mut rest = body;
    loop {
        let Some(idx) = rest.find(INVOKE_OPEN) else {
            break;
        };
        let after_open = &rest[idx + INVOKE_OPEN.len()..];
        let Some(tag_end) = after_open.find('>') else {
            break;
        };
        let attrs = &after_open[..tag_end];
        let name = attribute(attrs, "name").unwrap_or_default();
        let inner_start = &after_open[tag_end + 1..];
        let (inner, next) = match inner_start.find(INVOKE_CLOSE) {
            Some(end) => (
                &inner_start[..end],
                &inner_start[end + INVOKE_CLOSE.len()..],
            ),
            None => (inner_start, ""),
        };
        if !name.is_empty() {
            calls.push(DsmlCall {
                name,
                arguments: parse_parameters(inner),
            });
        }
        if next.is_empty() {
            break;
        }
        rest = next;
    }
    calls
}

/// 解析一个 `invoke` 内部的 `parameter` 并序列化成 JSON 对象字符串。
fn parse_parameters(inner: &str) -> String {
    let mut args = Map::new();
    let mut rest = inner;
    loop {
        let Some(idx) = rest.find(PARAM_OPEN) else {
            break;
        };
        let after_open = &rest[idx + PARAM_OPEN.len()..];
        let Some(tag_end) = after_open.find('>') else {
            break;
        };
        let attrs = &after_open[..tag_end];
        let name = attribute(attrs, "name").unwrap_or_default();
        let as_string = attribute(attrs, "string")
            .map(|value| value != "false")
            .unwrap_or(true);
        let value_start = &after_open[tag_end + 1..];
        let (raw_value, next) = match value_start.find(PARAM_CLOSE) {
            Some(end) => (
                &value_start[..end],
                &value_start[end + PARAM_CLOSE.len()..],
            ),
            None => (value_start, ""),
        };
        if !name.is_empty() {
            let value = if as_string {
                Value::String(raw_value.to_string())
            } else {
                parse_literal(raw_value)
            };
            args.insert(name, value);
        }
        if next.is_empty() {
            break;
        }
        rest = next;
    }
    serde_json::to_string(&Value::Object(args)).unwrap_or_else(|_| "{}".to_string())
}

/// `string="false"` 的参数值：能当 JSON 字面量（布尔 / 数字 / null / 容器）
/// 就还原，否则按字符串。
fn parse_literal(raw: &str) -> Value {
    let text = raw.trim();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if !value.is_string() {
            return value;
        }
    }
    Value::String(raw.to_string())
}

/// 标签属性里的 `key="value"` 取值（value 内不含双引号）。
fn attribute(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// U+FF5C 双竖线包裹的结构标记（测试代码里写全角字符容易看花，集中用转义）。
    const O: &str = "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";
    const C: &str = "</\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}";

    fn block(invokes: &[(&str, &[(&str, &str)])]) -> String {
        let mut out = format!("{O} calls>\n");
        for (name, params) in invokes {
            out.push_str(&format!("{O} invoke name=\"{name}\">\n"));
            for (key, value) in *params {
                out.push_str(&format!(
                    "{O} parameter name=\"{key}\" string=\"true\">{value}{C} parameter>\n"
                ));
            }
            out.push_str(&format!("{C} invoke>\n"));
        }
        out.push_str(&format!("{C} calls>"));
        out
    }

    fn args_of(call: &DsmlCall) -> Value {
        serde_json::from_str(&call.arguments).expect("arguments 必须是 JSON 对象串")
    }

    #[test]
    fn canonical_block_parses_into_one_call() {
        let text = block(&[(
            "Bash",
            &[
                ("command", "ls -la \"D:/Personal/Desktop/agent2api-main/.workbuddy\""),
                ("description", "列出 .workbuddy 目录内容"),
            ],
        )]);
        let mut splitter = DsmlSplitter::new();
        let mut pieces = splitter.feed(&text);
        pieces.extend(splitter.flush());
        assert_eq!(pieces.len(), 1, "整块只应产出一条 Calls：{pieces:?}");
        let Piece::Calls(calls) = &pieces[0] else {
            panic!("应解析成 Calls，实际：{:?}", pieces[0]);
        };
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Bash");
        let args = args_of(&calls[0]);
        assert_eq!(
            args["command"],
            "ls -la \"D:/Personal/Desktop/agent2api-main/.workbuddy\""
        );
        assert_eq!(args["description"], "列出 .workbuddy 目录内容");
    }

    #[test]
    fn two_invokes_in_one_block_yield_two_calls() {
        // 2026-12-22 真机 WorkBuddy 输出：一个块里两个 invoke。
        let text = block(&[
            ("Bash", &[("command", "wc -l a.md && sed -n '1,40p' a.md"), ("description", "看头部")]),
            ("Bash", &[("command", "tail -40 a.md"), ("description", "看末尾")]),
        ]);
        let mut splitter = DsmlSplitter::new();
        let mut calls = Vec::new();
        let mut pieces = splitter.feed(&text);
        pieces.extend(splitter.flush());
        for piece in pieces {
            if let Piece::Calls(list) = piece {
                calls.extend(list);
            }
        }
        assert_eq!(calls.len(), 2);
        assert_eq!(args_of(&calls[0])["command"], "wc -l a.md && sed -n '1,40p' a.md");
        assert_eq!(args_of(&calls[1])["command"], "tail -40 a.md");
    }

    /// 真实分片形态（p15 探针逐帧记录）：标记被任意切开，甚至 `<｜｜` 和
    /// `DSML｜｜` 都在不同帧。逐帧喂进去不应提前漏出正文，最终解析出完整调用。
    #[test]
    fn fragmented_marker_is_buffered_until_complete() {
        let frames = [
            "<\u{ff5c}\u{ff5c}",
            "DSML\u{ff5c}\u{ff5c} calls",
            ">\n<\u{ff5c}\u{ff5c}DSML",
            "\u{ff5c}\u{ff5c} invoke name",
            "=\"Bash\">\n<\u{ff5c}",
            "\u{ff5c}DSML\u{ff5c}\u{ff5c} parameter",
            " name=\"command\" string=\"",
            "true\">ls -la \"D:/Personal/Desktop/",
            "agent2api-main/.workbuddy\"</\u{ff5c}\u{ff5c}",
            "DSML\u{ff5c}\u{ff5c} parameter>\n",
            "<\u{ff5c}\u{ff5c}DSML",
            "\u{ff5c}\u{ff5c} parameter name=\"description\"",
            " string=\"true\">列出 .",
            "workbuddy 目录内容</\u{ff5c}\u{ff5c}",
            "DSML\u{ff5c}\u{ff5c} parameter",
            ">\n</\u{ff5c}\u{ff5c}DSML",
            "\u{ff5c}\u{ff5c} invoke>\n</\u{ff5c}\u{ff5c}",
            "DSML\u{ff5c}\u{ff5c} calls",
            ">",
        ];
        let mut splitter = DsmlSplitter::new();
        let mut pieces = Vec::new();
        for frame in frames {
            pieces.extend(splitter.feed(frame));
        }
        pieces.extend(splitter.flush());
        assert!(
            !pieces.iter().any(|piece| matches!(piece, Piece::Text(_))),
            "标记分片期间不应漏出正文：{pieces:?}"
        );
        let calls: Vec<&DsmlCall> = pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Calls(list) => Some(list),
                Piece::Text(_) => None,
            })
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1, "{pieces:?}");
        assert_eq!(calls[0].name, "Bash");
        let args = args_of(calls[0]);
        assert_eq!(
            args["command"],
            "ls -la \"D:/Personal/Desktop/agent2api-main/.workbuddy\""
        );
        assert_eq!(args["description"], "列出 .workbuddy 目录内容");
    }

    /// 逐字符喂（最苛刻的切法）：全角竖线是多字节字符，不能按字节切碎。
    #[test]
    fn char_by_char_feed_keeps_utf8_boundaries() {
        let text = format!(
            "先看一下。\n{}",
            block(&[("Bash", &[("command", "echo 你好 & pwd"), ("description", "打印")])])
        );
        let mut splitter = DsmlSplitter::new();
        let mut pieces = Vec::new();
        for ch in text.chars() {
            pieces.extend(splitter.feed(&ch.to_string()));
        }
        pieces.extend(splitter.flush());
        let joined_text: String = pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Text(text) => Some(text.as_str()),
                Piece::Calls(_) => None,
            })
            .collect();
        assert_eq!(joined_text, "先看一下。\n");
        let calls: Vec<DsmlCall> = pieces
            .into_iter()
            .filter_map(|piece| match piece {
                Piece::Calls(list) => Some(list),
                Piece::Text(_) => None,
            })
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(args_of(&calls[0])["command"], "echo 你好 & pwd");
    }

    #[test]
    fn plain_text_with_angle_brackets_passes_through_unchanged() {
        let mut splitter = DsmlSplitter::new();
        let mut pieces = splitter.feed("1 < 2 && a<b; 还有 <｜｜ 但不构成标记");
        pieces.extend(splitter.flush());
        let joined: String = pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Text(text) => Some(text.as_str()),
                Piece::Calls(_) => None,
            })
            .collect();
        assert_eq!(joined, "1 < 2 && a<b; 还有 <｜｜ 但不构成标记");
        assert!(!pieces.iter().any(|piece| matches!(piece, Piece::Calls(_))));
    }

    #[test]
    fn unclosed_block_flushes_as_original_text() {
        let full = block(&[("Bash", &[("command", "pwd"), ("description", "路径")])]);
        let cut = full.len() - 12;
        // 切在字符边界上
        let mut cut = cut;
        while !full.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut splitter = DsmlSplitter::new();
        let mut pieces = splitter.feed(&full[..cut]);
        pieces.extend(splitter.flush());
        assert!(!pieces.iter().any(|piece| matches!(piece, Piece::Calls(_))));
        let joined: String = pieces
            .iter()
            .filter_map(|piece| match piece {
                Piece::Text(text) => Some(text.as_str()),
                Piece::Calls(_) => None,
            })
            .collect();
        assert_eq!(joined, full[..cut]);
    }

    #[test]
    fn text_around_calls_is_kept_in_order() {
        let text = format!(
            "前文 < 正片\n{}\n后文",
            block(&[("Bash", &[("command", "pwd"), ("description", "路径")])])
        );
        let mut splitter = DsmlSplitter::new();
        let mut pieces = splitter.feed(&text);
        pieces.extend(splitter.flush());
        let shapes: Vec<&str> = pieces
            .iter()
            .map(|piece| match piece {
                Piece::Text(_) => "text",
                Piece::Calls(_) => "calls",
            })
            .collect();
        assert_eq!(shapes, ["text", "calls", "text"]);
        assert_eq!(
            pieces.iter().filter_map(|piece| match piece {
                Piece::Text(text) => Some(text.as_str()),
                Piece::Calls(_) => None,
            }).collect::<String>(),
            "前文 < 正片\n\n后文"
        );
    }

    #[test]
    fn string_false_parameters_become_json_literals() {
        let body = format!(
            "\n{O} invoke name=\"Read\">\n{O} parameter name=\"offset\" string=\"false\">42{C} parameter>\n{O} parameter name=\"text\" string=\"true\">42{C} parameter>\n{C} invoke>\n"
        );
        let text = format!("{O} calls>{body}{C} calls>");
        let mut splitter = DsmlSplitter::new();
        let mut pieces = splitter.feed(&text);
        pieces.extend(splitter.flush());
        let call = pieces
            .iter()
            .find_map(|piece| match piece {
                Piece::Calls(calls) => calls.first().cloned(),
                Piece::Text(_) => None,
            })
            .expect("应解析出 invoke");
        assert_eq!(call.name, "Read");
        let args = args_of(&call);
        assert_eq!(args["offset"], 42);
        assert_eq!(args["text"], "42");
    }
}
