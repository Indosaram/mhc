<div align="center">

<img src="assets/readme/banner.svg" alt="mhc — Maho Code" width="100%" />

**Maho Code (`mhc`) — Standalone native Rust multi-model coding agent for the terminal.**

[![Release](https://img.shields.io/github/v/release/Indosaram/mhc?style=flat-square)](https://github.com/Indosaram/mhc/releases/latest)
[![Rust 1.95 · 2024](https://img.shields.io/badge/rust-1.95_%C2%B7_2024-0d1117?style=flat-square&logo=rust)](Cargo.toml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](#license)

**English** · [简体中文](README.zh-CN.md)

<img src="assets/readme/demo.png" alt="mhc fixing a Rust compile error in the terminal" width="85%" />

</div>

## Why Maho Code (`mhc`)

| Metric / Behavior (4-node DAG: 3 parallel child agents + join) | `OmO` on `senpi` (Node.js) | **Maho Code (`mhc`, Native Rust)** |
| :--- | :--- | :--- |
| **Core runtime** | One V8 / Node process per child agent | **Single native Rust 2024 binary (in-process children)** |
| **Peak anonymous memory** *(historical, 2026-10-19)* | 1,356–1,398 MB | **83–86 MB (~16x lower)** |
| **Mean anonymous memory** *(historical, 2026-10-19)* | 894–931 MB | **70–73 MB (~13x lower)** |
| **Cgroup `memory.peak` (anon + cache + kernel)** | 1,629–1,668 MB | **158–161 MB (~10x lower)** |
| **Peak process count / wall time** | 13 processes / 94–107 s | **7 processes / 88–110 s (matching wall time)** |
| **Default shell env & telemetry** | Full env inherited, telemetry on | **Scrubs `*_API_KEY` / `*_TOKEN` / `*_SECRET`, telemetry off** |

- **~16x lower memory footprint.** On an identical fixed workflow DAG (3 parallel child agents + join), in a historical cgroup v2 measurement (`2026-10-19`), `mhc` peaked at **83–86 MB** of anonymous memory versus **1,356–1,398 MB** on `OmO` in the same wall time. Method, caveats, raw numbers and how to rerun it on the current build: [docs/memory-benchmark.md](docs/memory-benchmark.md).
- **Standalone native core binary.** No Node, Bun or npm required for core agent operation (the code-execution eval tool needs [Bun](https://bun.sh), and external package installation via `mhc install` uses `npm`). Some builtin skills run helper scripts with [Node.js](https://nodejs.org) or Python 3.11+.
- **Drop-in `~/.omo` compatibility.** Reads the exact same `~/.omo` config (`omo.jsonc`, `agent/settings.json`), models, credentials (`auth.json`) and agent definitions as `OmO`.
- **Verified `senpi` parity & `OmO` workflow compatibility.** `senpi` (MIT) TypeScript sources are ported file by file and checked against upstream-generated golden fixtures, paired with clean-room MIT multi-agent orchestration matching `OmO` workflows, TUI layout and keybindings.
- **Built-in multi-agent toolset.** Subagents, `ultrawork` / `ulw-loop` workflows, long-term memory, LSP, `ast-grep` tools and MCP server, web search and builtin skills ship in the release (the external `ast-grep` binary is not bundled in the archive; it is provisioned automatically at session start or read from `PATH`).
- **Multi-provider model routing.** Anthropic, OpenAI, Gemini, DeepSeek, Qwen, Kimi, ZAI, MiniMax, OpenRouter, Ollama, Bedrock, Azure and custom OpenAI-compatible endpoints.

## Privacy and safety defaults

`mhc` defaults to privacy-preserving and guarded operation out of the box. All intentional safety and privacy divergences from upstream are recorded in [docs/divergences.md](docs/divergences.md), and our vulnerability reporting policy is described in [SECURITY.md](SECURITY.md).

- **Telemetry is off by default.** No usage data, prompt texts, paths or attribution headers leave your machine unless you explicitly turn telemetry on. When enabled, telemetry sends non-sensitive runtime metrics (tool durations, model names, error codes; never file contents or prompt text). To enable, set `"telemetry": { "enabled": true }` in `~/.omo/omo.jsonc` or `"enableInstallTelemetry": true` in `~/.omo/agent/settings.json`.
- **GeoIP is never collected.** Even when telemetry is enabled, IP geolocation is permanently suppressed (`$geoip_disable: true`).
- **People profiling is off by default.** Long-term memory extracts project and primary-user facts, but third-party person profiling (`people/<slug>/`) is disabled unless opted in via `"memory": { "people": { "enabled": true } }` in `~/.omo/omo.jsonc`.
- **Optional guarded permission preset.** The default preset is `full-access`, as in OmO. Set `"permissionPreset": "guarded"` in `settings.json` (or `--permission-preset guarded`) to let tools operate freely within the project root and mhc-owned directories (`~/.omo/agent`, sessions, memory) while access to external directories, protected credentials (`auth.json` and the older credential files beside it), or system temp roots requires interactive confirmation. In headless mode (`-p`) or subagent tasks, outside-project access is then refused with an override hint.
- **Secret environment variable scrubbing.** Commands the model runs (bash, background sessions, monitors and the eval kernel) do not see secret-looking variables such as `GH_TOKEN`, `*_TOKEN`, `*_API_KEY`, `*_SECRET`, `*_AUTH` or `DATABASE_URL`, so `gh` with only `GH_TOKEN` set is not signed in there. Allow one with `"bashEnvPassthrough": ["GH_TOKEN"]` in `settings.json`, or turn scrubbing off with `"bashEnvScrub": false`. If settings cannot be loaded, bash, background and monitor commands are refused.
- **Optional bash sandbox.** Enable OS-level write confinement for shell commands on Linux (`bwrap`) and macOS (`sandbox-exec`) by setting `"bashSandbox": "auto"` or `"bashSandbox": "required"` (default is `"off"`). It covers bash, background sessions and monitors, not the eval kernel or `!` commands. Windows has no sandbox, so `"required"` refuses every command there.
- **Desktop control is opt-in.** The model can act on this machine's desktop only after you run `/computer on` in the session.
- **Other file encodings.** `read` and `edit` handle UTF-16 (with a byte order mark) and CP949 files and keep their encoding. CP949 is a guess from the bytes, and searching for Korean text inside CP949 files does not work.
- **Consent-gated impersonating providers.** Providers that present themselves as first-party clients (`anthropic` with OAuth subscription tokens, `anthropic-subscription`, `chatgpt-subscription`, `github-copilot`, `kimi-coding`, `devin`, `cursor`) are blocked until explicit risk consent is recorded via `/login <provider>` interactively or `mhc auth consent <provider>`.
- **Consent-gated account rotation.** Multi-account failover/rotation across rate limits is disabled by default; only the primary account slot is used until rotation consent is explicitly granted via `mhc auth consent <provider> --rotation`.
- **Configurable session retention.** Transcripts are kept indefinitely by default. Set `"sessionRetentionDays": N` (1–36500) in `settings.json` to automatically prune idle `*.jsonl` files older than N days at startup. *Note:* OmO does not take mhc's `.jsonl.lock` sidecar lock, so an idle session open only in OmO older than `sessionRetentionDays` could be pruned if retention is enabled.

### Upgrading from earlier mhc / OmO

If you are upgrading from earlier versions of mhc or OmO and want to restore upstream defaults, configure the corresponding settings:

| Behavior | Previous / OmO default | mhc hardened default | Restore previous behavior with |
| --- | --- | --- | --- |
| Shell environment | All process env vars inherited | Secret-looking variables scrubbed | `"bashEnvScrub": false` or `"bashEnvPassthrough": ["NAME"]` in `settings.json` |
| Usage telemetry | Enabled by default | Disabled (`off`) | `"telemetry": { "enabled": true }` in `~/.omo/omo.jsonc` or `"enableInstallTelemetry": true` in `settings.json` |
| GeoIP tracking | Enabled upstream | Always disabled (`$geoip_disable: true`) | Cannot be enabled (privacy guarantee) |
| People memory | Profiling third parties on | Profiling off (`people.enabled: false`) | `"memory": { "people": { "enabled": true } }` in `~/.omo/omo.jsonc` |
| Subscription logins | Allowed without prompt | Blocked until risk consent recorded | Run `mhc auth consent <provider> --yes` or `/login <provider>` |
| Multi-account rotation | Automatic rotation across pools | Rotation blocked until consented | Run `mhc auth consent <provider> --rotation --yes` |
| Bash OS sandbox | None (unconfined) | None (`"off"`, opt-in available) | Default `"bashSandbox": "off"` matches upstream |
| Session retention | Indefinite retention | Indefinite retention (opt-in available) | Default (unset `sessionRetentionDays`) keeps all transcripts |

## Install

Prebuilt release targets: **Linux x86_64**, **macOS Apple Silicon (`aarch64`)**, and **Windows x86_64** (on other platforms such as Intel macOS or Linux ARM64, [build from source](#build-from-source)).

Every release archive ships with a SHA-256 checksum (`.sha256`) and a [minisign](https://jedisct1.github.io/minisign/) signature (`.minisig`). When `minisign` is installed on `PATH`, the install script automatically verifies the release signature against mhc's pinned public key (`mhc-release.pub`).

```bash
curl -fsSL https://raw.githubusercontent.com/Indosaram/mhc/main/install.sh | sh
```

Installs to `~/.local/share/mhc` with `mhc` linked into `~/.local/bin`; run the same command again to upgrade. Pin a version with `MHC_VERSION=v2026.12.03.1`.

Windows x86_64 (PowerShell), installs to `%LOCALAPPDATA%\mhc` and adds it to your user PATH:

```powershell
irm https://raw.githubusercontent.com/Indosaram/mhc/main/install.ps1 | iex
```

Start `mhc` in Windows Terminal or PowerShell. In a Git Bash window use `winpty mhc` (see [Git Bash on Windows](docs/cli.md#git-bash-on-windows)).

## Updating

`mhc` includes built-in native self-update that downloads the complete release package, verifies SHA-256 checksums and minisign cryptographic signatures against the embedded release key, and atomically replaces the installation while preserving user state (`~/.omo/agent`):

```bash
mhc update           # Check and upgrade to the latest release
mhc update --force   # Verify the latest release and repair the installed copy (never downgrades)
mhc update --all     # Update both installed resource packages and native mhc
```

- **Session Safety & Rollback**: Running sessions keep the version they started with; new sessions use the new one. Automatic atomic rollback restores the previous version if the new one fails its check.
- **Automatic Updates**: An interactive session checks for a newer release in the background at every startup and every few minutes while it runs, and installs it, signed releases only. Set `"autoUpdate": false` in `~/.omo/agent/settings.json` to get only an "Update Available" notice instead.
- **Repair**: Running the installer again repairs a damaged install or a missing `mhc`; close all mhc sessions first.
- **macOS permissions**: mhc needs its own Full Disk Access grant; see [macOS privacy permissions](docs/configuration.md#macos-privacy-permissions).

## Quick start

```bash
export ANTHROPIC_API_KEY=...    # or OPENAI_API_KEY, GEMINI_API_KEY, ... (or /login inside mhc)
cd your-project
mhc
```

```bash
mhc "Explain how this repository is organized"   # start with a prompt
mhc -p "List all .rs files in src/"              # run once and exit
mhc --model sonnet:high                          # pick a model and thinking level
mhc --continue                                   # continue the last session
mhc doctor                                       # inspect loaded config files, profile, and resolved startup model
```

More: [CLI reference](docs/cli.md) · [Configuration](docs/configuration.md) · `mhc --help`

## Build from source

Needs Rust 1.95 (picked up from `rust-toolchain.toml`), `protoc` and [Bun](https://bun.sh).

The ast-grep tools also require the external `ast-grep` program. The intended behavior is asynchronous automatic provisioning at session start in the default OmO profile; if that does not succeed, install it manually: on macOS / Linux with Homebrew, use `brew install ast-grep`; on Windows, use `scoop install main/ast-grep`, `winget install ast-grep.ast-grep` or `choco install ast-grep`; on any platform, use `npm install --global @ast-grep/cli` or `cargo install ast-grep --locked`. Put the program on `PATH`, or set `OMO_AST_GREP_SG_PATH` to its executable path.

```bash
git clone https://github.com/Indosaram/mhc.git && cd mhc
cargo build --release -p maho-cli
./target/release/mhc
```

To build the full self-contained directory the release ships (skills and helper binaries), see `tools/package-native.mjs` and [docs/release.md](docs/release.md).

## Status and contributing

mhc is under active development and parity with upstream is tracked continuously. Upstream revisions are pinned in [PINS.md](PINS.md); see [docs/parity.md](docs/parity.md) for coverage and [docs/divergences.md](docs/divergences.md) for intentional safety/privacy divergences. Read [CONTRIBUTING.md](CONTRIBUTING.md) before sending changes, report security vulnerabilities via [SECURITY.md](SECURITY.md), and report problems in [issues](https://github.com/Indosaram/mhc/issues).

## Security

For security vulnerability reporting and policy, see [SECURITY.md](SECURITY.md).

## License

mhc is **MIT** ([LICENSES/MIT.txt](LICENSES/MIT.txt)).

- Core engine, builtin, extension, desktop and vendor crates derive from [senpi](https://github.com/code-yeongyu/senpi) (MIT) and other MIT-licensed projects pinned in [PINS.md](PINS.md), alongside clean-room MIT implementations ([docs/cleanroom/](docs/cleanroom/)) and MIT-licensed skills ([assets/omo-latest/MIT-SKILLS.md](assets/omo-latest/MIT-SKILLS.md)).

Third-party component licenses and notices are in [LICENSE](LICENSE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
