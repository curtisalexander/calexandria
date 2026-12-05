// These replace std's `print!` and `println!` in every module of this crate:
// they ignore write errors instead of panicking, so `calx sessions | head`
// ends quietly, and a closed stdout never stops a turn from being saved.
// They must come before the `mod` lines to be in scope there.
macro_rules! print {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout(), $($arg)*);
    }};
}
macro_rules! println {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

mod carrels;
mod editor;
mod marginalia;
mod notes;
mod palette;
mod settings;
mod status;

use std::io::BufRead;

use anyhow::{Context, Result};
use calx_core::agent::Agent;
use calx_core::approvals::Rules;
use calx_core::auth::{API_KEY_ENV, Auth, ChatGptAuth, CredentialStore, PendingLogin};
use calx_core::environment::{Environment, LocalEnvironment};
use calx_core::gateway::{DEFAULT_PORT, GatewayAuth, GatewayConfig, PendingGatewayLogin};
use calx_core::provider::{Api, Client, OPENAI_BASE_URL};
use calx_core::session::Sessions;
use calx_core::snowflake::{
    Method, PendingSsoLogin, SnowflakeAuth, SnowflakeCredential, read_private_key,
};
use calx_core::tools::Toolbox;
use clap::{Parser, Subcommand};
use marginalia::one_line;

const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = palette::ansi::BRICK;
const RESET: &str = "\x1b[0m";

/// Calexandria: a personal agent harness.
#[derive(Parser)]
#[command(name = "calx", version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Ask one question and exit. Without it, calx starts a conversation.
    prompt: Vec<String>,

    /// The model to use. Default with the Responses API: gpt-6.2-sol.
    #[arg(long, short, env = "CALX_MODEL")]
    model: Option<String>,

    /// Reasoning effort: none, low, medium, high, or xhigh. Default: medium
    /// with the Responses API; with Chat Completions, none is sent.
    #[arg(long, env = "CALX_EFFORT")]
    effort: Option<String>,

    /// The API the model server speaks: OpenAI's Responses API, or Chat
    /// Completions, which Ollama, MLX, vLLM, OpenRouter, and most gateways speak.
    #[arg(long, env = "CALX_API", value_enum, default_value_t = ApiArg::Responses)]
    api: ApiArg,

    /// The server's base URL, such as http://localhost:11434/v1 for Ollama.
    /// Default with the Responses API: https://api.openai.com/v1.
    #[arg(long, env = "CALX_BASE_URL")]
    base_url: Option<String>,

    /// Use the API key saved under this name (`calx key set NAME`) instead of
    /// the ChatGPT sign-in. Without it, Chat Completions sends no key.
    #[arg(
        long,
        env = "CALX_KEY",
        value_name = "NAME",
        conflicts_with = "gateway"
    )]
    key: Option<String>,

    /// Authenticate with the gateway sign-in saved under this name
    /// (`calx gateway login NAME`).
    #[arg(long, env = "CALX_GATEWAY", value_name = "NAME")]
    gateway: Option<String>,

    /// Use Snowflake Cortex with the sign-in saved under this name
    /// (`calx snowflake login NAME`). It speaks Chat Completions, at the
    /// account's Cortex URL unless --base-url says otherwise.
    #[arg(
        long,
        env = "CALX_SNOWFLAKE",
        value_name = "NAME",
        conflicts_with_all = ["key", "gateway"]
    )]
    snowflake: Option<String>,

    /// Run file edits and shell commands without asking first.
    #[arg(long, short = 'y')]
    yes: bool,

    /// Continue the most recent session in this directory.
    #[arg(long = "continue", short = 'c', conflicts_with = "resume")]
    continue_latest: bool,

    /// Resume a session by its ID, or the start of it; see `calx sessions`.
    #[arg(long, short = 'r', value_name = "ID")]
    resume: Option<String>,

    /// What a prompt sent while calx is working does: steer the running turn
    /// at its next pause, queue it for after the turn, or stop the turn and
    /// send it. Default: steer.
    #[arg(long, env = "CALX_WHILE_BUSY", value_enum)]
    while_busy: Option<status::Busy>,

    /// Keys for editing the prompt in the panel view: plain, or vim. Default: plain.
    #[arg(long, env = "CALX_PROMPT_KEYS", value_enum)]
    prompt_keys: Option<editor::Keys>,

    /// Compact the conversation once its context reaches this many tokens:
    /// the model trims old tool output and condenses old items, and the
    /// originals stay in the session. 0 turns it off; /compact does it now.
    /// Default: 200000.
    #[arg(long, env = "CALX_COMPACT_AT", value_name = "TOKENS")]
    compact_at: Option<u64>,

    /// The model's context window in tokens, such as 128k, when the server
    /// does not report it (OpenAI's API does not). Default: what the server
    /// reports, else 400k assumed.
    #[arg(long, env = "CALX_CONTEXT_WINDOW", value_name = "TOKENS", value_parser = settings::parse_window)]
    context_window: Option<u64>,

    /// Start in the panel view instead of plain scrolling output.
    #[arg(long, short = 'p', conflicts_with = "prompt")]
    panels: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ApiArg {
    Responses,
    Chat,
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Save an API key under NAME; it is read from the terminal, hidden, or from stdin.
    Set { name: String },
    /// List the names of saved keys.
    List,
    /// Remove a saved key.
    Remove { name: String },
}

#[derive(Subcommand)]
enum GatewayCommand {
    /// Sign in to a gateway in the browser. Later logins reuse its URLs.
    Login {
        name: String,
        /// Where the browser starts the sign-in.
        #[arg(long)]
        start_url: Option<String>,
        /// Where calx exchanges the sign-in for access tokens.
        #[arg(long)]
        token_url: Option<String>,
        /// The OAuth client ID, if the gateway wants one.
        #[arg(long)]
        client_id: Option<String>,
        /// The localhost port the browser comes back to (default 1456).
        #[arg(long)]
        port: Option<u16>,
    },
    /// List the gateways you are signed in to.
    List,
    /// Remove a gateway sign-in.
    Logout { name: String },
}

#[derive(Subcommand)]
enum SnowflakeCommand {
    /// Sign in to a Snowflake account: with --key-file, by key pair;
    /// without, by SSO in the browser. Later logins reuse its account and user.
    Login {
        name: String,
        /// The account identifier, such as myorg-myaccount, or the account's URL.
        #[arg(long)]
        account: Option<String>,
        /// Your Snowflake user name.
        #[arg(long)]
        user: Option<String>,
        /// The PEM private key whose public key is set on your Snowflake
        /// user. calx keeps an encrypted copy; it may be encrypted itself.
        #[arg(long, value_name = "PATH")]
        key_file: Option<std::path::PathBuf>,
    },
    /// List the Snowflake sign-ins.
    List,
    /// Remove a Snowflake sign-in.
    Logout { name: String },
}

#[derive(Subcommand)]
enum Command {
    /// Sign in with ChatGPT, so calx uses your ChatGPT plan.
    Login,
    /// Remove the saved ChatGPT sign-in.
    Logout,
    /// List recent sessions.
    Sessions,
    /// Save, list, or remove API keys, kept encrypted with a key in the OS keychain.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Sign in to a company model gateway; its token is refreshed in the background.
    #[command(subcommand)]
    Gateway(GatewayCommand),
    /// Sign in to Snowflake, to use the models of Snowflake Cortex.
    #[command(subcommand)]
    Snowflake(SnowflakeCommand),
    /// List what calx remembers, forget a memory, or search past sessions.
    Memory {
        /// Remove memory N, as numbered in the list.
        #[arg(long, value_name = "N", conflicts_with = "search")]
        forget: Option<i64>,
        /// Search every saved conversation for these words.
        #[arg(long, value_name = "WORDS")]
        search: Option<String>,
    },
    /// List the extensions in ~/.calx/extensions: tools written in Python.
    Extensions,
    /// List the approvals saved with `p` at an approval prompt.
    Rules {
        /// Remove rule N, as numbered in the list.
        #[arg(long, value_name = "N")]
        forget: Option<usize>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Login) => login().await,
        Some(Command::Logout) => logout(),
        Some(Command::Sessions) => list_sessions(),
        Some(Command::Key(command)) => key(command),
        Some(Command::Gateway(command)) => gateway(command).await,
        Some(Command::Snowflake(command)) => snowflake(command).await,
        Some(Command::Rules { forget }) => rules(forget),
        Some(Command::Extensions) => list_extensions(),
        Some(Command::Memory { forget, search }) => memory(forget, search),
        None => chat(&cli).await,
    }
}

async fn login() -> Result<()> {
    let pending = PendingLogin::start().await?;
    let code = browser_sign_in(
        "Sign in to ChatGPT",
        &pending.url,
        pending.wait_for_callback(),
        |line| pending.parse_pasted(line),
    )
    .await?;
    let credential = pending.finish(code).await?;
    let store = CredentialStore::open()?;
    store.save(Some(&credential))?;
    println!("Signed in. Saved to {}", store.path().display());
    Ok(())
}

/// Opens `url` in the browser and waits for the sign-in to come back, either
/// to the local callback server or as a URL the user pastes.
async fn browser_sign_in<T>(
    what: &str,
    url: &str,
    callback: impl std::future::Future<Output = Result<T>>,
    parse_pasted: impl Fn(&str) -> Result<T>,
) -> Result<T> {
    println!("{what} in your browser. If it does not open, visit:\n\n  {url}\n");
    let _ = open::that(url);
    println!(
        "If the browser cannot reach this machine (for example over SSH), paste the URL it ends on here:"
    );

    // Read stdin on a plain thread: a pending blocking read would otherwise keep
    // the async runtime from shutting down after a browser callback.
    let (tx, mut pasted) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if !line.trim().is_empty() && tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    tokio::pin!(callback);
    loop {
        tokio::select! {
            result = &mut callback => return result,
            Some(line) = pasted.recv() => match parse_pasted(&line) {
                Ok(grant) => return Ok(grant),
                Err(e) => eprintln!("{e}"),
            },
        }
    }
}

async fn gateway(command: GatewayCommand) -> Result<()> {
    let store = CredentialStore::open()?;
    match command {
        GatewayCommand::Login {
            name,
            start_url,
            token_url,
            client_id,
            port,
        } => {
            let saved = store.gateway(&name)?.map(|c| c.config);
            let config = match (start_url, token_url, saved) {
                (Some(start_url), Some(token_url), _) => GatewayConfig {
                    start_url,
                    token_url,
                    client_id,
                    port: port.unwrap_or(DEFAULT_PORT),
                },
                (None, None, Some(mut saved)) => {
                    saved.client_id = client_id.or(saved.client_id);
                    saved.port = port.unwrap_or(saved.port);
                    saved
                }
                (None, None, None) => {
                    anyhow::bail!("the first login to {name} needs --start-url and --token-url")
                }
                _ => anyhow::bail!("give both --start-url and --token-url, or neither"),
            };
            let pending = PendingGatewayLogin::start(config).await?;
            let grant = browser_sign_in(
                &format!("Sign in to {name}"),
                &pending.url,
                pending.wait_for_callback(),
                |line| pending.parse_pasted(line),
            )
            .await?;
            let credential = pending.finish(grant).await?;
            store.set_gateway(&name, Some(&credential))?;
            println!(
                "Signed in to {name}. Use it with `calx --gateway {name} --api chat --base-url <URL> -m <model>`."
            );
        }
        GatewayCommand::List => {
            let names = store.gateway_names()?;
            if names.is_empty() {
                println!(
                    "No gateways. Sign in to one with `calx gateway login NAME --start-url URL --token-url URL`."
                );
            }
            for name in names {
                let c = store.gateway(&name)?.context("listed but missing")?;
                println!("{name}  {DIM}{}{RESET}", c.config.start_url);
            }
        }
        GatewayCommand::Logout { name } => {
            anyhow::ensure!(store.gateway(&name)?.is_some(), "not signed in to {name}");
            store.set_gateway(&name, None)?;
            println!("Signed out of {name}.");
        }
    }
    Ok(())
}

async fn snowflake(command: SnowflakeCommand) -> Result<()> {
    let store = CredentialStore::open()?;
    match command {
        SnowflakeCommand::Login {
            name,
            account,
            user,
            key_file,
        } => {
            let saved = store.snowflake(&name)?;
            if let Some(Method::KeyPair { .. }) = saved.as_ref().map(|c| &c.method)
                && key_file.is_none()
            {
                anyhow::bail!(
                    "{name} signs in with a key pair; pass --key-file to replace the key, \
                     or run `calx snowflake logout {name}` first to switch to SSO"
                );
            }
            let (account, user) = match (account, user, saved) {
                (Some(account), Some(user), _) => (account, user),
                (account, user, Some(saved)) => {
                    (account.unwrap_or(saved.account), user.unwrap_or(saved.user))
                }
                _ => anyhow::bail!("the first login to {name} needs --account and --user"),
            };
            let credential = match key_file {
                Some(path) => {
                    let pem = std::fs::read_to_string(&path)
                        .with_context(|| format!("could not read {}", path.display()))?;
                    let key = read_private_key(&pem, || read_secret("Passphrase for the key: "))?;
                    SnowflakeCredential::key_pair(&account, &user, &key)
                }
                None => {
                    let pending = PendingSsoLogin::start(&account, &user).await?;
                    let token = browser_sign_in(
                        "Sign in to Snowflake",
                        &pending.url,
                        pending.wait_for_callback(),
                        |line| pending.parse_pasted(line),
                    )
                    .await?;
                    pending.finish(token).await?
                }
            };
            store.set_snowflake(&name, Some(&credential))?;
            println!(
                "Signed in to {name}: {} as {}, {}.",
                credential.server,
                credential.user,
                credential.describe()
            );
            if let Method::KeyPair { .. } = credential.method {
                println!(
                    "{DIM}Your Snowflake user's RSA_PUBLIC_KEY_FP (from DESC USER) must match that fingerprint.{RESET}"
                );
            }
            println!(
                "Use it with `calx --snowflake {name} -m <model>`, such as claude-sonnet-4-5."
            );
        }
        SnowflakeCommand::List => {
            let names = store.snowflake_names()?;
            if names.is_empty() {
                println!(
                    "No Snowflake sign-ins. Add one with `calx snowflake login NAME --account ACCOUNT --user USER`."
                );
            }
            for name in names {
                let c = store.snowflake(&name)?.context("listed but missing")?;
                println!(
                    "{name}  {DIM}{} as {}, {}{RESET}",
                    c.account,
                    c.user,
                    c.describe()
                );
            }
        }
        SnowflakeCommand::Logout { name } => {
            anyhow::ensure!(
                store.snowflake(&name)?.is_some(),
                "there is no Snowflake sign-in named {name}"
            );
            store.set_snowflake(&name, None)?;
            println!("Removed Snowflake sign-in {name}.");
        }
    }
    Ok(())
}

fn logout() -> Result<()> {
    let store = CredentialStore::open()?;
    store.save(None)?;
    println!("Signed out.");
    Ok(())
}

fn system_prompt(env: &dyn Environment, memories: Option<String>) -> String {
    let base = format!(
        "You are calx (Calexandria), Curtis Alexander's personal assistant, running in a terminal.\n\
         Be direct and concise. Format for a terminal: short paragraphs, plain lists, fenced code.\n\
         You can read, search, write, and edit files and run {} commands with your tools. Use \
         them to check facts about this machine instead of guessing. Search with grep and \
         find rather than the shell; they need no approval. Read a file before editing it.\n\
         Operating system: {}. Working directory: {}.",
        env.shell_name(),
        env.os(),
        env.working_dir()
    );
    match memories {
        Some(m) => format!("{base}\n\n{m}"),
        None => base,
    }
}

fn key(command: KeyCommand) -> Result<()> {
    let store = CredentialStore::open()?;
    match command {
        KeyCommand::Set { name } => {
            let key = read_secret(&format!("API key for {name}: "))?;
            anyhow::ensure!(!key.is_empty(), "no key given");
            store.set_api_key(&name, Some(&key))?;
            println!("Saved key {name}. Use it with `calx --key {name}`.");
        }
        KeyCommand::List => {
            let names = store.api_key_names()?;
            if names.is_empty() {
                println!("No saved keys. Add one with `calx key set NAME`.");
            }
            for name in names {
                println!("{name}");
            }
        }
        KeyCommand::Remove { name } => {
            anyhow::ensure!(
                store.api_key(&name)?.is_some(),
                "there is no key named {name}"
            );
            store.set_api_key(&name, None)?;
            println!("Removed key {name}.");
        }
    }
    Ok(())
}

/// Reads a line without showing it when stdin is a terminal.
fn read_secret(prompt: &str) -> Result<String> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim().to_string());
    }
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let mut text = String::new();
    let result = loop {
        match read() {
            Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => match k.code {
                KeyCode::Enter => break Ok(()),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    break Err(anyhow::anyhow!("cancelled"));
                }
                KeyCode::Char(c) => text.push(c),
                KeyCode::Backspace => {
                    text.pop();
                }
                _ => {}
            },
            Ok(Event::Paste(p)) => text.push_str(&p),
            Ok(_) => {}
            Err(e) => break Err(e.into()),
        }
    };
    crossterm::terminal::disable_raw_mode()?;
    eprintln!();
    result.map(|()| text.trim().to_string())
}

/// The model client the flags choose, with the model and effort from the
/// flags, else those saved for its server, and the server's settings key.
fn client(
    cli: &Cli,
    saved: &settings::Settings,
) -> Result<(Client, String, Option<String>, String)> {
    if let Some(name) = &cli.snowflake {
        let auth = SnowflakeAuth::load(name, CredentialStore::open()?)?;
        let base_url = cli
            .base_url
            .clone()
            .unwrap_or_else(|| auth.base_url.clone());
        return finish_client(cli, saved, Api::Chat, base_url, Auth::Snowflake(auth));
    }
    let api = match cli.api {
        ApiArg::Responses => Api::Responses,
        ApiArg::Chat => Api::Chat,
    };
    let base_url = match (&cli.base_url, api) {
        (Some(url), _) => url.clone(),
        (None, Api::Responses) => OPENAI_BASE_URL.to_string(),
        (None, Api::Chat) => anyhow::bail!(
            "Chat Completions needs --base-url (or CALX_BASE_URL), such as \
             http://localhost:11434/v1 for Ollama or http://localhost:8080/v1 for mlx_lm.server"
        ),
    };
    let auth = if let Ok(key) = std::env::var(API_KEY_ENV) {
        Auth::Key {
            name: API_KEY_ENV.into(),
            key,
        }
    } else if let Some(name) = &cli.gateway {
        Auth::Gateway(GatewayAuth::load(name, CredentialStore::open()?)?)
    } else if let Some(name) = &cli.key {
        let key = CredentialStore::open()?
            .api_key(name)?
            .with_context(|| format!("no key named {name}; save one with `calx key set {name}`"))?;
        Auth::Key {
            name: name.clone(),
            key,
        }
    } else if api == Api::Responses {
        Auth::ChatGpt(ChatGptAuth::load(CredentialStore::open()?)?)
    } else {
        Auth::None
    };
    finish_client(cli, saved, api, base_url, auth)
}

/// The client for a chosen server, with the model and effort from the flags,
/// else those saved for that server.
fn finish_client(
    cli: &Cli,
    saved: &settings::Settings,
    api: Api,
    base_url: String,
    auth: Auth,
) -> Result<(Client, String, Option<String>, String)> {
    let key = settings::server_key(
        match api {
            Api::Responses => "responses",
            Api::Chat => "chat",
        },
        &base_url,
    );
    let server = saved.servers.get(&key).cloned().unwrap_or_default();
    let model = match (cli.model.clone().or(server.model), api) {
        (Some(model), _) => model.clone(),
        (None, Api::Responses) => "gpt-6.2-sol".to_string(),
        (None, Api::Chat) => anyhow::bail!("name the model with -m, such as -m qwen3:8b"),
    };
    let effort = match (cli.effort.clone().or(server.effort), api) {
        (Some(e), _) if e == "none" => None,
        (Some(e), _) => Some(e),
        (None, Api::Responses) => Some("medium".to_string()),
        (None, Api::Chat) => None,
    };
    Ok((Client::new(api, &base_url, auth), model, effort, key))
}

/// The model's context window: from the flag, else saved in Prefs for this
/// server and model, else what the server reports.
async fn window(
    cli: &Cli,
    saved: &settings::Settings,
    server_key: &str,
    client: &Client,
    model: &str,
) -> Option<status::Window> {
    use status::{Window, WindowFrom};
    if let Some(tokens) = cli.context_window {
        return Some(Window {
            tokens,
            from: WindowFrom::Flag,
        });
    }
    if let Some(&tokens) = saved
        .servers
        .get(server_key)
        .and_then(|s| s.windows.get(model))
    {
        return Some(Window {
            tokens,
            from: WindowFrom::Prefs,
        });
    }
    client.context_window(model).await.map(|tokens| Window {
        tokens,
        from: WindowFrom::Server,
    })
}

fn memory(forget: Option<i64>, search: Option<String>) -> Result<()> {
    let db = Sessions::open()?;
    if let Some(id) = forget {
        println!("Forgot memory {id}: {}", db.forget(id)?.text);
        return Ok(());
    }
    if let Some(words) = search {
        let hits = db.search_sessions(&words, 20)?;
        if hits.is_empty() {
            println!("No saved conversation matches.");
        }
        for h in hits {
            println!(
                "{} §{:<4} {DIM}{} · {}{RESET}\n      {}",
                &h.session_id[..8.min(h.session_id.len())],
                h.seq,
                h.title,
                ago(h.updated_at),
                one_line(&h.snippet, 100)
            );
        }
        println!("\n{DIM}Open one with `calx -r <id>`.{RESET}");
        return Ok(());
    }
    let all = db.all_memories()?;
    if all.is_empty() {
        println!("No memories yet. `/remember TEXT` in a conversation saves one.");
    }
    for m in &all {
        println!("{}", status::memory_line(m));
        if let Some(p) = &m.project {
            println!("     {DIM}{p}{RESET}");
        }
    }
    Ok(())
}

fn rules(forget: Option<usize>) -> Result<()> {
    let mut rules = Rules::load(&std::env::current_dir()?)?;
    if let Some(n) = forget {
        let rule = rules.remove(n.checked_sub(1).context("rules are numbered from 1")?)?;
        println!("Removed: always {} in {}", rule.label(), rule.project);
        return Ok(());
    }
    if rules.rules.is_empty() {
        println!("No saved rules. Answer `p` when calx asks to run a tool to save one.");
        return Ok(());
    }
    let here = rules.project().display().to_string();
    for (i, rule) in rules.rules.iter().enumerate() {
        let place = if rule.project == here {
            format!("{DIM}this project{RESET}")
        } else {
            format!("{DIM}{}{RESET}", rule.project)
        };
        println!("{:>3}  {}  {place}", i + 1, rule.label());
    }
    println!(
        "\n{DIM}Saved in {}. Remove one with `calx rules --forget <N>`.{RESET}",
        rules.path().display()
    );
    Ok(())
}

fn list_extensions() -> Result<()> {
    let dir = calx_core::extensions::dir()?;
    let found = calx_core::extensions::scan(&dir);
    if found.is_empty() {
        println!(
            "No extensions. Put a Python script with a [tool.calx] table in {}.",
            dir.display()
        );
        return Ok(());
    }
    for f in &found {
        let file = f.path.file_name().unwrap_or_default().to_string_lossy();
        match &f.manifest {
            Ok(m) => {
                let e = m.exposure();
                let legs: Vec<&str> = [
                    (e.private, "private"),
                    (e.untrusted, "untrusted"),
                    (e.egress, "egress"),
                ]
                .into_iter()
                .filter_map(|(on, leg)| on.then_some(leg))
                .collect();
                let ask = if m.ask {
                    "asks first"
                } else {
                    "runs without asking"
                };
                let legs = if legs.is_empty() {
                    "none".to_string()
                } else {
                    legs.join(", ")
                };
                println!(
                    "{BOLD}{}{RESET}  {DIM}{file} · {ask} · opens: {legs}{RESET}",
                    m.name
                );
            }
            Err(e) => println!("{RED}{file}{RESET}  {DIM}not loaded: {e:#}{RESET}"),
        }
    }
    println!("\n{DIM}From {}.{RESET}", dir.display());
    Ok(())
}

fn list_sessions() -> Result<()> {
    let sessions = Sessions::open()?.list(20)?;
    if sessions.is_empty() {
        println!("No sessions yet.");
        return Ok(());
    }
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    for s in sessions {
        let place = if s.cwd == cwd {
            String::new()
        } else {
            format!("  {DIM}{}{RESET}", s.cwd)
        };
        println!(
            "{}  {DIM}{:>8}  {:>4} items{RESET}  {}{place}",
            &s.id[..8.min(s.id.len())],
            ago(s.updated_at),
            s.item_count,
            one_line(&s.title, 60)
        );
    }
    println!("\n{DIM}Resume one with `calx -r <id>`, or the latest here with `calx -c`.{RESET}");
    Ok(())
}

fn ago(ms: u64) -> String {
    let secs = calx_core::session::now_ms().saturating_sub(ms) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

async fn chat(cli: &Cli) -> Result<()> {
    let saved = settings::Settings::load()?;
    let (client, model, effort, server_key) = client(cli, &saved)?;
    let while_busy = cli.while_busy.or(saved.while_busy).unwrap_or_default();
    let window = window(cli, &saved, &server_key, &client, &model).await;
    // Without a size from the user, compaction follows the window.
    let compact_auto = cli.compact_at.or(saved.compact_at).is_none();
    let compact_at = cli
        .compact_at
        .or(saved.compact_at)
        .unwrap_or_else(|| calx_core::compaction::default_compact_at(window.map(|w| w.tokens)));
    let env = LocalEnvironment::current()?;
    let cwd = env.working_dir();
    let shell = env.shell_name().to_string();
    let sessions = Sessions::open()?;
    let resumed =
        match (&cli.resume, cli.continue_latest) {
            (Some(prefix), _) => Some(sessions.resolve(prefix)?),
            (None, true) => Some(sessions.latest(&cwd)?.context(
                "no earlier session in this directory; `calx sessions` lists all of them",
            )?),
            (None, false) => None,
        };
    let (session_id, items) = match resumed {
        Some(id) => {
            let items = sessions.load(&id)?;
            (id, items)
        }
        None => (calx_core::new_id(), Vec::new()),
    };
    let project = calx_core::memory::project_of(&cwd);
    let memories = sessions.prompt_memories(Some(&project))?;
    let mut toolbox = Toolbox::builtin(env.clone());
    toolbox.extend(calx_core::memory::tools(&session_id, &project));
    let taken: Vec<&str> = toolbox.specs().iter().map(|s| s.name).collect();
    let (extensions, warnings) =
        calx_core::extensions::load(&calx_core::extensions::dir()?, env.clone(), &taken);
    for warning in warnings {
        eprintln!("{RED}warning:{RESET} {warning}");
    }
    toolbox.extend(extensions);
    let mut agent = Agent {
        client,
        system: system_prompt(env.as_ref(), memories),
        toolbox,
        model,
        effort,
        session_id,
        items,
        context_tokens: 0,
        compact_at: (compact_at > 0).then_some(compact_at),
        compact_again_at: 0,
    };
    // Saves the items a finished turn added. A turn that fails or is
    // interrupted is not saved, matching what the next turn sends the model.
    let save = |agent: &Agent, before: usize| {
        let new = &agent.items[before..];
        if let Err(e) = sessions.append(&agent.session_id, &cwd, &agent.model, new) {
            eprintln!("{RED}warning:{RESET} could not save the session: {e:#}");
        }
    };
    if !agent.items.is_empty() && !cli.panels {
        println!(
            "{DIM}Resumed session {} ({} items).{RESET}",
            &agent.session_id[..8],
            agent.items.len()
        );
    }

    let rules = Rules::load(std::path::Path::new(&cwd))?;
    let mut simple =
        marginalia::Marginalia::new(cli.yes, rules, status::Tally::new(&agent), while_busy);
    simple.tally.window = window;
    if !cli.prompt.is_empty() {
        let before = agent.items.len();
        if simple.turn(&mut agent, &cli.prompt.join(" ")).await? {
            save(&agent, before);
        }
        return Ok(());
    }
    let panels = cli.panels
        || matches!(
            simple.converse(&mut agent, &save).await?,
            marginalia::Exit::Panels
        );
    if panels {
        let info = carrels::Info::new(&agent, &shell, &cwd);
        let tally = std::mem::take(&mut simple.tally);
        let mut app = carrels::App::new(&agent, info, cli.yes, simple.rules, tally);
        app.always = simple.always;
        app.busy = while_busy;
        app.set_prompt_keys(cli.prompt_keys.or(saved.prompt_keys).unwrap_or_default());
        app.set_layout(saved.layout.as_deref());
        app.server_key = server_key;
        app.set_window_source(compact_auto, cli.context_window.is_some());
        app.settings = saved;
        carrels::run(app, &mut agent, &save).await?;
    }
    Ok(())
}
