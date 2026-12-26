use crate::config::{is_neutrino2_spec, Config};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    Language,
    Speech,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub model: String,
    pub name: String,
    pub summary: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub installed: bool,
    pub kind: ModelKind,
    #[serde(default)]
    pub download_bytes: Option<u64>,
    #[serde(default)]
    pub unpacked_bytes: Option<u64>,
    #[serde(default)]
    pub path: Option<String>,
}

impl CatalogModel {
    pub fn primary_alias(&self) -> &str {
        self.aliases
            .first()
            .map(String::as_str)
            .unwrap_or(&self.model)
    }

    pub fn matches(&self, spec: &str) -> bool {
        let needle = spec.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return false;
        }
        self.model.to_ascii_lowercase() == needle
            || self.name.to_ascii_lowercase() == needle
            || self
                .aliases
                .iter()
                .any(|a| a.to_ascii_lowercase() == needle)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeechSupport {
    pub available: bool,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub this_platform: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub why_not: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCatalog {
    #[serde(default)]
    pub llm: Vec<CatalogModel>,
    #[serde(default)]
    pub speech: Vec<CatalogModel>,
    #[serde(default)]
    pub speech_support: Option<SpeechSupport>,
}

impl ModelCatalog {
    pub fn all_models(&self) -> impl Iterator<Item = &CatalogModel> {
        self.llm.iter().chain(self.speech.iter())
    }

    pub fn find(&self, spec: &str) -> Option<&CatalogModel> {
        self.all_models().find(|m| m.matches(spec))
    }

    pub fn canonical_alias(&self, spec: &str) -> String {
        self.find(spec)
            .map(|m| m.primary_alias().to_string())
            .unwrap_or_else(|| spec.trim().to_string())
    }

    pub fn display_name(&self, spec: &str) -> String {
        self.find(spec)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| spec.trim().to_string())
    }

    pub fn is_installed(&self, spec: &str) -> bool {
        if let Some(m) = self.find(spec) {
            return m.installed;
        }
        // Allow local container directories / .bin paths.
        Path::new(spec).exists()
    }
}

#[derive(Debug, Deserialize)]
struct RawCatalog {
    #[serde(default)]
    llm: Vec<RawCatalogRow>,
    #[serde(default)]
    speech: Vec<RawCatalogRow>,
    #[serde(default)]
    speech_support: Option<SpeechSupport>,
}

#[derive(Debug, Deserialize)]
struct RawCatalogRow {
    model: String,
    name: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    default: bool,
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    download_bytes: Option<u64>,
    #[serde(default)]
    unpacked_bytes: Option<u64>,
    #[serde(default)]
    path: Option<String>,
}

impl RawCatalogRow {
    fn into_model(self, kind: ModelKind) -> CatalogModel {
        CatalogModel {
            model: self.model,
            name: self.name,
            summary: self.summary,
            aliases: self.aliases,
            default: self.default,
            installed: self.installed,
            kind,
            download_bytes: self.download_bytes,
            unpacked_bytes: self.unpacked_bytes,
            path: self.path,
        }
    }
}

pub fn parse_fermion_models_json(raw: &str) -> Result<ModelCatalog> {
    let parsed: RawCatalog =
        serde_json::from_str(raw).context("failed to parse `fermion models --json` output")?;
    Ok(ModelCatalog {
        llm: parsed
            .llm
            .into_iter()
            .map(|r| r.into_model(ModelKind::Language))
            .collect(),
        speech: parsed
            .speech
            .into_iter()
            .map(|r| r.into_model(ModelKind::Speech))
            .collect(),
        speech_support: parsed.speech_support,
    })
}

pub fn fetch_catalog(fermion_bin: &Path) -> Result<ModelCatalog> {
    if !fermion_bin.exists() {
        return Err(anyhow!(
            "fermion binary not found at {}",
            fermion_bin.display()
        ));
    }
    let out = Command::new(fermion_bin)
        .args(["models", "--json"])
        .output()
        .with_context(|| format!("failed to run {} models --json", fermion_bin.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "`fermion models --json` failed ({}): {}",
            out.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_fermion_models_json(&stdout)
}

/// Builds CLI arguments for `fermion serve <model>`.
/// Neutrino-2-specific flags (`--ctx`, `--kv`, `--effort`, `--tool-profile`) are passed
/// only when launching Neutrino-2, avoiding argument errors on other LLM/speech models.
pub fn build_serve_args(model: &str, cfg: &Config) -> Vec<String> {
    let mut args = vec![
        "serve".to_string(),
        model.to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        cfg.fermion_port.to_string(),
    ];
    if is_neutrino2_spec(model) {
        args.push("--ctx".to_string());
        args.push(cfg.ctx.clone());
        args.push("--kv".to_string());
        args.push(cfg.kv_mode.as_str().to_string());
        if let Some(ref eff) = cfg.effort {
            if !eff.is_empty() {
                args.push("--effort".to_string());
                args.push(eff.clone());
            }
        }
        if let Some(ref tp) = cfg.tool_profile {
            if !tp.is_empty() {
                args.push("--tool-profile".to_string());
                args.push(tp.clone());
            }
        }
    }
    args
}

pub fn venv_python_for(fermion_bin: &Path) -> PathBuf {
    if let Some(parent) = fermion_bin.parent() {
        let py3 = parent.join("python3");
        if py3.exists() {
            return py3;
        }
        let py = parent.join("python");
        if py.exists() {
            return py;
        }
    }
    PathBuf::from("python3")
}

/// Uses fermion's official downloaders (with built-in SHA-256 verification).
pub const DOWNLOAD_PY_SCRIPT: &str = r#"
import sys
from fermion import _catalog

spec = sys.argv[1]
repo = _catalog.resolve_alias(spec)
entry = _catalog.MODELS.get(repo)

if entry and entry["kind"] == "neutrino2":
    from fermion._neutrino2.profiles import ensure_weights
    mp, sp = ensure_weights(auto_download=True)
    print(f"[llmctl] Downloaded Neutrino-2: {mp}", flush=True)
elif entry and entry["kind"] == "speech":
    from fermion._speech import fetch
    key = entry["profile"]
    pin = _catalog.SPEECH_PROFILES[key]
    p = fetch.ensure(repo, key, pin, quiet=False)
    print(f"[llmctl] Downloaded speech model {repo}: {p}", flush=True)
else:
    from fermion.cli import resolve_model
    kind, path = resolve_model(spec)
    print(f"[llmctl] Downloaded model {repo} ({kind}): {path}", flush=True)
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{
      "llm": [
        {
          "model": "FermionResearch/Neutrino-2",
          "name": "Neutrino-2",
          "summary": "26.4B looped reasoning model",
          "aliases": ["neutrino-2", "neutrino2", "n2"],
          "default": true,
          "installed": true
        },
        {
          "model": "fermionresearch/Neutrino-8B",
          "name": "Neutrino-8B",
          "summary": "An 8B language model",
          "aliases": ["neutrino", "neutrino-8b", "8b"],
          "default": false,
          "installed": false
        }
      ],
      "speech": [
        {
          "model": "FermionResearch/Phonon-Nano",
          "name": "Phonon-Nano",
          "summary": "English speech recognition in 8.4 MB",
          "aliases": ["phonon-nano"],
          "download_bytes": 8800000,
          "unpacked_bytes": 9200000,
          "default": false,
          "installed": false,
          "path": "/Users/test/.cache/fermion/speech/nano"
        }
      ],
      "speech_support": {
        "available": true,
        "engine": "cpu",
        "this_platform": "Darwin/arm64"
      }
    }"#;

    #[test]
    fn test_parse_fermion_models_json() {
        let cat = parse_fermion_models_json(SAMPLE_JSON).unwrap();
        assert_eq!(cat.llm.len(), 2);
        assert_eq!(cat.speech.len(), 1);
        assert_eq!(cat.llm[0].kind, ModelKind::Language);
        assert_eq!(cat.speech[0].kind, ModelKind::Speech);
        assert!(cat.is_installed("n2"));
        assert!(cat.is_installed("FermionResearch/Neutrino-2"));
        assert!(!cat.is_installed("neutrino-8b"));
        assert!(!cat.is_installed("phonon-nano"));
        assert_eq!(cat.canonical_alias("N2"), "neutrino-2");
        assert_eq!(cat.display_name("phonon-nano"), "Phonon-Nano");
        assert_eq!(
            cat.find("phonon-nano").unwrap().download_bytes,
            Some(8800000)
        );
    }

    #[test]
    fn test_build_serve_args_neutrino2_vs_other() {
        let cfg = Config {
            effort: Some("medium".to_string()),
            tool_profile: Some("vendor".to_string()),
            ctx: "64k".to_string(),
            ..Config::default()
        };

        let n2 = build_serve_args("neutrino-2", &cfg);
        assert_eq!(
            n2,
            vec![
                "serve",
                "neutrino-2",
                "--host",
                "127.0.0.1",
                "--port",
                "18421",
                "--ctx",
                "64k",
                "--kv",
                "auto",
                "--effort",
                "medium",
                "--tool-profile",
                "vendor"
            ]
        );

        let n8 = build_serve_args("neutrino-8b", &cfg);
        assert_eq!(
            n8,
            vec![
                "serve",
                "neutrino-8b",
                "--host",
                "127.0.0.1",
                "--port",
                "18421"
            ]
        );

        let ph = build_serve_args("phonon-nano", &cfg);
        assert_eq!(
            ph,
            vec![
                "serve",
                "phonon-nano",
                "--host",
                "127.0.0.1",
                "--port",
                "18421"
            ]
        );
    }
}
