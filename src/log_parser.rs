use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadEvent {
    pub model: String,
    pub phys_gb: f64,
    pub res_gb: f64,
    pub kv_mode: String,
    pub kv_mb: f64,
    pub ctx: u64,
    pub load_time_s: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceEvent {
    pub path: String,
    pub status: u16,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub tok_per_sec: Option<f64>,
    pub duration_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLogEvent {
    Load(LoadEvent),
    Inference(InferenceEvent),
}

fn load_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"Loaded\s+(?P<model>[^(\n]+?)\s*\(phys=(?P<phys>[0-9.]+)\s*GB,\s*res=(?P<res>[0-9.]+)\s*GB,\s*KV=(?P<kv_mode>.+?)\s+(?P<kv_mb>[0-9.]+)\s*MB,\s*ctx=(?P<ctx>\d+)\)\s+in\s+(?P<load_time>[0-9.]+)s",
        )
        .expect("valid load regex")
    })
}

fn inference_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"POST\s+(?P<path>/v1/\S+)\s+(?P<status>\d+)\s*·\s*(?P<in>[0-9,]+)\s+in(?:\s*\((?P<cached>[0-9,]+)\s+cached\))?\s*·\s*(?P<out>[0-9,]+)\s+out(?:\s*·\s*(?P<tok_s>[0-9.]+)\s+tok/s)?(?:.*?·\s*(?P<dur>[0-9.]+)s)?",
        )
        .expect("valid inference regex")
    })
}

pub fn parse_comma_u64(s: &str) -> Option<u64> {
    s.replace(',', "").parse::<u64>().ok()
}

pub fn parse_fermion_line(line: &str) -> Option<ParsedLogEvent> {
    if let Some(caps) = load_regex().captures(line) {
        let model = caps.name("model")?.as_str().trim().to_string();
        let phys_gb = caps.name("phys")?.as_str().parse::<f64>().ok()?;
        let res_gb = caps.name("res")?.as_str().parse::<f64>().ok()?;
        let kv_mode = caps.name("kv_mode")?.as_str().trim().to_string();
        let kv_mb = caps.name("kv_mb")?.as_str().parse::<f64>().ok()?;
        let ctx = caps.name("ctx")?.as_str().parse::<u64>().ok()?;
        let load_time_s = caps.name("load_time")?.as_str().parse::<f64>().ok()?;
        return Some(ParsedLogEvent::Load(LoadEvent {
            model,
            phys_gb,
            res_gb,
            kv_mode,
            kv_mb,
            ctx,
            load_time_s,
        }));
    }

    if let Some(caps) = inference_regex().captures(line) {
        let path = caps.name("path")?.as_str().to_string();
        let status = caps.name("status")?.as_str().parse::<u16>().ok()?;
        let prompt_tokens = parse_comma_u64(caps.name("in")?.as_str())?;
        let cached_tokens = caps
            .name("cached")
            .and_then(|m| parse_comma_u64(m.as_str()))
            .unwrap_or(0);
        let completion_tokens = parse_comma_u64(caps.name("out")?.as_str())?;
        let tok_per_sec = caps
            .name("tok_s")
            .and_then(|m| m.as_str().parse::<f64>().ok());
        let duration_s = caps
            .name("dur")
            .and_then(|m| m.as_str().parse::<f64>().ok());
        return Some(ParsedLogEvent::Inference(InferenceEvent {
            path,
            status,
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            tok_per_sec,
            duration_s,
        }));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_load_line_with_parens_kv() {
        let line = "[Fermion] Loaded Neutrino-2 (phys=4.77 GB, res=5.47 GB, KV=Fermion-KV (Balanced) 303.3 MB, ctx=32768) in 4.76s";
        let ev = parse_fermion_line(line).expect("should parse load line");
        assert_eq!(
            ev,
            ParsedLogEvent::Load(LoadEvent {
                model: "Neutrino-2".to_string(),
                phys_gb: 4.77,
                res_gb: 5.47,
                kv_mode: "Fermion-KV (Balanced)".to_string(),
                kv_mb: 303.3,
                ctx: 32768,
                load_time_s: 4.76,
            })
        );
    }

    #[test]
    fn test_parse_load_line_with_speculative_decoding() {
        let line = "[Fermion] Loaded Neutrino-2 + speculative decoding (phys=5.01 GB, res=5.82 GB, KV=Fermion-KV (Compact) 180.5 MB, ctx=131072) in 6.12s";
        let ev = parse_fermion_line(line).expect("should parse load line with spec");
        match ev {
            ParsedLogEvent::Load(l) => {
                assert_eq!(l.model, "Neutrino-2 + speculative decoding");
                assert_eq!(l.kv_mode, "Fermion-KV (Compact)");
                assert_eq!(l.ctx, 131072);
            }
            _ => panic!("expected Load event"),
        }
    }

    #[test]
    fn test_parse_inference_line_with_cached() {
        let line = "[fermion] POST /v1/chat/completions 200 · 5,490 in (5,465 cached) · 136 out · 53.1 tok/s · 2.70s";
        let ev = parse_fermion_line(line).expect("should parse inference line");
        assert_eq!(
            ev,
            ParsedLogEvent::Inference(InferenceEvent {
                path: "/v1/chat/completions".to_string(),
                status: 200,
                prompt_tokens: 5490,
                cached_tokens: 5465,
                completion_tokens: 136,
                tok_per_sec: Some(53.1),
                duration_s: Some(2.70),
            })
        );
    }

    #[test]
    fn test_parse_inference_line_without_cached_or_tok_s() {
        let line = "[fermion] POST /v1/chat/completions 200 · 1,024 in · 0 out · 0.45s";
        let ev = parse_fermion_line(line).expect("should parse minimal inference line");
        assert_eq!(
            ev,
            ParsedLogEvent::Inference(InferenceEvent {
                path: "/v1/chat/completions".to_string(),
                status: 200,
                prompt_tokens: 1024,
                cached_tokens: 0,
                completion_tokens: 0,
                tok_per_sec: None,
                duration_s: Some(0.45),
            })
        );
    }

    #[test]
    fn test_parse_inference_line_with_error_segment() {
        let line = "[fermion] POST /v1/chat/completions 500 · 100 in · 0 out · boom · 1.23s";
        let ev = parse_fermion_line(line).expect("should parse error inference line");
        assert_eq!(
            ev,
            ParsedLogEvent::Inference(InferenceEvent {
                path: "/v1/chat/completions".to_string(),
                status: 500,
                prompt_tokens: 100,
                cached_tokens: 0,
                completion_tokens: 0,
                tok_per_sec: None,
                duration_s: Some(1.23),
            })
        );
    }

    #[test]
    fn test_parse_unrelated_line_returns_none() {
        assert!(parse_fermion_line("INFO starting http server on 127.0.0.1:18421").is_none());
    }
}
