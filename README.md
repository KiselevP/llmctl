# LLMControl (`llmctl`)

[![CI](https://github.com/KiselevP/llmctl/actions/workflows/ci.yml/badge.svg)](https://github.com/KiselevP/llmctl/actions/workflows/ci.yml)

Lightweight native macOS Menu Bar controller, OpenAI-compatible SSE proxy, and embedded web dashboard for [Fermion](https://pypi.org/project/fermion-research/) (`Neutrino-*` LLM and `Phonon-*` speech models).

Built in pure Rust — **no Electron, no Node.js, no WebView**. Keeps a resident footprint of **~14–17 MB RAM** (`ri_phys_footprint`).

## Features

- **Tiny Footprint**: single ~3.9 MB stripped release binary with `lto = true`, running in **~14 MB idle / ~17 MB active** RAM (`proc_pid_rusage` / `ri_phys_footprint`).
- **Native macOS Menu Bar**: `LSUIElement = true` (no Dock icon), monochrome template glyph adapting to Light/Dark mode, dynamic **Fermion Models** submenu (`●` active, `✓` installed, `↓` available), quick idle-timeout switcher, and clean `SIGTERM → SIGKILL` process-group shutdown.
- **Single OpenAI-Compatible Proxy (`:18420`)**: non-buffering SSE streaming at `http://127.0.0.1:18420/v1`, intentionally placed off port `8000` to avoid conflicts with other local LLM apps.
- **Dynamic Fermion Catalog & Downloader**: reads all published models via `fermion models --json` (4 language + 7 speech models) and downloads missing weights using Fermion's official SHA-256-verified fetchers, with live progress and cancellation from both CLI and Web UI.
- **Smart Memory Management (built for 16 GB Macs)**:
  - **Idle Auto-Unload**: stops the active model after the configured idle timeout (default `15 min`), returning ~4–6 GB RAM to macOS.
  - **Lazy Wake-up**: transparently starts the default model on the first `/v1/*` request when unloaded and forwards the stream seamlessly.
  - **Pre-flight RAM Guard**: checks `memory_pressure -Q` before loading and warns (dashboard + macOS notification) if free memory drops below the threshold, listing heavy/suspect background processes.
- **Embedded Web Dashboard (`:18420/admin`)**: pure HTML + CSS + Vanilla JS embedded via `rust-embed` with 2-second SSE updates:
  - Live `ri_phys_footprint`, KV cache usage, macOS `memory_pressure`, and disk cache sizes (safe prefix-cache cleanup; model weights protected).
  - Real **TTFT** (measured to the first actual token chunk — `delta.content`, `delta.reasoning_content`, `delta.reasoning`, `delta.tool_calls`, or `text`).
  - Wall-clock startup time (`Start: Xs (mmap Ys)`), **Cache Efficiency (%)**, **Avg / Last tok/s**, and 100-line live logs.
  - Configuration sync: updates `providers.fermion` (`baseUrl` and `contextWindow`) atomically in `~/.pi/agent/models.json`.

## Architecture & Ports

| Component | Address | Purpose |
| --- | --- | --- |
| Proxy & Admin | `http://127.0.0.1:18420` | `/v1/*` OpenAI SSE proxy, `/admin` web UI, `/admin/api/*` JSON/SSE API |
| Fermion backend | `http://127.0.0.1:18421` | Internal `fermion serve <model>` process managed in its own process group |

## Requirements

- **Apple Silicon Mac** (M-series) running **macOS 26+**
- **Xcode Command Line Tools** (compiler & `codesign`/`sips`/`iconutil`)
- **Rust / Cargo** (`rustc` stable)
- **Python 3.11+** (with [`uv`](https://docs.astral.sh/uv/) recommended; falls back to `python3 -m venv` + `pip`)

### Fresh macOS Setup

If you are setting up a clean Mac from scratch:

```bash
# 1. Apple Command Line Tools
xcode-select --install

# 2. Rust toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 3. Python 3 & uv (via Homebrew)
brew install python uv

# 4. Ensure ~/.local/bin is on your PATH (for the `llmctl` CLI)
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
source ~/.zshrc
```

## Quick Start

```bash
git clone https://github.com/KiselevP/llmctl.git
cd llmctl
./install.sh
```

`install.sh` will:
1. Ensure a persistent virtualenv exists at `~/.local/share/llmctl/fermion-venv` with `fermion-research`.
2. Run `cargo test` and build `cargo build --release`.
3. Package and ad-hoc sign `/Applications/LLMControl.app` (`LSUIElement = true`, generated `AppIcon.icns`).
4. Symlink `~/.local/bin/llmctl` → `/Applications/LLMControl.app/Contents/MacOS/llmctl`.

> **Tip**: Set `CARGO_OFFLINE=1 ./install.sh` if building with a pre-populated Cargo cache.
>
> **Gatekeeper note**: If you later download a prebuilt unsigned/ad-hoc `.app` from Releases instead of building locally, clear the quarantine attribute with `xattr -cr /Applications/LLMControl.app`.

Launch from Spotlight / `/Applications/LLMControl.app`, or run:

```bash
open -a LLMControl
llmctl doctor
```

Open the dashboard at `http://127.0.0.1:18420/admin` (or run `llmctl dashboard`).

## Connecting Clients

Point any OpenAI-compatible client (such as **Pi** or **IntelliJ IDEA**) at:

```text
Base URL: http://127.0.0.1:18420/v1
Model:    neutrino-2
```

Quick streaming smoke test:

```bash
curl -N http://127.0.0.1:18420/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"neutrino-2","stream":true,"max_tokens":32,"messages":[{"role":"user","content":"Say hello."}]}'
```

## CLI Reference

```bash
llmctl models                         # List all Fermion models and install status
llmctl pull <alias>                   # Download a model with SHA-256 verification
llmctl up [model] [--ctx 32k|64k|131k] [--kv auto|compact|balanced|fp16] [--effort ...] [--no-pull]
llmctl switch <model> [--no-pull]     # Switch active model without changing :18420
llmctl down                           # Unload model from RAM (keeps daemon running)
llmctl status                         # Print compact status & live metrics
llmctl dashboard                      # Open http://127.0.0.1:18420/admin
llmctl logs [-f]                      # Print last 100 log lines or follow live stream
llmctl doctor                         # Check macOS, venv, catalog, Pi config, ports
llmctl quit                           # Cancel downloads, stop engine, and exit
```

## File Layout

| Path | Description |
| --- | --- |
| `/Applications/LLMControl.app` | Native macOS app bundle |
| `~/.local/bin/llmctl` | CLI symlink |
| `~/.local/share/llmctl/fermion-venv/` | Persistent Python venv for `fermion-research` |
| `~/.config/llmctl/config.json` | User configuration (ports, default model, ctx, KV, effort, timeouts) |
| `~/.local/state/llmctl/` | Rotating logs (`daemon.log`, `engine.log`, rotated at 5 MB) |

## Uninstall

```bash
llmctl quit || true
rm -rf /Applications/LLMControl.app ~/.local/bin/llmctl ~/.config/llmctl ~/.local/state/llmctl ~/.local/share/llmctl/fermion-venv
```

## License

`llmctl` is licensed under the [Apache License 2.0](LICENSE).

Fermion model weights are **not** bundled in this repository — they are downloaded separately by the user from Hugging Face and remain subject to their respective licenses (e.g. Fermion Community License).
