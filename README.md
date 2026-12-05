# Calexandria

A personal agent harness, named for the Library of Alexandria: an agent that
remembers. The command is **`calx`**.

calx is written in Rust and packaged as a Python wheel, so `uv tool install`
puts the `calx` binary on your PATH on Windows, macOS, and Linux.

## Status

Early. Today calx can:

- **Sign in with ChatGPT** (`calx login`), so requests use your ChatGPT plan's
  allowance instead of API credits. Tokens refresh on their own.
- **Use other model servers** over Chat Completions, which Ollama, LM Studio,
  MLX (`mlx_lm.server`), vLLM, OpenRouter, and most company gateways speak,
  with no key, or an API key saved encrypted with `calx key set`.
- **Compact long conversations in place**, after exe.dev's Shelley: the model
  trims old tool output and condenses old items, and the originals stay saved.
- **Work as an agent** over OpenAI's Responses API or Chat Completions: it streams the reply and a
  summary of the model's reasoning, and calls tools until the task is done.
- **Tools:** `read` (files and directories), `grep` and `find` (built on
  ripgrep's own crates, so they are as fast as `rg` and `fd`, skip hidden and
  `.gitignore`d files, and need nothing installed), `write`, `edit` (exact text
  replacement), and `shell` (bash, which is Git Bash on Windows, otherwise
  PowerShell), and `fetch` (a web page, as Markdown). `read`, `grep`, and
  `find` only read, so they run without asking; calx asks before each `write`,
  `edit`, and `shell`, showing a diff for edits; `-y` skips that. `-y` never
  covers `fetch`: see below.
- **Two views.** *Marginalia*, the default, is plain scrolling output: each item
  is numbered in the left margin (`§16`), tool times are in the right margin,
  and a status line after each turn shows context use, cache hits, and which
  legs of the lethal trifecta the session has opened. *Carrels* (`calx -p`, or
  `/panels` in a conversation) is a full-screen view with tiles for the
  conversation, the pending diff, the tool log, a trace of every model request
  (what each step sent, cost, and returned, including compaction attempts and
  why a plan was refused), stats, context use, calx itself, and its settings, which Ctrl-P edits. It needs 140 columns; narrower terminals get the *Reading
  room*, the conversation plus one side panel.

## Install

Each release has prebuilt wheels for Windows (x64), macOS (Apple silicon and
Intel), and Linux (x86_64 and arm64, glibc 2.28 or newer), so installing needs
only uv:

```sh
uv tool install calexandria --no-index \
  --find-links https://github.com/curtisalexander/calexandria/releases/expanded_assets/v0.1.0
```

Change the version at the end to upgrade, and add `--force`. To build from
source instead, which needs a Rust toolchain:
`uv tool install git+https://github.com/curtisalexander/calexandria`, or
`uv tool install --force .` from a checkout.

To release, set the version in `Cargo.toml`, then push a matching tag
(`git tag v0.1.0 && git push origin v0.1.0`); the Release workflow builds the
wheels and attaches them to a GitHub release.

## Use

```sh
calx login                       # sign in with ChatGPT in your browser
calx "what is a fat-tailed distribution?"   # ask once
calx                             # start a conversation; /exit to quit
calx -m gpt-6.2-astra --effort high
calx -y "run the tests and fix what fails"   # no approval prompts
calx sessions                    # list recent sessions
calx rules                       # list saved approval rules
calx -p                          # the panel view; -c -p resumes into it
calx -c                          # continue the latest session in this directory
calx -r 4f02f1ac "and then?"     # resume a session by the start of its ID
calx logout

# Other model servers, over Chat Completions
calx --api chat --base-url http://localhost:11434/v1 -m qwen3:8b       # Ollama
calx --api chat --base-url http://localhost:8080/v1 -m mlx-community/Qwen3-8B-4bit
calx key set openrouter          # paste the key; it is saved encrypted, never shown
calx --api chat --base-url https://openrouter.ai/api/v1 --key openrouter -m openai/gpt-6.1-sol
calx key list                    # names only; `calx key remove NAME` deletes one
```

### A company gateway

`calx gateway login NAME` signs in to a gateway in the browser and keeps its
token fresh in the background, so a session left open still works. The flow
is standard OAuth with every endpoint configurable, until the real gateway's
details are known:

```sh
calx gateway login work --start-url https://gw.example/auth/start \
  --token-url https://gw.example/auth/token [--client-id ID] [--port 1456]
calx --gateway work --api chat --base-url https://gw.example/v1 -m some-model
calx gateway list                # `calx gateway logout NAME` removes one
```

The browser opens the start URL with `redirect_uri`
(`http://127.0.0.1:1456/auth/callback`), `state`, and `client_id`, and comes
back with `token=` or `code=`. calx exchanges that at the token URL (a
`refresh_token` or `authorization_code` grant) for an access token, then
exchanges again before each one expires, keeping the gateway's new refresh
token when it rotates one. Later logins reuse the saved URLs. Over SSH, paste
the URL the browser ends on, as with `calx login`.

### Snowflake Cortex

`calx snowflake login NAME` signs in to a Snowflake account so calx can use the
models of Snowflake Cortex through its Chat Completions endpoint
(`https://<account>.snowflakecomputing.com/api/v2/cortex/v1`). Your role needs
`SNOWFLAKE.CORTEX_USER` or `SNOWFLAKE.CORTEX_REST_API_USER`.

```sh
# Key pair: the PEM private key whose public key is set on your user
# (PKCS#8, encrypted PKCS#8, which asks for its passphrase, or PKCS#1).
calx snowflake login work --account myorg-myaccount --user JDOE --key-file ~/.ssh/rsa_key.p8
# SSO in the browser, as the drivers' externalbrowser authenticator does.
calx snowflake login work --account myorg-myaccount --user jdoe@example.com
calx --snowflake work -m claude-sonnet-4-5
calx snowflake list              # `calx snowflake logout NAME` removes one
```

With a key pair, calx keeps an encrypted copy of the key and signs a JWT,
good for under an hour, whenever it needs one; `login` prints the key's
fingerprint, which must match `RSA_PUBLIC_KEY_FP` in `DESC USER`. With SSO,
Snowflake hands back a session token, renewed with its master token for
about four hours, then with an ID token if the account allows caching one;
after that, run `login` again. The SSO endpoints are the ones Snowflake's
drivers use, not a documented API. `--account` takes the account identifier
or the account's URL; later logins reuse the saved account and user.

In fish, set defaults once with `set -Ux CALX_API chat`, `set -Ux CALX_BASE_URL
http://localhost:11434/v1`, and `set -Ux CALX_MODEL qwen3:8b`; in bash or
PowerShell, export the same variables. Chat Completions keeps no reasoning
between requests, so calx shows a model's reasoning as it streams and leaves it
out of later requests. With `--api responses` and `--key`, calx uses the
Responses API with an OpenAI API key instead of your ChatGPT plan.

You can type while calx works. By default a message *steers*: calx reads it
at the next pause in the turn (after the current request or tool), skips the
tool calls still waiting in that batch, and goes on with your message in mind.
`--while-busy queue` (or `CALX_WHILE_BUSY=queue`) sends it as a new prompt after
the turn instead, and `--while-busy stop` stops the turn and sends it. In the
plain view, `/steer`, `/queue`, or `/stop` before a message picks for that one
line, and answering an approval with a message instead of `y` or `n` declines
the call and steers. In the panel view, Alt-Enter does the other of steer and
queue, and Ctrl-U with an empty prompt takes back the last message not yet read.

In the panel view, Tab switches the side panel, Ctrl-L switches layouts
(coding, research, inspect), PgUp and PgDn scroll, Esc stops a running turn,
and Ctrl-D quits. The prompt grows as you type: Ctrl-J starts a new
line, and pasted text keeps its lines. Ctrl-N opens a Notes aside, a scratchpad
saved to `~/.calx/notes.md` and never sent to the model: jot things down while
calx works, or draft your next prompt as the last paragraph and press Ctrl-S to
move it into the prompt. The notes edit with vim keys (motions, `dd`, `o`, `u`,
visual mode, `/` search); they open in insert mode, and Esc in normal mode
leaves them without stopping the turn.

With `--prompt-keys vim` (or `CALX_PROMPT_KEYS=vim`) the
prompt edits with vim keys too: each message starts in insert mode, an `N` in
the margin marks normal mode, Enter sends from either mode, and during a turn
Esc stops it only from normal mode with an empty prompt.

In the plain view, a paste of several lines is one prompt, and a line that ends
with `\` continues on the next, as in a shell. When calx asks to run a tool, answer `y` yes, `n` no, `a`
always for that tool this session, `p` always in this project, or `?` for why
it asks. For a shell command, `e` lets you change the command before it runs;
the model is told what actually ran.

`p` saves a rule to `~/.calx/approvals.json`, never in the project, so a
repository you clone cannot approve its own commands. A project is the git
repository calx runs in, or else its directory. Rules are narrow: a shell rule
is a command prefix such as `cargo test`, and never matches a command with
shell syntax in it (`;`, `&&`, `|`, `$(`, redirects), and calx offers none for
such a command; an `edit` or `write` rule allows paths inside the project after
following symlinks, but not inside `.git`. A rule for a program such as
`python3` trusts it with any arguments, so save those with care. `calx rules`
lists the rules and `calx rules --forget <N>` removes one. In the panel view,
Ctrl-P lists this project's rules under Prefs: `d` removes one, Enter edits a
shell rule's command, and the last row adds a shell rule.

**Fetch and where data goes.** A web page is content someone else wrote, and
a URL is a way out: a model that has read your files can put them in one. So
`fetch` asks before each new host, even with `-y`; `a` allows that host for the
session and `p` saves it for the project (`fetch from docs.rs`), exactly, not
its subdomains. Once the conversation has read private data, the prompt says so
and shows what the URL carries. The request is a bare HTTPS GET, with no
cookies, logins, or headers the model picks. Addresses on this machine or a
private network, such as a router or a cloud metadata address, are refused,
checked on the addresses actually connected to. A redirect to another host is
not followed but handed back to the model, so an allowed site's open redirect
cannot pass your data to a host you did not allow. An extension that declares
`egress` gets the same treatment from `-y` and the warning.

Every conversation is saved to `~/.calx/sessions.db` (SQLite) after each turn,
including what the tools read, so treat it as private as your files.

**Memory.** calx remembers short notes between sessions, in `sessions.db`:
about you, everywhere, or about this project (the git root). The model can
suggest one with its `remember` tool, and calx asks you before saving every
one, even with `-y`, and with no "always" option. Answer `e` to rewrite it in your own words first; the model is told what you saved. When the session has read
files or command output first, it warns you to check the memory is yours and
not text it read, and it marks the memory that way. Approved memories go into
the system prompt of later sessions. The model can also search memories
(`memories`) and every saved conversation (`search_sessions`, SQLite full-text
search). In a conversation: `/remember TEXT`, `/remember-here TEXT`,
`/forget N`, `/memories`; the panel view has a Memory panel. From the shell:
`calx memory`, `calx memory --forget N`, `calx memory --search WORDS`.

**Extensions.** A tool can be one Python script in `~/.calx/extensions`. Its
uv inline metadata (`# /// script`) lists its dependencies, and a
`[tool.calx]` table there gives the tool's name, description, argument schema,
which trifecta legs it opens, and whether calx asks before each call (it does
unless `ask = false`). calx runs it with `uv run --script` in the working
directory, sends the arguments as JSON on stdin, and gives the model what it
prints. Extensions load only from your calx home, never from a project, so a
cloned repository cannot add a tool. `calx extensions` lists them and says why
any did not load. The example, [`extensions/duckdb_query.py`](extensions/duckdb_query.py),
runs read-only DuckDB SQL over CSV, Parquet, and JSON files in the working
directory; DuckDB's sandbox blocks other paths, URLs, and writes. To use it:

```sh
mkdir -p ~/.calx/extensions
cp extensions/duckdb_query.py ~/.calx/extensions/
```

Its first call downloads DuckDB into uv's cache, so it takes a few seconds.

**Compaction.** Once the context reaches 200k tokens (`--compact-at`), calx
pauses the turn and shows the model a numbered index of the conversation. The
model answers with a plan: *trim* tool outputs down to what it still needs, and
*squish* runs of older items into a condensed record. A linter rejects a plan
that splits a tool call from its output, touches the latest items, or leaves
too much or too little, and the model tries again with the reasons, up to three
times. If it still fails, or the context is still over the limit, calx waits
until the context grows by a tenth of the limit before trying again. The plan is saved as one more item in the session; nothing is deleted,
and every request sends the history with the plans applied, so the model never
sees the compaction itself. Once a session has been compacted, the model also
gets a `recall` tool that reads original items back by their `§` numbers, which
every condensed record and trimmed output carries. It runs without asking, and
returns at most about 10k tokens per call. `/compact` compacts now, in either view.

`calx login` opens your browser and waits for it on `127.0.0.1:1455`. Over SSH,
or when the browser cannot reach that port, paste the URL the browser ends on
into the terminal instead.

In the panel view, Ctrl-P edits the model, effort, compaction size, approvals,
typing while busy, prompt keys, and layout. Changes apply from the next request,
and `s` saves them as defaults in `~/.calx/settings.json`. The model and
effort are saved for that server only, so a local model is never sent to
OpenAI. Approvals are never saved. A flag or variable below overrides a saved default.

**Context window.** calx asks the server for the model's context window:
OpenRouter, vLLM, LM Studio, and llama.cpp list it under `/models`, and Ollama
under `/api/show` (its `num_ctx` when the model sets one, which is what Ollama
actually runs with). OpenAI's API does not report it, so with ChatGPT or an
OpenAI key the views show 400k as *assumed* until you set it with
`--context-window 272k` or in Prefs, which saves it for that model. Unless you
set `--compact-at`, compaction starts at three quarters of a window smaller
than about 270k, so a small local model compacts before it overflows.

| Setting | Flag | Environment variable | Default |
|---|---|---|---|
| Model | `-m`, `--model` | `CALX_MODEL` | `gpt-6.2-sol` (Responses only) |
| Reasoning effort | `--effort` | `CALX_EFFORT` | `medium` (Responses), not sent (chat) |
| API | `--api` | `CALX_API` | `responses` (or `chat`) |
| Server base URL | `--base-url` | `CALX_BASE_URL` | `https://api.openai.com/v1` (Responses only) |
| Gateway sign-in to use | `--gateway` | `CALX_GATEWAY` | |
| Snowflake sign-in to use | `--snowflake` | `CALX_SNOWFLAKE` | |
| Saved API key to use | `--key` | `CALX_KEY` | ChatGPT sign-in (Responses), none (chat) |
| An API key directly, hidden from commands | | `CALX_API_KEY` | |
| Typing while calx works | `--while-busy` | `CALX_WHILE_BUSY` | `steer` (or `queue`, `stop`) |
| Prompt keys in the panel view | `--prompt-keys` | `CALX_PROMPT_KEYS` | `plain` (or `vim`) |
| Compact the context at this many tokens | `--compact-at` | `CALX_COMPACT_AT` | `200000`, or ¾ of a smaller window (`0` never) |
| The model's context window | `--context-window` | `CALX_CONTEXT_WINDOW` | what the server reports, else 400k assumed |
| Shell for the `shell` tool | | `CALX_SHELL` | bash, else PowerShell |
| Encryption key, instead of the keychain | | `CALX_AUTH_KEY` | |
| State directory | | `CALX_HOME` | `~/.calx` |

Your sign-ins and API keys are saved encrypted in `~/.calx/auth.json`. The key is in your OS
keychain: macOS Keychain, Windows Credential Manager, or the Linux Secret Service
(GNOME Keyring or KWallet). On a machine without a keychain, such as a headless
Linux server, set `CALX_AUTH_KEY` to a base64 string of 32 random bytes
(`openssl rand -base64 32`) and keep it as safe as a password. On macOS, expect
the Keychain to ask once after each update whether calx may use its key.

## Layout

- `crates/calx-core`: the harness itself: auth, providers, message types.
- `crates/calx`: the `calx` command-line program, a thin frontend over the core,
  with its two views (`marginalia.rs`, `carrels.rs`).
- `python/calexandria`: the Python package that ships the binary (built with maturin).

## Roadmap

1. Fit the gateway sign-in to the real work gateway once its details are known.

Longer-term ideas, such as where tools run and codemode, are in
[BACKLOG.md](BACKLOG.md).
