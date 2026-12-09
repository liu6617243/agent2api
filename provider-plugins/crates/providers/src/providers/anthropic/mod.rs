//! 通用 Anthropic 出站转换（system 折顶、content 分块、tool 参数归一）。
//!
//! ── 为什么在 `providers/` 而不是某个 provider 目录里 ──────────
//! 这三份实现原本住在 `providers/zcode/` 下，靠 `#[path]` 从 `src/anthropic.rs`
//! 引进来。2026-12-09 删除 zcode 时才发现：真正消费它们的是 **minimax**
//! （`providers/minimax/chat.rs` 用 `anthropic_outbound::anthropic_request_from_chat`
//! 做请求体转换），zcode 自己反而只是"顺手放在那儿"。
//!
//! 于是整体搬到 `providers/anthropic/` —— 与它服务的家脱钩，删哪家都不会
//! 再把共用代码一起带走。**别再搬回某个 provider 目录**：一旦这么做，下一个
//! 删 provider 的人会再踩一次同样的坑。

pub mod anthropic_outbound;
pub mod anthropic_shared;
pub mod native_tool;