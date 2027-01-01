use axum::http::StatusCode;
use axum::response::Response;

use crate::server::core::protocol::native::WireProtocol;
use crate::server::core::upstream::native::{NativeBody, NativeResponse};
use crate::server::errors::GatewayError;

use super::super::disconnect_guard::DisconnectGuard;
use super::super::pipeline::{self, Dialect, RecordContext, RecordingStream, TurnSource};
use super::super::queued_sse::{self, LateSseResult};

/// 协议 → 留存方言。
///
/// ── 为什么原生转发也要留存 ──────────────────────────────────
/// 原生分支（`NativeRequest::routed()`）恰恰是 Codex / Claude Code 的常态路径：
/// 上下游协议相同就完全绕过 Chat 投影。只在投影那条路上做留存，等于「用 Codex
/// 的用户永远不产生记忆」—— 而那正是这台机器上的主力客户端。
fn dialect_of(protocol: WireProtocol) -> Dialect {
    match protocol {
        WireProtocol::Anthropic => Dialect::Anthropic,
        WireProtocol::Responses => Dialect::Responses,
        WireProtocol::Chat => Dialect::Chat,
        // 上游 3.6.2 新增的 Gemini 协议：本地记忆留存的 Dialect 还没有 Gemini
        // 方言，而 Gemini 原生转发目前用空 TurnSource（不留存 turn），这一支
        // 实际不会被 capture 消费。给个显式分支保证 match 穷尽、不被上游新增
        // 变体打断编译；等将来为 Gemini 做方言时再换成对应值。
        WireProtocol::Gemini => Dialect::Chat,
    }
}

pub(in crate::server::api) fn respond(
    response: NativeResponse,
    context: RecordContext,
    turn_source: &TurnSource,
    guard: &mut DisconnectGuard,
) -> Response {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
    let mut context = RecordContext {
        status: i64::from(status.as_u16()),
        ..context
    };
    let mut result = match response.body {
        NativeBody::Stream(source) => {
            let terminals = match response.protocol {
                WireProtocol::Anthropic => pipeline::terminal::ANTHROPIC,
                WireProtocol::Responses => pipeline::terminal::RESPONSES,
                WireProtocol::Chat => pipeline::terminal::CHAT,
                WireProtocol::Gemini => pipeline::terminal::GEMINI,
            };
            // 原生分支的字节就是上游的原生协议帧（没有经过投影转换），
            // 所以方言直接按协议判 —— 用 Chat 口径去读 Responses 的
            // `output_text.delta` 会读到空串，而且不会报错。
            let turn = turn_source.capture(dialect_of(response.protocol));
            let stream =
                RecordingStream::with_terminals(source, context, terminals).with_turn(turn);
            guard.handoff();
            pipeline::sse_response_with_keepalive(
                status,
                Box::new(stream),
                response.protocol != WireProtocol::Gemini,
            )
        }
        NativeBody::Json(body) => {
            if context.is_stream
                && status.is_success()
                && response.protocol == WireProtocol::Responses
                && body.is_object()
            {
                // 直连原生 Responses 通道若忽略 stream=true 返回聚合 JSON，
                // 按同一套规则补齐流式事件序列，避免 SSE 与 WS 客户端将其误判为失败。
                context.raw_response = pipeline::capture_raw_json(&body);
                pipeline::record_entry(&context, None);
                guard.complete();
                let frames = crate::server::core::protocol::responses::completion_events(&body);
                let stream = futures::stream::iter(frames.into_iter().map(Ok::<_, std::io::Error>));
                let mut result = pipeline::sse_response(status, Box::new(stream));
                for (name, value) in response.headers {
                    if let Some(name) = name {
                        if name == axum::http::header::CONTENT_TYPE
                            || name == axum::http::header::CONTENT_LENGTH
                        {
                            continue;
                        }
                        result.headers_mut().append(name, value);
                    }
                }
                return result;
            }
            if context.is_stream
                && status.is_success()
                && response.protocol == WireProtocol::Gemini
                && (body.is_object() || body.is_array())
            {
                context.raw_response = pipeline::capture_raw_json(&body);
                pipeline::record_entry(&context, None);
                guard.complete();
                let frames: Vec<_> = match &body {
                    serde_json::Value::Array(items) => items
                        .iter()
                        .map(|item| Ok::<_, std::io::Error>(crate::server::core::protocol::chat_frame(item)))
                        .collect(),
                    _ => vec![Ok::<_, std::io::Error>(crate::server::core::protocol::chat_frame(&body))],
                };
                let stream = futures::stream::iter(frames);
                let mut result = pipeline::sse_response_with_keepalive(status, Box::new(stream), false);
                for (name, value) in response.headers {
                    if let Some(name) = name {
                        if name == axum::http::header::CONTENT_TYPE
                            || name == axum::http::header::CONTENT_LENGTH
                        {
                            continue;
                        }
                        result.headers_mut().append(name, value);
                    }
                }
                return result;
            }
            context.is_stream = false;
            context.raw_response = pipeline::capture_raw_json(&body);
            pipeline::record_entry(&context, None);
            guard.complete();
            // 请求后留存：原生非流式体的回答位置按协议分三种（见
            // `pipeline::answer_text_*`），这里按同一个 `protocol` 选口径。
            //
            // 带工具调用的响应不留存：原生分支正是 Codex / Claude Code 的常态
            // 路径，而它们的一次任务会走几十轮工具调用。每轮都写就成了执行日志
            // （真机一天 30 条），只有「没再调工具」的那一轮才是结论。
            let used_tools = match response.protocol {
                WireProtocol::Anthropic => pipeline::anthropic_used_tools(&body),
                WireProtocol::Responses => pipeline::responses_used_tools(&body),
                WireProtocol::Chat => pipeline::chat_used_tools(&body),
                // 上游 3.6.2 新增 Gemini：本地留存还没有 Gemini 方言，
                // Gemini 走空 turn_source，这里给 false + 空正文让 retain 早退。
                WireProtocol::Gemini => false,
            };
            if used_tools {
                pipeline::retain_tool_turn(turn_source);
            } else {
                let answer = match response.protocol {
                    WireProtocol::Anthropic => pipeline::answer_text_anthropic(&body),
                    WireProtocol::Responses => pipeline::answer_text_responses(&body),
                    WireProtocol::Chat => pipeline::answer_text_chat(&body),
                    WireProtocol::Gemini => String::new(),
                };
                pipeline::retain_answer(turn_source, &answer, false);
            }
            let mut result = pipeline::json_response(body);
            *result.status_mut() = status;
            result
        }
    };
    result.headers_mut().extend(response.headers);
    result
}

/// 延迟 SSE 路径（响应头已发出 `200 text/event-stream`）下的原生响应收尾。
pub(in crate::server::api) fn respond_late(
    response: NativeResponse,
    context: RecordContext,
    turn_source: &TurnSource,
    guard: &mut DisconnectGuard,
) -> LateSseResult {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
    let mut context = RecordContext {
        status: i64::from(status.as_u16()),
        ..context
    };
    match response.body {
        NativeBody::Stream(source) => {
            let terminals = match response.protocol {
                WireProtocol::Anthropic => pipeline::terminal::ANTHROPIC,
                WireProtocol::Responses => pipeline::terminal::RESPONSES,
                WireProtocol::Chat => pipeline::terminal::CHAT,
                WireProtocol::Gemini => pipeline::terminal::GEMINI,
            };
            // 延迟路径与快路径同一口径：也要边下发边攒 delta（判据见 `respond`）
            let turn = turn_source.capture(dialect_of(response.protocol));
            let stream =
                RecordingStream::with_terminals(source, context, terminals).with_turn(turn);
            guard.handoff();
            LateSseResult::Stream(Box::new(stream))
        }
        NativeBody::Json(body) => {
            context.raw_response = pipeline::capture_raw_json(&body);
            if !status.is_success() {
                let message = queued_sse::json_error_message(&body, status);
                context.is_stream = false;
                pipeline::record_entry(&context, Some(message.clone()));
                guard.complete();
                return LateSseResult::ErrorFrames(queued_sse::error_frames(
                    response.protocol,
                    &message,
                ));
            }
            if body.is_object() {
                pipeline::record_entry(&context, None);
                guard.complete();
                let frames = match response.protocol {
                    WireProtocol::Responses => {
                        crate::server::core::protocol::responses::completion_events(&body)
                    }
                    WireProtocol::Anthropic => queued_sse::anthropic_completion_events(&body),
                    WireProtocol::Chat => queued_sse::chat_completion_events(&body),
                    WireProtocol::Gemini => {
                        vec![crate::server::core::protocol::chat_frame(&body)]
                    }
                };
                // 延迟路径同样留存（记账已结束；口径同 `respond` 的 Json 分支）
                let used_tools = match response.protocol {
                    WireProtocol::Anthropic => pipeline::anthropic_used_tools(&body),
                    WireProtocol::Responses => pipeline::responses_used_tools(&body),
                    WireProtocol::Chat => pipeline::chat_used_tools(&body),
                    WireProtocol::Gemini => false,
                };
                if used_tools {
                    pipeline::retain_tool_turn(turn_source);
                } else {
                    let answer = match response.protocol {
                        WireProtocol::Anthropic => pipeline::answer_text_anthropic(&body),
                        WireProtocol::Responses => pipeline::answer_text_responses(&body),
                        WireProtocol::Chat => pipeline::answer_text_chat(&body),
                        WireProtocol::Gemini => String::new(),
                    };
                    pipeline::retain_answer(turn_source, &answer, false);
                }
                return LateSseResult::Frames(frames);
            }
            const INVALID_JSON_MSG: &str = "上游返回了非预期 JSON 响应体";
            context.is_stream = false;
            pipeline::record_entry(&context, Some(INVALID_JSON_MSG.to_string()));
            guard.complete();
            LateSseResult::ErrorFrames(queued_sse::error_frames(
                response.protocol,
                INVALID_JSON_MSG,
            ))
        }
    }
}

pub(in crate::server::api) fn error_response(
    protocol: WireProtocol,
    status: u16,
    error: &GatewayError,
) -> Option<Response> {
    let (source, body, headers) = error.native_response.as_ref()?;
    if *source != protocol {
        return None;
    }
    let mut response = pipeline::json_response(body.clone());
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    response.headers_mut().extend(headers.clone());
    Some(response)
}
