<div align="center">

<img src="assets/readme/banner.svg" alt="mhc — Maho Code" width="100%" />

**Maho Code (`mhc`) — 终端里的独立原生 Rust 多模型 AI 编程智能体。**

[![Release](https://img.shields.io/github/v/release/Indosaram/mhc?style=flat-square)](https://github.com/Indosaram/mhc/releases/latest)
[![Rust 1.95 · 2024](https://img.shields.io/badge/rust-1.95_%C2%B7_2024-0d1117?style=flat-square&logo=rust)](Cargo.toml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](#许可证)

[English](README.md) · **简体中文**

<img src="assets/readme/demo.png" alt="mhc 在终端中修复 Rust 编译错误" width="85%" />

</div>

## 为什么用 mhc

- **原生核心程序。** 核心智能体运行为独立原生可执行文件，无需 Node、Bun 或 npm（代码执行 eval 工具需要 [Bun](https://bun.sh)，扩展包安装 `mhc install` 需要 `npm`）。部分内置技能通过 [Node.js](https://nodejs.org) 或 Python 3.11+ 运行辅助脚本。
- **经过校验的 `senpi` 一致性与 `OmO` 工作流兼容。** 逐文件移植 `senpi`（MIT）TypeScript 源码并用上游生成的 golden fixtures 校验，同时通过洁净室（clean-room）MIT 多智能体编排实现兼容 `OmO` 工作流、界面与按键行为。
- **直接沿用现有配置。** 与 OmO 读取同一套 `~/.omo` 配置、模型、认证和智能体设置。
- **内置丰富功能。** 子智能体、`ultrawork` / `ulw-loop` 工作流、长期记忆、LSP、ast-grep 工具及 MCP 服务、网页搜索和内置技能随发布包提供；外部 `ast-grep` 程序不在包内。
- **支持各家模型。** Anthropic、OpenAI、Gemini、DeepSeek、通义千问、Kimi、智谱 ZAI、MiniMax、OpenRouter、Ollama、Bedrock、Azure 等。
- **内存占用低得多。** 在同一个固定工作流 DAG（3 个并行子智能体 + 汇总）上（历史测量），mhc 的匿名内存峰值为 83-86 MB，OmO 为 1356-1398 MB，约少 16 倍，耗时相同。测量方法、原始数据和复现步骤见 [docs/memory-benchmark.md](docs/memory-benchmark.md)（英文）。

## 隐私与安全默认设置

mhc 开箱即默认采用保护隐私与安全的保守策略。所有与上游有意的安全与隐私差异均记录在 [docs/divergences.md](docs/divergences.md)，漏洞报告流程见 [SECURITY.md](SECURITY.md)。

- **遥测默认关闭。** 除非明确开启，否则不会向外发送任何使用数据、提示词、路径或归因标头。开启后，仅发送不敏感的运行时指标（工具耗时、模型名、错误码；绝不发送文件内容或提示词）。如需开启，请在 `~/.omo/omo.jsonc` 中配置 `"telemetry": { "enabled": true }`，或在 `~/.omo/agent/settings.json` 中配置 `"enableInstallTelemetry": true`。
- **从不收集 GeoIP。** 即使开启遥测，也始终强制禁用 IP 地理位置解析（`$geoip_disable: true`）。
- **人物画像默认关闭。** 长期记忆会提取项目与主用户的事实，但第三方人物画像（`people/<slug>/`）默认关闭；如需启用，可在 `~/.omo/omo.jsonc` 中配置 `"memory": { "people": { "enabled": true } }`。
- **可选的 guarded 权限预设。** 默认预设与 OmO 相同，为 `full-access`。在 `settings.json` 中设置 `"permissionPreset": "guarded"`（或传 `--permission-preset guarded`）后，工具可自由访问项目目录与 mhc 自有目录（`~/.omo/agent`、会话、记忆）；在交互模式下，访问外部路径、凭据文件（`auth.json` 及其旁边的旧凭据文件）或系统临时目录根路径会提示用户确认；在非交互模式（`-p`）或子智能体任务中，外部访问会被拒绝并给出覆盖提示。
- **敏感环境变量清理。** 模型运行的命令（bash、后台会话、监视器及 eval 内核）看不到疑似密钥的变量，例如 `GH_TOKEN`、`*_TOKEN`、`*_API_KEY`、`*_SECRET`、`*_AUTH`、`DATABASE_URL`，因此仅靠 `GH_TOKEN` 登录的 `gh` 在其中处于未登录状态。可在 `settings.json` 中用 `"bashEnvPassthrough": ["GH_TOKEN"]` 放行指定变量，或用 `"bashEnvScrub": false` 关闭清理。若设置无法加载，bash、后台和监视器命令会被拒绝执行。
- **可选 bash 沙箱。** 支持在 Linux（`bwrap`）和 macOS（`sandbox-exec`）上为 Shell 命令启用操作系统级写隔离保护；在 `settings.json` 中配置 `"bashSandbox": "auto"` 或 `"bashSandbox": "required"`（默认 `"off"`）。沙箱覆盖 bash、后台会话和监视器，不覆盖 eval 内核和 `!` 命令。Windows 没有沙箱，因此 `"required"` 会拒绝所有命令。
- **桌面控制需手动开启。** 只有在会话中运行 `/computer on` 之后，模型才能操作本机桌面。
- **其他文件编码。** `read` 和 `edit` 支持 UTF-16（带 BOM）和 CP949 文件，并保留原编码。CP949 是根据字节猜测的；在 CP949 文件中搜索韩文不起作用。
- **第一方仿冒提供商风险确认。** 仿冒第一方客户端身份的提供商（如使用 Claude 订阅 OAuth 令牌的 `anthropic`、`anthropic-subscription`、`chatgpt-subscription`、`github-copilot`、`kimi-coding`、`devin`、`cursor`）在记录明确风险确认前会被阻止请求。可在交互模式下通过 `/login <provider>` 确认，或使用 `mhc auth consent <provider>` 命令记录确认。
- **多账号轮换风险确认。** 遇速率限制时的多账号自动轮换默认关闭，仅使用主账号；需执行 `mhc auth consent <provider> --rotation` 显式确认后方可开启轮换。
- **会话历史保留配置。** 默认永久保留会话。可在 `settings.json` 中设置 `"sessionRetentionDays": N`（1–36500），启动时自动清理闲置超过 N 天的 `*.jsonl` 会话。*注意：* 由于 OmO 不会获取 mhc 的 `.jsonl.lock` 伴生锁，若启用了会话清理，仅在 OmO 中打开且闲置超过 N 天的会话可能会被清理。

### 从早期 mhc / OmO 升级

若您从 mhc 早期版本或 OmO 升级，并希望恢复原有的宽松或上游默认行为，可配置相应设置：

| 行为 | 之前 / OmO 默认值 | mhc 安全默认值 | 恢复之前行为的方法 |
| --- | --- | --- | --- |
| Shell 环境变量 | 继承进程全部环境变量 | 过滤包含密钥特征的环境变量 | `settings.json` 中设置 `"bashEnvScrub": false` 或指定 `"bashEnvPassthrough": ["NAME"]` |
| 使用遥测 | 默认开启 | 默认关闭（`off`） | `~/.omo/omo.jsonc` 中设置 `"telemetry": { "enabled": true }` 或 `settings.json` 中设置 `"enableInstallTelemetry": true` |
| GeoIP 地理位置 | 上游默认开启 | 强制永久关闭（`$geoip_disable: true`） | 不可开启（隐私保障） |
| 人物画像记忆 | 默认记录第三方画像 | 默认关闭（`people.enabled: false`） | `~/.omo/omo.jsonc` 中设置 `"memory": { "people": { "enabled": true } }` |
| 订阅提供商登录 | 允许直接使用 | 须先记录风险确认 | 执行 `mhc auth consent <provider> --yes` 或在终端中执行 `/login <provider>` |
| 多账号轮换 | 遇限速自动多账号轮换 | 默认关闭轮换，仅使用主账号 | 执行 `mhc auth consent <provider> --rotation --yes` |
| Bash 操作系统沙箱 | 无沙箱限制 | 默认关闭（`"off"`，支持按需开启） | 默认 `"bashSandbox": "off"` 与上游一致 |
| 会话保留清理 | 永久保留 | 永久保留（支持按需开启） | 默认（未设置 `sessionRetentionDays`）保留全部历史会话 |

## 安装

预构建发布平台：**Linux x86_64**、**macOS Apple Silicon (`aarch64`)** 与 **Windows x86_64**（Intel macOS 或 Linux ARM64 等其他平台请[从源码构建](#从源码构建)）。

每个发布包均附带 SHA-256 校验和（`.sha256`）并经过 [minisign](https://jedisct1.github.io/minisign/) 签名（`.minisig`）。安装脚本在检测到 `PATH` 中的 `minisign` 时会自动校验签名与内置公钥（`mhc-release.pub`）。

```bash
curl -fsSL https://raw.githubusercontent.com/Indosaram/mhc/main/install.sh | sh
```

安装到 `~/.local/share/mhc`，并把 `mhc` 链接到 `~/.local/bin`；再次运行同一命令即可升级。指定版本：`MHC_VERSION=v2026.12.03.1`。

Windows x86_64（PowerShell），安装到 `%LOCALAPPDATA%\mhc` 并加入用户 PATH：

```powershell
irm https://raw.githubusercontent.com/Indosaram/mhc/main/install.ps1 | iex
```

请在 Windows Terminal 或 PowerShell 中启动 `mhc`。在 Git Bash 窗口中请使用 `winpty mhc`（见 [Git Bash on Windows](docs/cli.md#git-bash-on-windows)）。

## 更新与升级

mhc 支持原生自更新，自动下载完整自包含发布包，校验 SHA256 校验和及 minisign 签名，原子替换时完整保留用户配置与会话数据（`~/.omo/agent`）：

```bash
mhc update           # 检查并升级至最新发布版本
mhc update --force   # 校验最新发布版本并修复已安装的副本（绝不降级）
mhc update --all     # 顺序更新已安装的资源包及 mhc 原生程序
```

- **会话安全与回滚**：正在运行的会话继续使用其启动时的版本，新会话使用新版本；新版本未通过检查时自动原子回滚至原有版本。
- **自动更新**：交互终端每次启动时以及运行期间每隔几分钟在后台检查新版本，发现新版本即自动安装（仅限已签名的发布包），不阻塞界面加载与输入。在 `~/.omo/agent/settings.json` 中设置 `"autoUpdate": false` 可改为仅显示 "Update Available" 提示。
- **修复**：重新运行安装脚本可修复损坏的安装或缺失的 `mhc`；请先关闭所有 mhc 会话。
- **macOS 权限**：mhc 需要单独授予“完全磁盘访问权限”，见 [macOS privacy permissions](docs/configuration.md#macos-privacy-permissions)。

## 快速开始

```bash
export ANTHROPIC_API_KEY=...    # 或 OPENAI_API_KEY、GEMINI_API_KEY 等（也可在 mhc 内用 /login）
cd your-project
mhc
```

```bash
mhc "介绍一下这个仓库的结构"        # 带着提示词启动
mhc -p "列出 src/ 下所有 .rs 文件"   # 执行一次后退出
mhc --model sonnet:high            # 选择模型和思考强度
mhc --continue                     # 继续上一次会话
```

更多：[CLI 参考](docs/cli.md) · [配置](docs/configuration.md) · `mhc --help`

## 从源码构建

需要 Rust 1.95（由 `rust-toolchain.toml` 自动选择）、`protoc` 和 [Bun](https://bun.sh)。

使用 ast-grep 工具还需要外部 `ast-grep` 程序。预期行为是在默认 OmO 配置的会话开始时异步自动配置；若未成功，请手动安装：macOS / Linux（有 Homebrew）用 `brew install ast-grep`；Windows 用 `scoop install main/ast-grep`、`winget install ast-grep.ast-grep` 或 `choco install ast-grep`；各平台也可用 `npm install --global @ast-grep/cli` 或 `cargo install ast-grep --locked`。将程序加入 `PATH`，或通过 `OMO_AST_GREP_SG_PATH` 指定可执行文件路径。

```bash
git clone https://github.com/Indosaram/mhc.git && cd mhc
cargo build --release -p maho-cli
./target/release/mhc
```

如需构建与发布包相同的自包含目录（含技能和辅助程序），参见 `tools/package-native.mjs` 和 [docs/release.md](docs/release.md)。

## 项目状态与贡献

mhc 仍在积极开发中，与上游的一致性尚未全部完成。上游版本固定在 [PINS.md](PINS.md)，覆盖情况见 [docs/parity.md](docs/parity.md)，安全与隐私差异见 [docs/divergences.md](docs/divergences.md)。提交改动前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)，安全问题请通过 [SECURITY.md](SECURITY.md) 私下报告，其他问题请提交到 [issues](https://github.com/Indosaram/mhc/issues)。

## 安全

安全策略及漏洞报告流程见 [SECURITY.md](SECURITY.md)。

## 许可证

本仓库采用 **MIT**（[LICENSES/MIT.txt](LICENSES/MIT.txt)）。

- 核心引擎、内置组件、扩展、桌面端及 vendor crates 衍生自 [senpi](https://github.com/code-yeongyu/senpi)（MIT）及 [PINS.md](PINS.md) 所列的其他 MIT 许可项目，并结合洁净室（clean-room）MIT 实现（[docs/cleanroom/](docs/cleanroom/)）与 MIT 许可技能集（[assets/omo-latest/MIT-SKILLS.md](assets/omo-latest/MIT-SKILLS.md)）。

第三方组件的许可与声明见 [LICENSE](LICENSE) 与 [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md)。
