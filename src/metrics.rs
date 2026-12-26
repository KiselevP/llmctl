use crate::log_parser::{InferenceEvent, LoadEvent};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMetrics {
    pub total_requests: u64,
    pub active_requests: u64,
    pub last_request_at: Option<DateTime<Utc>>,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_completion_tokens: u64,
    pub last_tok_per_sec: Option<f64>,
    pub avg_tok_per_sec: Option<f64>,
    pub last_ttft_ms: Option<f64>,
    pub avg_ttft_ms: Option<f64>,
    pub last_duration_s: Option<f64>,
    pub startup_time_s: Option<f64>,
    pub load_info: Option<LoadEvent>,
    #[serde(skip)]
    tok_s_sum: f64,
    #[serde(skip)]
    tok_s_count: u64,
    #[serde(skip)]
    ttft_ms_sum: f64,
    #[serde(skip)]
    ttft_ms_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub total_requests: u64,
    pub active_requests: u64,
    pub last_request_at: Option<DateTime<Utc>>,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_completion_tokens: u64,
    pub cache_efficiency_pct: f64,
    pub last_tok_per_sec: Option<f64>,
    pub avg_tok_per_sec: Option<f64>,
    pub last_ttft_ms: Option<f64>,
    pub avg_ttft_ms: Option<f64>,
    pub last_duration_s: Option<f64>,
    pub startup_time_s: Option<f64>,
    pub load_info: Option<LoadEvent>,
}

impl SessionMetrics {
    pub fn cache_efficiency_pct(&self) -> f64 {
        if self.total_prompt_tokens == 0 {
            return 0.0;
        }
        ((self.total_cached_tokens as f64 / self.total_prompt_tokens as f64) * 100.0)
            .clamp(0.0, 100.0)
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            total_requests: self.total_requests,
            active_requests: self.active_requests,
            last_request_at: self.last_request_at,
            total_prompt_tokens: self.total_prompt_tokens,
            total_cached_tokens: self.total_cached_tokens,
            total_completion_tokens: self.total_completion_tokens,
            cache_efficiency_pct: self.cache_efficiency_pct(),
            last_tok_per_sec: self.last_tok_per_sec,
            avg_tok_per_sec: self.avg_tok_per_sec,
            last_ttft_ms: self.last_ttft_ms,
            avg_ttft_ms: self.avg_ttft_ms,
            last_duration_s: self.last_duration_s,
            startup_time_s: self.startup_time_s,
            load_info: self.load_info.clone(),
        }
    }

    pub fn record_request_start(&mut self) {
        self.total_requests += 1;
        self.active_requests += 1;
        self.last_request_at = Some(Utc::now());
    }

    pub fn record_request_end(&mut self, duration_s: f64) {
        self.active_requests = self.active_requests.saturating_sub(1);
        self.last_request_at = Some(Utc::now());
        self.last_duration_s = Some(duration_s);
    }

    pub fn record_ttft(&mut self, ttft_ms: f64) {
        if ttft_ms.is_finite() && ttft_ms >= 0.0 {
            self.last_ttft_ms = Some(ttft_ms);
            self.ttft_ms_sum += ttft_ms;
            self.ttft_ms_count += 1;
            self.avg_ttft_ms = Some(self.ttft_ms_sum / self.ttft_ms_count as f64);
        }
    }

    pub fn record_load(&mut self, info: LoadEvent) {
        self.load_info = Some(info);
    }

    pub fn record_startup_time(&mut self, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            self.startup_time_s = Some(secs);
        }
    }

    pub fn clear_load(&mut self) {
        self.load_info = None;
        self.startup_time_s = None;
    }

    pub fn record_inference_log(&mut self, ev: &InferenceEvent) {
        self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(ev.prompt_tokens);
        self.total_cached_tokens = self.total_cached_tokens.saturating_add(ev.cached_tokens);
        self.total_completion_tokens = self
            .total_completion_tokens
            .saturating_add(ev.completion_tokens);
        if let Some(tps) = ev.tok_per_sec {
            self.record_tok_per_sec(tps);
        }
        if let Some(dur) = ev.duration_s {
            self.last_duration_s = Some(dur);
        }
    }

    #[cfg(test)]
    pub fn record_proxy_usage(
        &mut self,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        generation_duration_s: Option<f64>,
    ) {
        self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(prompt_tokens);
        self.total_cached_tokens = self.total_cached_tokens.saturating_add(cached_tokens);
        self.total_completion_tokens = self
            .total_completion_tokens
            .saturating_add(completion_tokens);
        if let Some(dur) = generation_duration_s {
            if dur > 0.01 && completion_tokens > 0 {
                self.record_tok_per_sec(completion_tokens as f64 / dur);
            }
        }
    }

    fn record_tok_per_sec(&mut self, tps: f64) {
        if tps.is_finite() && tps > 0.0 {
            self.last_tok_per_sec = Some(tps);
            self.tok_s_sum += tps;
            self.tok_s_count += 1;
            self.avg_tok_per_sec = Some(self.tok_s_sum / self.tok_s_count as f64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_efficiency_edge_cases() {
        let mut m = SessionMetrics::default();
        assert_eq!(m.cache_efficiency_pct(), 0.0);

        m.record_proxy_usage(1000, 750, 100, Some(2.0));
        assert!((m.cache_efficiency_pct() - 75.0).abs() < 1e-6);
        assert!((m.last_tok_per_sec.unwrap() - 50.0).abs() < 1e-6);

        // Clamps to 100% if a backend ever reports cached > prompt
        m.record_proxy_usage(100, 500, 10, None);
        assert_eq!(m.cache_efficiency_pct(), 100.0);
    }

    #[test]
    fn test_avg_tok_per_sec_and_ttft() {
        let mut m = SessionMetrics::default();
        m.record_ttft(120.0);
        m.record_ttft(180.0);
        assert!((m.avg_ttft_ms.unwrap() - 150.0).abs() < 1e-6);
        assert!((m.last_ttft_ms.unwrap() - 180.0).abs() < 1e-6);

        m.record_inference_log(&InferenceEvent {
            path: "/v1/chat/completions".into(),
            status: 200,
            prompt_tokens: 1000,
            cached_tokens: 900,
            completion_tokens: 100,
            tok_per_sec: Some(40.0),
            duration_s: Some(2.5),
        });
        m.record_inference_log(&InferenceEvent {
            path: "/v1/chat/completions".into(),
            status: 200,
            prompt_tokens: 1000,
            cached_tokens: 900,
            completion_tokens: 100,
            tok_per_sec: Some(60.0),
            duration_s: Some(1.67),
        });
        assert!((m.cache_efficiency_pct() - 90.0).abs() < 1e-6);
        assert!((m.avg_tok_per_sec.unwrap() - 50.0).abs() < 1e-6);
        assert!((m.last_tok_per_sec.unwrap() - 60.0).abs() < 1e-6);
    }
}
