//! `config.env`: loading, parsing and validating every server setting.
//!
//! Lookup order for every key: real environment variable, then the config
//! file, then the compiled default. Docker Compose passes `config.env` in as
//! environment variables (`env_file:`), so inside the container the file
//! lookup simply finds nothing and the env wins; natively, the file is read
//! directly. Deliberately never calls `std::env::set_var`: it's racy once
//! the tokio runtime has spawned threads, and a map lookup does the same job.
//!
//! Everything is parsed once at startup. Any invalid value, including a
//! broken cross-variable rule, stops the server with a message naming the
//! variable, rather than quietly running on something else.

use crate::jobs::JobSettings;
use crate::models::catalog::{self, CatalogItem, HfRef, Origin};
use protocol::models::{MIN_CONTEXT, MIN_MODEL_LOAD_TIMEOUT_MS, MIN_PROGRESS_INTERVAL_MS};
use protocol::telemetry::MIN_SAMPLER_INTERVAL_MS;
use protocol::{valid_model_id, Backend, ClientSettings, InferenceSettings, ModelMeta, ModelSource, ModelSpec};
use serde::Serialize;
use std::{collections::HashMap, path::PathBuf, time::Duration};

pub struct ConfigFile {
    file: HashMap<String, String>,
    source: Option<PathBuf>,
}

impl ConfigFile {
    /// Reads the first existing file among `$DELEGATION_CONFIG` and then
    /// `candidates`. A missing file is fine (everything falls back to
    /// defaults); an explicitly named `$DELEGATION_CONFIG` that can't be
    /// read is reported, since that's almost certainly a typo.
    pub fn load(candidates: &[PathBuf]) -> Self {
        let explicit = std::env::var_os("DELEGATION_CONFIG").map(PathBuf::from);
        if let Some(path) = &explicit {
            if !path.is_file() {
                eprintln!(
                    "[{}] [config] DELEGATION_CONFIG={} not found, ignoring",
                    protocol::ts(),
                    path.display()
                );
            }
        }
        for path in explicit.iter().chain(candidates) {
            if let Ok(text) = std::fs::read_to_string(path) {
                return ConfigFile {
                    file: parse_dotenv(&text),
                    source: Some(path.clone()),
                };
            }
        }
        ConfigFile {
            file: HashMap::new(),
            source: None,
        }
    }

    /// The file values were read from, if any, for the startup log.
    pub fn source(&self) -> Option<&PathBuf> {
        self.source.as_ref()
    }

    /// A blank value counts as unset, so `KEY=` falls back to the default.
    pub fn get(&self, key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .or_else(|| self.file.get(key).cloned())
            .filter(|v| !v.trim().is_empty())
    }
}

/// Minimal dotenv: `KEY=value` lines, `#` comments, optional `export `
/// prefix and surrounding quotes. No interpolation or multi-line values.
fn parse_dotenv(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            Some((key.trim().to_string(), value.to_string()))
        })
        .collect()
}

/// Every setting, validated.
#[derive(Debug, Clone)]
pub struct Settings {
    pub port: u16,
    /// `SERVER_LOG_LEVEL=debug`: per-tick and per-sample lines.
    pub debug_logging: bool,
    pub auth_timeout: Duration,
    pub db_path: String,
    /// Pre-migration backups to keep next to the database.
    pub db_migration_backups_keep: usize,
    pub db_backups: BackupSettings,
    pub frontend_dir: String,
    /// Pushed to every client in `welcome`, `INFERENCE_*` included.
    pub client: ClientSettings,
    /// Catalog entries from the JSON file at `MODEL_CATALOG_PATH`, after
    /// the built-in ones (`models::catalog::builtin`).
    pub catalog_file: Vec<CatalogItem>,
    pub liveness_timeout: Duration,
    pub ws_ping_interval: Duration,
    pub last_seen_flush_interval: Duration,
    pub metrics: MetricsLimits,
    pub pairing_code_ttl_secs: u64,
    pub chat: ChatSettings,
    /// `JOB_*`: the job queue.
    pub jobs: JobSettings,
    pub dashboard: DashboardConfig,
    pub http: HttpSettings,
    pub auth: AuthSettings,
}

/// How the server sits on the internet: origins, cookies, client IPs.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpSettings {
    /// Normalised (`scheme://host[:port]`, lowercase, no default port).
    pub public_origin: String,
    /// Also normalised. Accepted for `Origin` checks alongside `public_origin`.
    pub extra_allowed_origins: Vec<String>,
    pub cookie_secure: bool,
    pub trust_cf_connecting_ip: bool,
}

impl HttpSettings {
    /// Whether a request's `Origin` header value is one this site accepts.
    pub fn origin_allowed(&self, origin: &str) -> bool {
        normalize_origin(origin).is_some_and(|o| o == self.public_origin || self.extra_allowed_origins.contains(&o))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Settings {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthSettings {
    pub session_idle_timeout: Duration,
    /// Lifetime of a "Remember me" session.
    pub session_absolute_timeout: Duration,
    /// `SESSION_ABSOLUTE_TIMEOUT_DAYS`, for the login page's checkbox.
    pub remember_days: u64,
    /// Lifetime of a session without "Remember me".
    pub session_short_timeout: Duration,
    pub session_touch_interval: Duration,
    pub password_min_len: usize,
    pub password_max_len: usize,
    pub argon2: Argon2Settings,
    pub login_max_failures: usize,
    pub login_max_failures_per_ip: usize,
    pub login_window: Duration,
    pub enroll_max_attempts_per_ip: usize,
    pub signup_enabled: bool,
    pub signup_max_per_ip: usize,
    pub signup_window: Duration,
    pub password_reset_ttl: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChatSettings {
    /// The longest a reply may go without a chunk (or its first one) before it's failed.
    pub idle_timeout: Duration,
    /// How often a streaming reply's text is written to the database.
    pub flush_interval: Duration,
    /// 0 keeps conversations forever.
    pub retention_days: u64,
    pub max_message_chars: usize,
    pub max_reply_chars: usize,
    pub max_active_replies_per_user: usize,
}

/// `DB_BACKUP_*`: the backups the server takes on a schedule.
#[derive(Debug, Clone, PartialEq)]
pub struct BackupSettings {
    /// Zero turns scheduled backups off.
    pub interval: Duration,
    pub keep: usize,
    pub dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricsLimits {
    /// Ring buffer length per client, and the graph width in samples.
    pub history_samples: usize,
    pub min_spacing: Duration,
    pub max_gpus: usize,
    pub max_string_len: usize,
}

/// What `GET /api/dashboard-config` returns. Field names are the
/// variable names, lowercased, minus the `DASHBOARD_` prefix; mirrored by
/// hand in `frontend/src/api.ts`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DashboardConfig {
    pub poll_interval_ms: u64,
    pub pause_when_hidden: bool,
    pub pairing_poll_interval_ms: u64,
    pub graph_width_px: u64,
    pub graph_height_px: u64,
    pub graph_grid_px: u64,
    pub graph_line_color: String,
    pub graph_grid_color: String,
    pub graph_bg_color: String,
    pub collapsed_max_gpus: u64,
    pub blink_period_ms: u64,
    pub metrics_history_samples: u64,
    pub tick_interval_ms: u64,
    pub pairing_code_ttl_secs: u64,
}

/// Keys that earlier versions read. They're ignored now; say so, rather
/// than let an old `config.env` look like it's still in effect.
const REPLACED_KEYS: &[(&str, &str)] = &[
    ("SERVER_HEARTBEAT_TIMEOUT_MS", "LIVENESS_TIMEOUT_MS"),
    ("SERVER_HEARTBEAT_SWEEP_INTERVAL_MS", "LIVENESS_TIMEOUT_MS"),
    ("SERVER_PAIRING_CODE_TTL_MS", "PAIRING_CODE_TTL_SECS"),
    ("CLIENT_ACK_TIMEOUT_MS", "SERVER_SILENCE_TIMEOUT_MS"),
    ("CLIENT_HEARTBEAT_INTERVAL_MS", "TICK_INTERVAL_MS"),
    ("CLIENT_RECONNECT_INITIAL_BACKOFF_MS", "RECONNECT_BACKOFF_INITIAL_MS"),
    ("CLIENT_RECONNECT_MAX_BACKOFF_MS", "RECONNECT_BACKOFF_MAX_MS"),
];

/// Keys that earlier versions read and that nothing replaces: the test
/// model, which is now the catalog's built-in first entry. A warning, not an
/// error, so a deployment that still sets them keeps starting.
const RETIRED_KEYS: &[&str] = &[
    "TEST_MODEL_ID",
    "TEST_MODEL_NAME",
    "TEST_MODEL_URL",
    "TEST_MODEL_SHA256",
    "TEST_MODEL_SIZE_BYTES",
    "TEST_MODEL_CONTEXT",
];

/// One line per old key that's still set, for a startup warning.
pub fn replaced_keys_in_use(lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    REPLACED_KEYS
        .iter()
        .filter(|(old, _)| lookup(old).is_some())
        .map(|(old, new)| format!("{old} is no longer used (see {new}); remove it from config.env"))
        .chain(RETIRED_KEYS.iter().filter(|key| lookup(key).is_some()).map(|key| {
            format!(
                "{key} is ignored: the catalog is now built in (server/catalog/builtin.json), \
                 plus MODEL_CATALOG_PATH; remove it from config.env"
            )
        }))
        .collect()
}

impl Settings {
    /// Parses and validates everything, returning every problem found (not
    /// just the first), each naming its variable.
    pub fn parse(lookup: impl Fn(&str) -> Option<String>) -> Result<Settings, Vec<String>> {
        let mut p = Parser {
            lookup: &lookup,
            errors: Vec::new(),
        };
        let defaults = ClientSettings::default();

        let port = p.int("SERVER_PORT", 7070, 1);
        if port > u64::from(u16::MAX) {
            p.errors
                .push(format!("SERVER_PORT must be at most {}, got {port}", u16::MAX));
        }
        let debug_logging = match p.string("SERVER_LOG_LEVEL", "info").to_ascii_lowercase().as_str() {
            "info" => false,
            "debug" => true,
            other => {
                p.errors
                    .push(format!("SERVER_LOG_LEVEL must be \"info\" or \"debug\", got {other:?}"));
                false
            }
        };
        let auth_timeout_ms = p.int("SERVER_AUTH_TIMEOUT_MS", 5_000, 1);
        let db_path = p.string("DB_PATH", "data/delegation.db");
        let db_migration_backups_keep = p.int("DB_MIGRATION_BACKUPS_KEEP", 3, 1);
        let backup_hours = p.int_in("DB_BACKUP_INTERVAL_HOURS", 24, 0, 168);
        let backups_keep = p.int_in("DB_BACKUP_KEEP", 7, 1, 100);
        // Next to the database by default, so it's inside the data volume.
        let default_backup_dir = match std::path::Path::new(&db_path).parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join("backups"),
            _ => std::path::PathBuf::from("backups"),
        };
        let backup_dir = p.string("DB_BACKUP_DIR", &default_backup_dir.to_string_lossy());
        let frontend_dir = p.string("FRONTEND_DIR", "frontend/dist");

        // ---- tick and liveness ----
        let tick = p.int("TICK_INTERVAL_MS", defaults.tick_interval_ms, 1);
        let sampler = p.int(
            "SAMPLER_INTERVAL_MS",
            defaults.sampler_interval_ms,
            MIN_SAMPLER_INTERVAL_MS,
        );
        let max_age = p.int("SAMPLE_MAX_AGE_MS", defaults.sample_max_age_ms, 1);
        let liveness = p.int("LIVENESS_TIMEOUT_MS", 4_000, 1);
        let ping = p.int("WS_PING_INTERVAL_MS", 2_000, 1);
        let silence = p.int("SERVER_SILENCE_TIMEOUT_MS", defaults.server_silence_timeout_ms, 1);
        let backoff_initial = p.int("RECONNECT_BACKOFF_INITIAL_MS", defaults.reconnect_backoff_initial_ms, 1);
        let backoff_max = p.int("RECONNECT_BACKOFF_MAX_MS", defaults.reconnect_backoff_max_ms, 1);
        let flush = p.int("LAST_SEEN_FLUSH_INTERVAL_MS", 30_000, 1);

        // ---- metrics ----
        // At least 2: the graph spaces samples width / (capacity - 1) apart.
        let history = p.int("METRICS_HISTORY_SAMPLES", 60, 2);
        let min_spacing = p.int("METRICS_MIN_SPACING_MS", 500, 0);
        let max_gpus = p.int("METRICS_MAX_GPUS", 16, 1);
        let max_string_len = p.int("METRICS_MAX_STRING_LEN", 128, 1);

        // ---- pairing ----
        let pairing_ttl = p.int("PAIRING_CODE_TTL_SECS", 600, 1);
        let pairing_poll = p.int("DASHBOARD_PAIRING_POLL_INTERVAL_MS", 1_500, 1);

        // ---- chat ----
        // Generous: a model's first token can take a while if it has to load.
        let chat_idle = p.int("CHAT_IDLE_TIMEOUT_MS", 120_000, 1);
        let chat_flush = p.int("CHAT_FLUSH_INTERVAL_MS", 3_000, 1);
        let chat_retention_days = p.int("CHAT_RETENTION_DAYS", 0, 0);
        let chat_max_message = p.int("CHAT_MAX_MESSAGE_CHARS", 100_000, 1);
        let chat_max_reply = p.int("CHAT_MAX_REPLY_CHARS", 400_000, 1);
        let chat_max_active = p.int("CHAT_MAX_ACTIVE_REPLIES_PER_USER", 3, 1);

        // ---- jobs ----
        let job_queue_timeout = p.int_in("JOB_QUEUE_TIMEOUT_SECS", 120, 5, 3_600);
        let job_max_attempts = p.int_in("JOB_MAX_ATTEMPTS", 3, 1, 10);
        let job_max_refusals = p.int_in("JOB_MAX_REFUSALS", 5, 1, 50);
        let job_refused_backoff = p.int_in("JOB_REFUSED_BACKOFF_MS", 2_000, 100, 60_000);
        let job_queue_max = p.int_in("JOB_QUEUE_MAX", 200, 1, 10_000);

        // ---- inference (pushed to clients) ----
        let inference_defaults = InferenceSettings::default();
        let inf_progress = p.int(
            "INFERENCE_PROGRESS_INTERVAL_MS",
            inference_defaults.progress_interval_ms,
            MIN_PROGRESS_INTERVAL_MS,
        );
        let inf_idle = p.int("INFERENCE_IDLE_UNLOAD_SECS", inference_defaults.idle_unload_secs, 0);
        let inf_load = p.int(
            "INFERENCE_MODEL_LOAD_TIMEOUT_MS",
            inference_defaults.model_load_timeout_ms,
            MIN_MODEL_LOAD_TIMEOUT_MS,
        );
        let inf_concurrent = p.int_in("INFERENCE_MAX_CONCURRENT", inference_defaults.max_concurrent, 1, 64);
        let inf_max_tokens = p.int_in("INFERENCE_MAX_TOKENS", inference_defaults.max_tokens, 1, 1 << 20);
        let inf_context = p.int_in(
            "INFERENCE_DEFAULT_CONTEXT",
            inference_defaults.default_context,
            MIN_CONTEXT,
            1 << 22,
        );
        let inf_threads = p.int_in("INFERENCE_THREADS", inference_defaults.threads, 0, 1_024);
        let inf_reserve = p.int("INFERENCE_DISK_RESERVE_MB", inference_defaults.disk_reserve_mb, 0);
        let inf_echo = p.bool("INFERENCE_ECHO_MODEL", inference_defaults.echo_model_enabled);
        let inf_fit_margin = p.int("INFERENCE_GPU_FIT_MARGIN_MB", inference_defaults.gpu_fit_margin_mib, 0);
        if inf_fit_margin > 1 << 20 {
            p.errors.push(format!(
                "INFERENCE_GPU_FIT_MARGIN_MB must be at most 1048576, got {inf_fit_margin}"
            ));
        }

        // ---- catalog: built in, then MODEL_CATALOG_PATH ----
        let catalog_path = (p.lookup)("MODEL_CATALOG_PATH").filter(|v| !v.trim().is_empty());
        let catalog_file = match &catalog_path {
            None => Vec::new(),
            Some(path) => match std::fs::read_to_string(path) {
                Ok(text) => match catalog_from_json(&text, inf_max_tokens, Origin::File) {
                    Ok(entries) => entries,
                    Err(errors) => {
                        p.errors
                            .extend(errors.into_iter().map(|e| format!("MODEL_CATALOG_PATH ({path}): {e}")));
                        Vec::new()
                    }
                },
                Err(e) => {
                    p.errors.push(format!("MODEL_CATALOG_PATH: couldn't read {path}: {e}"));
                    Vec::new()
                }
            },
        };
        // No overrides: a different file behind an id clients already have
        // is exactly what ids exist to prevent.
        for item in &catalog_file {
            if catalog::builtin().iter().any(|b| b.spec.id == item.spec.id) {
                p.errors.push(format!(
                    "MODEL_CATALOG_PATH: {:?} is a built-in catalog id; built-in entries can't be replaced, \
                     give yours a different id",
                    item.spec.id
                ));
            }
        }

        // ---- http: origins, cookies, client IPs ----
        // No default origin: every deployment has its own, and a wrong one breaks
        // logins (the Origin check) and reset links.
        let public_origin = p.required_origin("PUBLIC_ORIGIN");
        let extra_origins = p.origin_list("EXTRA_ALLOWED_ORIGINS");
        let cookie_secure = p.bool("COOKIE_SECURE", true);
        // Off unless the deployment says every request comes through Cloudflare:
        // trusting the header anywhere else lets anyone forge their address.
        let trust_cf_ip = p.bool("TRUST_CF_CONNECTING_IP", false);

        // ---- auth ----
        let idle_hours = p.int("SESSION_IDLE_TIMEOUT_HOURS", 168, 1);
        let absolute_days = p.int("SESSION_ABSOLUTE_TIMEOUT_DAYS", 30, 1);
        let short_hours = p.int("SESSION_SHORT_TIMEOUT_HOURS", 12, 1);
        let touch_secs = p.int("SESSION_TOUCH_INTERVAL_SECS", 300, 1);
        let password_min = p.int("AUTH_PASSWORD_MIN_LEN", 12, 1);
        let password_max = p.int("AUTH_PASSWORD_MAX_LEN", 256, 1);
        let argon2_memory = p.int("AUTH_ARGON2_MEMORY_KIB", 19_456, 8);
        let argon2_iterations = p.int("AUTH_ARGON2_ITERATIONS", 2, 1);
        let argon2_parallelism = p.int("AUTH_ARGON2_PARALLELISM", 1, 1);
        let login_max = p.int("AUTH_LOGIN_MAX_FAILURES", 5, 1);
        let login_max_ip = p.int("AUTH_LOGIN_MAX_FAILURES_PER_IP", 20, 1);
        let login_window = p.int("AUTH_LOGIN_WINDOW_SECS", 900, 1);
        let enroll_max_ip = p.int("ENROLL_MAX_ATTEMPTS_PER_IP", 10, 1);
        let signup_enabled = p.bool("AUTH_SIGNUP_ENABLED", true);
        let signup_max_ip = p.int("AUTH_SIGNUP_MAX_PER_IP", 5, 1);
        let signup_window = p.int("AUTH_SIGNUP_WINDOW_SECS", 3_600, 1);
        let reset_ttl_hours = p.int("PASSWORD_RESET_TTL_HOURS", 24, 1);

        // ---- dashboard ----
        let poll = p.int("DASHBOARD_POLL_INTERVAL_MS", 1_000, 1);
        let pause_when_hidden = p.bool("DASHBOARD_PAUSE_WHEN_HIDDEN", true);
        let graph_width = p.int("DASHBOARD_GRAPH_WIDTH_PX", 120, 1);
        let graph_height = p.int("DASHBOARD_GRAPH_HEIGHT_PX", 40, 1);
        let graph_grid = p.int("DASHBOARD_GRAPH_GRID_PX", 10, 1);
        let line_color = p.color("DASHBOARD_GRAPH_LINE_COLOR", "#00ff00");
        let grid_color = p.color("DASHBOARD_GRAPH_GRID_COLOR", "#008040");
        let bg_color = p.color("DASHBOARD_GRAPH_BG_COLOR", "#000000");
        let collapsed_max_gpus = p.int("DASHBOARD_COLLAPSED_MAX_GPUS", 1, 0);
        let blink_period = p.int("DASHBOARD_BLINK_PERIOD_MS", 1_000, 1);

        // ---- cross-variable rules ----
        p.at_least_twice("SAMPLE_MAX_AGE_MS", max_age, "SAMPLER_INTERVAL_MS", sampler);
        p.at_least_twice("LIVENESS_TIMEOUT_MS", liveness, "TICK_INTERVAL_MS", tick);
        p.at_least_twice("SERVER_SILENCE_TIMEOUT_MS", silence, "WS_PING_INTERVAL_MS", ping);
        if backoff_max < backoff_initial {
            p.errors.push(format!(
                "RECONNECT_BACKOFF_MAX_MS ({backoff_max}) must be at least RECONNECT_BACKOFF_INITIAL_MS ({backoff_initial})"
            ));
        }
        // A pinned job waits for its client to come back. It must be able
        // to wait out at least one full reconnect cycle.
        if u64::from(job_queue_timeout) * 1_000 < backoff_max + liveness {
            p.errors.push(format!(
                "JOB_QUEUE_TIMEOUT_SECS ({job_queue_timeout}) x 1000 must be at least RECONNECT_BACKOFF_MAX_MS \
                 ({backoff_max}) + LIVENESS_TIMEOUT_MS ({liveness}), or a job waiting for its client could fail \
                 before the client finishes one reconnect cycle"
            ));
        }
        if min_spacing >= tick {
            p.errors.push(format!(
                "METRICS_MIN_SPACING_MS ({min_spacing}) must be less than TICK_INTERVAL_MS ({tick}), \
                 or every sample would be dropped"
            ));
        }
        let builtin_contexts = catalog::builtin().iter().map(|b| {
            (
                format!("the built-in model {}'s context", b.spec.id),
                b.spec.context_length.unwrap_or(0),
            )
        });
        for (what, context) in
            std::iter::once(("INFERENCE_DEFAULT_CONTEXT".to_string(), inf_context)).chain(builtin_contexts)
        {
            if inf_max_tokens >= context {
                p.errors.push(format!(
                    "INFERENCE_MAX_TOKENS ({inf_max_tokens}) must be less than {what} ({context}), \
                     or no prompt would fit next to the reply"
                ));
            }
        }
        if password_max < password_min {
            p.errors.push(format!(
                "AUTH_PASSWORD_MAX_LEN ({password_max}) must be at least AUTH_PASSWORD_MIN_LEN ({password_min})"
            ));
        }
        // Argon2's own limits: lanes up to 2^24 - 1, and at least 8 KiB of memory per lane.
        let argon2 = Argon2Settings {
            memory_kib: u32::try_from(argon2_memory).unwrap_or(u32::MAX),
            iterations: u32::try_from(argon2_iterations).unwrap_or(u32::MAX),
            parallelism: u32::try_from(argon2_parallelism).unwrap_or(u32::MAX),
        };
        if argon2_parallelism > 0xff_ffff {
            p.errors.push(format!(
                "AUTH_ARGON2_PARALLELISM must be at most 16777215, got {argon2_parallelism}"
            ));
        } else if argon2_memory < 8 * argon2_parallelism {
            p.errors.push(format!(
                "AUTH_ARGON2_MEMORY_KIB ({argon2_memory}) must be at least 8 x AUTH_ARGON2_PARALLELISM ({argon2_parallelism}), \
                 i.e. at least {}",
                8 * argon2_parallelism
            ));
        } else if argon2::Params::new(argon2.memory_kib, argon2.iterations, argon2.parallelism, None).is_err() {
            p.errors.push(format!(
                "AUTH_ARGON2_MEMORY_KIB ({argon2_memory}), AUTH_ARGON2_ITERATIONS ({argon2_iterations}) and \
                 AUTH_ARGON2_PARALLELISM ({argon2_parallelism}) aren't valid Argon2 parameters"
            ));
        }

        if !p.errors.is_empty() {
            return Err(p.errors);
        }
        Ok(Settings {
            port: port as u16,
            debug_logging,
            auth_timeout: Duration::from_millis(auth_timeout_ms),
            db_path,
            db_migration_backups_keep: db_migration_backups_keep as usize,
            db_backups: BackupSettings {
                interval: Duration::from_secs(u64::from(backup_hours) * 3_600),
                keep: backups_keep as usize,
                dir: backup_dir,
            },
            frontend_dir,
            client: ClientSettings {
                tick_interval_ms: tick,
                sampler_interval_ms: sampler,
                sample_max_age_ms: max_age,
                server_silence_timeout_ms: silence,
                reconnect_backoff_initial_ms: backoff_initial,
                reconnect_backoff_max_ms: backoff_max,
                inference: InferenceSettings {
                    progress_interval_ms: inf_progress,
                    idle_unload_secs: inf_idle,
                    model_load_timeout_ms: inf_load,
                    max_concurrent: inf_concurrent,
                    max_tokens: inf_max_tokens,
                    default_context: inf_context,
                    threads: inf_threads,
                    disk_reserve_mb: inf_reserve,
                    echo_model_enabled: inf_echo,
                    gpu_fit_margin_mib: inf_fit_margin,
                },
            },
            catalog_file,
            liveness_timeout: Duration::from_millis(liveness),
            ws_ping_interval: Duration::from_millis(ping),
            last_seen_flush_interval: Duration::from_millis(flush),
            metrics: MetricsLimits {
                history_samples: history as usize,
                min_spacing: Duration::from_millis(min_spacing),
                max_gpus: max_gpus as usize,
                max_string_len: max_string_len as usize,
            },
            pairing_code_ttl_secs: pairing_ttl,
            chat: ChatSettings {
                idle_timeout: Duration::from_millis(chat_idle),
                flush_interval: Duration::from_millis(chat_flush),
                retention_days: chat_retention_days,
                max_message_chars: chat_max_message as usize,
                max_reply_chars: chat_max_reply as usize,
                max_active_replies_per_user: chat_max_active as usize,
            },
            jobs: JobSettings {
                queue_timeout: Duration::from_secs(u64::from(job_queue_timeout)),
                max_attempts: job_max_attempts,
                max_refusals: job_max_refusals,
                refused_backoff: Duration::from_millis(u64::from(job_refused_backoff)),
                queue_max: job_queue_max as usize,
            },
            http: HttpSettings {
                public_origin,
                extra_allowed_origins: extra_origins,
                cookie_secure,
                trust_cf_connecting_ip: trust_cf_ip,
            },
            auth: AuthSettings {
                session_idle_timeout: hours(idle_hours),
                session_absolute_timeout: hours(absolute_days.saturating_mul(24)),
                remember_days: absolute_days,
                session_short_timeout: hours(short_hours),
                session_touch_interval: Duration::from_secs(touch_secs),
                password_min_len: password_min as usize,
                password_max_len: password_max as usize,
                argon2,
                login_max_failures: login_max as usize,
                login_max_failures_per_ip: login_max_ip as usize,
                login_window: Duration::from_secs(login_window),
                enroll_max_attempts_per_ip: enroll_max_ip as usize,
                signup_enabled,
                signup_max_per_ip: signup_max_ip as usize,
                signup_window: Duration::from_secs(signup_window),
                password_reset_ttl: hours(reset_ttl_hours),
            },
            dashboard: DashboardConfig {
                poll_interval_ms: poll,
                pause_when_hidden,
                pairing_poll_interval_ms: pairing_poll,
                graph_width_px: graph_width,
                graph_height_px: graph_height,
                graph_grid_px: graph_grid,
                graph_line_color: line_color,
                graph_grid_color: grid_color,
                graph_bg_color: bg_color,
                collapsed_max_gpus,
                blink_period_ms: blink_period,
                metrics_history_samples: history,
                tick_interval_ms: tick,
                pairing_code_ttl_secs: pairing_ttl,
            },
        })
    }

    /// The effective configuration, for the startup log.
    pub fn summary(&self) -> Vec<String> {
        let c = &self.client;
        let m = &self.metrics;
        let d = &self.dashboard;
        let a = &self.auth;
        vec![
            format!(
                "server: port {}, log level {}, auth timeout {} ms, db {} (keeping {} pre-migration backups), \
                 frontend {}",
                self.port,
                if self.debug_logging { "debug" } else { "info" },
                self.auth_timeout.as_millis(),
                self.db_path,
                self.db_migration_backups_keep,
                self.frontend_dir
            ),
            if self.db_backups.interval.is_zero() {
                "scheduled db backups: off".to_string()
            } else {
                format!(
                    "scheduled db backups: every {} h to {}, keeping {}",
                    self.db_backups.interval.as_secs() / 3_600,
                    self.db_backups.dir,
                    self.db_backups.keep
                )
            },
            format!(
                "pushed to clients: tick {} ms, sampler {} ms, sample max age {} ms, server silence timeout {} ms, \
                 reconnect backoff {}..{} ms",
                c.tick_interval_ms,
                c.sampler_interval_ms,
                c.sample_max_age_ms,
                c.server_silence_timeout_ms,
                c.reconnect_backoff_initial_ms,
                c.reconnect_backoff_max_ms
            ),
            format!(
                "liveness: timeout {} ms, ws ping every {} ms, last_seen flush every {} ms",
                self.liveness_timeout.as_millis(),
                self.ws_ping_interval.as_millis(),
                self.last_seen_flush_interval.as_millis()
            ),
            format!(
                "metrics: {} samples per client, min spacing {} ms, max {} GPUs, max string length {}",
                m.history_samples,
                m.min_spacing.as_millis(),
                m.max_gpus,
                m.max_string_len
            ),
            format!(
                "pairing: code TTL {} s, dashboard polls its status every {} ms",
                self.pairing_code_ttl_secs, d.pairing_poll_interval_ms
            ),
            format!(
                "chat: idle timeout {} ms, flush every {} ms, retention {}, max message {} chars, \
                 max reply {} chars, {} active repl(ies) per user",
                self.chat.idle_timeout.as_millis(),
                self.chat.flush_interval.as_millis(),
                match self.chat.retention_days {
                    0 => "forever".to_string(),
                    days => format!("{days} day(s)"),
                },
                self.chat.max_message_chars,
                self.chat.max_reply_chars,
                self.chat.max_active_replies_per_user
            ),
            format!(
                "jobs: wait up to {} s in the queue, {} attempt(s), {} refusal(s) in a row, {} ms backoff after \
                 a refusal, at most {} queued",
                self.jobs.queue_timeout.as_secs(),
                self.jobs.max_attempts,
                self.jobs.max_refusals,
                self.jobs.refused_backoff.as_millis(),
                self.jobs.queue_max
            ),
            format!(
                "inference (pushed to clients): {} at once, max {} tokens, default context {}, threads {}, \
                 unload after {} s idle, load timeout {} ms, progress every {} ms, disk reserve {} MiB, echo model {}",
                c.inference.max_concurrent,
                c.inference.max_tokens,
                c.inference.default_context,
                match c.inference.threads {
                    0 => "auto".to_string(),
                    n => n.to_string(),
                },
                c.inference.idle_unload_secs,
                c.inference.model_load_timeout_ms,
                c.inference.progress_interval_ms,
                c.inference.disk_reserve_mb,
                if c.inference.echo_model_enabled { "on" } else { "off" }
            ),
            {
                let describe = |items: &[CatalogItem]| {
                    items
                        .iter()
                        .map(|i| {
                            format!(
                                "{} ({}, {} bytes, context {})",
                                i.spec.id,
                                i.spec.display_name,
                                i.spec.source.size_bytes,
                                i.spec.context_length.unwrap_or(0)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let builtin = catalog::builtin();
                format!(
                    "catalog: {} built in: {}{}",
                    builtin.len(),
                    describe(builtin),
                    if self.catalog_file.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "; plus {} from MODEL_CATALOG_PATH: {}",
                            self.catalog_file.len(),
                            describe(&self.catalog_file)
                        )
                    }
                )
            },
            format!(
                "http: public origin {}, extra origins [{}], secure cookie {}, trust CF-Connecting-IP {}",
                self.http.public_origin,
                self.http.extra_allowed_origins.join(", "),
                self.http.cookie_secure,
                self.http.trust_cf_connecting_ip
            ),
            format!(
                "auth: sign-up {}, sessions idle {} h / remember-me {} d / otherwise {} h, touch every {} s, \
                 passwords {}..{} chars, argon2id m={} KiB t={} p={}, reset links valid {} h",
                if a.signup_enabled { "enabled" } else { "disabled" },
                a.session_idle_timeout.as_secs() / 3600,
                a.remember_days,
                a.session_short_timeout.as_secs() / 3600,
                a.session_touch_interval.as_secs(),
                a.password_min_len,
                a.password_max_len,
                a.argon2.memory_kib,
                a.argon2.iterations,
                a.argon2.parallelism,
                a.password_reset_ttl.as_secs() / 3600
            ),
            format!(
                "rate limits: {} failed logins per username+IP and {} per IP every {} s, {} enrolls per IP \
                 in the same window, {} sign-ups per IP every {} s",
                a.login_max_failures,
                a.login_max_failures_per_ip,
                a.login_window.as_secs(),
                a.enroll_max_attempts_per_ip,
                a.signup_max_per_ip,
                a.signup_window.as_secs()
            ),
            format!(
                "dashboard: poll every {} ms, pause when hidden {}, graph {}x{} px grid {} px, \
                 colours line {} grid {} bg {}, {} GPU(s) when collapsed, blink every {} ms",
                d.poll_interval_ms,
                d.pause_when_hidden,
                d.graph_width_px,
                d.graph_height_px,
                d.graph_grid_px,
                d.graph_line_color,
                d.graph_grid_color,
                d.graph_bg_color,
                d.collapsed_max_gpus,
                d.blink_period_ms
            ),
        ]
    }
}

impl Settings {
    /// Valid but probably unintended combinations, for startup warnings.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.http.cookie_secure && self.http.public_origin.starts_with("http://") {
            warnings.push(format!(
                "COOKIE_SECURE is true but PUBLIC_ORIGIN ({}) is plain http: browsers won't send the session \
                 cookie except on localhost. Set COOKIE_SECURE=false for plain-http deployments.",
                self.http.public_origin
            ));
        }
        warnings
    }
}

/// One catalog entry, in `server/catalog/builtin.json` or the
/// `MODEL_CATALOG_PATH` file.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogFileEntry {
    id: String,
    name: String,
    url: String,
    sha256: String,
    size_bytes: u64,
    #[serde(default)]
    context: Option<u32>,
    #[serde(default)]
    min_runtime_version: Option<String>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    parameters: Option<String>,
    #[serde(default)]
    quantization: Option<String>,
    /// Where it lives on the Hugging Face Hub. When set, `url` must be the
    /// one it implies, so the two can't drift apart.
    #[serde(default)]
    hf: Option<HfRef>,
}

/// A catalog file (built in, or at `MODEL_CATALOG_PATH`): a JSON array of
/// entries, every one checked the same way. Every problem is reported.
pub fn catalog_from_json(text: &str, max_tokens: u32, origin: Origin) -> Result<Vec<CatalogItem>, Vec<String>> {
    let entries: Vec<CatalogFileEntry> = serde_json::from_str(text).map_err(|e| vec![format!("invalid JSON: {e}")])?;
    let mut errors = Vec::new();
    let mut items: Vec<CatalogItem> = Vec::new();
    for (i, e) in entries.into_iter().enumerate() {
        let at = format!("entry {} ({:?})", i + 1, e.id);
        if !valid_model_id(&e.id) {
            errors.push(format!("{at}: id must be lowercase letters, digits, '.', '_' and '-'"));
        }
        if items.iter().any(|i| i.spec.id == e.id) {
            errors.push(format!("{at}: the id is used twice"));
        }
        if e.name.is_empty() || e.name.chars().count() > 200 {
            errors.push(format!("{at}: name must be 1 to 200 characters"));
        }
        if !e.url.starts_with("https://") || e.url.len() <= "https://".len() || e.url.contains(char::is_whitespace) {
            errors.push(format!("{at}: url must be an https:// URL"));
        }
        let sha = e.sha256.to_ascii_lowercase();
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            errors.push(format!("{at}: sha256 must be 64 hex digits"));
        }
        if e.size_bytes == 0 {
            errors.push(format!("{at}: size_bytes must be at least 1"));
        }
        let context = e.context.unwrap_or(4_096);
        if !(MIN_CONTEXT..=1 << 22).contains(&context) {
            errors.push(format!("{at}: context must be between {MIN_CONTEXT} and {}", 1 << 22));
        } else if max_tokens >= context {
            errors.push(format!(
                "{at}: context ({context}) must be more than INFERENCE_MAX_TOKENS ({max_tokens})"
            ));
        }
        if let Some(v) = &e.min_runtime_version {
            if protocol::LlamaCppVersion::parse(v).is_none() {
                errors.push(format!("{at}: min_runtime_version must look like \"b12110\""));
            }
        }
        if let Some(hf) = &e.hf {
            let problems = hf.problems();
            if problems.is_empty() && e.url != hf.url() {
                errors.push(format!("{at}: url must be {} to match hf", hf.url()));
            }
            errors.extend(problems.into_iter().map(|problem| format!("{at}: {problem}")));
        }
        let spec = ModelSpec {
            id: e.id,
            display_name: e.name,
            backend: Backend::LlamaCpp,
            source: ModelSource {
                url: e.url,
                sha256: sha,
                size_bytes: e.size_bytes,
            },
            context_length: Some(context),
            meta: ModelMeta {
                family: e.family,
                parameters: e.parameters,
                quantization: e.quantization,
            },
            min_runtime_version: e.min_runtime_version,
        };
        items.push(CatalogItem { spec, hf: e.hf, origin });
    }
    if errors.is_empty() {
        Ok(items)
    } else {
        Err(errors)
    }
}

fn hours(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(3600))
}

/// `scheme://host[:port]` as a browser sends it in `Origin`: lowercase, no
/// path, no default port. None if it isn't an http(s) origin.
pub fn normalize_origin(raw: &str) -> Option<String> {
    let value = raw.trim().trim_end_matches('/');
    let (scheme, authority) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => ":443",
        "http" => ":80",
        _ => return None,
    };
    let authority = authority.to_ascii_lowercase();
    if authority.is_empty() || authority.contains(|c: char| matches!(c, '/' | '?' | '#' | '@') || c.is_whitespace()) {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        // An IPv6 literal's colons sit inside brackets.
        Some((host, port)) if !port.contains(']') => (host, Some(port)),
        _ => (authority.as_str(), None),
    };
    if host.is_empty() || port.is_some_and(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let authority = authority.strip_suffix(default_port).unwrap_or(&authority);
    Some(format!("{scheme}://{authority}"))
}

struct Parser<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    errors: Vec<String>,
}

impl Parser<'_> {
    fn string(&mut self, key: &str, default: &str) -> String {
        (self.lookup)(key)
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| default.to_string())
    }

    /// A whole number of at least `min`. On error, records it and returns
    /// the default so later cross-checks still have something to compare.
    fn int(&mut self, key: &str, default: u64, min: u64) -> u64 {
        let Some(raw) = (self.lookup)(key) else {
            return default;
        };
        match raw.trim().parse::<u64>() {
            Ok(n) if n >= min => n,
            Ok(n) => {
                self.errors.push(format!("{key} must be at least {min}, got {n}"));
                default
            }
            Err(_) => {
                self.errors
                    .push(format!("{key} must be a whole number (at least {min}), got {raw:?}"));
                default
            }
        }
    }

    /// A whole number from `min` to `max`, for the u32 settings.
    fn int_in(&mut self, key: &str, default: u32, min: u32, max: u32) -> u32 {
        let n = self.int(key, u64::from(default), u64::from(min));
        if n > u64::from(max) {
            self.errors.push(format!("{key} must be at most {max}, got {n}"));
            return default;
        }
        n as u32
    }

    fn bool(&mut self, key: &str, default: bool) -> bool {
        let Some(raw) = (self.lookup)(key) else {
            return default;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => {
                self.errors.push(format!("{key} must be true or false, got {raw:?}"));
                default
            }
        }
    }

    /// `#rgb` or `#rrggbb`, normalised to lowercase.
    fn color(&mut self, key: &str, default: &str) -> String {
        let Some(raw) = (self.lookup)(key) else {
            return default.to_string();
        };
        let value = raw.trim();
        let hex = value.strip_prefix('#').unwrap_or("");
        if (hex.len() == 3 || hex.len() == 6) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            value.to_ascii_lowercase()
        } else {
            self.errors
                .push(format!("{key} must be a hex colour like #0f0 or #00ff00, got {raw:?}"));
            default.to_string()
        }
    }

    fn origin(&mut self, key: &str, default: &str) -> String {
        let raw = self.string(key, default);
        normalize_origin(&raw).unwrap_or_else(|| {
            self.errors.push(format!(
                "{key} must be an origin like https://example.com or http://localhost:5173 (no path), got {raw:?}"
            ));
            default.to_string()
        })
    }

    /// An origin with no default: a missing one is an error.
    fn required_origin(&mut self, key: &str) -> String {
        const PLACEHOLDER: &str = "https://example.invalid";
        if (self.lookup)(key).is_none_or(|v| v.trim().is_empty()) {
            self.errors.push(format!(
                "{key} is required: the site's origin as browsers see it, e.g. https://delegation.example.com \
                 or http://127.0.0.1:7070 (no path)"
            ));
            return PLACEHOLDER.to_string();
        }
        self.origin(key, PLACEHOLDER)
    }

    /// Comma-separated origins; blank entries are skipped.
    fn origin_list(&mut self, key: &str) -> Vec<String> {
        let raw = self.string(key, "");
        let mut origins = Vec::new();
        for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            match normalize_origin(entry) {
                Some(origin) => origins.push(origin),
                None => self.errors.push(format!(
                    "{key} must be comma-separated origins like http://localhost:5173 (no paths), got {entry:?}"
                )),
            }
        }
        origins
    }

    fn at_least_twice(&mut self, key: &str, value: u64, other_key: &str, other: u64) {
        if value < other.saturating_mul(2) {
            self.errors.push(format!(
                "{key} ({value}) must be at least 2 x {other_key} ({other}), i.e. at least {}",
                other.saturating_mul(2)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The origin `parse` supplies when a test doesn't set PUBLIC_ORIGIN (which has no default).
    const TEST_ORIGIN: &str = "https://delegation.test";

    fn parse(pairs: &[(&str, &str)]) -> Result<Settings, Vec<String>> {
        let mut map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        map.entry("PUBLIC_ORIGIN".into()).or_insert_with(|| TEST_ORIGIN.into());
        Settings::parse(|key| map.get(key).cloned())
    }

    /// Asserts the config is rejected and the only error names `key`.
    fn rejects(pairs: &[(&str, &str)], key: &str) {
        let errors = parse(pairs).expect_err("expected the config to be rejected");
        assert_eq!(errors.len(), 1, "expected exactly one error, got {errors:?}");
        assert!(errors[0].starts_with(key), "error should name {key}: {:?}", errors[0]);
    }

    #[test]
    fn parses_dotenv_lines() {
        let map = parse_dotenv("# comment\n\nA=1\nexport B = two \nC=\"quoted\"\nD='single'\nnot a pair\n");
        assert_eq!(map.get("A").map(String::as_str), Some("1"));
        assert_eq!(map.get("B").map(String::as_str), Some("two"));
        assert_eq!(map.get("C").map(String::as_str), Some("quoted"));
        assert_eq!(map.get("D").map(String::as_str), Some("single"));
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn empty_config_gives_the_documented_defaults() {
        let s = parse(&[]).unwrap();
        assert_eq!(s.port, 7070);
        assert!(!s.debug_logging);
        assert_eq!(s.client, ClientSettings::default());
        assert_eq!(s.client.inference, InferenceSettings::default());
        assert!(s.catalog_file.is_empty(), "only the built-in catalog");
        assert_eq!(s.liveness_timeout, Duration::from_millis(4_000));
        assert_eq!(s.ws_ping_interval, Duration::from_millis(2_000));
        assert_eq!(s.last_seen_flush_interval, Duration::from_millis(30_000));
        assert_eq!(
            s.metrics,
            MetricsLimits {
                history_samples: 60,
                min_spacing: Duration::from_millis(500),
                max_gpus: 16,
                max_string_len: 128,
            }
        );
        assert_eq!(s.pairing_code_ttl_secs, 600);
        assert_eq!(
            s.chat,
            ChatSettings {
                idle_timeout: Duration::from_millis(120_000),
                flush_interval: Duration::from_millis(3_000),
                retention_days: 0,
                max_message_chars: 100_000,
                max_reply_chars: 400_000,
                max_active_replies_per_user: 3,
            }
        );
        assert_eq!(
            s.jobs,
            JobSettings {
                queue_timeout: Duration::from_secs(120),
                max_attempts: 3,
                max_refusals: 5,
                refused_backoff: Duration::from_millis(2_000),
                queue_max: 200,
            }
        );
        assert_eq!(
            s.http,
            HttpSettings {
                public_origin: TEST_ORIGIN.into(),
                extra_allowed_origins: vec![],
                cookie_secure: true,
                trust_cf_connecting_ip: false,
            }
        );
        assert_eq!(
            s.auth,
            AuthSettings {
                session_idle_timeout: Duration::from_secs(168 * 3600),
                session_absolute_timeout: Duration::from_secs(30 * 24 * 3600),
                remember_days: 30,
                session_short_timeout: Duration::from_secs(12 * 3600),
                session_touch_interval: Duration::from_secs(300),
                password_min_len: 12,
                password_max_len: 256,
                argon2: Argon2Settings {
                    memory_kib: 19_456,
                    iterations: 2,
                    parallelism: 1,
                },
                login_max_failures: 5,
                login_max_failures_per_ip: 20,
                login_window: Duration::from_secs(900),
                enroll_max_attempts_per_ip: 10,
                signup_enabled: true,
                signup_max_per_ip: 5,
                signup_window: Duration::from_secs(3600),
                password_reset_ttl: Duration::from_secs(24 * 3600),
            }
        );
        assert!(s.warnings().is_empty());
        assert_eq!(
            s.dashboard,
            DashboardConfig {
                poll_interval_ms: 1_000,
                pause_when_hidden: true,
                pairing_poll_interval_ms: 1_500,
                graph_width_px: 120,
                graph_height_px: 40,
                graph_grid_px: 10,
                graph_line_color: "#00ff00".into(),
                graph_grid_color: "#008040".into(),
                graph_bg_color: "#000000".into(),
                collapsed_max_gpus: 1,
                blink_period_ms: 1_000,
                metrics_history_samples: 60,
                tick_interval_ms: 1_000,
                pairing_code_ttl_secs: 600,
            }
        );
    }

    #[test]
    fn values_override_defaults_and_reach_the_dashboard_config() {
        let s = parse(&[
            ("TICK_INTERVAL_MS", "2000"),
            ("METRICS_HISTORY_SAMPLES", "120"),
            ("DASHBOARD_PAUSE_WHEN_HIDDEN", "false"),
            ("DASHBOARD_GRAPH_LINE_COLOR", "#0F0"),
            ("PAIRING_CODE_TTL_SECS", "300"),
            ("SERVER_LOG_LEVEL", "DEBUG"),
        ])
        .unwrap();
        assert_eq!(s.client.tick_interval_ms, 2_000);
        assert_eq!(s.dashboard.tick_interval_ms, 2_000);
        assert_eq!(s.metrics.history_samples, 120);
        assert_eq!(s.dashboard.metrics_history_samples, 120);
        assert!(!s.dashboard.pause_when_hidden);
        assert_eq!(s.dashboard.graph_line_color, "#0f0");
        assert_eq!(s.dashboard.pairing_code_ttl_secs, 300);
        assert!(s.debug_logging);
    }

    #[test]
    fn rejects_malformed_single_values() {
        rejects(&[("TICK_INTERVAL_MS", "fast")], "TICK_INTERVAL_MS");
        rejects(&[("TICK_INTERVAL_MS", "-5")], "TICK_INTERVAL_MS");
        rejects(&[("WS_PING_INTERVAL_MS", "0")], "WS_PING_INTERVAL_MS");
        rejects(&[("SAMPLER_INTERVAL_MS", "199")], "SAMPLER_INTERVAL_MS");
        rejects(&[("METRICS_HISTORY_SAMPLES", "1")], "METRICS_HISTORY_SAMPLES");
        rejects(&[("DASHBOARD_GRAPH_WIDTH_PX", "0")], "DASHBOARD_GRAPH_WIDTH_PX");
        rejects(&[("DASHBOARD_GRAPH_HEIGHT_PX", "4.5")], "DASHBOARD_GRAPH_HEIGHT_PX");
        rejects(&[("DASHBOARD_GRAPH_GRID_COLOR", "green")], "DASHBOARD_GRAPH_GRID_COLOR");
        rejects(&[("DASHBOARD_GRAPH_BG_COLOR", "#00000")], "DASHBOARD_GRAPH_BG_COLOR");
        rejects(&[("DASHBOARD_GRAPH_LINE_COLOR", "#ggg")], "DASHBOARD_GRAPH_LINE_COLOR");
        rejects(
            &[("DASHBOARD_PAUSE_WHEN_HIDDEN", "maybe")],
            "DASHBOARD_PAUSE_WHEN_HIDDEN",
        );
        rejects(&[("SERVER_PORT", "70000")], "SERVER_PORT");
        rejects(&[("SERVER_LOG_LEVEL", "trace")], "SERVER_LOG_LEVEL");
        // Zero is allowed where it means "none" or "off".
        assert!(parse(&[("DASHBOARD_COLLAPSED_MAX_GPUS", "0"), ("METRICS_MIN_SPACING_MS", "0")]).is_ok());
    }

    #[test]
    fn sample_max_age_must_cover_two_sampler_intervals() {
        rejects(&[("SAMPLER_INTERVAL_MS", "2000")], "SAMPLE_MAX_AGE_MS");
        rejects(&[("SAMPLE_MAX_AGE_MS", "999")], "SAMPLE_MAX_AGE_MS");
        assert!(parse(&[("SAMPLE_MAX_AGE_MS", "1000")]).is_ok());
    }

    #[test]
    fn liveness_timeout_must_cover_two_ticks() {
        rejects(&[("LIVENESS_TIMEOUT_MS", "1999")], "LIVENESS_TIMEOUT_MS");
        // Raising the tick alone breaks the default liveness timeout.
        rejects(&[("TICK_INTERVAL_MS", "2500")], "LIVENESS_TIMEOUT_MS");
        assert!(parse(&[("LIVENESS_TIMEOUT_MS", "2000")]).is_ok());
    }

    #[test]
    fn server_silence_timeout_must_cover_two_pings() {
        rejects(&[("WS_PING_INTERVAL_MS", "3001")], "SERVER_SILENCE_TIMEOUT_MS");
        rejects(&[("SERVER_SILENCE_TIMEOUT_MS", "3999")], "SERVER_SILENCE_TIMEOUT_MS");
        assert!(parse(&[("SERVER_SILENCE_TIMEOUT_MS", "4000")]).is_ok());
    }

    #[test]
    fn backoff_max_must_not_be_below_initial() {
        rejects(&[("RECONNECT_BACKOFF_INITIAL_MS", "60000")], "RECONNECT_BACKOFF_MAX_MS");
        assert!(parse(&[("RECONNECT_BACKOFF_INITIAL_MS", "30000")]).is_ok());
    }

    #[test]
    fn job_settings_have_ranges_and_the_queue_timeout_covers_a_reconnect() {
        for (key, low, high) in [
            ("JOB_QUEUE_TIMEOUT_SECS", "4", "3601"),
            ("JOB_MAX_ATTEMPTS", "0", "11"),
            ("JOB_MAX_REFUSALS", "0", "51"),
            ("JOB_REFUSED_BACKOFF_MS", "99", "60001"),
            ("JOB_QUEUE_MAX", "0", "10001"),
        ] {
            rejects(&[(key, low)], key);
            rejects(&[(key, high)], key);
        }
        let s = parse(&[
            ("JOB_QUEUE_TIMEOUT_SECS", "3600"),
            ("JOB_MAX_ATTEMPTS", "10"),
            ("JOB_MAX_REFUSALS", "1"),
            ("JOB_REFUSED_BACKOFF_MS", "100"),
            ("JOB_QUEUE_MAX", "1"),
        ])
        .unwrap();
        assert_eq!(s.jobs.queue_timeout, Duration::from_secs(3_600));
        assert_eq!((s.jobs.max_attempts, s.jobs.max_refusals, s.jobs.queue_max), (10, 1, 1));

        // The defaults: 120 000 >= 30 000 + 4 000. A queue timeout shorter
        // than one reconnect cycle is refused, whichever side moves.
        let errors = parse(&[("JOB_QUEUE_TIMEOUT_SECS", "33")]).unwrap_err();
        assert_eq!(
            errors,
            vec![
                "JOB_QUEUE_TIMEOUT_SECS (33) x 1000 must be at least RECONNECT_BACKOFF_MAX_MS (30000) + \
                  LIVENESS_TIMEOUT_MS (4000), or a job waiting for its client could fail before the client \
                  finishes one reconnect cycle"
                    .to_string()
            ]
        );
        assert!(parse(&[("JOB_QUEUE_TIMEOUT_SECS", "34")]).is_ok());
        rejects(&[("RECONNECT_BACKOFF_MAX_MS", "120000")], "JOB_QUEUE_TIMEOUT_SECS");
        assert!(parse(&[("RECONNECT_BACKOFF_MAX_MS", "116000")]).is_ok());
    }

    #[test]
    fn min_spacing_must_be_below_the_tick() {
        rejects(&[("METRICS_MIN_SPACING_MS", "1000")], "METRICS_MIN_SPACING_MS");
        rejects(
            &[("TICK_INTERVAL_MS", "500"), ("LIVENESS_TIMEOUT_MS", "4000")],
            "METRICS_MIN_SPACING_MS",
        );
        assert!(parse(&[("METRICS_MIN_SPACING_MS", "999")]).is_ok());
    }

    #[test]
    fn reports_every_problem_at_once() {
        let errors = parse(&[("TICK_INTERVAL_MS", "x"), ("DASHBOARD_GRAPH_BG_COLOR", "black")]).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
    }

    #[test]
    fn origins_are_normalised_and_validated() {
        let s = parse(&[
            ("PUBLIC_ORIGIN", "HTTPS://Example.com:443/"),
            ("EXTRA_ALLOWED_ORIGINS", "http://localhost:5173, ,http://127.0.0.1:80"),
        ])
        .unwrap();
        assert_eq!(s.http.public_origin, "https://example.com");
        assert_eq!(
            s.http.extra_allowed_origins,
            vec!["http://localhost:5173".to_string(), "http://127.0.0.1".to_string()]
        );
        assert!(s.http.origin_allowed("https://example.com"));
        assert!(s.http.origin_allowed("http://localhost:5173"));
        assert!(!s.http.origin_allowed("https://evil.example"));
        assert!(!s.http.origin_allowed("null"));
        assert!(!s.http.origin_allowed("http://localhost:5174"));

        rejects(&[("PUBLIC_ORIGIN", "llm.example.com")], "PUBLIC_ORIGIN");
        rejects(&[("PUBLIC_ORIGIN", "https://llm.example.com/app")], "PUBLIC_ORIGIN");
        rejects(&[("PUBLIC_ORIGIN", "ftp://llm.example.com")], "PUBLIC_ORIGIN");
        rejects(&[("PUBLIC_ORIGIN", "  ")], "PUBLIC_ORIGIN");
        // Required: no deployment's origin is a sensible default for another
        let missing = Settings::parse(|_| None).unwrap_err();
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].starts_with("PUBLIC_ORIGIN is required"), "{missing:?}");
        rejects(
            &[("EXTRA_ALLOWED_ORIGINS", "http://ok.test,http://bad.test:x")],
            "EXTRA_ALLOWED_ORIGINS",
        );
    }

    #[test]
    fn auth_rules_between_values() {
        rejects(
            &[("AUTH_PASSWORD_MIN_LEN", "20"), ("AUTH_PASSWORD_MAX_LEN", "19")],
            "AUTH_PASSWORD_MAX_LEN",
        );
        rejects(
            &[("AUTH_ARGON2_PARALLELISM", "4"), ("AUTH_ARGON2_MEMORY_KIB", "31")],
            "AUTH_ARGON2_MEMORY_KIB",
        );
        rejects(&[("AUTH_ARGON2_ITERATIONS", "0")], "AUTH_ARGON2_ITERATIONS");
        rejects(&[("AUTH_SIGNUP_ENABLED", "sometimes")], "AUTH_SIGNUP_ENABLED");
        let s = parse(&[("COOKIE_SECURE", "false"), ("SESSION_ABSOLUTE_TIMEOUT_DAYS", "7")]).unwrap();
        assert!(!s.http.cookie_secure);
        assert_eq!(s.auth.remember_days, 7);
        assert_eq!(s.auth.session_absolute_timeout, Duration::from_secs(7 * 86400));
        // Allowed but warned about.
        let s = parse(&[("PUBLIC_ORIGIN", "http://192.168.1.5:7070")]).unwrap();
        assert_eq!(s.warnings().len(), 1);
    }

    #[test]
    fn the_example_config_parses_to_the_compiled_defaults() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../config.env.example");
        let file = parse_dotenv(&std::fs::read_to_string(path).unwrap());
        let s = Settings::parse(|key| file.get(key).cloned()).expect("config.env.example is valid");
        let defaults = parse(&[]).unwrap();
        assert_eq!(s.client, defaults.client, "the pushed values, inference included");
        assert_eq!(s.catalog_file, defaults.catalog_file);
        assert_eq!(s.chat, defaults.chat);
        assert_eq!(s.jobs, defaults.jobs);
        assert_eq!(s.db_backups, defaults.db_backups);
    }

    #[test]
    fn backup_settings_have_ranges_and_default_to_the_data_dir() {
        let s = parse(&[]).unwrap();
        assert_eq!(
            s.db_backups,
            BackupSettings {
                interval: Duration::from_secs(24 * 3_600),
                keep: 7,
                dir: "data/backups".into(),
            }
        );
        let s = parse(&[("DB_PATH", "/app/data/delegation.db")]).unwrap();
        assert_eq!(s.db_backups.dir, "/app/data/backups");
        let s = parse(&[("DB_PATH", "delegation.db")]).unwrap();
        assert_eq!(s.db_backups.dir, "backups");
        let s = parse(&[
            ("DB_BACKUP_INTERVAL_HOURS", "0"),
            ("DB_BACKUP_KEEP", "100"),
            ("DB_BACKUP_DIR", "/backups"),
        ])
        .unwrap();
        assert_eq!(
            s.db_backups,
            BackupSettings {
                interval: Duration::ZERO,
                keep: 100,
                dir: "/backups".into(),
            }
        );
        assert!(parse(&[("DB_BACKUP_INTERVAL_HOURS", "168")]).is_ok());
        rejects(&[("DB_BACKUP_INTERVAL_HOURS", "169")], "DB_BACKUP_INTERVAL_HOURS");
        rejects(&[("DB_BACKUP_KEEP", "0")], "DB_BACKUP_KEEP");
        rejects(&[("DB_BACKUP_KEEP", "101")], "DB_BACKUP_KEEP");
    }

    #[test]
    fn catalog_files_are_checked() {
        let entry = |extra: serde_json::Value| {
            let mut e = serde_json::json!({
                "id": "qwen2.5-7b-instruct-q4_k_m",
                "name": "Qwen2.5 7B Instruct (Q4_K_M)",
                "url": "https://huggingface.co/bartowski/Qwen2.5-7B-Instruct-GGUF/resolve/main/Qwen2.5-7B-Instruct-Q4_K_M.gguf",
                "sha256": "65b8fcd92af6b4fefa935c625d1ac27ea29dcb6ee14589c55a8f115ceaaa1423",
                "size_bytes": 4683074240u64,
                "context": 8192
            });
            for (k, v) in extra.as_object().unwrap() {
                e[k] = v.clone();
            }
            serde_json::Value::Array(vec![e]).to_string()
        };
        let ok = catalog_from_json(&entry(serde_json::json!({})), 2048, Origin::File).unwrap();
        assert_eq!(ok[0].spec.source.size_bytes, 4_683_074_240);
        assert_eq!(ok[0].spec.context_length, Some(8192));
        assert_eq!(ok[0].spec.min_runtime_version, None);
        assert_eq!((ok[0].hf.as_ref(), ok[0].origin), (None, Origin::File));
        let bad = |extra: serde_json::Value, expect: &str| {
            let errors = catalog_from_json(&entry(extra), 2048, Origin::File).unwrap_err();
            assert!(errors.iter().any(|e| e.contains(expect)), "{expect}: {errors:?}");
        };
        bad(serde_json::json!({ "id": "../x" }), "id must be");
        bad(serde_json::json!({ "url": "http://x/y.gguf" }), "https://");
        bad(serde_json::json!({ "sha256": "abc" }), "sha256");
        bad(serde_json::json!({ "size_bytes": 0 }), "size_bytes");
        bad(serde_json::json!({ "context": 1024 }), "INFERENCE_MAX_TOKENS");
        bad(
            serde_json::json!({ "min_runtime_version": "12110" }),
            "min_runtime_version",
        );
        bad(serde_json::json!({ "surprise": 1 }), "unknown field");

        // hf: checked, and must agree with the url.
        let hf = |repo: &str, file: &str| serde_json::json!({ "hf": { "repo": repo, "file": file } });
        let with_hf = catalog_from_json(
            &entry(hf(
                "bartowski/Qwen2.5-7B-Instruct-GGUF",
                "Qwen2.5-7B-Instruct-Q4_K_M.gguf",
            )),
            2048,
            Origin::File,
        )
        .unwrap();
        assert_eq!(
            with_hf[0].hf.as_ref().unwrap().repo,
            "bartowski/Qwen2.5-7B-Instruct-GGUF"
        );
        bad(hf("bartowski", "Qwen2.5-7B-Instruct-Q4_K_M.gguf"), "hf.repo");
        bad(
            hf("bartowski/Qwen2.5-7B-Instruct-GGUF", "Qwen2.5-7B-Instruct-Q4_K_M.bin"),
            "hf.file",
        );
        bad(
            hf(
                "bartowski/Qwen2.5-7B-Instruct-GGUF",
                "sub/Qwen2.5-7B-Instruct-Q4_K_M.gguf",
            ),
            "hf.file",
        );
        bad(
            hf(
                "bartowski/Qwen2.5-7B-Instruct-GGUF",
                "..Qwen2.5-7B-Instruct-Q4_K_M.gguf",
            ),
            "hf.file",
        );
        bad(
            hf(
                "someone-else/Qwen2.5-7B-Instruct-GGUF",
                "Qwen2.5-7B-Instruct-Q4_K_M.gguf",
            ),
            "to match hf",
        );
        bad(
            serde_json::json!({ "hf": {
                "repo": "bartowski/Qwen2.5-7B-Instruct-GGUF",
                "file": "Qwen2.5-7B-Instruct-Q4_K_M.gguf",
                "revision": "0123456789abcdef0123456789abcdef01234567"
            } }),
            "resolve/0123456789abcdef0123456789abcdef01234567/",
        );
        bad(
            serde_json::json!({ "hf": { "repo": "a/b", "file": "c.gguf", "extra": 1 } }),
            "unknown field",
        );
        let twice = format!(
            "[{0},{0}]",
            entry(serde_json::json!({}))
                .trim_start_matches('[')
                .trim_end_matches(']')
        );
        assert!(catalog_from_json(&twice, 2048, Origin::File).unwrap_err()[0].contains("used twice"));
        let errors = parse(&[("MODEL_CATALOG_PATH", "/nonexistent/catalog.json")]).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("MODEL_CATALOG_PATH")), "{errors:?}");
    }

    #[test]
    fn inference_settings_are_validated() {
        let s = parse(&[
            ("INFERENCE_MAX_CONCURRENT", "2"),
            ("INFERENCE_THREADS", "8"),
            ("INFERENCE_IDLE_UNLOAD_SECS", "0"),
            ("INFERENCE_ECHO_MODEL", "true"),
        ])
        .unwrap();
        assert_eq!(s.client.inference.max_concurrent, 2);
        assert_eq!(s.client.inference.threads, 8);
        assert_eq!(s.client.inference.idle_unload_secs, 0);
        assert!(s.client.inference.echo_model_enabled);
        assert!(
            !parse(&[]).unwrap().client.inference.echo_model_enabled,
            "off by default"
        );

        rejects(&[("INFERENCE_MAX_CONCURRENT", "0")], "INFERENCE_MAX_CONCURRENT");
        rejects(&[("INFERENCE_MAX_CONCURRENT", "65")], "INFERENCE_MAX_CONCURRENT");
        rejects(&[("INFERENCE_DEFAULT_CONTEXT", "100")], "INFERENCE_DEFAULT_CONTEXT");
        rejects(
            &[("INFERENCE_PROGRESS_INTERVAL_MS", "10")],
            "INFERENCE_PROGRESS_INTERVAL_MS",
        );
        rejects(&[("INFERENCE_ECHO_MODEL", "maybe")], "INFERENCE_ECHO_MODEL");
        // The reply has to leave room for a prompt, in INFERENCE_DEFAULT_CONTEXT
        // and in the built-in 0.5B model's 4096 tokens (the 7B has 8192).
        let errors = parse(&[("INFERENCE_MAX_TOKENS", "4096")]).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[1].contains("qwen2.5-0.5b-instruct-q4_k_m"), "{errors:?}");
    }

    #[test]
    fn test_model_keys_are_ignored_with_a_warning() {
        let set = [
            ("TEST_MODEL_ID", "something-else"),
            ("TEST_MODEL_URL", "not even a url"),
        ];
        let lines = replaced_keys_in_use(|k| set.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string()));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines.iter().all(|l| l.contains("ignored") && l.contains("built in")),
            "{lines:?}"
        );
        // Not an error, and the catalog is the built-in one regardless.
        let s = parse(&set).unwrap();
        assert!(s.catalog_file.is_empty());
        let catalog = crate::models::catalog::Catalog::from_settings(&s);
        assert!(catalog.get("something-else").is_none());
        assert!(catalog.get("qwen2.5-0.5b-instruct-q4_k_m").is_some());
    }

    #[test]
    fn catalog_file_entries_come_after_the_builtin_ones_and_cant_replace_them() {
        let dir = std::env::temp_dir().join(format!("delegation-config-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, id: &str| {
            let path = dir.join(name);
            let entry = serde_json::json!([{
                "id": id,
                "name": "Some model",
                "url": "https://example.com/m.gguf",
                "sha256": "ab".repeat(32),
                "size_bytes": 10
            }]);
            std::fs::write(&path, entry.to_string()).unwrap();
            path.to_string_lossy().into_owned()
        };
        let distinct = write("distinct.json", "some-model");
        let clash = write("clash.json", "qwen2.5-7b-instruct-q4_k_m");
        let s = parse(&[("MODEL_CATALOG_PATH", &distinct)]).unwrap();
        let ids: Vec<String> = crate::models::catalog::Catalog::from_settings(&s)
            .list()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(
            ids,
            [
                "qwen2.5-0.5b-instruct-q4_k_m",
                "qwen2.5-7b-instruct-q4_k_m",
                "some-model"
            ]
        );
        let errors = parse(&[("MODEL_CATALOG_PATH", &clash)]).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("built-in catalog id"), "{errors:?}");
    }

    #[test]
    fn warns_about_replaced_keys() {
        let set = ["SERVER_HEARTBEAT_TIMEOUT_MS", "CLIENT_HEARTBEAT_INTERVAL_MS"];
        let lines = replaced_keys_in_use(|k| set.contains(&k).then(|| "1".to_string()));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("SERVER_HEARTBEAT_TIMEOUT_MS"));
    }
}
