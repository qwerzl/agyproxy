# agyproxy

A tiny, fast, server-hostable **OpenAI-compatible API proxy** written in Rust that lets you use your own **Google Antigravity subscription** (Free, Google AI Pro, Google AI Ultra, or Gemini Enterprise) from any OpenAI-compatible tool, SDK, editor, or web UI.

Instead of spoofing internal headers or reverse-engineering OAuth secrets, `agyproxy` drives Google's official **`agy acp`** (Agent Client Protocol JSON-RPC 2.0 server) over persistent, multiplexed stdio workers:

- **Tiny Rust binary** (~2 MB stripped release build, minimal pure-Rust dependencies, low memory footprint).
- **Use your own subscription**: Supports personal Google AI subscriptions (Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen, Orchestrator, Claude Opus 5.5, Claude Sonnet 5.5), Gemini Enterprise, Application Default Credentials (`AGY_ADC_AUTH=true`), or `GEMINI_API_KEY`.
- **Zero cold-start per request**: Keeps warm `agy acp` worker(s) alive and multiplexes isolated ACP sessions (`session/new` -> `session/prompt` -> `session/close`) concurrently.
- **Locked-down by default for server hosting**: An isolated agent profile disables local tools (`tools: []`, `commandExecutionPolicy: off`, `--sandbox`). Only the authenticated, loopback client MCP bridge receives tool permissions; host file and command callbacks stay disabled.
- **Full OpenAI API workflow**:
  - `GET /v1/models` & `GET /v1/models/{model}` (live subscription catalog + family aliases)
  - `POST /v1/chat/completions` (`stream: true` SSE & `stream: false`, multi-turn history, `reasoning_effort`, `reasoning_content`, base64 `image_url` vision, `response_format` JSON mode, `tools` / `tool_calls` function calling, `stop`, `stream_options.include_usage`, and instant upstream turn cancellation on client disconnect)
  - `POST /v1/responses` (streaming & non-streaming, flat function definitions, function calls and tool-result continuation)
  - `GET /v1/usage` (live 5-hour & weekly subscription quota limits JSON)
  - `GET /health`
- **Built-in Dioxus SSR Usage Dashboard (`/ui`)**:
  - **Usage & Limits (`/ui`)**: Live **5-Hour Window** and **Weekly Window** quota bars & reset countdowns per model group (`Gemini Models`, `Claude and GPT models`), AI credits balance, proxy request/token counters, and recent request log.
  - **Models & Setup (`/ui/models`)**: Live subscription catalog, OpenAI alias resolver (`gpt-4o`, `gpt-4o-mini`, `o3`), and copy-ready connection config.
  - **API Keys (`/ui/keys`)**: Create named client keys, copy each new key once, and revoke keys without restarting. Only hashes are stored.
  - **API Key Gate (`/ui/login`)**: Protected by an `HttpOnly` session cookie whenever `AGYPROXY_API_KEY` is configured (can also be disabled with `--disable-ui`).

---

## Quick Start

### 1. Install Antigravity CLI (`agy`)

If `agy` is not already installed on your machine or Linux server:

```bash
curl -fsSL https://antigravity.google/cli/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
```

### 2. Build `agyproxy`

```bash
cargo build --release
# Binary is at ./target/release/agyproxy
```

### 3. Authenticate Your Subscription

On macOS or a remote SSH Linux server:

```bash
./target/release/agyproxy login
```

> Over SSH, `agy acp --login` prints a Google OAuth URL. Open it in your local browser, sign in with your Google account, and paste the verification code back into the SSH terminal.

Verify everything is ready:

```bash
./target/release/agyproxy doctor
./target/release/agyproxy usage
./target/release/agyproxy models
```

### 4. Start the Server

**Local machine:**

```bash
./target/release/agyproxy serve --bind 127.0.0.1:8080
```

**Remote server (protected with an API key):**

```bash
AGYPROXY_API_KEY="sk-my-secret-key" ./target/release/agyproxy serve --bind 0.0.0.0:8080
```

---

## Usage Examples

### `curl`

```bash
# List models on your subscription
curl http://127.0.0.1:8080/v1/models \
  -H "Authorization: Bearer sk-my-secret-key"

# Non-streaming chat completion
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer sk-my-secret-key" \
  -d '{
    "model": "gemini-4-carbon-high",
    "messages": [
      {"role": "system", "content": "Be concise."},
      {"role": "user", "content": "Explain Rust ownership in two sentences."}
    ]
  }'

# Streaming SSE with base model + reasoning_effort
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer sk-my-secret-key" \
  -d '{
    "model": "gemini-4-neon",
    "reasoning_effort": "high",
    "stream": true,
    "messages": [{"role": "user", "content": "Write a haiku about Rust."}]
  }'
```

### Python (`openai` SDK)

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8080/v1",
    api_key="sk-my-secret-key",  # any non-empty string if --api-key is unset locally
)

stream = client.chat.completions.create(
    model="claude-sonnet-5-5-high",
    messages=[{"role": "user", "content": "Compare epoll and io_uring briefly."}],
    stream=True,
)
for chunk in stream:
    if chunk.choices and chunk.choices[0].delta.content:
        print(chunk.choices[0].delta.content, end="", flush=True)
```

---

## Hosting on a Linux Server

### Option A: Docker Compose (Recommended for Headless Linux)

The final image uses Google's digest-pinned `distroless/cc-debian13` base, with
no shell, package manager, or download tools. Builds support Linux amd64 and arm64
and bundle the official Antigravity CLI 1.5.25 with verified release checksums.

`agy` stores OAuth tokens in the OS secret keyring. The included [`Dockerfile`](./Dockerfile) and native Rust [entrypoint](./deploy/docker-entrypoint.rs) configure a headless D-Bus session and unlocked `gnome-keyring`, persisted in `/data`:

```bash
# 1. Start the container
AGYPROXY_API_KEY="sk-your-strong-key" docker compose up -d --build

# 2. Authenticate once with your personal Google subscription (persists in volume)
docker compose exec -it agyproxy /usr/local/bin/docker-entrypoint agyproxy login

# 3. Restart or verify health
curl http://127.0.0.1:8080/health
```

The image targets the default API-only mode. Shell-based agent tools are unavailable.
To check the runtime and credential persistence without a Google sign-in:

```sh
docker build -t agyproxy:distroless .
docker build --target runtime-deps -t agyproxy:runtime-deps .
python3 tests/test_distroless_image.py agyproxy:distroless agyproxy:runtime-deps
```

### Option B: Bare-Metal Linux + `systemd`

1. Install `agy` and copy `target/release/agyproxy` to `/usr/local/bin/agyproxy`.
2. On headless Linux without a desktop keyring, ensure `dbus-user-session` and `gnome-keyring` are installed (or use `AGY_ADC_AUTH=true` for Google Cloud ADC).
3. Run `agyproxy login` once as your service user, then install [`deploy/agyproxy.service`](./deploy/agyproxy.service):

```bash
sudo cp deploy/agyproxy.service /etc/systemd/system/agyproxy.service
sudo systemctl daemon-reload
sudo systemctl enable --now agyproxy
```

---

## Multiple accounts and automatic failover

Use `--accounts-file /path/to/accounts.json` or `AGYPROXY_ACCOUNTS_FILE` to load
an ordered JSON array of accounts:

```json
[
  {"name": "primary", "agy_bin": "/usr/local/bin/agy-primary", "runtime_dir": "/var/lib/agyproxy/primary/workspace"},
  {"name": "secondary", "agy_bin": "/usr/local/bin/agy-secondary", "runtime_dir": "/var/lib/agyproxy/secondary/workspace"}
]
```

Each executable must invoke the official `agy` CLI with its own credentials.
On headless Linux, give each account a separate `HOME` **and private D-Bus/keyring
session**. A different workspace alone does not isolate Google sign-ins. Pass all
arguments through unchanged so ACP, `/usage`, and `/credits` use the same account.
The file contains executable paths and labels, never OAuth tokens. Restart the
proxy after changing the account list or signing in a previously offline account.
The NixOS deployment in `qwerzl/nixconfig` provisions these sessions and provides
`agyproxy-login primary` and `agyproxy-login secondary`.

Requests keep the exact requested model and try accounts in configured order.
With multiple accounts, an account is skipped when either reported 5-hour or
weekly quota for the model's pool is exhausted, quota cannot be checked, or the
account does not offer the model. Gemini and Claude/GPT pools route independently.
Quota is cached for 60 seconds and checked again after resets. An upstream quota
error also moves to the next account if no text or reasoning has been returned and local agent tools are disabled;
a partially emitted response is never replayed. A 60-second pool cooldown avoids
repeatedly retrying a quota error while Google's usage report catches up.
If all accounts are exhausted, clients receive a rate-limit error.

The dashboard and `/v1/usage` show each account's windows, errors, and last-used
models. Original top-level usage fields continue to describe the primary account.
Google's account-suspension responses return `antigravity_account_disabled`
instead of successful assistant text. That account remains unavailable until
the proxy restarts; the denied request is never replayed on another account.
To exclude an account persistently while retaining its dashboard entry, set
`"disabled_reason": "Provider suspension, awaiting appeal"` in its account entry.
Use only accounts you control and are authorized to use; Google's subscription
terms still apply to proxying and account rotation.

Development tests require Python 3 for the local fake CLI/ACP fixture. They do
not call Google or consume subscription quota.

For Responses, send the complete `input` history, including earlier response
`output` items and `function_call_output` items with their original `call_id`.
Client functions use a native MCP batch call while the original ACP prompt stays
open. Returning the client results completes that native call, so the CLI retains
real tool history and reasoning. Earlier tool events are never replayed as XML or
plain assistant/user messages. Large results remain available through a private
MCP reader. Small outputs are returned inline even when batched with large
ones, subject to the batch budget. Larger outputs carry bounded previews. The
reader accepts a literal search term or a UTF-8 byte offset.

A continuation may include new user messages alongside all pending tool results.
The live MCP batch returns those updates with the results. The proxy reuses a
session when its API key, model, instructions, function definitions, and history
match. When a session expires, the process restarts, or a client switches routes,
the proxy can start a fresh session from the complete history in the request.
It makes the ordered transcript and completed outputs available through the
session's private MCP reader. Recovery requires a matching result for each
historical call and does not execute those calls. Provider-private reasoning is
available only in the original live session.

Tool-call responses use per-generation counters in the CLI's local session database. OpenAI
usage reports the last model generation so internal MCP reads do not multiply
the context size seen by clients. Input includes cached tokens. The dashboard
counts all generations and reconciles them with the official ACP prompt totals.
When the CLI has no current generation record, the API uses the reconciled
usage since the preceding response. A missing reasoning breakdown is left unknown.
For an account wrapper that changes HOME, set `cli_home` in that account's
configuration to the wrapper's home directory.

Limits are 32 retained conversations, 32 MiB of tool results per conversation,
and 256 MiB of results across the process. Pending native turns use the global
concurrency allowance. `stop` sequences, `previous_response_id`, stored item
references, and OpenAI-hosted built-in tools are not supported for this path.

Each request logs a `Prepared conversation for ACP` summary with its response ID,
resolved model, tool-definition count, message/tool counts, unmatched tool-result
count, and incoming/prepared text sizes. These summaries contain no prompt text,
function arguments, file contents or API keys. Compare consecutive summaries to
check whether history reached the proxy. For native tool requests, use the
`Continuing native ACP conversation` entry to verify the same session ID and
the counts of retained events, new events, and pending calls. Native sessions
use the CLI's `--process-per-session` mode to isolate concurrent MCP state.

```sh
cargo build --locked
python3 tests/test_conversation_history.py target/debug/agyproxy
```

## API key management

Set `AGYPROXY_API_KEYS_FILE` to a writable JSON file, then open **API Keys** in
the portal. Create a named key for each app, copy the full key when it is created,
and revoke it when it is no longer needed. Creation and revocation take effect
without restarting the proxy. The list shows masked prefixes, creation dates,
and active or revoked status; full keys cannot be retrieved later.

```sh
AGYPROXY_API_KEY="your-existing-admin-key" \
AGYPROXY_API_KEYS_FILE="/var/lib/agyproxy/api-keys.json" \
agyproxy serve
```

The store keeps SHA-256 hashes of random 256-bit keys, uses atomic writes and
owner-only file permissions on Unix, and survives service restarts. Its parent
directory must already exist and be writable by the service user. Run one proxy
process per store file; it is not a shared database for multiple instances.

Managed keys authorize `Authorization: Bearer <key>` or `X-API-Key` on the API.
They cannot sign into the portal or manage other keys. Browser cookies do not
authorize the model API. Existing `AGYPROXY_API_KEY` keys remain active and are
managed through server configuration; they provide portal administration for
standalone installs. The NixOS deployment keeps portal access behind Kanidm and
stores managed keys in `/var/lib/agyproxy/api-keys.json`.

Revocation blocks new requests; requests already running can finish. To rotate
a key, create its replacement, update the app, then revoke the old key.

Run the HTTP security and restart checks with a local fake CLI:

```sh
cargo build --locked
python3 tests/test_key_management.py target/debug/agyproxy
```

## Configuration Reference

All flags have matching environment variables:

| Flag | Env Var | Default | Description |
| --- | --- | --- | --- |
| `-b, --bind` | `AGYPROXY_BIND` | `127.0.0.1:8080` | Listen `ip:port` |
| `--api-key` | `AGYPROXY_API_KEY` | _(unset)_ | Comma-separated Bearer key(s) required on `/v1/*` |
| `--api-keys-file` | `AGYPROXY_API_KEYS_FILE` | _(unset)_ | Persistent store for named API keys managed through `/ui/keys` |
| `--agy-bin` | `AGY_BIN` | `agy` | Path to the `agy` CLI executable |
| `--default-model` | `AGYPROXY_DEFAULT_MODEL` | _(subscription default)_ | Fallback model when `model` is omitted or an OpenAI alias (`gpt-4o`) is used |
| `--workers` | `AGYPROXY_WORKERS` | `1` | Number of persistent `agy acp` processes in the pool |
| `--max-concurrent` | `AGYPROXY_MAX_CONCURRENT` | `32` | Max simultaneous in-flight completions |
| `--request-timeout-secs` | `AGYPROXY_REQUEST_TIMEOUT_SECS` | `600` | Per-request timeout in seconds (`0` = unlimited) |
| `--strict-models` | `AGYPROXY_STRICT_MODELS` | `false` | Reject OpenAI alias names (`gpt-4o`, `gpt-4o-mini`, `o3`) instead of mapping them |
| `--include-reasoning` | `AGYPROXY_INCLUDE_REASONING` | `true` | Emit `reasoning_content` when thought chunks are streamed |
| `--enable-agent-tools` | `AGYPROXY_ENABLE_AGENT_TOOLS` | `false` | Opt in to local `agy` agent tools (keep `false` on servers) |
| `--max-body-mib` | `AGYPROXY_MAX_BODY_MIB` | `32` | Max HTTP JSON body size in MiB |
| `--disable-ui` | `AGYPROXY_DISABLE_UI` | `false` | Disable the built-in Dioxus SSR Web UI (`/ui`) |
