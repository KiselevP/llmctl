use anyhow::{anyhow, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_PROXY_PORT: u16 = 18420;
pub const DEFAULT_FERMION_PORT: u16 = 18421;
pub const DEFAULT_MODEL: &str = "neutrino-2";

pub const VALID_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh"];
pub const VALID_TOOL_PROFILES: &[&str] = &["graded", "vendor", "vendor-thinking", "antiloop"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum KvMode {
    Auto,
    Compact,
    Balanced,
    Fp16,
}

impl KvMode {
    pub fn as_str(self) -> &'static str {
        match self {
            KvMode::Auto => "auto",
            KvMode::Compact => "compact",
            KvMode::Balanced => "balanced",
            KvMode::Fp16 => "fp16",
        }
    }
}

impl fmt::Display for KvMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub proxy_port: u16,
    pub fermion_port: u16,
    pub default_model: String,
    pub ctx: String,
    pub kv_mode: KvMode,
    pub effort: Option<String>,
    pub tool_profile: Option<String>,
    pub idle_timeout_mins: u64,
    pub ram_guard_min_free_pct: u32,
    pub fermion_bin: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            proxy_port: DEFAULT_PROXY_PORT,
            fermion_port: DEFAULT_FERMION_PORT,
            default_model: DEFAULT_MODEL.to_string(),
            ctx: "32k".to_string(),
            kv_mode: KvMode::Auto,
            effort: None,
            tool_profile: None,
            idle_timeout_mins: 15,
            ram_guard_min_free_pct: 20,
            fermion_bin: None,
        }
    }
}

pub fn is_neutrino2_spec(model: &str) -> bool {
    matches!(
        model.trim().to_ascii_lowercase().as_str(),
        "neutrino-2" | "neutrino2" | "n2" | "fermionresearch/neutrino-2"
    )
}

pub fn normalize_optional_choice(
    value: Option<String>,
    valid: &[&str],
    field: &str,
) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "default" || trimmed == "auto" {
        return Ok(None);
    }
    if valid.contains(&trimmed.as_str()) {
        Ok(Some(trimmed))
    } else {
        Err(anyhow!(
            "invalid {field} value '{raw}', expected one of: {}",
            valid.join(", ")
        ))
    }
}

impl Config {
    pub fn config_path() -> Result<PathBuf> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
        Ok(home.join(".config").join("llmctl").join("config.json"))
    }

    pub fn state_dir() -> Result<PathBuf> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
        Ok(home.join(".local").join("state").join("llmctl"))
    }

    pub fn default_fermion_bin() -> Result<PathBuf> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
        Ok(home
            .join(".local")
            .join("share")
            .join("llmctl")
            .join("fermion-venv")
            .join("bin")
            .join("fermion"))
    }

    pub fn pi_models_path() -> Result<PathBuf> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve home directory"))?;
        Ok(home.join(".pi").join("agent").join("models.json"))
    }

    pub fn resolved_fermion_bin(&self) -> Result<PathBuf> {
        match &self.fermion_bin {
            Some(p) if !p.trim().is_empty() => Ok(PathBuf::from(expand_tilde(p))),
            _ => Self::default_fermion_bin(),
        }
    }

    pub fn proxy_base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.proxy_port)
    }

    pub fn admin_url(&self) -> String {
        format!("http://127.0.0.1:{}/admin", self.proxy_port)
    }

    pub fn validate(&self) -> Result<()> {
        if self.proxy_port == 0 || self.fermion_port == 0 {
            return Err(anyhow!("ports must be non-zero"));
        }
        if self.proxy_port == self.fermion_port {
            return Err(anyhow!("proxy_port and fermion_port must be distinct"));
        }
        if self.default_model.trim().is_empty() {
            return Err(anyhow!("default_model cannot be empty"));
        }
        ctx_to_tokens(&self.ctx)?;
        if let Some(ref eff) = self.effort {
            if !VALID_EFFORTS.contains(&eff.as_str()) {
                return Err(anyhow!(
                    "invalid effort '{eff}', expected one of: {}",
                    VALID_EFFORTS.join(", ")
                ));
            }
        }
        if let Some(ref tp) = self.tool_profile {
            if !VALID_TOOL_PROFILES.contains(&tp.as_str()) {
                return Err(anyhow!(
                    "invalid tool_profile '{tp}', expected one of: {}",
                    VALID_TOOL_PROFILES.join(", ")
                ));
            }
        }
        if self.ram_guard_min_free_pct > 95 {
            return Err(anyhow!("ram_guard_min_free_pct must be between 0 and 95"));
        }
        Ok(())
    }

    pub fn load_or_create() -> Result<Self> {
        let path = Self::config_path()?;
        if !path.exists() {
            let cfg = Self::default();
            cfg.save()?;
            return Ok(cfg);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut cfg: Config = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        cfg.effort = normalize_optional_choice(cfg.effort, VALID_EFFORTS, "effort")?;
        cfg.tool_profile =
            normalize_optional_choice(cfg.tool_profile, VALID_TOOL_PROFILES, "tool_profile")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        self.validate()?;
        let path = Self::config_path()?;
        let data = serde_json::to_string_pretty(self)?;
        atomic_write(&path, format!("{data}\n").as_bytes())
    }
}

pub fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

pub fn normalize_ctx(ctx: &str) -> Result<String> {
    let tokens = ctx_to_tokens(ctx)?;
    let label = match tokens {
        32768 => "32k".to_string(),
        65536 => "64k".to_string(),
        131072 => "131k".to_string(),
        n => n.to_string(),
    };
    Ok(label)
}

pub fn ctx_to_tokens(ctx: &str) -> Result<u64> {
    let s = ctx.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(anyhow!("context window cannot be empty"));
    }
    let val = match s.as_str() {
        "8k" => 8192,
        "16k" => 16384,
        "32k" => 32768,
        "64k" | "65k" => 65536,
        "128k" | "131k" => 131072,
        "256k" | "262k" => 262144,
        "512k" | "524k" => 524288,
        "1m" => 1048576,
        other => {
            if let Some(prefix) = other.strip_suffix('k') {
                prefix
                    .parse::<u64>()
                    .map_err(|_| anyhow!("invalid ctx value: {ctx}"))?
                    .checked_mul(1024)
                    .ok_or_else(|| anyhow!("ctx value overflow: {ctx}"))?
            } else if let Some(prefix) = other.strip_suffix('m') {
                prefix
                    .parse::<u64>()
                    .map_err(|_| anyhow!("invalid ctx value: {ctx}"))?
                    .checked_mul(1024 * 1024)
                    .ok_or_else(|| anyhow!("ctx value overflow: {ctx}"))?
            } else {
                other
                    .parse::<u64>()
                    .map_err(|_| anyhow!("invalid ctx value: {ctx}"))?
            }
        }
    };
    if val < 512 {
        return Err(anyhow!("ctx value must be at least 512 tokens, got {val}"));
    }
    Ok(val)
}

/// Synchronizes ONLY `providers.fermion` in `~/.pi/agent/models.json`.
/// Leaves `providers.omlx` and all other providers untouched.
pub fn sync_pi_models_json(path: &Path, ctx_tokens: u64, proxy_port: u16) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut root: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;

    let desired_base_url = format!("http://127.0.0.1:{proxy_port}/v1");
    let mut changed = false;

    if let Some(fermion) = root
        .get_mut("providers")
        .and_then(Value::as_object_mut)
        .and_then(|p| p.get_mut("fermion"))
        .and_then(Value::as_object_mut)
    {
        if fermion.get("baseUrl").and_then(Value::as_str) != Some(desired_base_url.as_str()) {
            fermion.insert("baseUrl".to_string(), json!(desired_base_url));
            changed = true;
        }

        if let Some(models) = fermion.get_mut("models").and_then(Value::as_array_mut) {
            for model in models.iter_mut() {
                if model.get("id").and_then(Value::as_str) == Some("neutrino-2") {
                    if let Some(obj) = model.as_object_mut() {
                        if obj.get("contextWindow").and_then(Value::as_u64) != Some(ctx_tokens) {
                            obj.insert("contextWindow".to_string(), json!(ctx_tokens));
                            changed = true;
                        }
                    }
                }
            }
        }
    }

    if changed {
        let out = serde_json::to_string_pretty(&root)?;
        atomic_write(path, format!("{out}\n").as_bytes())?;
    }
    Ok(changed)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_path = parent.join(format!(".{file_name}.llmctl.{}.tmp", std::process::id()));

    let mut file = fs::File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_ctx_to_tokens() {
        assert_eq!(ctx_to_tokens("32k").unwrap(), 32768);
        assert_eq!(ctx_to_tokens("64k").unwrap(), 65536);
        assert_eq!(ctx_to_tokens("65K").unwrap(), 65536);
        assert_eq!(ctx_to_tokens("131k").unwrap(), 131072);
        assert_eq!(ctx_to_tokens("128k").unwrap(), 131072);
        assert_eq!(ctx_to_tokens("16384").unwrap(), 16384);
        assert!(ctx_to_tokens("100").is_err());
        assert!(ctx_to_tokens("bad").is_err());
    }

    #[test]
    fn test_legacy_config_migration_ignores_omlx_fields() {
        let legacy = json!({
            "proxy_port": 18420,
            "fermion_port": 18421,
            "omlx_port": 18422,
            "default_engine": "neutrino",
            "ctx": "32k",
            "kv_mode": "auto",
            "idle_timeout_mins": 15,
            "ram_guard_min_free_pct": 20,
            "omlx_cli": "/Applications/oMLX.app/Contents/MacOS/omlx-cli"
        });
        let cfg: Config = serde_json::from_value(legacy).unwrap();
        assert_eq!(cfg.proxy_port, 18420);
        assert_eq!(cfg.fermion_port, 18421);
        assert_eq!(cfg.default_model, "neutrino-2");
        assert!(cfg.effort.is_none());
        assert!(cfg.tool_profile.is_none());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_is_neutrino2_spec() {
        assert!(is_neutrino2_spec("neutrino-2"));
        assert!(is_neutrino2_spec("N2"));
        assert!(is_neutrino2_spec("FermionResearch/Neutrino-2"));
        assert!(!is_neutrino2_spec("neutrino-8b"));
        assert!(!is_neutrino2_spec("phonon-nano"));
    }

    #[test]
    fn test_sync_pi_models_json_updates_only_fermion() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("models.json");
        let input = json!({
            "providers": {
                "omlx": {
                    "baseUrl": "http://127.0.0.1:8000/v1",
                    "api": "openai-completions",
                    "apiKey": "dummy-local-key",
                    "models": [{"id": "Mellum2.1-12B-A2.5B-Thinking-mlx-nvfp4"}]
                },
                "fermion": {
                    "baseUrl": "http://127.0.0.1:8000/v1",
                    "api": "openai-completions",
                    "apiKey": "local-no-key",
                    "models": [
                        {"id": "neutrino-2", "contextWindow": 32768, "custom": true}
                    ]
                },
                "other": {
                    "baseUrl": "https://example.invalid/v1"
                }
            },
            "keepMe": 42
        });
        fs::write(&path, serde_json::to_string_pretty(&input).unwrap()).unwrap();

        let changed = sync_pi_models_json(&path, 65536, 18420).unwrap();
        assert!(changed);

        let updated: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(updated["keepMe"], 42);
        assert_eq!(
            updated["providers"]["other"]["baseUrl"],
            "https://example.invalid/v1"
        );
        // oMLX must remain untouched at :8000
        assert_eq!(
            updated["providers"]["omlx"]["baseUrl"],
            "http://127.0.0.1:8000/v1"
        );
        assert_eq!(
            updated["providers"]["fermion"]["baseUrl"],
            "http://127.0.0.1:18420/v1"
        );
        assert_eq!(
            updated["providers"]["fermion"]["models"][0]["contextWindow"],
            65536
        );
        assert_eq!(updated["providers"]["fermion"]["models"][0]["custom"], true);

        // Idempotent second call
        assert!(!sync_pi_models_json(&path, 65536, 18420).unwrap());
    }
}
