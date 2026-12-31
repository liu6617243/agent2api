//! 跨 SSE 分片的思考标签拆解（`<thinking>` / ` thinking` / `<reasoning>` / `<thought>`）。
//!
//! ── 为什么需要它 ────────────────────────────────────────────
//! WorkBuddy（含国际版）等上游会把思考直接写在 `delta.content` 的正文里，
//! 用 `<thinking>…</thinking>` / ` thinking…` / `<reasoning>…</reasoning>` /
//! `<thought>…</thought>` 包起来，而不是像 OpenAI 那样另开 `reasoning_content`。
//! 直接透传的话客户端会把这些标签连同思考原文一起当正文渲染 —— 思考块里出现
//! 几千字「让我先看看…」的自我对白，工具调用场景下更会污染模型上下文。
//! 上游（Agent2Providers 71128ce0，workbuddy / workbuddy-intl 的 `ChatContentFilter`）
//! 的做法：正文经本状态机拆解，思考片段写进 `delta.reasoning_content`、正文只留
//! 可见部分。本模块是那台状态机的**纯算法部分**（逐字对照上游
//! `wasm/sdk/src/thinking.rs`）；「拆出来的思考往哪儿写」由 `sse.rs` 的
//! [`super::sse::ReasoningCoalescer`] 负责（它已有现成的思考累积与合帧下发）。
//!
//! ── 为什么要跟踪代码围栏 / 行内反引号 ────────────────────────
//! 模型写代码时会在正文里**引用**这些标签（讲解 XML、贴一段带 ` thinking`
//! 的日志）。行内被反引号包住、或处在 ```` ``` ```` / `~~~` 围栏内的文本是
//! **字面量**，不是思考标签 —— 把它们也拆走，用户看到的代码就缺了一截。
//! 判据与上游一致：[`CodeState::is_quoted`] 为真时命中的标签按正文原样输出。
//!
//! ── 跨分片的三条硬要求 ──────────────────────────────────────
//!   - 标签会被网络分片切两半（`<thi` + `nking>`）：末尾可能是某个标签前缀的
//!     那截**必须留在 `pending` 里**等下一片，不能提前当正文下发；
//!   - 关闭标签同理（`</think` + `ing>`）—— 提前下发就会把半个标签漏进思考文本；
//!   - 流结束（`finish`）时 `pending` 里剩下的必须**原样吐出**（那是真正文或
//!     真思考的尾巴，不是被切碎的标签），否则丢字。
//!
//! 状态机是**纯 std、无外部依赖**，可以单独测（见文件末尾）。

/// 四对标签。顺序无关（按最早出现的位置取最小者），但**开闭两向都要参与匹配**：
/// 上游在流里偶发只给关闭标签（前面那截在上一轮被截断），此时按「关闭标签」
/// 处理（`close = None`），不能当正文透传。
const TAGS: [(&str, &str); 4] = [
    ("<thinking>", "</thinking>"),
    (" thinking", "</think>"),
    ("<reasoning>", "</reasoning>"),
    ("<thought>", "</thought>"),
];

/// Markdown 引用态：代码围栏（行首 ```` ``` ```` / `~~~`）与行内反引号跨度。
///
/// 只做「当前这段正文是不是字面量」一个判断，不解析 Markdown 其余语法 ——
/// 判据刻意做得**保守**（宁可多认字面量，不要少认）：[`Self::is_quoted`] 返回
/// 真时标签按正文输出，误判的代价是「一段本该拆的思考没拆」，反过来的代价是
/// 「用户看到的代码缺了一截」，后者严重得多。
#[derive(Clone)]
struct CodeState {
    /// 当前处在行首（还没遇到该行第一个非空白字节）
    at_line_start: bool,
    /// 已确认的围栏字符（`` ``` `` 为 b'`'，`~~~` 为 b'~'）与长度；0 = 不在围栏里
    fence_char: u8,
    fence_len: usize,
    /// 正在数的候选围栏（行首连续的同字符）
    pending_fence_char: u8,
    pending_fence_len: usize,
    /// 已确认的行内反引号跨度长度；0 = 不在行内代码里
    inline_tick_len: usize,
    /// 正在数的候选反引号串
    pending_tick_len: usize,
}

impl Default for CodeState {
    /// ⚠️ `at_line_start` 初始是 **true**（流一开始就在行首）—— 用它判「行首
    /// ```` ``` ```` 开栏」的地方全靠这一个初始值，derive 出来的 false 会让
    /// 「响应一开头就是代码块」的那种流认不出围栏（首行的 `<thinking>` 会被误拆）。
    fn default() -> Self {
        Self {
            at_line_start: true,
            fence_char: 0,
            fence_len: 0,
            pending_fence_char: 0,
            pending_fence_len: 0,
            inline_tick_len: 0,
            pending_tick_len: 0,
        }
    }
}

impl CodeState {
    /// 当前是否处在「字面量」区域：围栏内、行内反引号内，
    /// 或者行首已出现半个围栏（上游口径：行首见到连续反引号就先当字面量，
    /// 等换行确认）。
    fn is_quoted(&self) -> bool {
        self.fence_len >= 3
            || self.inline_tick_len > 0
            || (self.fence_len == 0 && self.pending_fence_char == b'`' && self.pending_fence_len > 0)
    }

    fn advance(&mut self, text: &str) {
        for byte in text.bytes() {
            if byte == b'\n' {
                // 行尾结算：围栏里的行遇到「与开栏同字符、同长度或更长」的整行
                // 才算关栏；不在围栏里则待定串 ≥3 就开栏（CommonMark 的 3+ 规则）。
                if self.fence_len >= 3 && self.pending_fence_len >= self.fence_len {
                    self.fence_char = 0;
                    self.fence_len = 0;
                } else if self.fence_len == 0 && self.pending_fence_len >= 3 {
                    self.fence_char = self.pending_fence_char;
                    self.fence_len = self.pending_fence_len;
                    self.inline_tick_len = 0;
                    self.pending_tick_len = 0;
                }
                self.pending_fence_char = 0;
                self.pending_fence_len = 0;
                self.at_line_start = true;
                continue;
            }
            if byte == b'\r' {
                continue;
            }
            if self.at_line_start {
                if byte == b' ' || byte == b'\t' {
                    continue;
                }
                if (self.fence_len == 0 && (byte == b'`' || byte == b'~'))
                    || (self.fence_len >= 3 && byte == self.fence_char)
                {
                    self.pending_fence_char = byte;
                    self.pending_fence_len = 1;
                    self.at_line_start = false;
                    continue;
                }
                self.at_line_start = false;
            } else if self.pending_fence_len > 0 {
                if byte == self.pending_fence_char {
                    self.pending_fence_len += 1;
                    continue;
                }
                if self.fence_len >= 3 {
                    // 围栏内：候选串只是正文（不够长/字符不同），清掉继续
                    if byte == b' ' || byte == b'\t' {
                        continue;
                    }
                    self.pending_fence_char = 0;
                    self.pending_fence_len = 0;
                    continue;
                }
                if self.pending_fence_len >= 3 {
                    if self.pending_fence_char == b'`' && byte == b'`' {
                        self.pending_fence_char = 0;
                        self.pending_fence_len = 0;
                    }
                    continue;
                }
                let ticks = if self.pending_fence_char == b'`' {
                    self.pending_fence_len
                } else {
                    0
                };
                self.pending_fence_char = 0;
                self.pending_fence_len = 0;
                if ticks > 0 {
                    self.apply_ticks(ticks);
                }
            }
            if self.fence_len >= 3 {
                continue;
            }
            // 行内反引号：连续数串，遇到非反引号就结算（等长配对 -> 进入/退出）
            if byte == b'`' {
                self.pending_tick_len += 1;
            } else if self.pending_tick_len > 0 {
                let ticks = std::mem::take(&mut self.pending_tick_len);
                self.apply_ticks(ticks);
            }
        }
        if self.pending_tick_len > 0 && self.fence_len == 0 {
            let ticks = std::mem::take(&mut self.pending_tick_len);
            self.apply_ticks(ticks);
        }
    }

    fn apply_ticks(&mut self, ticks: usize) {
        if self.inline_tick_len == 0 {
            self.inline_tick_len = ticks;
        } else if self.inline_tick_len == ticks {
            self.inline_tick_len = 0;
        }
    }
}

/// 拆解状态机（`Default` 即初始态）。
#[derive(Default)]
pub struct Parser {
    /// 已喂进来但还判不定归属的尾巴（可能是标签前缀被分片切开）
    pending: String,
    /// 当前处在哪个思考标签里：`Some(close)` = 思考态，`None` = 正文态
    close: Option<&'static str>,
    /// 正文态的 Markdown 引用态（思考态里不跟踪：思考内容不渲染 Markdown）
    code: CodeState,
    /// 刚出思考块：下一片开头的换行是标签带的，要削掉
    pending_trim_newline: bool,
    /// `finish()` 只能生效一次
    finished: bool,
}

/// 一段文本及其归属：`reasoning = true` 是思考（写 `reasoning_content`），
/// `false` 是可见正文（留在 `delta.content`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub reasoning: bool,
}

impl Parser {
    /// 当前是否完全空闲（没有待定标签、不在思考块里、Markdown 态也干净）。
    /// 转发流据此判断「能否原样透传这一帧」的快捷路径 —— 见 `sse.rs` 的用法。
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        self.close.is_none()
            && self.pending.is_empty()
            && !self.pending_trim_newline
            && self.fence_len_idle()
    }

    #[cfg(test)]
    fn fence_len_idle(&self) -> bool {
        self.code.fence_len == 0
            && self.code.pending_fence_len == 0
            && self.code.inline_tick_len == 0
            && self.code.pending_tick_len == 0
    }

    /// 喂一段正文增量，返回**此刻已能定归属**的片段（可能为空：尾巴还压着）。
    pub fn push(&mut self, text: &str) -> Vec<Piece> {
        if text.is_empty() {
            return Vec::new();
        }
        self.pending.push_str(text);
        self.drain(false)
    }

    /// 流结束：把压着的尾巴全部按当前归属吐出（只生效一次）。
    pub fn finish(&mut self) -> Vec<Piece> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.drain(true)
    }

    fn emit_content(&mut self, output: &mut Vec<Piece>, text: String) {
        if !text.is_empty() {
            self.code.advance(&text);
            output.push(Piece { text, reasoning: false });
        }
    }

    fn drain(&mut self, final_chunk: bool) -> Vec<Piece> {
        let mut output = Vec::new();
        while !self.pending.is_empty() {
            // 刚出思考块的换行裁剪：标签后紧跟的那一个换行属于标签排版，不属正文。
            // 只在**下一片开头**裁一次（上游口径）；`final_chunk` 时剩下的单个
            // 换行直接扔掉（流就到这里了）。
            if self.pending_trim_newline {
                if self.pending == "\n" || self.pending == "\r" {
                    if final_chunk {
                        self.pending.clear();
                        self.pending_trim_newline = false;
                    }
                    break;
                }
                if self.pending.starts_with("\n\n") || self.pending.starts_with("\r\n") {
                    self.pending.drain(..2);
                    if self.code.fence_len == 0 {
                        self.code.at_line_start = true;
                    }
                } else if self.pending.starts_with('\n') {
                    self.pending.drain(..1);
                    if self.code.fence_len == 0 {
                        self.code.at_line_start = true;
                    }
                }
                self.pending_trim_newline = false;
                continue;
            }
            if let Some(close) = self.close {
                // 思考态：找关闭标签
                if let Some(at) = self.pending.find(close) {
                    if at > 0 {
                        output.push(Piece {
                            text: self.pending[..at].into(),
                            reasoning: true,
                        });
                    }
                    let rest = self.pending[at + close.len()..].to_string();
                    self.pending = rest;
                    self.pending_trim_newline = true;
                    self.close = None;
                    continue;
                }
            } else {
                // 正文态：找最早出现的任意标签（开或闭）
                let next = TAGS
                    .iter()
                    .flat_map(|(open, close)| [(*open, Some(*close)), (*close, None)])
                    .filter_map(|(tag, close)| self.pending.find(tag).map(|at| (at, tag, close)))
                    .min_by_key(|(at, _, _)| *at);
                if let Some((at, tag, close)) = next {
                    // 用「到命中位置为止」的 Markdown 态判是不是字面量：
                    // 围栏/行内代码里的标签原样输出（见模块头）。
                    let mut probe = self.code.clone();
                    probe.advance(&self.pending[..at]);
                    if probe.is_quoted() {
                        let literal_end = at + tag.len();
                        let literal = self.pending[..literal_end].to_string();
                        self.pending.drain(..literal_end);
                        self.emit_content(&mut output, literal);
                        continue;
                    }
                    let prefix = self.pending[..at].to_string();
                    self.pending.drain(..at);
                    self.emit_content(&mut output, prefix);
                    let rest = self.pending[tag.len()..].to_string();
                    self.pending = rest;
                    if close.is_none() {
                        // 只见到关闭标签（开标签在上一轮/被截断）：当它收尾思考
                        self.pending_trim_newline = true;
                    }
                    self.close = close;
                    continue;
                }
            }
            // 没命中完整标签：把「可能是标签前缀」的尾巴留下，其余照归属输出
            let keep = if final_chunk {
                0
            } else if let Some(close) = self.close {
                trailing_tag(&self.pending, &[close])
            } else {
                trailing_any(&self.pending).max(trailing_fence_chars(&self.pending))
            };
            let safe = self.pending.len() - keep;
            if safe > 0 {
                let piece = self.pending[..safe].to_string();
                self.pending.drain(..safe);
                if self.close.is_some() {
                    output.push(Piece {
                        text: piece,
                        reasoning: true,
                    });
                } else {
                    self.emit_content(&mut output, piece);
                }
            }
            break;
        }
        output
    }
}

/// 文本末尾「可能是某个给定标签的前缀」的最长字节数（按字符边界对齐）。
fn trailing_tag(text: &str, tags: &[&str]) -> usize {
    tags.iter()
        .filter_map(|tag| {
            (1..tag.len().min(text.len() + 1))
                .rev()
                .find(|length| text.is_char_boundary(text.len() - *length) && text.ends_with(&tag[..*length]))
        })
        .max()
        .unwrap_or(0)
}

/// 同 [`trailing_tag`]，但匹配全部四对标签的开闭形态（正文态用）。
fn trailing_any(text: &str) -> usize {
    TAGS.iter()
        .flat_map(|(open, close)| [*open, *close])
        .filter_map(|tag| {
            (1..tag.len().min(text.len() + 1))
                .rev()
                .find(|length| text.is_char_boundary(text.len() - *length) && text.ends_with(&tag[..*length]))
        })
        .max()
        .unwrap_or(0)
}

/// 文本末尾的连续反引号/波浪号个数：行首围栏可能正被分片切开（` `` ` + `` ` ``），
/// 留到下一片再判「是不是围栏」。
fn trailing_fence_chars(text: &str) -> usize {
    let bytes = text.as_bytes();
    let Some(&last) = bytes.last() else {
        return 0;
    };
    if last != b'`' && last != b'~' {
        return 0;
    }
    bytes.iter().rev().take_while(|&&b| b == last).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(pieces: &[Piece]) -> (String, String) {
        let mut content = String::new();
        let mut reasoning = String::new();
        for piece in pieces {
            if piece.reasoning {
                reasoning.push_str(&piece.text);
            } else {
                content.push_str(&piece.text);
            }
        }
        (content, reasoning)
    }

    #[test]
    fn thinking_block_is_split_out_of_content() {
        let mut parser = Parser::default();
        let mut all = parser.push("先看 <thinking>让我想想</thinking>再回答。");
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, "先看 再回答。");
        assert_eq!(reasoning, "让我想想");
        assert!(parser.is_idle(), "没有标签/围栏残留时状态机应回到空闲");
    }

    /// 响应**一开头**就是代码块：围栏的开栏判据靠 `at_line_start` 的初始值 true
    /// （见 `CodeState::default` 的 ⚠️）。首行围栏认不出来，框里的 `<thinking>`
    /// 就会被当成真思考拆走 —— 用户看到的代码缺一截。
    #[test]
    fn a_fence_at_the_very_start_of_the_stream_is_recognized() {
        let mut parser = Parser::default();
        let text = "```\n<thinking>字面量</thinking>\n```";
        let mut all = parser.push(text);
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, text);
        assert!(reasoning.is_empty());
    }

    #[test]
    fn tag_split_across_chunks_is_not_leaked_as_content() {
        let mut parser = Parser::default();
        let mut all = Vec::new();
        for chunk in ["开头 <thi", "nking>思考", "中段</thin", "king>结尾"] {
            all.extend(parser.push(chunk));
        }
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, "开头 结尾");
        assert_eq!(reasoning, "思考中段");
    }

    #[test]
    fn four_tag_pairs_are_all_recognized() {
        for (open, close) in TAGS {
            let mut parser = Parser::default();
            let text = format!("A{open}B{close}C");
            let mut all = parser.push(&text);
            all.extend(parser.finish());
            let (content, reasoning) = joined(&all);
            assert_eq!(content, "AC", "open={open}");
            assert_eq!(reasoning, "B", "open={open}");
        }
    }

    #[test]
    fn newline_right_after_the_close_tag_is_trimmed() {
        let mut parser = Parser::default();
        let mut all = parser.push(" thinking想点东西</thinking>\n正文");
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, "正文");
        assert_eq!(reasoning, "想点东西");
    }

    #[test]
    fn tags_inside_a_fenced_code_block_stay_literal() {
        let mut parser = Parser::default();
        let text = "讲解：\n```xml\n<thinking>这是示例</thinking>\n```\n完。";
        let mut all = parser.push(text);
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, text);
        assert!(reasoning.is_empty());
    }

    #[test]
    fn tags_inside_inline_code_stay_literal() {
        let mut parser = Parser::default();
        let text = "上游用 `<thinking>` 包住思考。";
        let mut all = parser.push(text);
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, text);
        assert!(reasoning.is_empty());
    }

    #[test]
    fn unfinished_close_tag_is_flushed_as_reasoning_on_finish() {
        let mut parser = Parser::default();
        let mut all = parser.push("<thinking>还没写完就断了");
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert!(content.is_empty());
        assert_eq!(reasoning, "还没写完就断了");
    }

    #[test]
    fn a_trailing_partial_tag_is_flushed_as_content_on_finish() {
        let mut parser = Parser::default();
        let mut all = parser.push("正文结尾 <thin");
        all.extend(parser.finish());
        let (content, reasoning) = joined(&all);
        assert_eq!(content, "正文结尾 <thin");
        assert!(reasoning.is_empty());
    }
}
