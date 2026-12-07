use std::sync::{atomic::AtomicBool, Arc};

use serde_json::json;

use crate::server::ServerState;
use crate::server::config;
use crate::server::core::{
    account_store::AccountStore, auth::AuthService, auto_checkin::AutoCheckin,
    billing::BillingService, login::LoginService, update::UpdateManager,
    upstream::UpstreamService,
};
use crate::server::db::Db;
use crate::server::request_stats::{RequestStats, Retention};

use super::{terminal, RecordContext, RecordingStream, TerminalFrames, TerminalScan};

mod recording;

const UNSPACED_DONE: &str = "data:[DONE]\n\n";
const SPACED_DONE: &str = "data: [DONE]\n\n";
const OLD_CHAT: TerminalFrames = &[b"data: [DONE]\n\n"];
const LAST_CHUNK: &str = r#"data: {"id":"c1","choices":[{"index":0,"finish_reason":"stop"}],"usage":{"prompt_tokens":71476}}"#;
/// 与 `LAST_CHUNK` 同形状但**不带 usage**、且以 `\n\n` 收尾的完整帧。
///
/// 用来钉住「中间帧 / 普通帧带不带 usage 不算数」：`RecordingStream` 只认
/// 截至断开的**最后一条完整帧**（见 `UsageScan`），这条帧代表「正文还在继续」。
const PLAIN_CHUNK: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";

fn seen_after(frames: TerminalFrames, chunks: &[&str]) -> bool {
    let mut scan = TerminalScan::new(frames);
    for chunk in chunks {
        scan.push(chunk.as_bytes());
    }
    scan.seen
}

fn longest(frames: TerminalFrames) -> usize {
    frames.iter().map(|frame| frame.len()).max().unwrap_or(0)
}

#[test]
fn unspaced_done_counts_as_terminal() {
    assert!(seen_after(terminal::CHAT, &[LAST_CHUNK, UNSPACED_DONE]));
    assert!(!seen_after(OLD_CHAT, &[LAST_CHUNK, UNSPACED_DONE]));
}

#[test]
fn spaced_done_still_counts() {
    assert!(seen_after(terminal::CHAT, &[LAST_CHUNK, SPACED_DONE]));
    assert!(seen_after(OLD_CHAT, &[LAST_CHUNK, SPACED_DONE]));
}

#[test]
fn crlf_line_endings_count() {
    assert!(seen_after(terminal::CHAT, &["data: [DONE]\r\n\r\n"]));
    assert!(seen_after(terminal::CHAT, &["data:[DONE]\r\n\r\n"]));
}

#[test]
fn only_a_whole_frame_counts_when_chunks_split() {
    assert!(seen_after(
        terminal::CHAT,
        &[LAST_CHUNK, "\n\ndata:[DON", "E]\n\n"]
    ));
    assert!(seen_after(terminal::CHAT, &["\n\ndata:[DON", "E]\n\n"]));
    assert!(seen_after(terminal::CHAT, &["data:[DONE]", "\n"]));
    assert!(!seen_after(terminal::CHAT, &["data:[DON", "E]"]));
}

#[test]
fn done_echoed_inside_content_is_not_a_terminal_frame() {
    let echoed = "data: {\"content\":\"示例：data: [DONE]\\n\\n 就是结束标记\"}\n\n";
    assert!(!seen_after(terminal::CHAT, &[echoed]));
    let unspaced = "data: {\"content\":\"示例：data:[DONE] 就是结束标记\"}\n\n";
    assert!(!seen_after(terminal::CHAT, &[unspaced]));
    assert!(!seen_after(
        terminal::CHAT,
        &["data:[DONE", "\", \"x\":1}", "\n"]
    ));
}

#[test]
fn scan_window_stays_bounded() {
    for frames in [terminal::CHAT, terminal::RESPONSES, terminal::ANTHROPIC] {
        let mut scan = TerminalScan::new(frames);
        for _ in 0..2000 {
            assert!(!scan.push("data: {\"content\":\"很长的一段回答内容\"}\n\n".as_bytes()));
        }
        assert!(scan.window.len() <= longest(frames).saturating_sub(1));
    }
}

#[test]
fn other_entries_keep_their_own_frames() {
    assert!(seen_after(
        terminal::RESPONSES,
        &["event: response.completed\n"]
    ));
    assert!(seen_after(
        terminal::RESPONSES,
        &["event: response.failed\n"]
    ));
    assert!(seen_after(terminal::ANTHROPIC, &["event: message_stop\n"]));
    assert!(!seen_after(
        terminal::RESPONSES,
        &[UNSPACED_DONE, SPACED_DONE]
    ));
    assert!(!seen_after(
        terminal::ANTHROPIC,
        &[UNSPACED_DONE, SPACED_DONE]
    ));
    assert!(!seen_after(
        terminal::CHAT,
        &["event: response.completed\n", "event: message_stop\n"]
    ));
    assert!(!seen_after(terminal::RESPONSES, &["event: message_stop\n"]));
    assert!(!seen_after(
        terminal::ANTHROPIC,
        &["event: response.completed\n"]
    ));
}

#[test]
fn every_terminal_survives_every_two_chunk_split() {
    for frames in [terminal::CHAT, terminal::RESPONSES, terminal::ANTHROPIC] {
        for frame in frames {
            for split in 0..=frame.len() {
                let mut scan = TerminalScan::new(frames);
                scan.push(&frame[..split]);
                scan.push(&frame[split..]);
                assert!(
                    scan.seen,
                    "收尾帧 {frame:?} 在第 {split} 字节切分后应当仍被识别"
                );
            }
        }
    }
}

#[test]
fn terminals_arriving_one_byte_at_a_time_are_recognized_once() {
    for frames in [terminal::CHAT, terminal::RESPONSES, terminal::ANTHROPIC] {
        for frame in frames {
            let mut scan = TerminalScan::new(frames);
            let hits = frame
                .iter()
                .filter(|byte| scan.push(std::slice::from_ref(*byte)))
                .count();
            assert_eq!(hits, 1, "收尾帧 {frame:?} 只能首次命中一次");
            assert!(!scan.push(frame));
            assert!(scan.seen);
            assert!(scan.window.len() <= longest(frames).saturating_sub(1));
        }
    }
}

#[test]
fn incomplete_or_quoted_terminal_events_do_not_finish_the_stream() {
    for (frames, prefix, quoted) in [
        (
            terminal::RESPONSES,
            "event: response.completed",
            "data: {\"text\":\"event: response.completed\\n\"}\n\n",
        ),
        (
            terminal::ANTHROPIC,
            "event: message_stop",
            "data: {\"text\":\"event: message_stop\\n\"}\n\n",
        ),
    ] {
        assert!(!seen_after(frames, &[prefix]));
        assert!(!seen_after(frames, &[quoted]));
    }
}

#[test]
fn empty_terminal_table_never_retains_response_bytes() {
    let mut scan = TerminalScan::new(&[]);
    assert!(!scan.push(UNSPACED_DONE.as_bytes()));
    assert!(!scan.seen);
    assert!(scan.window.is_empty());
}

/// 喂若干分片给 `UsageScan`，返回最终判据。
fn usage_after(chunks: &[&str]) -> bool {
    let mut scan = super::UsageScan::new();
    for chunk in chunks {
        scan.push(chunk.as_bytes());
    }
    scan.last_frame_had_usage
}

/// 2026-11-29 线上形态：最后一条 `data:` 帧报了非 null 的 usage，但没有 `[DONE]`。
/// 上游报 usage 即宣告本轮结束（内容与用量都完整），必须算「已宣告结束」。
#[test]
fn usage_frame_without_done_counts_as_finished() {
    assert!(usage_after(&[
        PLAIN_CHUNK,
        "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":129909,\"completion_tokens\":103,\"total_tokens\":130012}}\n\n",
    ]));
}

/// **`"usage":null` 不算报了**：WorkBuddy 转发过来的每个 delta 帧都带这个尾巴，
/// 只按「出现过 `"usage"` 字样」判会把所有中途断流都洗成成功。
#[test]
fn null_usage_does_not_count_as_reported() {
    assert!(!usage_after(&[
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}],\"usage\":null}\n\n",
    ]));
    // 冒号两侧带空白也认
    assert!(!usage_after(&["data: {\"usage\" : null}\n\n"]));
}

/// usage 出现在中间帧、最后一条帧不带 ⇒ 这一轮还没说完，不能算已结束。
#[test]
fn usage_in_an_earlier_frame_does_not_count() {
    assert!(!usage_after(&[
        "data: {\"usage\":{\"prompt_tokens\":1}}\n\n",
        PLAIN_CHUNK,
    ]));
}

/// 空行 / 注释行 / `event:` 行不承载载荷，不能擦掉上一条帧的结论；
/// 收尾帧 `[DONE]` 本身不带 usage，同样不能把「已宣告结束」冲掉。
#[test]
fn blank_and_meta_lines_never_erase_the_verdict() {
    const USAGE: &str = "data: {\"usage\":{\"prompt_tokens\":1}}\n\n";
    assert!(usage_after(&[USAGE, "\n\n\n"]));
    assert!(usage_after(&[USAGE, ": keepalive\n\n"]));
    assert!(usage_after(&[USAGE, "event: ping\n\n"]));
    assert!(usage_after(&[USAGE, UNSPACED_DONE]));
}

/// CRLF 行尾（部分上游这么发）与 LF 同判，且半行跨分片也要接得上。
#[test]
fn crlf_line_endings_are_recognized_across_chunks() {
    assert!(usage_after(&["data: {\"usage\":{\"prompt_tokens\":1}}\r\n\r\n"]));
    assert!(usage_after(&[
        "data: {\"usage\":{\"prompt_tokens\":1}}\r\n\r",
        "\n",
    ]));
}

/// 半行（还没有换行）不算完整帧；空流 / 全空行都不算。
#[test]
fn incomplete_line_or_empty_stream_never_counts() {
    assert!(!usage_after(&["data: {\"usage\":{\"prompt_tokens\":1}"]));
    assert!(!usage_after(&[]));
    assert!(!usage_after(&["\n\n\n"]));
}
// ─── 请求体 model 的长度上限 ─────────────────────────────────

/// 一个只带临时库的服务状态：没有账号、没有自定义提供商，模型目录是空的。
///
/// 只能在 `test_support::isolated` 给出的隔离进程里建（配置快照是进程级状态）。
fn isolated_state() -> (tempfile::TempDir, ServerState) {
    crate::server::logging::process_started_at();
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db = Db::open(&dir.path().join("agent2api.db")).expect("打开库失败");
    config::init(Some(db.clone()));
    let store = AccountStore::with_db(Some(db.clone()));
    let auth = AuthService::new(store.clone());
    let billing = BillingService::new(auth.clone());
    let state = ServerState {
        port: 0,
        panel_port: None,
        host: "127.0.0.1".parse().unwrap(),
        local_panel: false,
        config_dir: dir.path().to_path_buf(),
        ui_dir: None,
        ui_assets: None,
        login: LoginService::new(store.clone()),
        upstream: UpstreamService::new(store.clone(), auth.clone()),
        auto_checkin: AutoCheckin::new(store.clone(), billing.clone()),
        update: UpdateManager::new(dir.path().join("updates")),
        store,
        auth,
        billing,
        request_stats: Arc::new(RequestStats::with_db(Some(db.clone()), Retention::default)),
        advertisements: crate::server::core::advertisements::AdvertisementCache::new(Some(db.clone())),
        docs: crate::server::core::docs::DocsCache::new(Some(db.clone())),
        panel_events_stop: tokio_util::sync::CancellationToken::new(),
        drain_cutoff: tokio_util::sync::CancellationToken::new(),
        db: Some(db),
        upgrade_pending: Arc::new(AtomicBool::new(false)),
        startup_maintenance: Arc::new(AtomicBool::new(false)),
    };
    (dir, state)
}

#[test]
fn model_length_over_limit_is_rejected_with_400() {
    crate::test_support::isolated(
        concat!(module_path!(), "::model_length_over_limit_is_rejected_with_400"),
        || {
            let (_dir, state) = isolated_state();
            let mut payload = json!({ "model": "m".repeat(257) });
            let error = super::resolve_model(&state, &mut payload, None)
                .expect_err("超过 256 个字符的模型名应在模型解析入口被拒");
            assert_eq!(error.http_status().as_u16(), 400);
        },
    );
}

#[test]
fn model_length_at_limit_passes_through() {
    crate::test_support::isolated(
        concat!(module_path!(), "::model_length_at_limit_passes_through"),
        || {
            let (_dir, state) = isolated_state();
            let at_limit = "m".repeat(256);
            let mut payload = json!({ "model": at_limit });
            let resolved = super::resolve_model(&state, &mut payload, None)
                .expect("恰好 256 个字符的模型名不应被长度上限拒绝");
            // 隔离环境里一家可用提供商都没有：未知名字不会被目录否掉
            // （`resolve_model` 说明里的第二条例外），于是临界值应当原样通过
            assert_eq!(resolved, at_limit);
        },
    );
}

#[test]
fn model_length_rejection_does_not_echo_the_name() {
    crate::test_support::isolated(
        concat!(module_path!(), "::model_length_rejection_does_not_echo_the_name"),
        || {
            let (_dir, state) = isolated_state();
            let over_limit = "m".repeat(257);
            let mut payload = json!({ "model": over_limit });
            let error = super::resolve_model(&state, &mut payload, None)
                .expect_err("超过 256 个字符的模型名应在模型解析入口被拒");
            // 这条摘要会原样进请求日志的 error 列：不能把被拒的名字再抄一遍
            assert!(
                !error.message.contains(over_limit.as_str()),
                "拒绝文案不应回显超长的模型名"
            );
        },
    );
}

