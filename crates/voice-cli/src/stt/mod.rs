//! STT 子系统：基于 transcribe-rs 的本地 Whisper 语音转文字。
//!
//! # 架构（参考 fastembed 已验证的 ModelPool 模式）
//! - [`engine_pool`]：进程级引擎池（全局 `DashMap` 缓存 + double-checked `INIT_LOCK` + round-robin）
//! - [`accel`]：启动时一次性配置全局 GPU 加速（macOS=metal/CoreML，Linux=cpu 或 `--features cuda`/`vulkan`）
//! - [`audio`]：ffmpeg-sidecar 转 16k/mono/s16le → `Vec<f32>` samples
//! - [`options`]：`SttTranscribeOptions` → transcribe-rs `WhisperInferenceParams`
//!
//! # 阶段
//! - **P0**：引擎池 + 批量转录跑通（本模块）
//! - **P2**：[`local_agreement`] + [`streaming_session`] 真流式（LocalAgreement 2 + WS）
//!
//! # 并发模型
//! 同步推理走 `spawn_blocking`（调用方负责，见 handler）；
//! 单引擎实例 `Arc<Mutex<WhisperEngine>>` 串行，`pool_size > 1` 多实例并发。

pub mod accel;
pub mod audio;
pub mod engine_pool;
pub mod error;
pub mod local_agreement;
pub mod options;
pub mod script_convert;
pub mod sherpa_engine_pool;
pub mod sherpa_model_paths;
pub mod sherpa_punc;
pub mod streaming_session;
pub mod tensa_engine;

pub use engine_pool::{
    EngineInstance, EngineKey, EnginePool, SttEngineSpec, SttInvocation, WhisperInstance,
    WhisperPool, get_or_init_engine, get_or_init_whisper,
};
pub use error::SttError;
pub use local_agreement::{CompareGranularity, LaConfig, LaDecision, LocalAgreement};
pub use options::SttTranscribeOptions;
pub use script_convert::{convert_if_needed, to_simplified};
pub use sherpa_engine_pool::{
    SherpaAsrLoadParams, SherpaEngineInstance, SherpaEnginePool,
    get_or_init_engine as sherpa_get_or_init_engine, recognize as sherpa_recognize,
};
pub use sherpa_model_paths::{
    DEFAULT_SENSEVOICE_DIR, SenseVoiceQuant, SherpaAsrKind, SherpaAsrPaths,
};
pub use streaming_session::{
    Decoder, SessionConfig, SessionError, StreamEvent, StreamingSession, WhisperDecoder,
    build_streaming_decoder,
};
pub use tensa_engine::{
    TensaAsrLoadParams, TensaRequestOptions,
    invocation_from_config as tensa_invocation_from_config,
    request_options as tensa_request_options, run_invocation as run_tensa_invocation,
};

use crate::models::config::OutputScript;
use crate::models::request::{Segment, TranscriptionResponse, WordTimestamp};
use sherpa_onnx::OfflineRecognizerResult;

/// tensa 词→段聚合：相邻词静音间隔超过此值（秒）切新段。
pub const WORD_GAP_SEGMENT_S: f64 = 0.8;
/// tensa 词→段聚合：单段时长上限（秒），超过强制切分（对齐 whisper 段级粒度）。
pub const MAX_SEGMENT_DURATION_S: f64 = 30.0;

/// 清空全部 STT 引擎缓存（transcribe-rs dyn 池 + 流式 whisper 池 + sherpa-onnx 池），释放模型内存。
///
/// 仅供测试/基准隔离用（如 benches/stt_engines.rs 一次只驻留一个引擎，避免多模型占满内存）；
/// **生产路径靠缓存命中，不调用**。调用方须先 drop 掉持有的池 Arc clone。
pub fn clear_all_caches() {
    engine_pool::clear_cache();
    sherpa_engine_pool::clear_cache();
    tensa_engine::clear_cache();
}

/// 判断字符是否为 CJK 表意文字 / 假名 / 全角标点（无空格书写，拼接时不加空格）。
fn is_no_space_char(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF      // 平假名 / 片假名
        | 0x3000..=0x303F    // CJK 符号与标点（。、「」）
        | 0x3400..=0x4DBF    // CJK 扩展 A
        | 0x4E00..=0x9FFF    // CJK 统一表意文字
        | 0xF900..=0xFAFF    // CJK 兼容表意文字
        | 0xFF00..=0xFFEF    // 全角形式（，！？）
        | 0x20000..=0x2FA1F  // 扩展 B 及以后
    )
}

/// 句末标点（中英）：当前词以此结尾则下一段从下一个词开始。
fn ends_sentence(word: &str) -> bool {
    matches!(
        word.trim_end().chars().next_back(),
        Some('。' | '！' | '？' | '…' | '.' | '!' | '?' | ';' | '；')
    )
}

/// 带空白信息的词级 token（`space_before` 来自引擎完整文本中的真实间隔）。
#[derive(Debug, Clone, PartialEq)]
pub struct TimedToken {
    pub start: f32,
    pub end: f32,
    pub text: String,
    /// 原文中与前一 token 之间是否有空白；`false` = 直接拼接（拉丁 subword "M"+"ala"、数字 "1"+"5"）
    pub space_before: bool,
}

/// 用引擎返回的完整 `text` 为每个 token 标注 `space_before`（空白真值来自原文，不靠启发式）。
///
/// 按序在 `text` 中定位各 token（允许中间夹空白）：两 token 间原文有空白 → `true`，紧邻 →
/// `false`。定位失败（NFKC / 大小写归一导致 token 非原文子串）→ 回退为 CJK 启发式
/// （CJK 字符间不加空格），游标不前进。
pub fn attach_spacing(text: &str, words: &[WordTimestamp]) -> Vec<TimedToken> {
    let mut out = Vec::with_capacity(words.len());
    let mut cursor = 0usize;
    let mut prev_is_cjk = None;
    for w in words {
        let tok = w.text.trim();
        if tok.is_empty() {
            continue;
        }
        let first_cjk = tok.chars().next().is_some_and(is_no_space_char);
        let space_before = match text.get(cursor..).and_then(|rest| rest.find(tok)) {
            Some(off) => {
                let pos = cursor + off;
                let gap = &text[cursor..pos];
                let gap_has_non_ws = gap.chars().any(|c| !c.is_whitespace());
                cursor = pos + tok.len();
                if gap_has_non_ws {
                    // 原文与 token 对不上（归一化差异）：退回启发式
                    prev_is_cjk == Some(false) && !first_cjk
                } else {
                    !gap.is_empty()
                }
            }
            None => prev_is_cjk == Some(false) && !first_cjk,
        };
        prev_is_cjk = Some(first_cjk);
        out.push(TimedToken {
            start: w.start,
            end: w.end,
            text: tok.to_owned(),
            space_before,
        });
    }
    out
}

/// 词级 token → 段级 `Segment`（tensa 路径；纯函数，便于单测）。
///
/// 切段规则（任一满足）：① 前一 token 以句末标点结尾；② 相邻 token 静音 gap > `max_gap_s`；
/// ③ 当前段时长 > `max_dur_s`。段文本按 [`TimedToken::space_before`] 拼接（原文空白真值）。
/// `confidence` 恒 0.0（与 whisper / sherpa 路径一致）。
pub fn group_words_into_segments(
    tokens: &[TimedToken],
    max_gap_s: f64,
    max_dur_s: f64,
) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut current: Option<(f32, f32, String)> = None;

    for (idx, w) in tokens.iter().enumerate() {
        let prev = idx.checked_sub(1).and_then(|i| tokens.get(i));
        let break_before = match (&current, prev) {
            (None, _) => true,
            (Some((start, end, _)), Some(p)) => {
                ends_sentence(&p.text)
                    || (w.start as f64 - *end as f64) > max_gap_s
                    || (w.end as f64 - *start as f64) > max_dur_s
            }
            (Some(_), None) => false,
        };

        if break_before {
            if let Some((start, end, buf)) = current.take() {
                segments.push(Segment {
                    start,
                    end,
                    text: buf,
                    confidence: 0.0,
                });
            }
            current = Some((w.start, w.end, w.text.clone()));
        } else if let Some((_, end, buf)) = current.as_mut() {
            if w.space_before {
                buf.push(' ');
            }
            buf.push_str(&w.text);
            *end = w.end;
        }
    }
    if let Some((start, end, buf)) = current.take() {
        segments.push(Segment {
            start,
            end,
            text: buf,
            confidence: 0.0,
        });
    }
    segments
}

/// 引擎未指定语种（Auto）时按文本脚本推断：含假名 → `ja`；含 CJK 表意文字 → `zh`；其余 `None`。
pub fn infer_language_from_text(text: &str) -> Option<&'static str> {
    let mut has_ideograph = false;
    for c in text.chars() {
        match c as u32 {
            0x3040..=0x30FF => return Some("ja"),
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F => {
                has_ideograph = true
            }
            _ => {}
        }
    }
    has_ideograph.then_some("zh")
}

/// 把 transcribe-rs [`transcribe_rs::TranscriptionResult`] 映射为 HTTP `TranscriptionResponse`，
/// 并按 `output_script` 对 `text` + `segments[].text` 做繁→简转换。
///
/// 仅 **transcribe-rs whisper** 走这里（sherpa-onnx 四引擎走 [`map_sherpa_recognition_result`]）。
/// 统一同步（`/transcribe`）与异步（`/api/v1/tasks/transcribe`、`transcribeFromUrl`）三处映射，消除重复代码；异步存库即简体
/// （取结果端点无需再转）。返回 response 的 `language`/`duration`/`processing_time`/`metadata`
/// 留空，由调用方按上下文补（如同步 handler 补 metadata）。
pub fn map_transcription_result(
    result: transcribe_rs::TranscriptionResult,
    script: OutputScript,
) -> TranscriptionResponse {
    TranscriptionResponse {
        text: convert_if_needed(&result.text, script),
        segments: result
            .segments
            .unwrap_or_default()
            .into_iter()
            .map(|s| Segment {
                start: s.start,
                end: s.end,
                text: convert_if_needed(&s.text, script),
                confidence: 0.0, // transcribe-rs 0.3.11 TranscriptionSegment 无 confidence
            })
            .collect(),
        language: None,
        duration: None,
        processing_time: 0.0,
        metadata: None,
        words: None,
        mode: None,
    }
}

/// 把 sherpa-onnx [`OfflineRecognizerResult`] 映射为 HTTP `TranscriptionResponse`，
/// 并按 `output_script` 对 `text` 做繁→简转换。
///
/// SenseVoice / FireRedASR2 / Fun-ASR-Nano / Qwen3-ASR 四引擎共用（sherpa-onnx 池）。
/// 与 [`map_transcription_result`] 对称（统一同步/异步三处映射），但**源类型不同**：
/// sherpa-onnx 返回 `OfflineRecognizerResult`（非 transcribe-rs `TranscriptionResult`）。
/// AED/LLM-decoder 模型（FireRedASR2-AED / Fun-ASR-Nano / Qwen3-ASR）不返回 segment 级
/// 时间戳，故 `segments` 为空。`language`/`duration`/`processing_time`/`metadata` 留空，
/// 由调用方按上下文补（如同步 handler 补 metadata）。
pub fn map_sherpa_recognition_result(
    result: OfflineRecognizerResult,
    script: OutputScript,
) -> TranscriptionResponse {
    TranscriptionResponse {
        text: convert_if_needed(&result.text, script),
        segments: Vec::new(),
        language: None,
        duration: None,
        processing_time: 0.0,
        metadata: None,
        words: None,
        mode: None,
    }
}

#[cfg(test)]
mod tensa_mapping_tests {
    use super::*;

    fn word(start: f32, end: f32, text: &str) -> WordTimestamp {
        WordTimestamp {
            start,
            end,
            text: text.to_owned(),
        }
    }

    /// 英文单词间默认有空格
    fn spaced(words: &[WordTimestamp]) -> Vec<TimedToken> {
        words
            .iter()
            .enumerate()
            .map(|(i, w)| TimedToken {
                start: w.start,
                end: w.end,
                text: w.text.clone(),
                space_before: i > 0,
            })
            .collect()
    }

    #[test]
    fn attach_spacing_follows_source_text() {
        let text = "29岁的Mala去了";
        let words = [
            word(0.0, 0.2, "29"),
            word(0.2, 0.4, "岁"),
            word(0.4, 0.6, "的"),
            word(0.6, 0.8, "M"),
            word(0.8, 1.0, "ala"),
            word(1.0, 1.2, "去"),
            word(1.2, 1.4, "了"),
        ];
        let toks = attach_spacing(text, &words);
        assert_eq!(
            toks.iter().map(|t| t.space_before).collect::<Vec<_>>(),
            vec![false, false, false, false, false, false, false]
        );
        // 英文单词之间原文有空格 → space_before
        let toks = attach_spacing(
            "hello big world",
            &[
                word(0.0, 0.1, "hello"),
                word(0.1, 0.2, "big"),
                word(0.2, 0.3, "world"),
            ],
        );
        assert!(toks[1].space_before);
        assert!(toks[2].space_before);
        // token 不是原文子串（归一化差异）→ 英文启发式：加空格
        let toks = attach_spacing(
            "HELLO WORLD",
            &[word(0.0, 0.1, "hello"), word(0.1, 0.2, "world")],
        );
        assert!(toks[1].space_before);
        let segs = group_words_into_segments(&toks, 0.8, 30.0);
        assert_eq!(segs[0].text, "hello world");
    }

    #[test]
    fn groups_english_words_into_sentence_segments() {
        let words = [
            word(0.0, 0.3, "Hello"),
            word(0.3, 0.6, "world."),
            word(0.6, 0.9, "This"),
            word(0.9, 1.2, "is"),
            word(1.2, 1.5, "fine"),
        ];
        let segs = group_words_into_segments(&spaced(&words), 0.8, 30.0);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "Hello world.");
        assert_eq!((segs[0].start, segs[0].end), (0.0, 0.6));
        assert_eq!(segs[1].text, "This is fine");
        assert_eq!(segs[1].start, 0.6);
    }

    #[test]
    fn breaks_on_silence_gap() {
        let words = [word(0.0, 0.5, "a"), word(3.0, 3.5, "b")];
        let segs = group_words_into_segments(&spaced(&words), 0.8, 30.0);
        assert_eq!(segs.len(), 2);
    }

    #[test]
    fn cjk_words_are_joined_without_spaces() {
        let words = [
            word(0.0, 0.2, "你"),
            word(0.2, 0.4, "好"),
            word(0.4, 0.6, "，"),
            word(0.6, 0.8, "世"),
            word(0.8, 1.0, "界"),
        ];
        let toks = attach_spacing("你好，世界", &words);
        let segs = group_words_into_segments(&toks, 0.8, 30.0);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "你好，世界");
    }

    #[test]
    fn splits_when_segment_exceeds_max_duration() {
        let words: Vec<WordTimestamp> = (0..10)
            .map(|i| word(i as f32, i as f32 + 0.5, "w"))
            .collect();
        let segs = group_words_into_segments(&spaced(&words), 100.0, 3.0);
        assert!(
            segs.len() >= 3,
            "expected forced splits, got {}",
            segs.len()
        );
        assert!(segs.iter().all(|s| (s.end - s.start) as f64 <= 3.5));
    }

    #[test]
    fn empty_input_yields_no_segments() {
        assert!(group_words_into_segments(&[], 0.8, 30.0).is_empty());
    }

    #[test]
    fn infers_language_from_script() {
        assert_eq!(infer_language_from_text("こんにちは世界"), Some("ja"));
        assert_eq!(infer_language_from_text("你好，世界"), Some("zh"));
        assert_eq!(infer_language_from_text("hello 世界"), Some("zh"));
        assert_eq!(infer_language_from_text("hello world"), None);
        assert_eq!(infer_language_from_text(""), None);
    }
}
