//! Binary entry point: the MCP server and the `reembed`, `index-repo`,
//! `index-repos`, `okf-index`, `okf-check` and `hash-key` subcommands. Settings are
//! documented in docs/configuration.md, the indexer in docs/indexing.md.

#![forbid(unsafe_code)]

use std::sync::Arc;

use mem0ri4n::auth::{hash_key, KeyMap};
use mem0ri4n::embedding::{Embedder, EmbeddingProvider, OllamaProvider, OpenAiCompatProvider};
use mem0ri4n::server::{router, AppState};
use mem0ri4n::storage::Store;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// `MEM0RI4N_INDEX_SELF` (and `--allow-slow`) as the policy of a local run.
fn self_policy(allow_slow: bool) -> anyhow::Result<mem0ri4n::repo_index::SelfPolicy> {
    use mem0ri4n::repo_index::SelfPolicy;
    let max_texts: usize = env_or("MEM0RI4N_INDEX_SELF_MAX_TEXTS", "200")
        .parse()
        .map_err(|_| anyhow::anyhow!("MEM0RI4N_INDEX_SELF_MAX_TEXTS must be a whole number"))?;
    Ok(match env_or("MEM0RI4N_INDEX_SELF", "all").as_str() {
        "all" => SelfPolicy::All,
        "small" if allow_slow => SelfPolicy::All,
        "small" => SelfPolicy::Small { max_texts },
        "off" => SelfPolicy::Off,
        other => anyhow::bail!("MEM0RI4N_INDEX_SELF must be off|small|all, got {other:?}"),
    })
}

/// `MEM0RI4N_INDEX_SELF_MAX_LOAD`: the 1-minute load average above which
/// a local run skips. Unset or empty: no gate.
fn self_max_load() -> anyhow::Result<Option<f64>> {
    let v = env_or("MEM0RI4N_INDEX_SELF_MAX_LOAD", "");
    let v = v.trim();
    if v.is_empty() {
        return Ok(None);
    }
    match v.parse::<f64>() {
        Ok(f) if f.is_finite() && f >= 0.0 => Ok(Some(f)),
        _ => anyhow::bail!("MEM0RI4N_INDEX_SELF_MAX_LOAD must be a number >= 0, got {v:?}"),
    }
}

/// `MEM0RI4N_INDEX_STATUS_FILE`, else
/// `${XDG_STATE_HOME:-$HOME/.local/state}/mem0ri4n/index-status.json`;
/// None when set to `off` or when no home is known.
fn status_file_path() -> Option<std::path::PathBuf> {
    let nonempty = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    match nonempty("MEM0RI4N_INDEX_STATUS_FILE").as_deref() {
        Some("off") => None,
        Some(p) => Some(p.into()),
        None => {
            let base = nonempty("XDG_STATE_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    nonempty("HOME").map(|h| std::path::Path::new(&h).join(".local/state"))
                })?;
            Some(base.join("mem0ri4n/index-status.json"))
        }
    }
}

struct BatchArgs {
    config: std::path::PathBuf,
    remote: Option<String>,
    only: Vec<String>,
    allow_slow: bool,
    print_key_envs: bool,
    check: bool,
    trigger: mem0ri4n::repo_batch::Trigger,
}

const BATCH_USAGE: &str = "usage: mem0ri4n index-repos [--config <file>] [--remote <server-url>] \
    [--only <name>|<scope>/<name>]... [--allow-slow] [--print-key-envs] [--check] \
    [--trigger commit|session|idle|manual]";

fn batch_args(rest: &[String]) -> anyhow::Result<BatchArgs> {
    let mut a = BatchArgs {
        config: std::path::PathBuf::new(),
        remote: None,
        only: Vec::new(),
        allow_slow: false,
        print_key_envs: false,
        check: false,
        trigger: mem0ri4n::repo_batch::Trigger::Manual,
    };
    let mut config = None;
    // The env fallback lets the git hook, session-start and index-client.sh
    // set the trigger without editing a configured command string.
    let mut trigger = std::env::var("MEM0RI4N_INDEX_TRIGGER")
        .ok()
        .filter(|v| !v.is_empty());
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .filter(|v| !v.starts_with("--") && !v.is_empty())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value; {BATCH_USAGE}"))
        };
        match flag.as_str() {
            "--config" => config = Some(value()?),
            "--remote" => a.remote = Some(value()?),
            "--only" => a.only.push(value()?),
            "--allow-slow" => a.allow_slow = true,
            "--print-key-envs" => a.print_key_envs = true,
            "--check" => a.check = true,
            "--trigger" => trigger = Some(value()?),
            other => anyhow::bail!("unknown argument {other:?}; {BATCH_USAGE}"),
        }
    }
    if let Some(t) = trigger {
        a.trigger = mem0ri4n::repo_batch::Trigger::parse(&t).ok_or_else(|| {
            anyhow::anyhow!("trigger must be commit|session|idle|manual, got {t:?}; {BATCH_USAGE}")
        })?;
    }
    a.config = if let Some(c) = config {
        c.into()
    } else {
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| anyhow::anyhow!("HOME is unset; pass --config <file>"))?;
        std::path::Path::new(&home).join(".config/mem0ri4n/repos.json")
    };
    Ok(a)
}

struct IndexRepoArgs {
    repo: String,
    scope: String,
    name: Option<String>,
    excludes: Vec<String>,
    allow_slow: bool,
    remote: Option<String>,
    git_ref: Option<String>,
}

const INDEX_REPO_USAGE: &str =
    "usage: mem0ri4n index-repo --repo <path> --scope <scope> [--name <repo-name>] \
    [--exclude <glob>]... [--allow-slow] [--remote <server-url> [--ref <git-ref>]]";

fn index_repo_args(rest: &[String]) -> anyhow::Result<IndexRepoArgs> {
    let (mut repo, mut scope) = (None, None);
    let mut a = IndexRepoArgs {
        repo: String::new(),
        scope: String::new(),
        name: None,
        excludes: Vec::new(),
        allow_slow: false,
        remote: None,
        git_ref: None,
    };
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .filter(|v| !v.starts_with("--") && !v.is_empty())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value; {INDEX_REPO_USAGE}"))
        };
        match flag.as_str() {
            "--repo" => repo = Some(value()?),
            "--scope" => scope = Some(value()?),
            "--name" => a.name = Some(value()?),
            "--exclude" => a.excludes.push(value()?),
            "--allow-slow" => a.allow_slow = true,
            "--remote" => a.remote = Some(value()?),
            "--ref" => a.git_ref = Some(value()?),
            other => anyhow::bail!("unknown argument {other:?}; {INDEX_REPO_USAGE}"),
        }
    }
    a.repo = repo.ok_or_else(|| anyhow::anyhow!("--repo is required; {INDEX_REPO_USAGE}"))?;
    a.scope = scope.ok_or_else(|| anyhow::anyhow!("--scope is required; {INDEX_REPO_USAGE}"))?;
    anyhow::ensure!(
        a.remote.is_some() || a.git_ref.is_none(),
        "--ref only applies with --remote; {INDEX_REPO_USAGE}"
    );
    Ok(a)
}

const OKF_USAGE: &str = "usage: mem0ri4n okf-index --repo <path> [--exclude <glob>]...";

fn okf_index_args(rest: &[String]) -> anyhow::Result<(std::path::PathBuf, Vec<String>)> {
    let mut repo = None;
    let mut excludes = Vec::new();
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .filter(|v| !v.starts_with("--") && !v.is_empty())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value; {OKF_USAGE}"))
        };
        match flag.as_str() {
            "--repo" => repo = Some(value()?),
            "--exclude" => excludes.push(value()?),
            other => anyhow::bail!("unknown argument {other:?}; {OKF_USAGE}"),
        }
    }
    let repo = repo.ok_or_else(|| anyhow::anyhow!("--repo is required; {OKF_USAGE}"))?;
    Ok((repo.into(), excludes))
}

const CHECK_USAGE: &str = "usage: mem0ri4n okf-check --repo <path> --glossary <file>... [--ref <ref>] [--term <id or label>]... [--depth <n>] [--format json|text|mermaid] [--stamp]";

fn okf_check_args(
    rest: &[String],
) -> anyhow::Result<(
    std::path::PathBuf,
    mem0ri4n::okf_check::Options,
    mem0ri4n::okf_check::Format,
)> {
    use mem0ri4n::okf_check::Format;
    let mut repo = None;
    let mut opts = mem0ri4n::okf_check::Options {
        depth: 1,
        ..Default::default()
    };
    let mut format = Format::Json;
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        if flag == "--stamp" {
            opts.stamp = true;
            continue;
        }
        let value = it
            .next()
            .filter(|v| !v.starts_with("--") && !v.is_empty())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{flag} needs a value; {CHECK_USAGE}"))?;
        match flag.as_str() {
            "--repo" => repo = Some(value),
            "--glossary" => opts.glossaries.push(value),
            "--ref" => opts.git_ref = Some(value),
            "--term" => opts.terms.push(value),
            "--depth" => {
                opts.depth = value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--depth needs a number; {CHECK_USAGE}"))?;
            }
            "--format" => {
                format = match value.as_str() {
                    "json" => Format::Json,
                    "text" => Format::Text,
                    "mermaid" => Format::Mermaid,
                    other => anyhow::bail!("unknown --format {other:?}; {CHECK_USAGE}"),
                };
            }
            other => anyhow::bail!("unknown argument {other:?}; {CHECK_USAGE}"),
        }
    }
    let repo = repo.ok_or_else(|| anyhow::anyhow!("--repo is required; {CHECK_USAGE}"))?;
    if opts.glossaries.is_empty() {
        anyhow::bail!("--glossary is required; {CHECK_USAGE}");
    }
    Ok((repo.into(), opts, format))
}

/// `POST /hooks/push`: on only with `MEM0RI4N_WEBHOOK_SECRET`. The repos
/// config is `MEM0RI4N_WEBHOOK_CONFIG`, else the `index-repos` default.
fn webhook_config(
    model: &str,
    doc_prefix_chars: usize,
    doc_prefix: &str,
) -> Option<Arc<mem0ri4n::webhook::Webhook>> {
    let secret = std::env::var("MEM0RI4N_WEBHOOK_SECRET")
        .ok()
        .filter(|s| !s.is_empty())?;
    let config = std::env::var("MEM0RI4N_WEBHOOK_CONFIG")
        .ok()
        .filter(|c| !c.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|h| !h.is_empty())
                .map(|h| std::path::Path::new(&h).join(".config/mem0ri4n/repos.json"))
        });
    let Some(config) = config else {
        tracing::error!("MEM0RI4N_WEBHOOK_SECRET is set but there is no repos config (set MEM0RI4N_WEBHOOK_CONFIG); /hooks/push stays off");
        return None;
    };
    match mem0ri4n::repo_batch::load_config(&config) {
        Ok(entries) => {
            tracing::info!(config = %config.display(), repos = ?entries.iter().map(mem0ri4n::repo_batch::RepoEntry::label).collect::<Vec<_>>(), "push webhook on at /hooks/push");
        }
        Err(e) => {
            tracing::warn!(config = %config.display(), error = %format!("{e:#}"), "push webhook on, but its repos config does not load yet");
        }
    }
    Some(Arc::new(mem0ri4n::webhook::Webhook::new(
        secret,
        config,
        model.to_string(),
        doc_prefix_chars,
        doc_prefix.to_string(),
    )))
}

const MAIN_USAGE: &str = "usage: mem0ri4n [--version | reembed | index-repo --repo <path> --scope <scope> [--name <name>] [--exclude <glob>]... [--allow-slow] [--remote <url> [--ref <ref>]] | index-repos [--config <file>] [--remote <url>] [--only <name>]... [--allow-slow] [--print-key-envs] | okf-index --repo <path> [--exclude <glob>]... | okf-check --repo <path> --glossary <file>... [--ref <ref>] [--term <t>]... [--depth <n>] [--format json|text|mermaid] [--stamp] | hash-key <key>]";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let subcommand = args.next();
    let rest: Vec<String> = args.collect();
    // Checked before logging, keys or the db, so a wrong argument changes
    // nothing on disk and starts no server.
    match subcommand.as_deref() {
        Some("--version" | "-V") => {
            println!("mem0ri4n {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        None
        | Some("reembed" | "index-repo" | "index-repos" | "okf-index" | "okf-check" | "hash-key") =>
            {}
        Some(other) => anyhow::bail!("unknown subcommand '{other}'; {MAIN_USAGE}"),
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Scripts parse the JSON report on stdout, so logs must not mix in.
    if matches!(
        subcommand.as_deref(),
        Some("index-repos" | "okf-index" | "okf-check")
    ) {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    // hash-key must work on a machine with no db and no provider.
    if subcommand.as_deref() == Some("hash-key") {
        let Some(key) = rest.first().filter(|k| !k.is_empty()) else {
            anyhow::bail!("usage: mem0ri4n hash-key <key>");
        };
        println!("{}", hash_key(key));
        return Ok(());
    }
    if subcommand.as_deref() == Some("okf-index") {
        let (repo, excludes) = okf_index_args(&rest)?;
        let report = mem0ri4n::okf_index::write_indexes(&repo, &excludes)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if subcommand.as_deref() == Some("okf-check") {
        let (repo, opts, format) = okf_check_args(&rest)?;
        let report = mem0ri4n::okf_check::check(&repo, &opts)?;
        println!("{}", mem0ri4n::okf_check::render(&report, format)?);
        let code = report.exit_code();
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    // Checked before any provider, key or db, so a wrong argument starts no
    // run.
    let index_repo = match subcommand.as_deref() {
        Some("index-repo") => Some(index_repo_args(&rest)?),
        _ => None,
    };
    // Checked before any provider or db, so a bad file fails fast.
    let batch = match subcommand.as_deref() {
        Some("index-repos") => {
            let a = batch_args(&rest)?;
            let entries = mem0ri4n::repo_batch::load_config(&a.config)?;
            let entries = mem0ri4n::repo_batch::select(&entries, &a.only)?;
            if a.print_key_envs {
                for k in mem0ri4n::repo_batch::key_envs(&entries) {
                    println!("{k}");
                }
                return Ok(());
            }
            Some((a, entries))
        }
        _ => None,
    };

    if std::env::var("MEM0RI4N_API_KEY").is_ok_and(|v| !v.is_empty()) {
        anyhow::bail!(
            "MEM0RI4N_API_KEY is no longer supported (0.10.0): migrate to MEM0RI4N_KEYS. \
             Hash each key with `mem0ri4n hash-key <key>` and set \
             MEM0RI4N_KEYS='<hash>:w=<scope>[:r=<scope>,...];...', then unset MEM0RI4N_API_KEY"
        );
    }
    let keys = match std::env::var("MEM0RI4N_KEYS") {
        Ok(spec) if !spec.trim().is_empty() => {
            let map = KeyMap::parse(&spec).map_err(|e| {
                tracing::error!(error = %e, "MEM0RI4N_KEYS is malformed");
                e
            })?;
            tracing::info!(keys = map.len(), "key map loaded");
            map
        }
        _ => {
            tracing::warn!(
                "MEM0RI4N_KEYS is unset: /mcp and /console will refuse every request (401)"
            );
            KeyMap::default()
        }
    };

    let db_path = env_or("MEM0RI4N_DB_PATH", "./mem0ri4n.db");
    let port: u16 = env_or("MEM0RI4N_PORT", "3000")
        .parse()
        .map_err(|_| anyhow::anyhow!("MEM0RI4N_PORT must be a valid port number"))?;
    let bind: std::net::IpAddr = env_or("MEM0RI4N_BIND", "127.0.0.1")
        .trim()
        .parse()
        .map_err(|_| {
            anyhow::anyhow!("MEM0RI4N_BIND must be an IP address such as 127.0.0.1 or 0.0.0.0")
        })?;
    // 0.85 as a raw cosine in the nomic-embed-text space, deliberately
    // aggressive to cut noise as the store grows: on a sample 1.5k-row store
    // 41% of rows sit at or above it, far more than the near-identical
    // duplicates. 0.90 caught zero pairs there (max nearest-neighbour cosine
    // 0.896). The aggression is cheap: a hit is not destructive (the incoming
    // write is stored and the older row archived with `superseded_by`), and
    // dialling back is one env change and a restart.
    //
    // Deliberately the same number as MEM0RI4N_MAINTENANCE_ARCHIVE.
    let dedup_threshold: f32 = env_or("MEM0RI4N_DEDUP_THRESHOLD", "0.85")
        .parse()
        .map_err(|_| anyhow::anyhow!("MEM0RI4N_DEDUP_THRESHOLD must be a number"))?;
    let provider_name = env_or("EMBEDDING_PROVIDER", "ollama");
    let ollama_url = env_or("OLLAMA_URL", "http://localhost:11434");
    let model = env_or("EMBEDDING_MODEL", "nomic-embed-text");

    // The repo indexer subtracts the prefix from its per-input budget.
    let doc_prefix_chars: usize;
    // The prefix text itself, for the repo index config fingerprint.
    let doc_prefix_text: String;
    // index-repo with an OPENAI_BASE_URL list: (chosen index, chosen url).
    let mut embed_choice: Option<(usize, String)> = None;
    let provider: Box<dyn EmbeddingProvider> = match provider_name.as_str() {
        "ollama" => {
            doc_prefix_chars = "search_document: ".chars().count();
            doc_prefix_text = "search_document: ".to_string();
            Box::new(OllamaProvider::new(ollama_url, model.clone()))
        }
        "openai-compatible" => {
            anyhow::ensure!(
                std::env::var("EMBEDDING_MODEL").is_ok_and(|v| !v.is_empty()),
                "EMBEDDING_PROVIDER=openai-compatible requires EMBEDDING_MODEL to be set \
                 explicitly: there is no safe default, and the model must support a \
                 dimensions=768 request parameter"
            );
            // No default endpoint: a missing setting must never send text to a
            // third party.
            let base_spec = std::env::var("OPENAI_BASE_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "EMBEDDING_PROVIDER=openai-compatible requires OPENAI_BASE_URL to be set \
                         explicitly (the embeddings server, e.g. http://127.0.0.1:8080/v1); \
                         there is no default endpoint"
                    )
                })?;
            let api_key = std::env::var("OPENAI_API_KEY")
                .ok()
                .filter(|v| !v.is_empty());
            let urls = mem0ri4n::embedding::split_url_list(&base_spec);
            let base_url = match urls.len() {
                0 => anyhow::bail!("OPENAI_BASE_URL holds no URL"),
                1 => urls[0].clone(),
                _ if !matches!(subcommand.as_deref(), Some("index-repo" | "index-repos")) => {
                    anyhow::bail!(
                        "OPENAI_BASE_URL holds {} comma-separated URLs; a list is only for \
                     `index-repo` and `index-repos`. The server and reembed take exactly one URL",
                        urls.len()
                    )
                }
                _ => {
                    tracing::info!(urls = ?urls, "probing embed URLs in order");
                    let (i, _) = mem0ri4n::embedding::choose_embed_url(
                        &urls,
                        &model,
                        api_key.clone(),
                        std::time::Duration::from_secs(2),
                        std::time::Duration::from_secs(30),
                    )
                    .await?;
                    embed_choice = Some((i, urls[i].clone()));
                    urls[i].clone()
                }
            };
            // Off by default: task prefixes are model-specific and wrong for the
            // cloud models. A local nomic-embed-text server needs
            // "search_document: " / "search_query: " or retrieval quality drops
            // with no visible error.
            let doc_prefix = env_or("EMBEDDING_DOC_PREFIX", "");
            let query_prefix = env_or("EMBEDDING_QUERY_PREFIX", "");
            doc_prefix_chars = doc_prefix.chars().count();
            doc_prefix_text = doc_prefix.clone();
            Box::new(
                OpenAiCompatProvider::new(base_url, model.clone(), api_key)
                    .with_prefixes(doc_prefix, query_prefix),
            )
        }
        other => anyhow::bail!(
            "unsupported EMBEDDING_PROVIDER '{other}': supported values are \
             \"ollama\" and \"openai-compatible\""
        ),
    };

    let embedder = Arc::new(Embedder::new(provider));

    if let Some((a, entries)) = batch {
        use mem0ri4n::repo_batch::{run_batch, BatchOptions};
        use mem0ri4n::repo_index::{IndexStore, LocalStore, SelfPolicy};
        let opts = BatchOptions {
            model: model.clone(),
            doc_prefix_chars,
            doc_prefix: doc_prefix_text.clone(),
            trigger: a.trigger,
            allow_rewind: std::env::var("MEM0RI4N_INDEX_ALLOW_REWIND").is_ok_and(|v| v == "1"),
            remote: a.remote.is_some(),
            check_only: a.check,
            // Remote runs: the client embeds, the policy governs only a
            // machine indexing its own db.
            policy: match a.remote {
                Some(_) => SelfPolicy::All,
                None => self_policy(a.allow_slow)?,
            },
            max_load: match a.remote {
                Some(_) => None,
                None => self_max_load()?,
            },
        };
        let labels: Vec<String> = entries
            .iter()
            .map(mem0ri4n::repo_batch::RepoEntry::label)
            .collect();
        tracing::info!(
            config = %a.config.display(), repos = ?labels, only = ?a.only, remote = ?a.remote,
            provider = %provider_name, model = %model, doc_prefix_chars, embed_url = ?embed_choice,
            policy = ?opts.policy, max_load = ?opts.max_load, trigger = ?opts.trigger, check = a.check, "indexing repos from config"
        );
        let report = if let Some(url) = &a.remote {
            run_batch(&entries, &embedder, &opts, |e| {
                // The key is read per entry and never logged.
                let key = std::env::var(e.key_env())
                    .ok()
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("--remote needs the server key in env {}", e.key_env())
                    })?;
                let st = mem0ri4n::repo_remote::RemoteStore::new(url, &key, &e.scope, &e.name)?;
                Ok(Box::new(st) as Box<dyn IndexStore>)
            })
            .await
        } else {
            let store = Store::open(&db_path)?;
            run_batch(&entries, &embedder, &opts, |e| {
                Ok(Box::new(LocalStore::new(&store, &e.scope, &e.name)) as Box<dyn IndexStore>)
            })
            .await
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        // Not fatal: the report above is the run's result.
        match status_file_path() {
            Some(path) => match mem0ri4n::repo_batch::write_status(&path, &report) {
                Ok(()) => tracing::info!(path = %path.display(), "index status file updated"),
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "cannot write the index status file");
                }
            },
            None => {
                tracing::info!("index status file off (MEM0RI4N_INDEX_STATUS_FILE=off or no HOME)");
            }
        }
        // 5 tells the caller an embedder start would only fail again.
        let code = if a.check {
            report.check_exit_code()
        } else {
            report.exit_code()
        };
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if let Some(IndexRepoArgs {
        repo,
        scope,
        name,
        excludes,
        allow_slow,
        remote,
        git_ref,
    }) = index_repo
    {
        if std::env::var("MEM0RI4N_INDEX_MAX_FALLBACK_TEXTS").is_ok_and(|v| !v.is_empty()) {
            tracing::warn!("MEM0RI4N_INDEX_MAX_FALLBACK_TEXTS was removed in 0.14.0 and is ignored; use MEM0RI4N_INDEX_SELF / MEM0RI4N_INDEX_SELF_MAX_TEXTS");
        }
        let repo_path = std::path::PathBuf::from(&repo);
        let name = match name {
            Some(n) => n,
            None => std::fs::canonicalize(&repo_path)?
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .ok_or_else(|| {
                    anyhow::anyhow!("cannot derive a repo name from {repo}; pass --name")
                })?,
        };
        let mut cfg = mem0ri4n::repo_index::IndexConfig {
            repo_path,
            scope: scope.clone(),
            name: name.clone(),
            model: model.clone(),
            doc_prefix_chars,
            excludes,
            allow_rewind: std::env::var("MEM0RI4N_INDEX_ALLOW_REWIND").is_ok_and(|v| v == "1"),
            policy: mem0ri4n::repo_index::SelfPolicy::All,
            git_ref: None,
            doc_prefix: doc_prefix_text.clone(),
            // A single-repo run may rewind over this clone's own rewritten
            // unpushed commits.
            kind: mem0ri4n::repo_index::RepoKind::Personal,
            max_load: None,
        };
        let report = if let Some(url) = remote {
            // The self-indexing policy covers only a machine embedding for
            // its own db.
            let key = std::env::var("MEM0RI4N_INDEX_KEY")
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("--remote needs the server key in env MEM0RI4N_INDEX_KEY")
                })?;
            cfg.git_ref = Some(git_ref.unwrap_or_else(|| "origin/main".to_string()));
            tracing::info!(
                remote = %url, git_ref = ?cfg.git_ref, provider = %provider_name, model = %model, %repo, %scope, %name,
                doc_prefix_chars, excludes = ?cfg.excludes, embed_url = ?embed_choice, "indexing repo to a remote store"
            );
            let st = mem0ri4n::repo_remote::RemoteStore::new(&url, &key, &scope, &name)?;
            mem0ri4n::repo_index::index_with(&st, &embedder, &cfg).await?
        } else {
            let self_mode = env_or("MEM0RI4N_INDEX_SELF", "all");
            cfg.policy = self_policy(allow_slow)?;
            cfg.max_load = self_max_load()?;
            tracing::info!(
                db_path = %db_path, provider = %provider_name, model = %model, %repo, %scope, %name,
                doc_prefix_chars, excludes = ?cfg.excludes, embed_url = ?embed_choice, allow_slow,
                self_mode = %self_mode, policy = ?cfg.policy, max_load = ?cfg.max_load, "indexing repo"
            );
            let store = Store::open(&db_path)?;
            mem0ri4n::repo_index::index_repo(&store, &embedder, &cfg).await?
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let store = Arc::new(Store::open(&db_path)?);

    match subcommand.as_deref() {
        None => {}
        Some("reembed") => {
            tracing::info!(db_path = %db_path, provider = %provider_name, model = %model, "reembedding all memories");
            let n = mem0ri4n::reembed_all(&store, &embedder).await?;
            tracing::info!(reembedded = n, "reembed complete");
            return Ok(());
        }
        Some(other) => anyhow::bail!("unknown subcommand '{other}'; {MAIN_USAGE}"),
    }

    // So the first recall after a restart does not pay for the build.
    store.warm_vectors()?;

    // Read once and shared by the worker and the write gate. The two must
    // agree on where the link band starts, or a pair would be linked by one
    // and ignored by the other depending on which saw it first.
    let maintenance_link: f32 = env_or("MEM0RI4N_MAINTENANCE_LINK", "0.80").parse()?;

    // Default off: it archives unattended, so it stays behind an explicit
    // opt-in.
    let maintenance = mem0ri4n::maintenance::MaintenanceConfig {
        enabled: matches!(
            env_or("MEM0RI4N_MAINTENANCE", "off").as_str(),
            "on" | "1" | "true"
        ),
        // Same 0.85 the write gate uses, so the worker enforces on old rows
        // exactly what the door enforces on new ones. Raising it costs one
        // restart; nothing it archived is lost, only flagged.
        archive_threshold: env_or("MEM0RI4N_MAINTENANCE_ARCHIVE", "0.85").parse()?,
        link_threshold: maintenance_link,
        slice_rows: env_or("MEM0RI4N_MAINTENANCE_SLICE", "25").parse()?,
        tick: std::time::Duration::from_secs(
            env_or("MEM0RI4N_MAINTENANCE_TICK_SECS", "30").parse()?,
        ),
        budget: std::time::Duration::from_millis(
            env_or("MEM0RI4N_MAINTENANCE_BUDGET_MS", "100").parse()?,
        ),
        section_budget: std::time::Duration::from_millis(
            env_or("MEM0RI4N_MAINTENANCE_SECTION_BUDGET_MS", "1000").parse()?,
        ),
        model: model.clone(),
    };
    mem0ri4n::maintenance::spawn(Arc::clone(&store), maintenance);

    // A leftover snapshot setting must not stop the server, but the operator
    // should learn it does nothing.
    let leftover: Vec<String> = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| k == "MEM0RI4N_SNAPSHOTS" || k.starts_with("MEM0RI4N_SNAPSHOT_"))
        .collect();
    if !leftover.is_empty() {
        tracing::warn!(vars = ?leftover, "snapshot scopes were removed in 0.16.0; these env vars are ignored");
    }

    let state = AppState {
        store,
        embedder,
        keys: Arc::new(keys),
        dedup_threshold,
        link_threshold: maintenance_link,
        embedding_provider: provider_name.clone(),
        embedding_model: model.clone(),
        console_building: Arc::default(),
        console_origins: Arc::new(
            env_or("MEM0RI4N_CONSOLE_ORIGINS", "")
                .split(',')
                .map(|o| o.trim().trim_end_matches('/').to_string())
                .filter(|o| !o.is_empty())
                .collect(),
        ),
        webhook: webhook_config(&model, doc_prefix_chars, &doc_prefix_text),
    };

    let listener = tokio::net::TcpListener::bind((bind, port)).await?;
    let addr = listener.local_addr()?;
    tracing::info!(
        %addr,
        db_path = %db_path,
        provider = %provider_name,
        model = %model,
        dedup_threshold,
        keys = state.keys.len(),
        "mem0ri4n MCP server listening on {addr}"
    );
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    tracing::info!("mem0ri4n stopped");
    Ok(())
}

/// SIGINT or SIGTERM. As PID 1 in a container the process gets no
/// default SIGTERM handler, so without this `podman stop` waited and killed.
async fn shutdown_signal() {
    let int = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "no SIGTERM handler; only SIGINT stops the server");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = int => tracing::info!("SIGINT: shutting down"),
        () = term => tracing::info!("SIGTERM: shutting down"),
    }
}
