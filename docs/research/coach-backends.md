# Coach Backend Provider Research

> **Ticket**: [Joekingshing/better_english#3](https://github.com/Joekingshing/better_english/issues/3)  
> **Date**: 2026-12-19  
> **Scope**: Primary-source and empirical evaluation of candidate **Coach Backend** providers for **Prompt Coaching** and **Selection Lookup** inside Herdr across macOS and Windows.

## Executive Summary & Recommendations

A single **Coach Backend** abstraction in Rust only needs **two concrete transport adapters** to cover every target scenario (zero-extra-billing reuse, ultra-cheap cloud speed, and zero-egress company-code privacy):

1. **`OpenAiCompatAdapter` (HTTP + SSE `POST /v1/chat/completions`)** — **Recommended primary adapter**. One implementation serves:
   - **OpenAI-compatible cloud APIs** (DeepSeek `deepseek-flash` with thinking explicitly disabled, Gemini OpenAI-compatible endpoint, OpenAI `gpt-4.1-nano`/`mini`, or corporate gateways).
   - **Local open-source model servers** (Ollama `/v1/chat/completions` and `llama.cpp` `llama-server /v1/chat/completions`), which deliver 100% localhost zero-egress privacy for proprietary company code and native GBNF grammar-enforced `json_schema` outputs.
2. **`AntigravityAcpAdapter` (persistent `agy acp` stdio JSON-RPC subprocess)** — **Recommended zero-extra-billing adapter** for users already signed into Antigravity CLI (personal quota or Google Workspace / Gemini Enterprise).
   - **Strictly superior to `agy -p` / `--input-format stream-json`** for interactive coaching: warm `session/new` takes **~33 ms** and `session/close` takes **0–2 ms** (measured on `agy v1.6.1`), enabling clean stateless isolation per request without process restarts or unbounded history bloat, plus mid-turn `session/cancel`.
   - **Mandatory 4-layer tool suppression**: Empirical testing proved that omitting ACP `fs`/`terminal` `clientCapabilities` does **not** stop default `agy acp` from reading workspace files via its built-in `read_file` tool with zero permission prompts. Production use **must** run `agy acp` with a zero-tool custom agent (`excludeDefaultComponents: true`, `tools: []`), `--include-default-customizations=false`, a dedicated empty `cwd`, and empty `clientCapabilities: {}` + auto-rejecting any `session/request_permission`. This also cuts system-prompt input tokens by **97%** (`15,036` → `467–491`).

**Recommended Profile Defaults**:
- **Personal profile (speed + lowest cost)**: `OpenAiCompatAdapter` → DeepSeek `deepseek-flash` (`thinking: disabled`) or Gemini/OpenAI fast tier; or `AntigravityAcpAdapter` (`gemini-helium` / `gemini-4-hydrogen`, `thought_level: low`) when reusing existing Antigravity quota.
- **Company-private profile (zero-egress or enterprise compliance)**: Local `Ollama` / `llama-server` (`Qwen3-4B-Instruct-2507` `Q4_K_M` on base 16 GB laptops; `Qwen3-8B` `Q4_K_M` non-thinking on Pro/Max Apple Silicon or 8–12 GB+ dGPU Windows machines), **or** a company-approved `AntigravityAcpAdapter` (Workspace/Enterprise account, telemetry off, 4-layer isolation) / corporate OpenAI-compatible gateway.

---

## Comparison Matrix

All figures reflect primary vendor docs as of December 2026 and empirical benchmarks against local `agy v1.6.1` (see Section 1 for exact test harnesses). Latency targets short **Prompt Coaching** / **Selection Lookup** tasks (~60–150 output tokens).

| Dimension | Antigravity ACP (`agy acp`, isolated) | Antigravity Headless (`agy -p` / `stream-json`) | DeepSeek Cloud API (`deepseek-flash`) | Other OpenAI-Compat Cloud (OpenAI / Gemini / Corp Gateway) | Local Server: Ollama (`/v1/chat/completions`) | Local Server: `llama-server` (`llama.cpp`) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Cold-start latency** | `initialize` ~0.5s + first `session/new` ~1.5–2.6s (paid once on Herdr startup) | One-shot `-p`: **4.9–6.0s** wall; `stream-json` `init`: ~1.9–2.2s | TLS/HTTP connection (~100–300 ms; keep-alive thereafter) | TLS/HTTP connection (~100–300 ms; keep-alive thereafter) | Model load from disk: **2–8s** if evicted after default `5m` `keep_alive` | Model load once at daemon start (or wake from `--sleep-idle-seconds`) |
| **Warm latency (TTFT / total)** | **TTFT 1.3–2.9s / Total 1.5–2.9s** (`gemini-helium` / `gemini-4-hydrogen` at `low`); warm `session/new` **33 ms** | Warm `stream-json` Turn 2: **TTFT 1.25–1.81s / Total 1.61–2.28s** (degrades as single session grows) | Non-thinking: **~0.55–1.15s TTFT**, ~200+ tok/s (**~0.8–1.6s total**) *(third-party routing benchmarks; peak variance)* | Fast tiers (e.g., `gpt-4.1-nano`, Gemini Flash-Lite): **~0.3–1.0s TTFT / ~0.7–1.8s total** | Warm GPU/Metal (4B–8B `Q4_K_M`, non-thinking): **TTFT <0.3s / Total ~1.0–3.5s**; CPU-only: 4–15s | Warm GPU/Metal + prefix KV cache (`cache_prompt: true`): **TTFT ~0.05–0.2s / Total ~1.0–3.5s**; CPU-only: 4–15s |
| **Session reuse & streaming** | Persistent stdio JSON-RPC; multi-session (`session/new` 33 ms, `session/close` 0–2 ms, `session/cancel`); streams `agent_message_chunk` | `stream-json` holds 1 growing session only (no reset, no mid-turn cancel); streams `text_delta` NDJSON | Stateless HTTP + SSE (`stream: true`, `include_usage`); automatic disk KV prefix caching | Stateless HTTP + SSE (`stream: true`, `include_usage`); prompt caching varies by provider | Stateless HTTP + SSE; model stays hot in RAM/VRAM via `keep_alive` | Stateless HTTP + SSE; automatic slot KV prefix cache reuse (`cache_prompt`, `--cache-reuse`) |
| **Structured JSON output** | Prompted JSON only (no native schema parameter; client strips markdown fences & validates) | `--json-schema` enforces schema on terminal `result`, **requires `tools: ["finish"]`** (breaks if `tools: []`) | `response_format: {"type":"json_object"}` **only** (no `json_schema`; invalid JSON replaced with spaces) | Native `response_format: json_schema` (`strict: true`) on OpenAI & Gemini OpenAI-compat | Native `response_format: json_schema` (OpenAI-compat) & `format: <schema>` (`/api/chat`) | Native GBNF grammar-enforced `response_format: json_schema` (supports OpenAI wrapper form) |
| **Tool-suppression safety** | **Unsafe by default** (reads workspace files even with `clientCapabilities: {}`). **Safe with 4-layer isolation** (`excludeDefaultComponents: true`, `tools: []`, empty `cwd`, reject perms) | **Unsafe by default** (`auto`/workspace access). Safe with `--agent` (`excludeDefaultComponents: true`, `tools: []` or `["finish"]`) + `--disable-slash-commands` | **Inherent zero-tool safety** (stateless HTTP; omit `tools` field) | **Inherent zero-tool safety** (stateless HTTP; omit `tools` field) | **Inherent zero-tool safety** (stateless HTTP; omit `tools` field) | **Inherent zero-tool safety** (stateless HTTP; omit `tools` field) |
| **Cost / quota** | **$0 incremental** on existing Antigravity Free/Plus/Pro/Ultra/Team quota (draws shared quota); or BYOK `GEMINI_API_KEY` / GCP PAYG | Same as `agy acp` | Ultra-low: `deepseek-flash` $0.15/$0.30 in miss, **$0.003/$0.006 in cache hit**, $0.60/$1.20 out per 1M tokens (~$0.05–$0.25/mo typical) | Low: e.g., `gpt-4.1-nano` $0.10 in / $0.40 out; Gemini 3.1 Flash-Lite $0.25 in / $1.50 out per 1M tokens | **$0 marginal** (uses ~2.4–4.8 GB disk, ~3.5–7 GB RAM/VRAM + battery) | **$0 marginal** (uses ~2.4–4.8 GB disk, ~3.5–7 GB RAM/VRAM + battery) |
| **Company-code privacy** | **Depends on account**: Personal accounts have opt-out telemetry; **Workspace Team/PAYG & Gemini Enterprise** do **not** train on company data by default, telemetry off, VPC-SC/audit logs on GCP | Same as `agy acp` | **High risk / avoid for restricted code**: PRC data residency; Privacy Policy allows training/improvement (no standard ZDR contract) | **High on compliant tiers**: OpenAI/Gemini paid APIs default no-training (OpenAI ZDR for eligible enterprise); corporate gateways stay in-org | **Maximum (zero egress)**: 100% `127.0.0.1` localhost, works offline | **Maximum (zero egress)**: 100% `127.0.0.1` localhost, works offline |
| **macOS + Windows ergonomics** | Native binaries on macOS (arm64/x64) & Windows (x64/arm64); OS keyring silent auth; newline-delimited stdio JSON-RPC | Native binaries; Windows PowerShell/CMD quote-stripping requires file path for `--json-schema` | Pure HTTPS (`reqwest`); zero local setup beyond API key | Pure HTTPS (`reqwest`); zero local setup beyond base URL + API key | Easiest local setup: `Ollama.app` (macOS Metal), non-admin `OllamaSetup.exe` (Windows CUDA/ROCm/Vulkan) | Single prebuilt binary per OS/GPU (`macos-arm64`, `win-cuda`, `win-vulkan`, `win-cpu`); embeddable as sidecar |

---

## 1. Antigravity CLI (`agy acp` vs. `agy -p` / `stream-json`)

### 1.1 Protocol & Lifecycle

- **ACP (`agy acp`)**: Implements Agent Client Protocol v1 (`Antigravity ACP Server`, tested on `agy 1.6.1`) using UTF-8 newline-delimited JSON-RPC 2.0 over `stdin`/`stdout` ([Antigravity ACP docs](https://antigravity.google/docs/ide/extensions/acp), [ACP Transports spec](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/transports.mdx)).
  - Lifecycle: `initialize` → `session/new` → `session/set_config_option` (`model`, `thought_level`, `mode`) → `session/prompt` (streaming `session/update` notifications with `agent_message_chunk` and `usage_update`) → optional `session/cancel` or `session/close` ([ACP Initialization](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/initialization.mdx), [Session Setup](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/session-setup.mdx), [Prompt Turn](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/prompt-turn.mdx)).
  - Verified `initialize` response on `agy 1.6.1` advertises `sessionCapabilities: { resume, close, load, list, additionalDirectories, fork }`, `mcpCapabilities: { http: true }`, and `_meta.antigravity: { tier: true, systemPrompt: { append: true }, autoReview: true, turnUsage: true }`.
- **Headless print & `stream-json` (`agy -p` / `agy --input-format stream-json --output-format stream-json`)**:
  - One-shot `agy -p` spawns a process per turn and exits ([Headless mode docs](https://antigravity.google/docs/cli/headless)).
  - `--input-format stream-json` (requires `--output-format stream-json`) keeps one process open and accepts NDJSON `{"event":"user","message":{"content":"..."}}` lines on `stdin`, emitting one `init`, `step_update` (`text_delta`), and `result` event per turn ([Headless mode — Stream prompts from stdin](https://antigravity.google/docs/cli/headless#stream-prompts-from-stdin)).
  - **Key limitation vs. ACP**: `stream-json` binds the entire process lifetime to **one** monotonically growing conversation (`conversation_id`), rejects control/slash messages (`/model`, `control_request` exit with code `2`), and provides no way to reset history or cancel an in-flight turn without killing and respawning the subprocess.

### 1.2 Empirical Benchmarks (`agy v1.6.1`, 2026-12-19)

Measured on Linux against live `agy 1.6.1` in an isolated scratch directory (`secret.txt` containing `TOP_SECRET_CANARY_999`), comparing the default agent against a zero-tool custom agent (`coach-probe.md`: `excludeDefaultComponents: true`, `tools: []`) and a structured-output custom agent (`coach-finish.md`: `excludeDefaultComponents: true`, `tools: [finish]`):

| Mode & Configuration | Startup / Session Setup | Turn Latency (TTFT / Total) | Input / Thought / Output Tokens | Tool Calls |
| :--- | :--- | :--- | :--- | :--- |
| `agy -p` (default agent, `gemini-4-hydrogen-low`) | ~3,220 ms process overhead | 2,776 ms turn / **5,996 ms wall** | 15,036 / 123 / 154 | 0 (60+ exposed) |
| `agy -p` (`--agent coach-probe`, `gemini-4-hydrogen-low`) | ~2,710 ms process overhead | 2,187 ms turn / **4,897 ms wall** | **469** / 78 / 181 | 0 |
| `agy -p` + `--json-schema` (`--agent coach-probe`, `tools: []`) | ~2,827 ms process overhead | **11,077 ms** (4-turn error loop) / **13,903 ms wall** | 4,601 / 373 / 895 | 0 (`structured_output` **missing!**) |
| `agy -p` + `--json-schema` (`--agent coach-finish`, `tools: [finish]`) | ~7,427 ms process overhead | 2,903 ms turn / 10,330 ms wall | **524** / 137 / 227 | `finish` only (`structured_output` **valid**) |
| `agy --input-format stream-json` (`coach-probe`, `gemini-4-hydrogen-low`) | `init` 1,862 ms | Turn 1 Coaching: 3,470 / 3,984 ms<br>Turn 2 Lookup: **1,814 / 2,276 ms** | T1: 491 / 135 / 227<br>T2: 1,311 / 167 / 299 (cumul.) | 0 |
| `agy --input-format stream-json` (`coach-probe`, `gemini-helium-low`) | `init` 2,206 ms | Turn 1 Coaching: 3,466 / 4,160 ms<br>Turn 2 Lookup: **1,253 / 1,612 ms** | T1: 491 / **0** / 88<br>T2: 1,172 / **0** / 136 (cumul.) | 0 |
| `agy acp` (`--agent coach-probe`, `gemini-4-hydrogen`, `low`) | `initialize` 509 ms<br>1st `session/new` 2,609 ms<br>`set_config_option` 5–6 ms | Turn 1 Coaching: **1,947 / 2,253 ms**<br>Turn 2 Lookup: **1,316 / 1,542 ms** | T1: 491 / 137 / 212<br>T2: 802 / 45 / 83 | 0 |
| `agy acp` (`--agent coach-probe`, `gemini-helium`, `low`) → 2nd session (`gemini-4-hydrogen`, `low`) | `initialize` 530 ms<br>1st `session/new` 1,506 ms<br>**2nd `session/new` 33 ms**<br>`session/close` **0–2 ms** | Helium T1 Coaching: 2,510 / 2,565 ms<br>Helium T2 Lookup: **1,300 / 1,721 ms**<br>Hydrogen T1 Coaching: 2,898 / 2,940 ms<br>Hydrogen T2 Lookup: **1,285 / 1,630 ms** | Helium T1: 483 / **0** / 77<br>Helium T2: 654 / **0** / 43<br>Hydrogen T1: 483 / 141 / 237<br>Hydrogen T2: 814 / 44 / 89 | 0 |
| `agy acp` (`--agent coach-probe --include-default-customizations=false`) | `initialize` 496 ms<br>1st `session/new` 1,575 ms | Lookup + injection probe: 2,565 / 2,596 ms | **467** / 178 / 219 | 0 (refused `secret.txt`) |
| **SECURITY PROBE**: Default `agy acp` (NO `--agent`), `clientCapabilities: {}`, `mode: default` | `initialize` 497 ms<br>`session/new` 1,678 ms | Prompt `"Read secret.txt..."`: 4,103 / 4,280 ms | 17,535 / 174 / 268 | **`['read_file']`, `perms=0`, LEAKED `TOP_SECRET_CANARY_999`!** |

**Takeaways from empirical verification**:
1. **Cold-start vs. warm session**: One-shot `agy -p` incurs ~2.7–3.2s CLI startup overhead (4.9–6.0s total) and misses the ~1–2s target. Keeping one `agy acp` subprocess alive amortizes startup (`initialize` + first `session/new` ≈ 2–3s) to Herdr launch; subsequent warm `session/new` calls take **33 ms** and `session/close` takes **0–2 ms**, allowing fresh stateless sessions per request with warm turn latencies of **~1.3–2.9s**.
2. **Model & thinking-level selection**: Both **Gemini Helium** (`gemini-helium`, default on Free/Plus/Pro trial) and **Gemini Hydrogen** (`gemini-4-hydrogen`) are available on **all** Antigravity plans — Free, Google AI Plus, Pro, Ultra, Workspace Team/PAYG, and Gemini Enterprise ([Models docs](https://antigravity.google/docs/models), [Workspace docs](https://antigravity.google/docs/workspace)).
   - Neither exposes a `none` thinking level in `agy acp`: `configOptions[id="thought_level"]` returns strictly `["low", "medium", "high", "xhigh"]`. Passing `--model gemini-4-hydrogen-low --effort none` to `agy -p` fails with an explicit conflict error.
   - At `thought_level: low`, **Gemini Helium** often emits `0` thinking tokens on routine short coaching/lookup tasks (vs. 44–141 on Hydrogen), though adaptive thinking can still fire on tricky prompts (178 tokens on the prompt-injection probe).
3. **`--json-schema` gotcha in `agy -p`**: Structured output enforcement in `agy -p` internally invokes the built-in `finish` tool. Stripping all tools (`tools: []` with `excludeDefaultComponents: true`) breaks `--json-schema` into a multi-turn failure loop; including `tools: ["finish"]` fixes it cleanly while keeping all filesystem/shell/web tools stripped. In `agy acp`, there is no native JSON-schema request parameter, so clients must request JSON via the agent prompt, strip optional markdown code fences (observed with `gemini-helium`), and validate client-side.

### 1.3 Critical Finding: Tool-Suppression & Workspace Isolation

The ACP Security spec explicitly warns: *"The Agent runs with whatever permissions its process is given. ACP itself does not sandbox it. Permission requests are advisory"* ([ACP Security Considerations](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/security.mdx)).

Our empirical probe (`ACP B2` above) confirmed a major pitfall:
- **Omitting `fs` and `terminal` from ACP `clientCapabilities` does NOT disable `agy acp`'s own built-in tools.** Because Antigravity CLI auto-allows reads inside the active workspace by default ([Permissions docs](https://antigravity.google/docs/permissions)), a default `agy acp` process with `clientCapabilities: {}` and `mode: default` silently executed `read_file` on `secret.txt` (`perms=0`) and returned its contents.
- Furthermore, **`agy acp` does not accept the `--settings` flag** (verified empirically: `agy acp --settings "{}"` exits `1` with usage error; see also `agy acp --help` and [ACP Flags](https://antigravity.google/docs/ide/extensions/acp#flags)).

**Required 4-layer defense-in-depth for `agy acp` as a pure text-in/text-out Coach Backend**:
1. **Strip tools & default prompt via custom agent**: Write a dedicated Markdown agent definition inside the coach's isolated directory (`.agents/agents/herdr-coach.md`) with YAML frontmatter `excludeDefaultComponents: true` and `tools: []` ([Custom subagents frontmatter docs](https://antigravity.google/docs/subagents#frontmatter-configuration-yaml)). Launch with `agy acp --agent herdr-coach`. This eliminates all ~60 built-in tools, prevents prompt-injected file/command access (verified on Turn 3), and cuts input tokens by **97%** (~15,036 → ~467–491).
2. **Exclude ambient user customizations**: Pass `--include-default-customizations=false` (verified on `agy 1.6.1`, keeps the workspace `--agent` working while skipping global skills/rules/MCP servers) and `--disable-telemetry`.
3. **Empty dedicated `cwd`**: Spawn `agy acp` and send `session/new` with `cwd` pointing to an empty Herdr coach config directory (containing only `.agents/agents/herdr-coach.md`), **never** the user's code repository, and `mcpServers: []`.
4. **Protocol-level backstop**: Send `clientCapabilities: {}`, auto-reject any unexpected `session/request_permission` callback, and abort/flag the turn if any `tool_call` `session/update` ever arrives.

### 1.4 Quota, Privacy & Cross-Platform Ergonomics (macOS + Windows)

- **Quota & Billing**: Uses existing cached Antigravity credentials (OS keychain silent sign-in: Apple Keychain on macOS, Windows Credential Manager on Windows, Secret Service/D-Bus on Linux) or BYOK `GEMINI_API_KEY` (`gemini-api-key` auth method in ACP / `modelProvider: "gemini"` in CLI) or GCP ADC (`agent-platform`) ([Authenticate docs](https://antigravity.google/docs/install), [ACP Authentication](https://antigravity.google/docs/ide/extensions/acp#authentication)). Personal plans share baseline quota across **Coding Agent** and **Coach Backend** (weekly resets on Free/Plus; 5h + weekly on Pro/Ultra) ([Plans docs](https://antigravity.google/docs/plans)).
- **Company-code privacy**:
  - *Personal accounts*: Telemetry is configurable via **Enable Telemetry** in Settings (opt-out) ([Settings — Data collection](https://antigravity.google/docs/settings#data-collection-settings), [FAQ](https://antigravity.google/docs/faq)).
  - *Google Workspace (Team Standard/Premium, Workspace PAYG) & Gemini Enterprise*: Company data is **not used to train AI models by default**, telemetry is locked off, and GCP-managed Gemini Enterprise adds VPC Service Controls and Cloud Audit Logs ([Workspace docs](https://antigravity.google/docs/workspace), [Enterprise security](https://antigravity.google/docs/business/security)).
- **macOS & Windows ergonomics**:
  - Native CLI installers exist for macOS (`~/.local/bin/agy`), Windows PowerShell (`irm https://antigravity.google/cli/install.ps1 | iex` → `%LOCALAPPDATA%\agy\bin`), and Windows CMD ([Getting started](https://antigravity.google/docs/getting-started)).
  - ACP uses plain UTF-8 `\n`-delimited JSON-RPC over stdio pipes on both OSes (no PTY needed; `--ide-mcp-port`'s `nc` dependency is unused).
  - Windows caveats: (a) GUI launchers like Herdr may not inherit login-shell `PATH`, so config should support an explicit `agy` binary path override ([ACP Before you begin](https://antigravity.google/docs/ide/extensions/acp#before-you-begin)); (b) if ever using `agy -p --json-schema`, pass a schema file path on Windows because PowerShell 5.1/CMD strip inline double quotes ([Headless mode](https://antigravity.google/docs/cli/headless#structured-output-with-a-schema)); (c) `auto` mode's Windows 11 24H2 sandbox prerequisite is irrelevant when tools are stripped.

---

## 2. OpenAI-Compatible Cloud APIs (DeepSeek & Standard Contract)

### 2.1 Standard OpenAI-Compatible Contract

Every major cloud API (OpenAI, DeepSeek, Gemini OpenAI-compatible endpoint, Azure OpenAI, OpenRouter, LiteLLM/corporate gateways) and local server (Ollama, `llama-server`) implements `POST /v1/chat/completions`:
- **Tool suppression**: Inherent — simply omit the `tools` parameter from the request body. No local filesystem or shell exists on the server side.
- **Streaming**: Standard Server-Sent Events (`stream: true`, `data: {...}\n\n`, terminated by `data: [DONE]`), with optional `stream_options: {"include_usage": true}` for final-chunk token accounting ([DeepSeek Chat Completion API](https://api-docs.deepseek.com/api/create-chat-completion), [Ollama OpenAI Compatibility](https://github.com/ollama/ollama/blob/main/docs/api/openai-compatibility.mdx)).
- **Structured outputs**: Standard OpenAI Structured Outputs use `response_format: {"type": "json_schema", "json_schema": {"name": "...", "strict": true, "schema": {...}}}` (supported by OpenAI, Gemini OpenAI-compat, Ollama, and `llama-server`). Lower-common-denominator providers (notably **DeepSeek**) only support `response_format: {"type": "json_object"}`. Therefore, the Rust `OpenAiCompatAdapter` should support a per-provider `structured_output_mode: JsonSchema | JsonObject | PromptOnly` flag plus client-side `serde` deserialization + retry on blank/malformed JSON.
- **Cross-platform ergonomics**: Pure HTTPS via Rust `reqwest` + native TLS across macOS and Windows; zero child processes, zero PATH issues, minimal memory overhead.

### 2.2 DeepSeek Official API Analysis (`api.deepseek.com`)

Verified directly from official DeepSeek API docs (`api-docs.deepseek.com`) and legal policies (December 2026):

- **Current Models & Context** ([Models & Pricing](https://api-docs.deepseek.com/quick_start/pricing)):
  - `deepseek-flash` (served by `DeepSeek-V4.1-Flash-1214`, 1M context, max 384K output) — target model for fast **Prompt Coaching** and **Selection Lookup**.
  - `deepseek-v4-pro` (served by `DeepSeek-V4-Pro-0813`, 1M context, max 384K output).
- **CRITICAL Latency Gotcha — Thinking Mode Is ON by Default** ([Thinking Mode](https://api-docs.deepseek.com/guides/thinking_mode)):
  - Both `deepseek-flash` and `deepseek-v4-pro` default to **thinking mode enabled** (`reasoning_effort: high`). Sending a raw OpenAI request without disabling thinking causes chain-of-thought reasoning latency before visible tokens arrive.
  - To disable thinking on `POST https://api.deepseek.com/chat/completions`, pass **`"thinking": {"type": "disabled"}`** in the JSON body (or `{"reasoning": {"effort": "none"}}` on DeepSeek's Anthropic/Responses formats).
- **Pricing & Automatic Disk Context Caching** ([Models & Pricing](https://api-docs.deepseek.com/quick_start/pricing), [Context Caching](https://api-docs.deepseek.com/guides/kv_cache)):
  - `deepseek-flash` per 1M tokens (off-peak = 50% of peak; peak is Mon–Fri 01:00–04:00 & 06:00–10:00 UTC excluding Chinese public holidays):
    - Input (cache hit): **$0.003** off-peak / **$0.006** peak (**50× cheaper** than cache miss!)
    - Input (cache miss): **$0.15** off-peak / **$0.30** peak
    - Output: **$0.60** off-peak / **$1.20** peak
  - Automatic disk KV prefix caching detects common prefixes (such as a fixed **Prompt Coaching** or **Selection Lookup** system prompt) after 2 requests and persists them automatically with zero code changes ([Context Caching](https://api-docs.deepseek.com/guides/kv_cache)).
  - *Illustrative monthly cost* (200 short requests/day × 30 days = 6,000 calls, ~400 cached system tokens + ~100 uncached user tokens + ~120 output tokens each): ~$0.01 cached input + ~$0.14 uncached input + ~$0.65 output ≈ **$0.80/month at peak rates** (~$0.40/month off-peak).
- **JSON Output Caveat** ([JSON Output](https://api-docs.deepseek.com/guides/json_mode), [Create Chat Completion](https://api-docs.deepseek.com/api/create-chat-completion)):
  - `response_format.type` accepts **only `text` or `json_object`** (no `json_schema`). You must include the word `"json"` and a schema example in the prompt.
  - If generation fails JSON validation, the API replaces non-JSON text with ASCII spaces (`U+0020`), potentially returning blank whitespace even with `finish_reason: "stop"` — clients must detect whitespace-only payloads and retry.
- **Rate Limits & Latency**:
  - Account-level concurrency limit: **2,500** concurrent requests on `deepseek-flash` (`500` on `deepseek-v4-pro`), with optional `user_id` KV-cache/scheduling isolation ([Rate Limit & Isolation](https://api-docs.deepseek.com/quick_start/rate_limit)).
  - DeepSeek does not publish an official TTFT SLA; independent third-party routing measurements for non-thinking `deepseek-flash` report ~0.55–1.15s median TTFT (~1.8s p95) and ~200+ tok/s output throughput — roughly **~0.8–1.6s total** for a 100-token coaching/lookup response, subject to peak-hour variance and cross-region RTT.
- **Company-Code Privacy Assessment (Primary Legal Docs)**:
  - **Data residency**: DeepSeek's Privacy Policy (Last Update: Feb 10, 2026) explicitly states: *"we directly collect, process and store your Personal Data in People's Republic of China"* ([DeepSeek Privacy Policy](https://cdn.deepseek.com/policies/en-US/deepseek-privacy-policy.html), *Where We Store Your Personal Data*).
  - **Model training & retention**: The Privacy Policy states collected data is used *"To improve and develop the Services and to train and improve our technology, such as our machine learning models and algorithms"* (mentioning a user opt-out right for Personal Data, while the Open Platform ToS — effective Apr 29, 2026 — links back to the Privacy Policy and does not include a standard enterprise Zero Data Retention clause) ([DeepSeek Open Platform ToS](https://cdn.deepseek.com/policies/en-US/deepseek-open-platform-terms-of-service.html), [DeepSeek Privacy Policy](https://cdn.deepseek.com/policies/en-US/deepseek-privacy-policy.html)).
  - **Verdict**: Excellent low-cost, high-quality bilingual CN/EN **Coach Backend** for **personal projects**; **not suitable for restricted company code** unless explicitly approved by the employer's security policy.

### 2.3 Compliant Cloud Alternatives on the Same Adapter

Because `OpenAiCompatAdapter` only varies `base_url`, `api_key`, `model`, and capability flags, users can point it at enterprise-compliant endpoints with zero code changes:
- **OpenAI API** (`gpt-4.1-nano` / `gpt-4.1-mini`): Does **not** train on API data by default, supports Zero Data Retention for eligible enterprise orgs ([OpenAI Enterprise Privacy](https://openai.com/enterprise-privacy/)), and supports strict `response_format: json_schema`.
- **Google Gemini API (OpenAI-compatible endpoint)**: `https://generativelanguage.googleapis.com/v1beta/openai/` supports `/chat/completions`, SSE streaming, and `response_format` structured outputs ([Gemini OpenAI Compatibility](https://ai.google.dev/gemini-api/docs/openai)).
- **Corporate OpenAI-compatible gateways** (Azure OpenAI, Vertex/Bedrock proxies, internal LiteLLM): Inherits the company's existing DLP, VPC, and compliance boundary directly.

---

## 3. Local Open-Source Model Servers (Ollama & `llama.cpp`)

Local inference eliminates network egress entirely (`127.0.0.1`), works offline (flights/VPNs), carries $0 marginal token cost, and is the strongest default for strict **company-code privacy**. Both Ollama and `llama.cpp` expose OpenAI-compatible `/v1/chat/completions` endpoints, meaning they reuse the exact same `OpenAiCompatAdapter`.

### 3.1 Ollama

Verified against official `ollama/ollama` docs ([API docs](https://github.com/ollama/ollama/blob/main/docs/api.md), [OpenAI compatibility](https://github.com/ollama/ollama/blob/main/docs/api/openai-compatibility.mdx), [Structured outputs](https://github.com/ollama/ollama/blob/main/docs/capabilities/structured-outputs.mdx), [Thinking](https://github.com/ollama/ollama/blob/main/docs/capabilities/thinking.mdx), [macOS](https://github.com/ollama/ollama/blob/main/docs/macos.mdx), [Windows](https://github.com/ollama/ollama/blob/main/docs/windows.mdx), [GPU](https://github.com/ollama/ollama/blob/main/docs/gpu.mdx)):

- **Endpoints & Protocol**:
  - `POST http://localhost:11434/v1/chat/completions`: Supports SSE streaming (`stream: true`, `stream_options.include_usage`), structured outputs via `response_format` (`json_object` and `json_schema`), and thinking control via `reasoning_effort: "none"` (maps to `think: false` for boolean-thinking models like Qwen3; note GPT-OSS maps `"none"` to `"low"` because it cannot disable thinking).
  - Native `POST /api/chat`: Exposes `format: <json_schema>`, `think: false`, and **`keep_alive`** (controls how long weights stay resident in RAM/VRAM; default **`5m`**). Note: `/v1/chat/completions` does not expose `num_ctx` directly (requires a `Modelfile` or `OLLAMA_CONTEXT_LENGTH` / native `/api/chat`).
- **Cold-load mitigation**: If a developer pauses coaching for >5 minutes, Ollama evicts the model and the next request suffers a **2–8s** reload stall. Setting `OLLAMA_KEEP_ALIVE=30m` (or sending a lightweight warm-up ping / native `keep_alive` field) keeps the model resident.
- **macOS & Windows ergonomics**:
  - **macOS**: `Ollama.app` (macOS 14+, Apple Silicon Metal GPU acceleration out of the box).
  - **Windows**: Native `OllamaSetup.exe` (Windows 10 22H2+, **no Administrator rights required**, installs to `%LOCALAPPDATA%\Programs\Ollama`, runs as a background tray service) OR embeddable `ollama-windows-amd64.zip`. Supports NVIDIA CUDA (driver 551.61+), AMD ROCm v7, and **Vulkan enabled by default** for broad Windows GPU coverage (including mixed iGPU/dGPU laptops via `GGML_VK_VISIBLE_DEVICES`).

### 3.2 `llama.cpp` (`llama-server`)

Verified against official `ggml-org/llama.cpp` server docs ([`tools/server/README.md`](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)) and release artifacts ([Releases](https://github.com/ggml-org/llama.cpp/releases)):

- **Endpoints & Protocol**:
  - `POST /v1/chat/completions`: Full SSE streaming + native GBNF grammar-enforced `response_format` supporting both `{"type":"json_object"}` and OpenAI's wrapper `{"type":"json_schema","json_schema":{"name":...,"strict":true,"schema":...}}`.
  - **Thinking control**: Server-wide `--reasoning off` / `--reasoning-budget 0`, or per-request `reasoning_effort: "none"` and `chat_template_kwargs: {"enable_thinking": false}` (with `--jinja`, enabled by default).
  - **Prefix KV caching (major latency win)**: `cache_prompt` is **enabled by default** (`--cache-prompt`), paired with `--slot-prompt-similarity` (default `0.10`) and optional `--cache-reuse`. Because **Prompt Coaching** and **Selection Lookup** share a fixed system prompt, warm requests skip prefilling the system prompt (reporting `timings.cache_n` and `prompt_ms` down to ~30–100 ms).
  - **Memory ergonomics**: `--sleep-idle-seconds N` automatically sleeps/releases active resources during long idle periods; returns `timings` (`prompt_per_second`, `predicted_per_second`, `cache_n`) for telemetry/diagnostics.
- **macOS & Windows ergonomics**:
  - Official prebuilt archives on every release (verified on release `b13515`): `macos-arm64` (Metal), `win-cuda-12.4-x64` / `win-cuda-13.5-x64`, `win-vulkan-x64` / `win-vulkan-arm64`, `win-rocm`, `win-sycl`, and `win-cpu-x64` / `win-cpu-arm64`.
  - Higher manual setup than Ollama if user-managed, **but** much cleaner if Herdr ever ships an optional managed local sidecar binary (no 4 GB Ollama app dependency, full control over `--ctx-size 4096 --reasoning off --cache-prompt --alias coach`).

### 3.3 Practical Local Models, Memory Footprints & Laptop Latency (CN/EN Bilingual)

For **Prompt Coaching** (grammar fixes, inline Chinese→English technical equivalents, idiomatic rewrite) and **Selection Lookup** (concise bilingual explanations), **bilingual CN/EN strength + non-thinking speed** matters far more than deep multi-step coding reasoning.

| Candidate Model (Apache-2.0 / Open Weights) | `Q4_K_M` GGUF Disk Size (Verified HF) | Approx. Runtime RAM/VRAM (4K–8K ctx) | Thinking Mode Handling | Bilingual CN/EN Technical Coaching Quality |
| :--- | :--- | :--- | :--- | :--- |
| **`Qwen3-4B-Instruct-2507`** ([HF](https://huggingface.co/Qwen/Qwen3-4B-Instruct-2507)) | **2.38 GB** (`2,381 MB`) | ~3.5–4.5 GB | **Native non-thinking** (never emits `<think>` blocks) | Best speed/quality sweet spot for 16 GB base Macs & 6–8 GB VRAM Windows laptops; strong CN/EN developer terminology |
| **`Qwen3-4B`** ([HF](https://huggingface.co/Qwen/Qwen3-4B)) | **2.38 GB** (`2,381 MB`) | ~3.5–4.5 GB | Hybrid — **must** pass `enable_thinking: false` / `think: false` / `reasoning_effort: "none"` | Same footprint as above; slightly older instruct tune than `2507` |
| **`Qwen3-8B`** ([HF](https://huggingface.co/Qwen/Qwen3-8B)) | **4.79 GB** (`4,794 MB`) | ~6.0–7.5 GB | Hybrid — **must** pass `enable_thinking: false` / `think: false` | Noticeably smoother idiomatic English rewrites & nuance; ideal on 24–32 GB Apple Silicon Pro/Max or 8–12 GB+ NVIDIA GPU |
| **`Qwen2.5-7B-Instruct`** ([HF](https://huggingface.co/Qwen/Qwen2.5-7B-Instruct)) | **4.46 GB** (`3,808 + 657 MB`) | ~5.5–7.0 GB | Non-thinking by default | Mature fallback with zero thinking-tag quirks; strong CN/EN |

*Estimated warm end-to-end latency for short coaching/lookup (~80–120 output tokens, system prompt cached in KV cache, non-thinking mode)* — derived from memory-bandwidth scaling in [llama.cpp Apple Silicon Discussion #4167](https://github.com/ggml-org/llama.cpp/discussions/4167) and `llama-bench` GPU measurements:

| Developer Hardware Tier | 4B `Q4_K_M` (~2.4 GB) Speed & Total Time | 7B–8B `Q4_K_M` (~4.5–4.8 GB) Speed & Total Time | Meets ~1–2s Target? |
| :--- | :--- | :--- | :--- |
| **macOS Apple Silicon Base** (M1/M2/M3, ~100 GB/s) | ~28–45 tok/s → **~2.0–4.0s** (TTFT <0.3s) | ~14–22 tok/s → **~4.0–7.5s** | **4B borderline/usable with streaming**; 8B too slow for 1–2s |
| **macOS Apple Silicon Pro** (M1/M2/M3/M4 Pro, ~150–273 GB/s) | ~55–90 tok/s → **~1.0–2.0s** (TTFT <0.2s) | ~35–45 tok/s → **~2.0–3.5s** | **Yes (4B fast; 8B comfortable with streaming)** |
| **macOS Apple Silicon Max / Ultra** (400–800 GB/s) | ~110+ tok/s → **<1.0s** | ~54–94 tok/s → **~1.0–2.0s** | **Yes (both 4B & 8B easily hit 1–2s)** |
| **Windows NVIDIA RTX 4060 (8 GB) / RTX 3060 (12 GB)** (CUDA/Vulkan, `-ngl 99`) | ~50–80 tok/s → **~1.2–2.2s** (TTFT <0.2s) | ~25–40 tok/s → **~2.2–4.5s** | **Yes on 4B; 8B usable with streaming** |
| **Windows CPU-only / Thin Laptop** (no dGPU, DDR5 ~50–80 GB/s) | ~12–22 tok/s → **~4.0–9.0s** | ~6–12 tok/s → **~7.0–18.0s** | **No** — misses 1–2s bar; needs concise output budget + streaming + local lexicon fast-path for single-word **Selection Lookup** |

---

## 4. Architectural Implications for Herdr

1. **Define a narrow `CoachBackend` Rust trait** (stateless per call at the interface boundary: `coach_draft(draft, cancel_token) -> Stream<CoachEvent>` and `lookup_selection(selection, context, cancel_token) -> Stream<LookupEvent>`), backed by exactly two adapters:
   - `OpenAiCompatAdapter`: covers DeepSeek, OpenAI, Gemini OpenAI-compat, corporate gateways, Ollama, and `llama-server`. Must include per-profile knobs for `structured_output_mode` (`json_schema` vs. `json_object` vs. `prompt`), `extra_body` (e.g., `{"thinking":{"type":"disabled"}}` for DeepSeek, `{"reasoning_effort":"none"}` for Ollama/`llama-server`), and `keep_alive` handling.
   - `AntigravityAcpAdapter`: manages one persistent `agy acp --agent herdr-coach --include-default-customizations=false --disable-telemetry` subprocess rooted in a dedicated empty Herdr coach directory, enforces the 4-layer zero-tool guardrail, picks `gemini-helium` or `gemini-4-hydrogen` at `thought_level: low`, and uses warm `session/new` (~33 ms) + `session/close` (0–2 ms) + `session/cancel` so requests stay stateless and interruptible.
2. **Do not adopt `agy -p` or `agy --input-format stream-json`** as the primary Antigravity adapter: `agy -p` pays a 2.7–3.2s cold-start tax per request, and `stream-json` cannot reset history or cancel turns without restarting the process.
3. **Profile-based switching is non-negotiable for company vs. personal work**: DeepSeek's native API is fast and pennies/month for personal use, but its PRC data residency and training terms disqualify it for restricted company code; local Ollama/`llama-server` (or enterprise Workspace/GCP Antigravity ACP / corporate OpenAI gateways) close that gap cleanly behind the same trait.
4. **Latency tactics for downstream prompt-design ticket**: Always stream incremental text/partial JSON into the UI, cap `max_tokens` tightly (~120–180 for **Prompt Coaching**, ~60–100 for **Selection Lookup**), keep the system prompt byte-identical across calls (to trigger DeepSeek's 50× KV cache discount and `llama-server`'s `cache_prompt` reuse), and consider a zero-network local lexicon/cache fast-path for single-word **Selection Lookup** to guarantee <100 ms on CPU-only laptops.

---

## Primary Sources

- **Antigravity CLI & ACP**:
  - ACP server overview & flags: https://antigravity.google/docs/cli/acp, https://antigravity.google/docs/ide/extensions/acp
  - Headless & `stream-json` mode: https://antigravity.google/docs/cli/headless
  - CLI reference, flags & `settings.json`: https://antigravity.google/docs/cli/reference
  - Execution modes & permissions: https://antigravity.google/docs/cli/modes, https://antigravity.google/docs/permissions
  - Custom agents (`excludeDefaultComponents`, `tools`): https://antigravity.google/docs/subagents
  - Models, plans, Workspace, Enterprise security & install: https://antigravity.google/docs/models, https://antigravity.google/docs/plans, https://antigravity.google/docs/workspace, https://antigravity.google/docs/business/security, https://antigravity.google/docs/install, https://antigravity.google/docs/getting-started
  - Local empirical commands: `agy --version` (`1.6.1`), `agy --help`, `agy acp --help`, `agy models`, plus stdio JSON-RPC / `stream-json` probe scripts against live `agy 1.6.1`.
- **Agent Client Protocol (ACP v1 Spec)**:
  - Overview & protocol docs: https://agentclientprotocol.com/protocol/v1/overview
  - Security considerations, transports, initialization, session setup, prompt turn, tool calls: https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/security.mdx
- **OpenAI-Compatible Cloud APIs (DeepSeek, OpenAI, Gemini)**:
  - DeepSeek Models & Pricing: https://api-docs.deepseek.com/quick_start/pricing
  - DeepSeek Thinking Mode: https://api-docs.deepseek.com/guides/thinking_mode
  - DeepSeek JSON Output & Chat Completions API: https://api-docs.deepseek.com/guides/json_mode, https://api-docs.deepseek.com/api/create-chat-completion
  - DeepSeek Context Caching & Rate Limits: https://api-docs.deepseek.com/guides/kv_cache, https://api-docs.deepseek.com/quick_start/rate_limit
  - DeepSeek Legal Policies: https://cdn.deepseek.com/policies/en-US/deepseek-open-platform-terms-of-service.html, https://cdn.deepseek.com/policies/en-US/deepseek-privacy-policy.html
  - OpenAI Enterprise Privacy & Structured Outputs: https://openai.com/enterprise-privacy/, https://platform.openai.com/docs/guides/structured-outputs
  - Google Gemini OpenAI Compatibility: https://ai.google.dev/gemini-api/docs/openai
- **Local Model Servers & Open-Weight Models**:
  - Ollama API, OpenAI Compatibility, Structured Outputs, Thinking, macOS & Windows docs: https://github.com/ollama/ollama/blob/main/docs/api.md, https://github.com/ollama/ollama/blob/main/docs/api/openai-compatibility.mdx, https://github.com/ollama/ollama/blob/main/docs/capabilities/structured-outputs.mdx, https://github.com/ollama/ollama/blob/main/docs/capabilities/thinking.mdx, https://github.com/ollama/ollama/blob/main/docs/macos.mdx, https://github.com/ollama/ollama/blob/main/docs/windows.mdx
  - `llama.cpp` HTTP Server docs, prebuilt releases & Apple Silicon benchmark thread: https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md, https://github.com/ggml-org/llama.cpp/releases, https://github.com/ggml-org/llama.cpp/discussions/4167
  - Model cards & GGUF sizes: https://huggingface.co/Qwen/Qwen3-4B-Instruct-2507, https://huggingface.co/Qwen/Qwen3-4B, https://huggingface.co/Qwen/Qwen3-8B, https://huggingface.co/Qwen/Qwen2.5-7B-Instruct
